//! Minimal MCP (Model Context Protocol) client — stdio transport
//! only — plus the curated preset registry and the per-workspace
//! config merge helpers.
//!
//! Design (ADR 0033): the coder does **not** advertise every tool
//! of every enabled MCP server to the model. Instead two meta-tools
//! (`mcp_list_tools` / `mcp_call`, defined in
//! [`crate::tools::ToolRegistry`]) carry the enabled-server list in
//! their descriptions; per-server tool schemas only enter the
//! context when the model asks for them. That keeps the tool list
//! stable and the token cost proportional to actual use.
//!
//! The client is hand-rolled rather than pulling in an MCP SDK:
//! stdio MCP is newline-delimited JSON-RPC 2.0 with a three-step
//! handshake — the same "few hundred lines around a parser" bet as
//! the inference client (ADR 0010).

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::future::join_all;
use moon_protocol::coder_mcp::{CoderMcpWorkspaceConfig, McpServerConfig, McpServerStatus};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin};
use tokio::sync::{oneshot, Mutex};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::error::CoderError;

/// Protocol revision we ask for at `initialize`. Servers negotiate
/// down when they're older; we don't gate on the reply.
const MCP_PROTOCOL_VERSION: &str = "2025-06-18";

/// Handshake + `tools/list` budget. Generous because `npx`-shaped
/// servers may download their package on first spawn.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(60);

/// Per-`tools/call` budget. Browser automation steps are slow but
/// bounded; a genuinely hung server shouldn't park a turn forever.
const CALL_TIMEOUT: Duration = Duration::from_secs(120);

/// Grace period after closing stdin (EOF) for an MCP server and its
/// browser descendants to shut down cleanly before we escalate to
/// `SIGTERM`.
const SHUTDOWN_EOF_GRACE: Duration = Duration::from_secs(2);

/// Grace period after `SIGTERM` to a host process group before
/// sending `SIGKILL`.
const SHUTDOWN_TERM_GRACE: Duration = Duration::from_secs(1);

/// Cap on the container-side cleanup `docker exec` sweep so a
/// stopped or unresponsive container never blocks teardown.
const CONTAINER_SWEEP_TIMEOUT: Duration = Duration::from_secs(5);

/// Env var stamped on container-spawned MCP servers so their entire
/// descendant tree (`npx` → `node` → `chromium` / SwiftShader) can
/// be located and reaped via `/proc/*/environ` if stdin EOF doesn't
/// tear them all down.
const CONTAINER_CONN_ENV: &str = "MOON_MCP_CONN";

/// Process-unique counter for [`CONTAINER_CONN_ENV`] tags.
static NEXT_CONN_SEQ: AtomicU64 = AtomicU64::new(1);

/// The `@playwright/mcp` version the preset spawns. Pinned, not
/// `@latest`: the server only launches the chromium revision its own
/// playwright dependency expects, and moon-base pre-installs exactly
/// that revision (`images/moon-base/Dockerfile` derives it from this
/// same pin — keep the `PLAYWRIGHT_MCP_VERSION` ARG there in sync).
/// `@latest` drifted a revision ahead within days of an image bake
/// and every fresh container regressed to a 170 MB download or a
/// hard "not installed" loop (ADR 0033).
pub const PLAYWRIGHT_MCP_VERSION: &str = "0.0.79";

/// The curated preset list. Bootstrap posture: playwright is the
/// server the team actually asked for; further presets are added
/// when someone needs them, not preemptively.
pub fn preset_servers() -> Vec<McpServerConfig> {
	vec![McpServerConfig {
		id: "playwright".into(),
		label: "Playwright".into(),
		command: "npx".into(),
		// `--browser chromium` pins Playwright's bundled Chromium
		// (`npx playwright install chromium`) instead of the
		// server's default `chrome` channel, which requires real
		// Google Chrome at /opt/google/chrome — not installable on
		// every distro and not something a dev box should need.
		args: vec![
			"-y".into(),
			format!("@playwright/mcp@{PLAYWRIGHT_MCP_VERSION}"),
			"--browser".into(),
			"chromium".into(),
			// The coder drives the browser via snapshots; a headed
			// window popping open on the dev's display is noise,
			// and the server runs in the (display-less) workspace
			// container.
			"--headless".into(),
			// In-memory profile. Without this the server locks a
			// shared persistent profile dir and the *second*
			// concurrent instance (per-session isolation spawns one
			// per running agent) dies with "browser already in
			// use". Costs persisted logins across sessions, which
			// nothing relied on; state still persists across calls
			// within a session because the instance stays alive.
			"--isolated".into(),
		],
		env: Default::default(),
		// No `--output-dir`: artefacts land in the server's own
		// default, `<roots[0]>/.playwright-mcp`, which the `roots`
		// capability makes deterministic (see ADR 0033). The
		// trade-off is a visible untracked dir in repos that don't
		// ignore it.
		//
		// The screenshot guidance below exists because a session
		// burned four tool calls hunting for a `filename` shot:
		// playwright resolves a bare `filename` against the
		// workspace root (not `.playwright-mcp/`), reports it as
		// an anchorless `./name.png`, and only returns pixels
		// inline when *it* names the file. Omitting `filename` is
		// strictly better for the coder — no path to guess, no
		// stray file in the repo.
		description: "Browser automation via Playwright: navigate, click, type, take accessibility snapshots and \
		              screenshots of real pages. Use it to exercise or debug a running web app. For screenshots, \
		              omit `filename` — the image comes back inline; a supplied `filename` saves into the \
		              workspace root (leaving a file you must clean up) and returns no pixels."
			.into(),
	}]
}

/// Merge presets + a workspace's custom servers into the settings
/// UI's row shape. Presets first, in registry order; customs after,
/// in insertion order. A custom entry whose id collides with a
/// preset is skipped (the preset wins).
pub fn server_rows(config: &CoderMcpWorkspaceConfig) -> Vec<McpServerStatus> {
	let presets = preset_servers();
	let mut rows: Vec<McpServerStatus> = presets
		.iter()
		.map(|preset| McpServerStatus {
			config: preset.clone(),
			preset: true,
			enabled: config.enabled.iter().any(|id| id == &preset.id),
		})
		.collect();
	for custom in &config.custom {
		if presets.iter().any(|preset| preset.id == custom.id) {
			continue;
		}
		rows.push(McpServerStatus {
			config: custom.clone(),
			preset: false,
			enabled: config.enabled.iter().any(|id| id == &custom.id),
		});
	}
	rows
}

/// The subset of servers currently enabled for a workspace, in row
/// order. This is what the meta-tool definitions advertise and what
/// dispatch validates against.
pub fn enabled_servers(config: &CoderMcpWorkspaceConfig) -> Vec<McpServerConfig> {
	server_rows(config)
		.into_iter()
		.filter(|row| row.enabled)
		.map(|row| row.config)
		.collect()
}

/// Owns the live connections, keyed by server id **plus the session
/// driving the call**. Connections are spawned lazily on first use
/// and kept alive across turns — that's deliberate: playwright's
/// value is a browser session that persists between `mcp_call`s.
/// The per-session dimension exists because a coordinator fleet
/// runs turns in parallel: sharing one playwright process meant
/// every worker fought over the same browser's "current tab" (tab
/// switches are global state, so even disciplined per-agent tab
/// usage races). Each session now gets its own server instance —
/// its own browser. The session comes from the turn-scoped
/// [`crate::inference::SESSION_HINT`] task-local; calls outside a
/// turn (settings probes) fall back to a shared per-server slot.
/// Children die with the IDE (`kill_on_drop`), when the user
/// disables the server, or when the session's worker is retired.
#[derive(Default)]
pub struct McpManager {
	connections: Mutex<HashMap<String, Arc<McpConnection>>>,
}

/// Composite connection key. `\u{1}` can't appear in a server id
/// (ids are slug-validated) so the two dimensions can't collide.
fn connection_key(server_id: &str) -> String {
	let session = crate::inference::SESSION_HINT
		.try_with(|s| s.clone())
		.unwrap_or_default();
	format!("{server_id}\u{1}{session}")
}

impl McpManager {
	/// `tools/list`, spawning + handshaking the server first if it
	/// isn't running yet. Follows `nextCursor` pagination.
	pub async fn list_tools(
		&self,
		config: &McpServerConfig,
		spawn: &McpSpawnTarget,
		cancel: &CancellationToken,
	) -> Result<Vec<Value>, CoderError> {
		let conn = self.connection(config, spawn, cancel).await?;
		let mut tools = Vec::new();
		let mut cursor: Option<String> = None;
		loop {
			let params = match &cursor {
				Some(c) => json!({ "cursor": c }),
				None => json!({}),
			};
			let result = self
				.request(&conn, config, "tools/list", params, HANDSHAKE_TIMEOUT, cancel)
				.await?;
			if let Some(page) = result.get("tools").and_then(Value::as_array) {
				tools.extend(page.iter().cloned());
			}
			match result.get("nextCursor").and_then(Value::as_str) {
				Some(next) if !next.is_empty() => cursor = Some(next.to_string()),
				_ => break,
			}
		}
		Ok(tools)
	}

	/// `tools/call`. An MCP-level `isError: true` result becomes a
	/// thrown [`CoderError`] carrying the server's content — the
	/// tool-error convention the loop already feeds back to the
	/// model as `isError: true`.
	/// `images_ok` gates the typed-image path: `false` (active model
	/// takes no image input) renders image blocks as "not attached"
	/// notes steering the model toward text alternatives, and skips
	/// the attachment collection entirely.
	pub async fn call_tool(
		&self,
		config: &McpServerConfig,
		spawn: &McpSpawnTarget,
		tool: &str,
		args: Value,
		cancel: &CancellationToken,
		images_ok: bool,
	) -> Result<Value, CoderError> {
		let conn = self.connection(config, spawn, cancel).await?;
		let params = json!({ "name": tool, "arguments": args });
		let result = self
			.request(&conn, config, "tools/call", params, CALL_TIMEOUT, cancel)
			.await?;
		let text = cap_result_text(spawn.host_paths(&render_content(&result, images_ok)));
		if result.get("isError").and_then(Value::as_bool).unwrap_or(false) {
			return Err(CoderError::tool_failed("mcp_call", text));
		}
		let images = if images_ok {
			collect_images(&result).await
		} else {
			Vec::new()
		};
		let mut out = json!({
			"server": config.id,
			"tool": tool,
			"content": text,
		});
		// `images` is the runner's typed-image convention: the
		// key leaves the text projection and reaches the model as
		// real image blocks. A playwright screenshot is the case
		// this exists for.
		if !images.is_empty() {
			out
				.as_object_mut()
				.expect("mcp result object")
				.insert("images".into(), serde_json::to_value(images).unwrap_or_default());
		}
		Ok(out)
	}

	/// Drop and gracefully shut down a server's connections — every
	/// session's instance of it. Called when the user disables or
	/// removes the server.
	pub async fn drop_connection(&self, id: &str) {
		let removed = self.take_matching(|key| key.split('\u{1}').next() == Some(id)).await;
		shutdown_connections(removed).await;
	}

	/// Drop and gracefully shut down the connections a specific
	/// session owns (all servers). Called when a worker is retired,
	/// a sub-agent finishes, a session is deleted, or the idle
	/// reaper fires so headless browsers don't outlive the session.
	pub async fn drop_session_connections(&self, session_id: &str) {
		let removed = self
			.take_matching(|key| key.split('\u{1}').nth(1) == Some(session_id))
			.await;
		shutdown_connections(removed).await;
	}

	/// Drop and gracefully shut down every live connection. Called
	/// when the workspace stops (`AppCore::stop_all`) or when the
	/// session's bash target flips (host ↔ container, ADR 0041) so
	/// no server or browser descendant survives past the flip or
	/// IDE exit.
	pub async fn drop_all_connections(&self) {
		let removed: Vec<Arc<McpConnection>> = {
			let mut guard = self.connections.lock().await;
			guard.drain().map(|(_, conn)| conn).collect()
		};
		shutdown_connections(removed).await;
	}

	async fn take_matching<F>(&self, mut predicate: F) -> Vec<Arc<McpConnection>>
	where
		F: FnMut(&str) -> bool,
	{
		let mut guard = self.connections.lock().await;
		let keys: Vec<String> = guard.keys().filter(|k| predicate(k)).cloned().collect();
		keys.into_iter().filter_map(|k| guard.remove(&k)).collect()
	}

	async fn connection(
		&self,
		config: &McpServerConfig,
		spawn: &McpSpawnTarget,
		cancel: &CancellationToken,
	) -> Result<Arc<McpConnection>, CoderError> {
		let key = connection_key(&config.id);
		let mut connections = self.connections.lock().await;
		if let Some(existing) = connections.get(&key) {
			if existing.alive().await {
				return Ok(existing.clone());
			}
			if let Some(dead) = connections.remove(&key) {
				dead.shutdown().await;
			}
		}
		let conn = Arc::new(McpConnection::spawn(config, spawn)?);
		// Handshake while holding the map lock: serialises
		// concurrent first-calls onto one spawn instead of racing
		// two children for the same server id.
		// `roots` tells the server which directories this session
		// is about — the workspace's bound folders. Servers use it
		// to scope file access and to resolve relative paths
		// (playwright derives both its output dir and its
		// file-access sandbox from the first root), so declaring
		// it beats every per-server path workaround. `listChanged:
		// false` because we don't push updates: a server picks its
		// roots up at handshake, and a bound-folder change during
		// a live session is rare enough to be covered by the
		// respawn on disable/enable.
		let init_params = json!({
			"protocolVersion": MCP_PROTOCOL_VERSION,
			"capabilities": { "roots": { "listChanged": false } },
			"clientInfo": { "name": "moon-ide", "version": env!("CARGO_PKG_VERSION") },
		});
		if let Err(err) = conn.request("initialize", init_params, HANDSHAKE_TIMEOUT, cancel).await {
			conn.shutdown().await;
			return Err(CoderError::tool_failed(
				"mcp_call",
				format!("MCP server `{}` failed to initialize: {err}", config.id),
			));
		}
		if let Err(err) = conn.notify("notifications/initialized", json!({})).await {
			conn.shutdown().await;
			return Err(err);
		}
		connections.insert(key, conn.clone());
		Ok(conn)
	}

	async fn request(
		&self,
		conn: &Arc<McpConnection>,
		config: &McpServerConfig,
		method: &str,
		params: Value,
		timeout: Duration,
		cancel: &CancellationToken,
	) -> Result<Value, CoderError> {
		let result = conn.request(method, params, timeout, cancel).await;
		if let Err(err) = &result {
			// A dead child can't serve the next call either — reap
			// just this session's instance (and any surviving
			// descendants) so the next call respawns fresh without
			// disturbing sibling sessions' browsers. Aborts keep
			// the connection: the server is fine, the user just
			// hit Esc.
			if !matches!(err, CoderError::Aborted) && !conn.alive().await {
				let key = connection_key(&config.id);
				let removed = self.connections.lock().await.remove(&key);
				if let Some(dead) = removed {
					dead.shutdown().await;
				} else {
					conn.shutdown().await;
				}
			}
		}
		result
	}
}

/// One workspace directory advertised to servers over the MCP
/// `roots` capability, in the *server's* path space (container
/// paths for a container spawn).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpRoot {
	pub path: String,
	pub name: String,
}

/// A bound folder's bind-mount pair, used to rewrite paths a
/// container-side server reports back into host paths the coder's
/// filesystem tools resolve against.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpMount {
	pub host_root: String,
	pub container_root: String,
}

/// Where to spawn a server process, resolved by the caller (the
/// tool registry knows the workspace's container name + cwd; this
/// module doesn't probe docker itself). MCP servers follow the
/// workspace: container when the shell is running, host
/// otherwise — wherever the coder's `bash` would run. There is
/// deliberately no per-server knob (an early `runs` config field
/// was removed unused; the workspace mode *is* the answer).
pub struct McpSpawnTarget {
	pub kind: McpSpawnKind,
	/// Bound folders to advertise via `roots/list`, **active
	/// folder first** — servers that accept a single workspace
	/// root take the first one (playwright derives its output
	/// dir and its file-access sandbox from it).
	pub roots: Vec<McpRoot>,
	/// Mount pairs for container→host path rewriting. Empty for
	/// a host spawn (paths already are host paths).
	pub mounts: Vec<McpMount>,
}

pub enum McpSpawnKind {
	Host { cwd: String },
	Container { name: String, cwd: String },
}

impl McpSpawnTarget {
	/// Rewrite container-local absolute paths in `text` to their
	/// host-side equivalent, so the model can hand a reported
	/// file path straight to the (host-side) filesystem tools.
	/// Covers every bound folder's mount, not just the active
	/// one — a server told about all roots can report a path in
	/// any of them. No-op for a host spawn.
	fn host_paths(&self, text: &str) -> String {
		let mut out = text.to_owned();
		for mount in &self.mounts {
			out = replace_path_prefix(&out, &mount.container_root, &mount.host_root);
		}
		out
	}
}

/// Replace every occurrence of `from` in `text` with `to`, but only
/// where `from` ends at a **path boundary** — end of string, or a
/// character that can't continue a path segment. Without the
/// boundary check, mapping `/workspace/app` would also rewrite the
/// unrelated `/workspace/app-2`. Servers embed paths in prose
/// (`saved to <p>`, `denied: <p>, <p>`), so the boundary set has to
/// cover punctuation, not just `/`.
fn replace_path_prefix(text: &str, from: &str, to: &str) -> String {
	if from.is_empty() {
		return text.to_owned();
	}
	let mut out = String::with_capacity(text.len());
	let mut rest = text;
	while let Some(idx) = rest.find(from) {
		let (before, matched) = rest.split_at(idx);
		let after = &matched[from.len()..];
		out.push_str(before);
		let continues_segment = after
			.chars()
			.next()
			.is_some_and(|c| c.is_alphanumeric() || matches!(c, '.' | '_' | '-' | '~'));
		out.push_str(if continues_segment { from } else { to });
		rest = after;
	}
	out.push_str(rest);
	out
}

/// The `roots/list` result: one entry per bound folder as a
/// `file://` URI, in the server's own path space. Order is
/// meaningful — servers that only take a single workspace root use
/// the first, which is why the caller puts the active folder there.
fn roots_result(roots: &[McpRoot]) -> Value {
	let entries: Vec<Value> = roots
		.iter()
		.map(|root| {
			json!({
				"uri": file_uri(&root.path),
				"name": root.name,
			})
		})
		.collect();
	json!({ "roots": entries })
}

/// `file://` URI for an absolute path. Percent-encodes the few
/// characters that would otherwise break URI parsing on the
/// server side; the segment separator is left intact.
fn file_uri(path: &str) -> String {
	let mut out = String::from("file://");
	for ch in path.chars() {
		match ch {
			'%' => out.push_str("%25"),
			' ' => out.push_str("%20"),
			'#' => out.push_str("%23"),
			'?' => out.push_str("%3F"),
			c => out.push(c),
		}
	}
	out
}

/// Write one newline-delimited JSON-RPC message. Shared by the
/// request path and the reader task's reply path so the framing
/// lives in one place.
async fn write_line(stdin: &mut ChildStdin, message: &Value) -> Result<(), CoderError> {
	let mut line =
		serde_json::to_string(message).map_err(|err| CoderError::Internal(format!("mcp: serialize message: {err}")))?;
	line.push('\n');
	stdin
		.write_all(line.as_bytes())
		.await
		.map_err(|err| CoderError::tool_failed("mcp_call", format!("MCP server stdin closed: {err}")))?;
	stdin
		.flush()
		.await
		.map_err(|err| CoderError::tool_failed("mcp_call", format!("MCP server stdin closed: {err}")))
}

/// In-flight requests parked on their response oneshots, keyed by
/// JSON-RPC id. `Err` carries the server's error message (or
/// "exited").
type PendingMap = Arc<std::sync::Mutex<HashMap<u64, oneshot::Sender<Result<Value, String>>>>>;

enum CleanupTarget {
	Host {
		#[cfg(unix)]
		pgid: Option<i32>,
	},
	Container {
		name: String,
		tag: String,
	},
}

struct McpConnection {
	server_id: String,
	child: Mutex<Child>,
	/// Shared with the reader task, which writes responses to
	/// server→client requests (`roots/list`) on the same pipe.
	/// Wrapped in `Option` so [`Self::shutdown`] can close stdin
	/// eagerly (delivering EOF to the server) instead of waiting on
	/// the reader task to drop its `Arc` clone — descendants such as
	/// Chromium keep stdout open after `npx` dies, which otherwise
	/// kept the reader alive and held stdin open indefinitely.
	stdin: Arc<Mutex<Option<ChildStdin>>>,
	pending: PendingMap,
	next_id: AtomicU64,
	reader_task: std::sync::Mutex<Option<JoinHandle<()>>>,
	stderr_task: std::sync::Mutex<Option<JoinHandle<()>>>,
	cleanup: CleanupTarget,
	shut_down: AtomicBool,
}

async fn shutdown_connections(conns: Vec<Arc<McpConnection>>) {
	join_all(conns.iter().map(|conn| conn.shutdown())).await;
}

impl McpConnection {
	fn spawn(config: &McpServerConfig, target: &McpSpawnTarget) -> Result<Self, CoderError> {
		let conn_tag = format!(
			"{}-{}",
			std::process::id(),
			NEXT_CONN_SEQ.fetch_add(1, Ordering::Relaxed)
		);
		let mut command = match &target.kind {
			McpSpawnKind::Host { cwd } => {
				let mut command = tokio::process::Command::new(&config.command);
				command.args(&config.args).current_dir(cwd).envs(&config.env);
				// Isolate the server and its entire descendant tree
				// (`npx` → `playwright-mcp` → `chromium` / SwiftShader)
				// into a dedicated process group so shutdown can signal
				// `-pgid` instead of only the direct wrapper process.
				#[cfg(unix)]
				command.process_group(0);
				command
			}
			// `-i` keeps stdin open — that *is* the transport.
			// No `-t`: a TTY would garble the JSON framing.
			McpSpawnKind::Container { name, cwd } => {
				let mut command = tokio::process::Command::new("docker");
				command.arg("exec").arg("-i").arg("-w").arg(cwd);
				// Stamp every container-side process tree with a unique
				// env tag so teardown can reap surviving descendants via
				// `/proc/*/environ` if stdin EOF doesn't close them all.
				command.arg("-e").arg(format!("{CONTAINER_CONN_ENV}={conn_tag}"));
				// `docker exec` inherits the container's image env only
				// (no login shell, no .bashrc), so per-server env has to
				// ride on the exec call itself.
				for (key, value) in &config.env {
					command.arg("-e").arg(format!("{key}={value}"));
				}
				command.arg(name).arg(&config.command).args(&config.args);
				command
			}
		};
		command
			.stdin(std::process::Stdio::piped())
			.stdout(std::process::Stdio::piped())
			.stderr(std::process::Stdio::piped())
			.kill_on_drop(true);
		let mut child = command.spawn().map_err(|err| {
			CoderError::tool_failed(
				"mcp_call",
				format!("could not spawn MCP server `{}` ({}): {err}", config.id, config.command),
			)
		})?;
		let cleanup = match &target.kind {
			McpSpawnKind::Host { .. } => CleanupTarget::Host {
				#[cfg(unix)]
				pgid: child.id().and_then(|pid| i32::try_from(pid).ok()),
			},
			McpSpawnKind::Container { name, .. } => CleanupTarget::Container {
				name: name.clone(),
				tag: conn_tag,
			},
		};
		let stdout = child
			.stdout
			.take()
			.ok_or_else(|| CoderError::Internal("mcp: child stdout not piped".into()))?;
		let stdin = Arc::new(Mutex::new(Some(
			child
				.stdin
				.take()
				.ok_or_else(|| CoderError::Internal("mcp: child stdin not piped".into()))?,
		)));
		let pending: PendingMap = Arc::new(std::sync::Mutex::new(HashMap::new()));
		// Reader: one task per connection. Three kinds of inbound
		// message:
		//   - responses (`id`, no `method`) → the parked oneshot;
		//   - requests (`id` + `method`) → answered here, on the
		//     same pipe (that's `roots/list`, see `roots_result`);
		//   - notifications (`method`, no `id`) → logged, dropped.
		// On EOF every pending call fails with "server exited".
		let reader_pending = pending.clone();
		let reader_stdin = stdin.clone();
		let server_id = config.id.clone();
		let roots = target.roots.clone();
		let reader_task = tokio::spawn(async move {
			let mut lines = BufReader::new(stdout).lines();
			while let Ok(Some(line)) = lines.next_line().await {
				let Ok(message) = serde_json::from_str::<Value>(&line) else {
					tracing::debug!(server = %server_id, "mcp: skipping non-JSON stdout line");
					continue;
				};
				let method = message.get("method").and_then(Value::as_str);
				let Some(id) = message.get("id").and_then(Value::as_u64) else {
					if let Some(method) = method {
						tracing::debug!(server = %server_id, method, "mcp: ignoring server notification");
					}
					continue;
				};
				// Server→client request. Every request must get a
				// reply or the server blocks forever waiting —
				// hence the explicit "method not found" for
				// anything we don't implement.
				if let Some(method) = method {
					let reply = match method {
						"roots/list" => json!({ "jsonrpc": "2.0", "id": id, "result": roots_result(&roots) }),
						_ => json!({
							"jsonrpc": "2.0",
							"id": id,
							"error": { "code": -32601, "message": format!("method `{method}` not supported by moon-ide") },
						}),
					};
					let mut guard = reader_stdin.lock().await;
					let Some(stdin) = guard.as_mut() else {
						break;
					};
					if let Err(err) = write_line(stdin, &reply).await {
						tracing::debug!(server = %server_id, error = %err, method, "mcp: failed to answer server request");
					}
					continue;
				}
				let Some(sender) = reader_pending.lock().expect("mcp pending lock").remove(&id) else {
					continue;
				};
				let outcome = if let Some(error) = message.get("error") {
					Err(
						error
							.get("message")
							.and_then(Value::as_str)
							.map(str::to_string)
							.unwrap_or_else(|| error.to_string()),
					)
				} else {
					Ok(message.get("result").cloned().unwrap_or(Value::Null))
				};
				let _ = sender.send(outcome);
			}
			let orphans: Vec<_> = reader_pending.lock().expect("mcp pending lock").drain().collect();
			for (_, sender) in orphans {
				let _ = sender.send(Err("MCP server exited".into()));
			}
		});
		// Stderr → debug logs. MCP servers commonly chat on stderr
		// (npx progress bars, playwright banners); useful when a
		// server misbehaves, noise otherwise.
		let stderr_task = child.stderr.take().map(|stderr| {
			let server_id = config.id.clone();
			tokio::spawn(async move {
				let mut lines = BufReader::new(stderr).lines();
				while let Ok(Some(line)) = lines.next_line().await {
					tracing::debug!(server = %server_id, "mcp stderr: {line}");
				}
			})
		});
		Ok(Self {
			server_id: config.id.clone(),
			child: Mutex::new(child),
			stdin,
			pending,
			next_id: AtomicU64::new(1),
			reader_task: std::sync::Mutex::new(Some(reader_task)),
			stderr_task: std::sync::Mutex::new(stderr_task),
			cleanup,
			shut_down: AtomicBool::new(false),
		})
	}

	async fn alive(&self) -> bool {
		if self.shut_down.load(Ordering::Acquire) {
			return false;
		}
		matches!(self.child.lock().await.try_wait(), Ok(None))
	}

	async fn notify(&self, method: &str, params: Value) -> Result<(), CoderError> {
		let message = json!({ "jsonrpc": "2.0", "method": method, "params": params });
		self.write_line(&message).await
	}

	async fn request(
		&self,
		method: &str,
		params: Value,
		timeout: Duration,
		cancel: &CancellationToken,
	) -> Result<Value, CoderError> {
		let id = self.next_id.fetch_add(1, Ordering::Relaxed);
		let (tx, rx) = oneshot::channel();
		self.pending.lock().expect("mcp pending lock").insert(id, tx);
		let message = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
		if let Err(err) = self.write_line(&message).await {
			self.pending.lock().expect("mcp pending lock").remove(&id);
			return Err(err);
		}
		let outcome = tokio::select! {
			_ = cancel.cancelled() => {
				self.pending.lock().expect("mcp pending lock").remove(&id);
				return Err(CoderError::Aborted);
			}
			outcome = tokio::time::timeout(timeout, rx) => outcome,
		};
		match outcome {
			Ok(Ok(Ok(result))) => Ok(result),
			Ok(Ok(Err(message))) => Err(CoderError::tool_failed("mcp_call", message)),
			// Sender dropped without a reply — reader task ended.
			Ok(Err(_)) => Err(CoderError::tool_failed("mcp_call", "MCP server exited")),
			Err(_) => {
				self.pending.lock().expect("mcp pending lock").remove(&id);
				Err(CoderError::tool_failed(
					"mcp_call",
					format!("MCP request `{method}` timed out after {}s", timeout.as_secs()),
				))
			}
		}
	}

	async fn write_line(&self, message: &Value) -> Result<(), CoderError> {
		let mut guard = self.stdin.lock().await;
		let Some(stdin) = guard.as_mut() else {
			return Err(CoderError::tool_failed("mcp_call", "MCP server stdin closed"));
		};
		write_line(stdin, message).await
	}

	fn abort_io_tasks(&self) {
		if let Some(handle) = self.reader_task.lock().expect("mcp reader lock").take() {
			handle.abort();
		}
		if let Some(handle) = self.stderr_task.lock().expect("mcp stderr lock").take() {
			handle.abort();
		}
	}

	/// Gracefully stop the MCP server and guarantee its entire
	/// descendant tree (e.g. `npx` → `playwright-mcp` → `chromium`)
	/// is reaped:
	///
	/// 1. Abort IO tasks and close stdin immediately (MCP's graceful
	///    shutdown signal — Playwright closes its browser on EOF).
	/// 2. Wait briefly for the process and its descendants to exit.
	/// 3. Escalate to `SIGTERM` → `SIGKILL` against the whole host
	///    process group (`-pgid`), or sweep matching tagged processes
	///    inside the workspace container.
	async fn shutdown(&self) {
		if self.shut_down.swap(true, Ordering::AcqRel) {
			return;
		}
		self.abort_io_tasks();
		let orphans: Vec<_> = self.pending.lock().expect("mcp pending lock").drain().collect();
		for (_, sender) in orphans {
			let _ = sender.send(Err("MCP server stopped".into()));
		}
		// Close stdin before touching signals so well-behaved servers
		// exit cleanly on EOF and close their own child browsers.
		{
			let _ = self.stdin.lock().await.take();
		}

		let mut child = self.child.lock().await;
		match &self.cleanup {
			CleanupTarget::Host {
				#[cfg(unix)]
				pgid,
			} => {
				#[cfg(unix)]
				{
					let pgid = *pgid;
					if wait_for_exit_and_group(&mut child, pgid, SHUTDOWN_EOF_GRACE).await {
						return;
					}
					if let Some(pgid) = pgid {
						kill_process_group(pgid, libc::SIGTERM);
					}
					if wait_for_exit_and_group(&mut child, pgid, SHUTDOWN_TERM_GRACE).await {
						return;
					}
					if let Some(pgid) = pgid {
						kill_process_group(pgid, libc::SIGKILL);
					}
					let _ = child.start_kill();
					let _ = tokio::time::timeout(Duration::from_millis(500), child.wait()).await;
				}
				#[cfg(not(unix))]
				{
					if tokio::time::timeout(SHUTDOWN_EOF_GRACE, child.wait()).await.is_err() {
						let _ = child.kill().await;
					}
				}
			}
			CleanupTarget::Container { name, tag } => {
				if tokio::time::timeout(SHUTDOWN_EOF_GRACE, child.wait()).await.is_err() {
					let _ = child.kill().await;
				}
				// Even if `docker exec` exited, a wrapper (`npx`) can
				// leave Chromium descendants running inside the
				// container. Sweep any surviving tagged processes.
				sweep_container_processes(name, tag, &self.server_id).await;
			}
		}
	}
}

impl Drop for McpConnection {
	fn drop(&mut self) {
		self.abort_io_tasks();
		if self.shut_down.swap(true, Ordering::AcqRel) {
			return;
		}
		if let Ok(mut stdin) = self.stdin.try_lock() {
			stdin.take();
		}
		#[cfg(unix)]
		if let CleanupTarget::Host { pgid: Some(pgid) } = self.cleanup {
			kill_process_group(pgid, libc::SIGKILL);
		}
		if let Ok(mut child) = self.child.try_lock() {
			let _ = child.start_kill();
		}
	}
}

#[cfg(unix)]
fn pgid_alive(pgid: i32) -> bool {
	if pgid <= 0 {
		return false;
	}
	// `kill(-pgid, 0)` succeeds (or returns EPERM) iff at least one
	// process in the group still exists.
	let rc = unsafe { libc::kill(-pgid, 0) };
	if rc == 0 {
		return true;
	}
	std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
}

#[cfg(unix)]
fn kill_process_group(pgid: i32, signal: i32) {
	if pgid <= 0 {
		return;
	}
	let _ = unsafe { libc::kill(-pgid, signal) };
}

#[cfg(unix)]
async fn wait_for_exit_and_group(child: &mut Child, pgid: Option<i32>, grace: Duration) -> bool {
	let deadline = Instant::now() + grace;
	loop {
		let child_exited = matches!(child.try_wait(), Ok(Some(_)) | Err(_));
		let group_alive = pgid.is_some_and(pgid_alive);
		if child_exited && !group_alive {
			return true;
		}
		if Instant::now() >= deadline {
			return false;
		}
		tokio::time::sleep(Duration::from_millis(50)).await;
	}
}

/// Reap any container-side processes still carrying
/// `MOON_MCP_CONN=<tag>` after `docker exec` closed. Fast no-op when
/// the server already shut down cleanly on stdin EOF.
async fn sweep_container_processes(container_name: &str, tag: &str, server_id: &str) {
	const SWEEP_SCRIPT: &str = r#"
tag="MOON_MCP_CONN=$1"
pids=""
for p in /proc/[0-9]*/environ; do
	grep -qzF "$tag" "$p" 2>/dev/null || continue
	pid=${p#/proc/}
	pid=${pid%/environ}
	[ "$pid" = "$$" ] && continue
	pids="$pids $pid"
done
[ -z "$pids" ] && exit 0
kill -TERM $pids 2>/dev/null || true
sleep 0.5
for pid in $pids; do
	[ -d "/proc/$pid" ] && kill -KILL "$pid" 2>/dev/null || true
done
"#;
	let mut cmd = tokio::process::Command::new("docker");
	cmd
		.arg("exec")
		.arg(container_name)
		.arg("sh")
		.arg("-c")
		.arg(SWEEP_SCRIPT)
		.arg("_")
		.arg(tag)
		.stdin(std::process::Stdio::null())
		.stdout(std::process::Stdio::null())
		.stderr(std::process::Stdio::null())
		.kill_on_drop(true);
	let result = tokio::time::timeout(CONTAINER_SWEEP_TIMEOUT, cmd.status()).await;
	match result {
		Ok(Ok(_)) => {}
		Ok(Err(err)) => {
			tracing::debug!(server = %server_id, container = %container_name, %err, "mcp: container sweep failed");
		}
		Err(_) => {
			tracing::debug!(server = %server_id, container = %container_name, "mcp: container sweep timed out");
		}
	}
}

/// Largest image we forward to the model from an MCP result,
/// measured in base64 characters (~1.5 MB decoded). Playwright
/// screenshots at default viewport are far below this; anything
/// bigger stays a placeholder so one result can't crowd out the
/// context window.
const IMAGE_MAX_BASE64_CHARS: usize = 2_000_000;

/// Hard cap on the text projection of one `tools/call` result.
/// Built-in tools each bound their own output (`bash` 64 kB,
/// `read_file` / `web_fetch` 200 kB), but an MCP server can return
/// anything — one 331 kB `browser_run_code_unsafe` dump once pinned
/// a session's compaction keep-window above the compact threshold,
/// wedging it into a compaction-per-turn loop. Only the text leg is
/// capped; image blocks ride the typed `images` path and are never
/// touched.
const RESULT_TEXT_MAX_BYTES: usize = 100_000;

/// Truncate an oversized result text at a char boundary and append
/// a note telling the model how much was cut and how to get the
/// rest, so it iterates with a narrower query instead of assuming
/// it saw everything.
fn cap_result_text(text: String) -> String {
	if text.len() <= RESULT_TEXT_MAX_BYTES {
		return text;
	}
	let mut cut = RESULT_TEXT_MAX_BYTES;
	while cut > 0 && !text.is_char_boundary(cut) {
		cut -= 1;
	}
	let total = text.len();
	let mut out = text[..cut].to_string();
	out.push_str(&format!(
		"\n[mcp result truncated — {total} bytes total, first {cut} kept; narrow the query (filter, paginate, or aggregate server-side) and call again if you need the rest]"
	));
	out
}

/// Flatten a `tools/call` result's content blocks to the text the
/// model reads. Text blocks pass through; image blocks become a
/// one-line placeholder — the pixels themselves ride separately
/// (see [`collect_images`]) when `images_ok`, or not at all when
/// the active model takes no image input (the placeholder then
/// says so and points at text alternatives, e.g. playwright's
/// accessibility snapshot instead of a screenshot); audio /
/// resource blocks stay placeholders.
fn render_content(result: &Value, images_ok: bool) -> String {
	let Some(blocks) = result.get("content").and_then(Value::as_array) else {
		return result.to_string();
	};
	let mut out = String::new();
	for block in blocks {
		if !out.is_empty() {
			out.push('\n');
		}
		match block.get("type").and_then(Value::as_str) {
			Some("text") => out.push_str(block.get("text").and_then(Value::as_str).unwrap_or_default()),
			Some("image") => {
				let mime = block.get("mimeType").and_then(Value::as_str).unwrap_or("image");
				let bytes = block.get("data").and_then(Value::as_str).map(str::len).unwrap_or(0);
				if images_ok {
					out.push_str(&format!("[{mime} image attached — ~{} kB]", bytes / 1000));
				} else {
					out.push_str(&format!(
						"[{mime} image not attached — the active model does not accept image input; use a text \
						 alternative (e.g. an accessibility snapshot instead of a screenshot)]"
					));
				}
			}
			Some("resource") | Some("resource_link") => {
				out.push_str(&format!(
					"[resource: {}]",
					block.get("resource").unwrap_or(&Value::Null)
				));
			}
			_ => out.push_str(&block.to_string()),
		}
	}
	out
}

/// Collect a `tools/call` result's image blocks as typed
/// attachments, for the runner's `images` convention. Oversized
/// or malformed blocks are skipped (their placeholder stays in
/// the rendered text either way).
///
/// Async because screenshots get re-encoded on the way through
/// (see [`crate::images`]) and that's CPU-bound enough to belong
/// on the blocking pool — a playwright frame runs ~0.2 s.
async fn collect_images(result: &Value) -> Vec<crate::inference::ImageAttachment> {
	let Some(blocks) = result.get("content").and_then(Value::as_array) else {
		return Vec::new();
	};
	let mut images = Vec::new();
	for block in blocks {
		if block.get("type").and_then(Value::as_str) != Some("image") {
			continue;
		}
		let Some(data) = block.get("data").and_then(Value::as_str) else {
			continue;
		};
		if data.is_empty() || data.len() > IMAGE_MAX_BASE64_CHARS {
			tracing::debug!(bytes = data.len(), "mcp: skipping oversized or empty image block");
			continue;
		}
		let data = data.to_string();
		let mime = block
			.get("mimeType")
			.and_then(Value::as_str)
			.unwrap_or("image/png")
			.to_string();
		match tokio::task::spawn_blocking(move || crate::images::attachment_from_base64(&data, &mime)).await {
			Ok(attachment) => images.push(attachment),
			Err(err) => tracing::warn!(error = %err, "mcp: image encoding task died; dropping the block"),
		}
	}
	images
}

/// Mint an id for a custom server — `mcp-<unix-ms>`, same shape
/// as [`crate::providers::new_provider_id`] minus the entropy
/// suffix (custom servers are added one click at a time; two in
/// the same millisecond doesn't happen).
pub fn new_custom_id() -> String {
	let ms = std::time::SystemTime::now()
		.duration_since(std::time::UNIX_EPOCH)
		.unwrap_or_default()
		.as_millis();
	format!("mcp-{ms}")
}

/// Validate a user-supplied custom server id/label/command. Kept
/// here so the Tauri command layer and any future config import
/// share one rule set.
pub fn validate_custom(config: &McpServerConfig) -> Result<(), CoderError> {
	if config.label.trim().is_empty() {
		return Err(CoderError::invalid_args("mcp", "label must not be empty"));
	}
	if config.command.trim().is_empty() {
		return Err(CoderError::invalid_args("mcp", "command must not be empty"));
	}
	Ok(())
}

#[cfg(test)]
mod tests {
	#[tokio::test]
	async fn connection_keys_are_per_session() {
		let in_a = crate::inference::SESSION_HINT
			.scope("sess-a".to_string(), async { super::connection_key("playwright") })
			.await;
		let in_b = crate::inference::SESSION_HINT
			.scope("sess-b".to_string(), async { super::connection_key("playwright") })
			.await;
		let outside = super::connection_key("playwright");
		assert_ne!(in_a, in_b);
		assert_ne!(in_a, outside);
		// Same session, same key — the browser persists across calls.
		let again = crate::inference::SESSION_HINT
			.scope("sess-a".to_string(), async { super::connection_key("playwright") })
			.await;
		assert_eq!(in_a, again);
	}

	use super::*;

	fn custom(id: &str) -> McpServerConfig {
		McpServerConfig {
			id: id.into(),
			label: id.into(),
			command: "echo".into(),
			..Default::default()
		}
	}

	/// The moon-base image pre-installs the chromium revision the
	/// preset's pinned `@playwright/mcp` expects; a drifted pin
	/// regresses every fresh container to a 170 MB download or a
	/// "not installed" loop. Parse the Dockerfile's ARG and hold
	/// the two in lockstep.
	#[test]
	fn playwright_pin_matches_moon_base_dockerfile() {
		let dockerfile = concat!(env!("CARGO_MANIFEST_DIR"), "/../../images/moon-base/Dockerfile");
		let contents = std::fs::read_to_string(dockerfile).expect("moon-base Dockerfile readable");
		let arg = contents
			.lines()
			.find_map(|line| line.trim().strip_prefix("ARG PLAYWRIGHT_MCP_VERSION="))
			.expect("Dockerfile declares ARG PLAYWRIGHT_MCP_VERSION");
		assert_eq!(
			arg, PLAYWRIGHT_MCP_VERSION,
			"images/moon-base/Dockerfile pins @playwright/mcp@{arg} but the preset spawns \
			 @playwright/mcp@{PLAYWRIGHT_MCP_VERSION} — keep them in sync (see ADR 0033)"
		);
	}

	#[test]
	fn rows_merge_presets_and_customs_with_enabled_flags() {
		let config = CoderMcpWorkspaceConfig {
			enabled: vec!["playwright".into(), "mcp-1".into()],
			custom: vec![custom("mcp-1"), custom("mcp-2")],
		};
		let rows = server_rows(&config);
		assert_eq!(rows.len(), 3);
		assert!(rows[0].preset && rows[0].enabled);
		assert_eq!(rows[1].config.id, "mcp-1");
		assert!(!rows[1].preset && rows[1].enabled);
		assert!(!rows[2].enabled);
	}

	#[test]
	fn custom_id_colliding_with_preset_is_skipped() {
		let config = CoderMcpWorkspaceConfig {
			enabled: vec![],
			custom: vec![custom("playwright")],
		};
		let rows = server_rows(&config);
		assert_eq!(rows.len(), 1);
		assert!(rows[0].preset);
		assert_eq!(rows[0].config.command, "npx");
	}

	#[test]
	fn enabled_servers_filters_and_keeps_order() {
		let config = CoderMcpWorkspaceConfig {
			enabled: vec!["mcp-2".into()],
			custom: vec![custom("mcp-1"), custom("mcp-2")],
		};
		let enabled = enabled_servers(&config);
		assert_eq!(enabled.len(), 1);
		assert_eq!(enabled[0].id, "mcp-2");
	}

	/// End-to-end over a real child process: spawn a minimal
	/// stdio MCP server (inline Node script), handshake, list,
	/// call, and error-path. Skips silently when `node` isn't on
	/// PATH — the dev toolchain ships it, minimal CI might not.
	#[tokio::test]
	async fn client_handshakes_lists_and_calls_against_fake_server() {
		if !std::process::Command::new("node")
			.arg("--version")
			.output()
			.map(|o| o.status.success())
			.unwrap_or(false)
		{
			eprintln!("skipping: node not on PATH");
			return;
		}
		// The fake server exercises the inbound direction too: on
		// `initialize` it fires a `roots/list` request back at us
		// (like playwright does) and then reports what it got as
		// an `echo_roots` tool result.
		const FAKE_SERVER: &str = r#"
const rl = require('readline').createInterface({ input: process.stdin });
let seenRoots = 'none';
let nextId = 1000;
rl.on('line', (line) => {
	const msg = JSON.parse(line);
	const reply = (result) => process.stdout.write(JSON.stringify({ jsonrpc: '2.0', id: msg.id, result }) + '\n');
	if (msg.method === 'initialize') {
		const caps = msg.params && msg.params.capabilities || {};
		reply({ protocolVersion: '2025-06-18', capabilities: { tools: {} }, serverInfo: { name: 'fake', version: '1.0' } });
		if (caps.roots) {
			process.stdout.write(JSON.stringify({ jsonrpc: '2.0', id: nextId++, method: 'roots/list' }) + '\n');
			// Also probe an unsupported request: we must get an
			// error reply rather than silence.
			process.stdout.write(JSON.stringify({ jsonrpc: '2.0', id: nextId++, method: 'sampling/createMessage' }) + '\n');
		}
		return;
	}
	if (msg.method === undefined && msg.result && msg.result.roots) {
		seenRoots = msg.result.roots.map((r) => r.uri).join(',');
		return;
	}
	if (msg.method === undefined && msg.error) {
		seenRoots += '|err:' + msg.error.code;
		return;
	}
	if (msg.method === 'tools/list') {
		reply({ tools: [{ name: 'echo', description: 'echoes', inputSchema: { type: 'object' } }] });
	} else if (msg.method === 'tools/call' && msg.params.name === 'echo_roots') {
		reply({ content: [{ type: 'text', text: seenRoots }], isError: false });
	} else if (msg.method === 'tools/call' && msg.params.name === 'echo') {
		reply({ content: [{ type: 'text', text: 'echo: ' + msg.params.arguments.text }], isError: false });
	} else if (msg.method === 'tools/call') {
		reply({ content: [{ type: 'text', text: 'no such tool' }], isError: true });
	}
});
"#;
		let config = McpServerConfig {
			id: "fake".into(),
			label: "Fake".into(),
			command: "node".into(),
			args: vec!["-e".into(), FAKE_SERVER.into()],
			..Default::default()
		};
		let spawn = McpSpawnTarget {
			kind: McpSpawnKind::Host { cwd: "/tmp".into() },
			roots: vec![
				McpRoot {
					path: "/tmp/app".into(),
					name: "app".into(),
				},
				McpRoot {
					path: "/tmp/lib".into(),
					name: "lib".into(),
				},
			],
			mounts: Vec::new(),
		};
		let manager = McpManager::default();
		let cancel = CancellationToken::new();

		let tools = manager.list_tools(&config, &spawn, &cancel).await.expect("tools/list");
		assert_eq!(tools.len(), 1);
		assert_eq!(tools[0].get("name").and_then(Value::as_str), Some("echo"));

		let result = manager
			.call_tool(&config, &spawn, "echo", json!({ "text": "hi" }), &cancel, true)
			.await
			.expect("tools/call");
		assert_eq!(result.get("content").and_then(Value::as_str), Some("echo: hi"));

		// The server's `roots/list` was answered with both bound
		// folders, in order, and its unsupported request got a
		// JSON-RPC "method not found" instead of hanging.
		let roots = manager
			.call_tool(&config, &spawn, "echo_roots", json!({}), &cancel, true)
			.await
			.expect("tools/call echo_roots");
		assert_eq!(
			roots.get("content").and_then(Value::as_str),
			Some("file:///tmp/app,file:///tmp/lib|err:-32601")
		);

		let err = manager
			.call_tool(&config, &spawn, "nope", json!({}), &cancel, true)
			.await
			.expect_err("isError result throws");
		assert!(err.to_string().contains("no such tool"), "got: {err}");

		manager.drop_connection("fake").await;
	}

	/// A live connection answers calls without respawning
	/// (playwright's browser session persists between calls), and
	/// `drop_all_connections` — the host↔container toggle hook
	/// (ADR 0041) — clears it so the next call respawns fresh.
	#[tokio::test]
	async fn cached_connection_reused_until_drop_all() {
		if !std::process::Command::new("node")
			.arg("--version")
			.output()
			.map(|o| o.status.success())
			.unwrap_or(false)
		{
			eprintln!("skipping: node not on PATH");
			return;
		}
		// The fake server reports its pid as an `echo_pid` tool
		// result, so connection reuse vs. respawn is observable
		// through calls — never by locking the manager's map
		// (list_tools holds that lock across the spawn).
		const PID_SERVER: &str = r#"
const rl = require('readline').createInterface({ input: process.stdin });
rl.on('line', (line) => {
	const msg = JSON.parse(line);
	const reply = (result) => process.stdout.write(JSON.stringify({ jsonrpc: '2.0', id: msg.id, result }) + '\n');
	if (msg.method === 'initialize') {
		reply({ protocolVersion: '2025-06-18', capabilities: { tools: {} }, serverInfo: { name: 'pid', version: '1.0' } });
	} else if (msg.method === 'tools/list') {
		reply({ tools: [{ name: 'echo_pid', description: 'reports pid', inputSchema: { type: 'object' } }] });
	} else if (msg.method === 'tools/call' && msg.params.name === 'echo_pid') {
		reply({ content: [{ type: 'text', text: String(process.pid) }], isError: false });
	}
});
"#;
		let config = McpServerConfig {
			id: "pid".into(),
			label: "Pid".into(),
			command: "node".into(),
			args: vec!["-e".into(), PID_SERVER.into()],
			..Default::default()
		};
		let spawn = McpSpawnTarget {
			kind: McpSpawnKind::Host { cwd: "/tmp".into() },
			roots: Vec::new(),
			mounts: Vec::new(),
		};
		let manager = McpManager::default();
		let cancel = CancellationToken::new();
		let pid_of = async |manager: &McpManager| {
			manager
				.call_tool(&config, &spawn, "echo_pid", json!({}), &cancel, true)
				.await
				.expect("echo_pid")
				.get("content")
				.and_then(Value::as_str)
				.map(str::to_owned)
				.expect("pid text")
		};

		let first = pid_of(&manager).await;
		let second = pid_of(&manager).await;
		assert_eq!(first, second, "live connection must be reused");

		manager.drop_all_connections().await;
		let third = pid_of(&manager).await;
		assert_ne!(first, third, "drop_all must force a respawn");
		manager.drop_all_connections().await;
	}

	/// Regression test for orphaned Chromium / Playwright trees: a
	/// wrapper server that spawns a grandchild holding stdout open
	/// (and ignores stdin EOF) must have BOTH the server and the
	/// grandchild reaped on drop — no `ppid=1` survivors.
	#[cfg(unix)]
	#[tokio::test]
	async fn drop_reaps_grandchild_process_tree() {
		if !std::process::Command::new("node")
			.arg("--version")
			.output()
			.map(|o| o.status.success())
			.unwrap_or(false)
		{
			eprintln!("skipping: node not on PATH");
			return;
		}
		// Mimics `npx` → `playwright-mcp` → `chromium`: spawns a
		// long-lived grandchild that inherits stdout/stderr and keeps
		// running even if the wrapper ignores stdin EOF.
		const TREE_SERVER: &str = r#"
const { spawn } = require('child_process');
const rl = require('readline').createInterface({ input: process.stdin });
const grandchild = spawn(process.execPath, ['-e', 'setInterval(() => {}, 60000)'], {
	stdio: ['ignore', 'inherit', 'inherit'],
});
// Keep the parent alive past stdin EOF to exercise the process-group
// SIGTERM/SIGKILL escalation path too.
const keepalive = setInterval(() => {}, 60000);
rl.on('line', (line) => {
	const msg = JSON.parse(line);
	const reply = (result) => process.stdout.write(JSON.stringify({ jsonrpc: '2.0', id: msg.id, result }) + '\n');
	if (msg.method === 'initialize') {
		reply({ protocolVersion: '2025-06-18', capabilities: { tools: {} }, serverInfo: { name: 'tree', version: '1.0' } });
	} else if (msg.method === 'tools/call' && msg.params.name === 'pids') {
		reply({ content: [{ type: 'text', text: `${process.pid},${grandchild.pid}` }], isError: false });
	}
});
"#;
		let config = McpServerConfig {
			id: "tree".into(),
			label: "Tree".into(),
			command: "node".into(),
			args: vec!["-e".into(), TREE_SERVER.into()],
			..Default::default()
		};
		let spawn = McpSpawnTarget {
			kind: McpSpawnKind::Host { cwd: "/tmp".into() },
			roots: Vec::new(),
			mounts: Vec::new(),
		};
		let manager = McpManager::default();
		let cancel = CancellationToken::new();
		let out = manager
			.call_tool(&config, &spawn, "pids", json!({}), &cancel, true)
			.await
			.expect("pids call");
		let text = out.get("content").and_then(Value::as_str).expect("pids text");
		let (parent_pid, grandchild_pid): (i32, i32) = {
			let mut parts = text.split(',');
			(
				parts.next().unwrap().parse().unwrap(),
				parts.next().unwrap().parse().unwrap(),
			)
		};
		assert!(pgid_alive(parent_pid), "server process group should be live");
		assert_eq!(unsafe { libc::kill(grandchild_pid, 0) }, 0, "grandchild should be live");

		manager.drop_all_connections().await;

		assert!(!pgid_alive(parent_pid), "process group must be fully reaped");
		let rc = unsafe { libc::kill(grandchild_pid, 0) };
		let err = std::io::Error::last_os_error().raw_os_error();
		assert!(
			rc != 0 && err == Some(libc::ESRCH),
			"grandchild pid {grandchild_pid} survived drop (rc={rc}, err={err:?})"
		);
	}

	/// Verifies that dropping a connection closes stdin immediately
	/// (no cyclic `reader_stdin` leak), so a server that exits on
	/// stdin EOF finishes well inside the EOF grace window.
	#[tokio::test]
	async fn drop_closes_stdin_eagerly_for_graceful_eof_exit() {
		if !std::process::Command::new("node")
			.arg("--version")
			.output()
			.map(|o| o.status.success())
			.unwrap_or(false)
		{
			eprintln!("skipping: node not on PATH");
			return;
		}
		const EOF_SERVER: &str = r#"
const rl = require('readline').createInterface({ input: process.stdin });
rl.on('line', (line) => {
	const msg = JSON.parse(line);
	const reply = (result) => process.stdout.write(JSON.stringify({ jsonrpc: '2.0', id: msg.id, result }) + '\n');
	if (msg.method === 'initialize') {
		reply({ protocolVersion: '2025-06-18', capabilities: { tools: {} }, serverInfo: { name: 'eof', version: '1.0' } });
	} else if (msg.method === 'tools/list') {
		reply({ tools: [] });
	}
});
rl.on('close', () => process.exit(0));
"#;
		let config = McpServerConfig {
			id: "eof".into(),
			label: "Eof".into(),
			command: "node".into(),
			args: vec!["-e".into(), EOF_SERVER.into()],
			..Default::default()
		};
		let spawn = McpSpawnTarget {
			kind: McpSpawnKind::Host { cwd: "/tmp".into() },
			roots: Vec::new(),
			mounts: Vec::new(),
		};
		let manager = McpManager::default();
		let cancel = CancellationToken::new();
		manager.list_tools(&config, &spawn, &cancel).await.expect("list_tools");
		let started = Instant::now();
		manager.drop_all_connections().await;
		assert!(
			started.elapsed() < SHUTDOWN_EOF_GRACE,
			"EOF-aware server should exit before EOF grace expires (took {:?})",
			started.elapsed()
		);
	}

	#[test]
	fn render_content_flattens_blocks() {
		let result = json!({
			"content": [
				{ "type": "text", "text": "hello" },
				{ "type": "image", "mimeType": "image/png", "data": "AAAA" },
			]
		});
		let text = render_content(&result, true);
		assert!(text.starts_with("hello\n["));
		assert!(text.contains("image/png"));
		assert!(text.contains("image attached"));

		// Same blocks for a text-only model: the placeholder flips
		// to a "not attached" note steering toward text sources.
		let text = render_content(&result, false);
		assert!(text.contains("image not attached"));
		assert!(text.contains("does not accept image input"));
	}

	#[test]
	fn cap_result_text_passes_small_results_through() {
		let text = "a".repeat(RESULT_TEXT_MAX_BYTES);
		assert_eq!(cap_result_text(text.clone()), text);
	}

	#[test]
	fn cap_result_text_truncates_at_char_boundary_with_note() {
		// Multi-byte char straddling the cap: the cut must land on
		// a boundary, not panic mid-codepoint.
		let mut text = "a".repeat(RESULT_TEXT_MAX_BYTES - 1);
		text.push('é');
		text.push_str(&"z".repeat(50_000));
		let out = cap_result_text(text.clone());
		assert!(out.len() < text.len());
		assert!(out.contains("[mcp result truncated"));
		assert!(out.contains(&format!("{} bytes total", text.len())));
		assert!(!out.contains('z'));
	}

	#[tokio::test]
	async fn collect_images_builds_typed_attachments() {
		let result = json!({
			"content": [
				{ "type": "text", "text": "shot taken" },
				{ "type": "image", "mimeType": "image/png", "data": "QUJD" },
				{ "type": "image", "data": "" },
			]
		});
		let images = collect_images(&result).await;
		assert_eq!(images.len(), 1, "empty data blocks are skipped");
		assert_eq!(images[0].mime, "image/png");
		assert_eq!(images[0].data_url, "data:image/png;base64,QUJD");
	}

	#[tokio::test]
	async fn collect_images_skips_oversized_blocks() {
		let big = "A".repeat(IMAGE_MAX_BASE64_CHARS + 1);
		let result = json!({
			"content": [{ "type": "image", "mimeType": "image/png", "data": big }]
		});
		assert!(collect_images(&result).await.is_empty());
	}

	#[test]
	fn preset_runs_chromium_headless() {
		let preset = &preset_servers()[0];
		assert_eq!(preset.id, "playwright");
		assert!(preset.args.iter().any(|a| a == "--headless"));
		let chromium = preset
			.args
			.windows(2)
			.any(|w| w[0] == "--browser" && w[1] == "chromium");
		assert!(chromium, "preset should pin Playwright's bundled chromium");
	}

	/// A container spawn over two bound folders: `app` (active)
	/// and `lib`.
	fn container_target() -> McpSpawnTarget {
		McpSpawnTarget {
			kind: McpSpawnKind::Container {
				name: "moon-ws-default-dev-1".into(),
				cwd: "/workspace/app".into(),
			},
			roots: vec![
				McpRoot {
					path: "/workspace/app".into(),
					name: "app".into(),
				},
				McpRoot {
					path: "/workspace/lib".into(),
					name: "lib".into(),
				},
			],
			mounts: vec![
				McpMount {
					host_root: "/home/me/code/app".into(),
					container_root: "/workspace/app".into(),
				},
				McpMount {
					host_root: "/home/me/code/lib".into(),
					container_root: "/workspace/lib".into(),
				},
			],
		}
	}

	#[test]
	fn container_target_rewrites_reported_paths_to_host() {
		let target = container_target();
		let text = "### Screenshot\nsaved to /workspace/app/.playwright-mcp/page-1.png\nroot is /workspace/app";
		let rewritten = target.host_paths(text);
		assert_eq!(
			rewritten,
			"### Screenshot\nsaved to /home/me/code/app/.playwright-mcp/page-1.png\nroot is /home/me/code/app"
		);
	}

	/// Every advertised root is translated, not just the active
	/// folder's — a server told about all roots can report a path
	/// in any of them (the file-access-denied message lists them
	/// all, for instance).
	#[test]
	fn container_target_rewrites_sibling_folder_paths_too() {
		let target = container_target();
		let text = "denied: /workspace/lib/fixtures/a.png outside roots: /workspace/app, /workspace/lib";
		assert_eq!(
			target.host_paths(text),
			"denied: /home/me/code/lib/fixtures/a.png outside roots: /home/me/code/app, /home/me/code/lib"
		);
	}

	#[test]
	fn container_rewrite_leaves_unmounted_paths_alone() {
		let target = container_target();
		// Not a bound folder, and a same-prefix sibling that
		// must not be mangled into `/home/me/code/app-2`.
		let text = "see /workspace/other/file.txt and /workspace/app-2/x";
		assert_eq!(target.host_paths(text), text);
	}

	#[test]
	fn host_target_leaves_paths_untouched() {
		let target = McpSpawnTarget {
			kind: McpSpawnKind::Host {
				cwd: "/home/me/code/app".into(),
			},
			roots: vec![McpRoot {
				path: "/home/me/code/app".into(),
				name: "app".into(),
			}],
			mounts: Vec::new(),
		};
		let text = "saved to /home/me/code/app/.playwright-mcp/page-1.png";
		assert_eq!(target.host_paths(text), text);
	}

	#[test]
	fn replace_path_prefix_respects_segment_boundaries() {
		let f = |text| replace_path_prefix(text, "/ws/app", "/host/app");
		// Boundaries: separator, punctuation, quote, end of input.
		assert_eq!(f("/ws/app/x.png"), "/host/app/x.png");
		assert_eq!(f("a /ws/app, b"), "a /host/app, b");
		assert_eq!(f("(/ws/app)"), "(/host/app)");
		assert_eq!(f("\"/ws/app\""), "\"/host/app\"");
		assert_eq!(f("at /ws/app"), "at /host/app");
		assert_eq!(f("/ws/app:8080"), "/host/app:8080");
		// Not boundaries — a longer sibling directory name.
		assert_eq!(f("/ws/app-2/x"), "/ws/app-2/x");
		assert_eq!(f("/ws/apple"), "/ws/apple");
		assert_eq!(f("/ws/app.bak"), "/ws/app.bak");
		// Repeated occurrences all get rewritten.
		assert_eq!(f("/ws/app and /ws/app/x"), "/host/app and /host/app/x");
	}

	#[test]
	fn roots_result_emits_file_uris_in_order() {
		let target = container_target();
		let result = roots_result(&target.roots);
		let roots = result.get("roots").and_then(Value::as_array).expect("roots array");
		assert_eq!(roots.len(), 2);
		// Active folder first — servers that take a single
		// workspace root use `roots[0]`.
		assert_eq!(
			roots[0].get("uri").and_then(Value::as_str),
			Some("file:///workspace/app")
		);
		assert_eq!(roots[0].get("name").and_then(Value::as_str), Some("app"));
		assert_eq!(
			roots[1].get("uri").and_then(Value::as_str),
			Some("file:///workspace/lib")
		);
	}

	#[test]
	fn file_uri_escapes_characters_that_break_uri_parsing() {
		assert_eq!(file_uri("/home/me/my code"), "file:///home/me/my%20code");
		assert_eq!(file_uri("/tmp/a#b?c"), "file:///tmp/a%23b%3Fc");
		assert_eq!(file_uri("/tmp/100%"), "file:///tmp/100%25");
		// Separators stay intact.
		assert_eq!(file_uri("/a/b/c"), "file:///a/b/c");
	}
}
