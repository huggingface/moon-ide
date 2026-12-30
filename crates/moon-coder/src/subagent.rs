//! Sub-agent runner.
//!
//! A sub-agent is a fresh agent loop spawned from inside the
//! parent's tool dispatch. It has its own short-lived `messages`
//! history, its own [`ToolContext`] (folder + mode), and its own
//! cancellation token derived from the parent's so an abort
//! cascades. Sub-agents return a single text result that the parent
//! sees as the `task` tool's return value; the rest of the
//! sub-agent's transcript is kept addressable via its
//! `sub_session_id` for the UI's pop-out view (Phase E).
//!
//! The wire-level tool name on the parent is `task` (matches the
//! convention from every other agent product the team has used and
//! the model picked up on it without prompting). Internally we keep
//! the `subagent` naming for types and the module — that's what
//! actually gets spawned, and it disambiguates from the `Session`
//! type that backs both parents and sub-agents.
//!
//! Today's contract:
//!
//! - Mode is `Research` or `Agent`. `Research` blocks `write_file`
//!   and `edit_file` at the dispatch boundary (see
//!   [`ToolRegistry::dispatch`]); the "no mutation via `bash`" half
//!   is behavioural and lives in the system prompt.
//! - Sub-agents inherit the parent's everyday driver model
//!   ([`crate::models::CoderModels::standard`]). There used to be
//!   a `fast`/`large` selector; we dropped it because (1) it
//!   implied sub-agents were second-class workers, which made the
//!   parent reluctant to delegate non-trivial tasks; and (2) it
//!   was unused complexity — the team uses one model for actual
//!   work and a separate cheap model for the auto-rename title
//!   generator + compaction summaries. The cheap model
//!   ([`crate::models::CoderModels::cheap`]) is still used
//!   internally by sub-agents for compaction; it's not selectable
//!   per-call.
//! - Iteration cap: same [`MAX_TURN_ITERATIONS`] as the parent.
//!   Sub-agents used to run a tighter cap (50) on the assumption
//!   they were scoped tasks, but in practice that just made them
//!   bail mid-refactor when delegated a meaty chunk of work; auto-
//!   compaction handles the "context too big" failure mode the
//!   older byte cap was approximating, so there's no reason to
//!   throttle a sub-agent harder than its parent.
//! - Token-aware compaction kicks in at the same threshold as the
//!   parent loop ([`crate::compaction::COMPACT_THRESHOLD`]); the
//!   summary becomes a synthetic `system` message that replaces
//!   the older prefix.
//! - Depth cap: 2, enforced by tool-list shape ([ADR 0081]).
//!   `Agent`-mode sub-agents see a trimmed research-only `task`
//!   (synchronous, no detach) so they can fan read-heavy legwork
//!   out of their own context; `Research` sub-agents never see the
//!   tool, so the tree bottoms out there.
//! - User continuation: the pop-out composer steers a running
//!   sub-agent mid-flight (queued, drained at the next iteration
//!   top) and resumes a finished one with a follow-up (history
//!   rebuilt from its JSONL, fresh detached loop, parent agent not
//!   involved). See [`queue_subagent_steer`] / [`resume_subagent`].
//!   The parent agent rides the same channel for its *detached*
//!   runs via the `task_steer` tool (ADR 0071).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use camino::{Utf8Path, Utf8PathBuf};
use moon_core::WorkspaceFolderEntry;
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use crate::compaction;
use crate::defaults::{MAX_TURN_ITERATIONS, OUTPUT_CAP_CONTINUATIONS, OUTPUT_CAP_CONTINUATION_PROMPT};
use crate::error::CoderError;
use crate::event::CoderEvent;
use crate::inference::{AssistantResponse, ChatMessage, InferenceClient, StreamEvent, TokenUsage, ToolDefinition};
use crate::models::SharedCoderModels;
use crate::runner::FolderEventSink;
use crate::sessions::{
	self, current_time_ms, new_session_id, sessions_dir, subagent_session_dir, SessionHeader, SessionRecord,
	SESSION_SCHEMA_VERSION,
};
use crate::tools::{CoderMode, ToolContext, ToolRegistry};

/// Generated as `sub-<19-char-id>`. Different prefix from session
/// ids (`sess-...`) so a tail of the events can tell them apart at
/// a glance. Reuses [`new_session_id`]'s entropy generator so we
/// don't ship a second timestamp scheme.
fn new_subagent_id() -> String {
	format!("sub-{}", new_session_id().trim_start_matches("sess-"))
}

/// Minimum gap between auto-fetches against the same folder. A
/// parent that fans out four `task` calls against one folder in a
/// single assistant message should only trigger one `git fetch`,
/// not four; and a chatty session that keeps delegating to the
/// same sibling shouldn't re-fetch on every spawn. 5 minutes is
/// well below any realistic "refs went stale" window while still
/// collapsing every burst.
const SUBAGENT_FETCH_THROTTLE: Duration = Duration::from_secs(5 * 60);

/// Last successful auto-fetch dispatch time, keyed by folder root.
/// Process-global because sub-agents across every session and
/// folder share the throttle — the thing we're rate-limiting is
/// "hitting a given remote", which is per-folder, not per-session.
fn subagent_fetch_throttle() -> &'static Mutex<HashMap<String, Instant>> {
	static MAP: std::sync::OnceLock<Mutex<HashMap<String, Instant>>> = std::sync::OnceLock::new();
	MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Kick off a best-effort `git fetch` against the sub-agent's
/// target folder so a sub-agent that inspects `origin/main`
/// (`git log origin/main`, `git diff origin/main...HEAD`, …) sees
/// fresh remote-tracking refs rather than whatever was last
/// fetched. Demand-driven: the human-facing active folder already
/// has its own periodic auto-fetch loop, but a sibling folder a
/// sub-agent is dispatched against may not have been fetched in a
/// long time — this closes that staleness window exactly when it
/// would otherwise bite.
///
/// Fire-and-forget on purpose: a fetch is up to a 30s network call
/// (capped inside `git_fetch`) and the sub-agent's opening tool
/// calls are almost never an `origin/main` read, so blocking the
/// dispatch on it would add latency for no benefit. The fetch races
/// ahead of the sub-agent's reasoning and lands before it matters.
/// A `git fetch` only moves remote-tracking refs — never the
/// working tree, index, or `HEAD` — so there's no conflict risk and
/// nothing to surprise an in-flight edit. Failures (offline, no
/// upstream, auth refused, timeout) are swallowed by `git_fetch`'s
/// own quiet path; the sub-agent just runs against whatever refs it
/// has, same as before this existed.
fn kick_off_subagent_fetch(folder: &Arc<WorkspaceFolderEntry>) {
	let root = folder.folder.path.clone();
	{
		let mut throttle = subagent_fetch_throttle().lock().expect("throttle map poisoned");
		let now = Instant::now();
		if let Some(last) = throttle.get(&root) {
			if now.duration_since(*last) < SUBAGENT_FETCH_THROTTLE {
				return;
			}
		}
		throttle.insert(root, now);
	}
	let host = folder.host.clone();
	tokio::spawn(async move {
		if let Err(err) = host.git_fetch().await {
			tracing::debug!(%err, "sub-agent pre-fetch failed (ignored)");
		}
	});
}

/// One steer queued against a running sub-agent from the pop-out
/// composer. Mirrors the parent's `PendingSteer` contract: the
/// panel renders a muted "queued" row the moment the steer is
/// accepted (via a wrapped `UserMessage { queued: true }`), and
/// the sub-agent drains it into its message history at the top of
/// its next iteration, flipping the row with a `SteerDrained`.
#[derive(Debug, Clone)]
struct QueuedSubagentSteer {
	id: String,
	text: String,
	/// `true` when the steer came from the supervising agent (the
	/// parent's `task_steer` tool) rather than the user's pop-out
	/// composer. Rides the existing `from_coordinator` wire flag so
	/// the transcript tags the row as agent-sent, not user-sent.
	from_coordinator: bool,
}

/// Live steer channel for one running sub-agent. An entry exists
/// exactly while the sub-agent's loop runs — registered before
/// `SubagentSpawned` is announced, removed once the loop settles —
/// so a steer against an absent id means "not running" and the
/// caller gets `false` back. The sink is the sub-agent's own
/// (parent-tagged) sink, captured so queue-time emission lands in
/// the same UI bucket as the rest of the sub-agent's events. The
/// cancel token is the run's own (a child of the parent turn's for
/// tool-dispatch runs, a fresh root for user-resumed runs), so the
/// pop-out's stop button can abort one sub-agent without touching
/// its siblings or the parent.
struct SubagentSteerChannel {
	queue: Vec<QueuedSubagentSteer>,
	sink: FolderEventSink,
	cancel: CancellationToken,
}

/// Process-global registry, same pattern as the fetch throttle
/// above: sub-agents run deep inside the parent's tool dispatch,
/// so the Tauri command layer can't reach them through `Coder`'s
/// session state — the id-keyed map is the rendezvous point.
fn subagent_steer_registry() -> &'static Mutex<HashMap<String, SubagentSteerChannel>> {
	static MAP: std::sync::OnceLock<Mutex<HashMap<String, SubagentSteerChannel>>> = std::sync::OnceLock::new();
	MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Queue a mid-flight steer against a running sub-agent. Emits the
/// queued `UserMessage` row into the sub-agent's transcript
/// immediately; the text reaches the model at the top of the
/// sub-agent's next iteration. `from_coordinator` marks steers sent
/// by the supervising agent (`task_steer`) rather than the user's
/// pop-out composer. Returns `false` when the sub-agent isn't
/// running (finished, aborted, or unknown id) — the message is not
/// delivered and the caller should keep it.
pub(crate) fn queue_subagent_steer(subagent_id: &str, text: String, from_coordinator: bool) -> bool {
	let mut registry = subagent_steer_registry().lock().expect("steer registry poisoned");
	let Some(channel) = registry.get_mut(subagent_id) else {
		return false;
	};
	let steer_id = crate::runner::new_message_id();
	channel.queue.push(QueuedSubagentSteer {
		id: steer_id.clone(),
		text: text.clone(),
		from_coordinator,
	});
	channel.sink.send(wrap_inner(
		subagent_id,
		CoderEvent::UserMessage {
			id: steer_id,
			text,
			images: Vec::new(),
			queued: true,
			created_at_ms: Some(current_time_ms()),
			from_coordinator,
		},
	));
	true
}

fn register_subagent_steer_channel(subagent_id: &str, sink: FolderEventSink, cancel: CancellationToken) {
	subagent_steer_registry()
		.lock()
		.expect("steer registry poisoned")
		.insert(
			subagent_id.to_string(),
			SubagentSteerChannel {
				queue: Vec::new(),
				sink,
				cancel,
			},
		);
}

/// Atomically claim `subagent_id` for a user-driven resume: if no
/// channel exists, register one (with a fresh root token) and
/// return it for the resumed run; if one appeared in the meantime
/// (the sub-agent is running after all), queue `text` as an
/// ordinary steer instead and return `None`. Single registry lock
/// so a double-click / concurrent continue can't spawn two loops
/// over the same JSONL.
pub(crate) fn claim_subagent_for_resume(
	subagent_id: &str,
	text: &str,
	sink: &FolderEventSink,
) -> Option<CancellationToken> {
	let mut registry = subagent_steer_registry().lock().expect("steer registry poisoned");
	if registry.contains_key(subagent_id) {
		drop(registry);
		queue_subagent_steer(subagent_id, text.to_string(), false);
		return None;
	}
	let cancel = CancellationToken::new();
	registry.insert(
		subagent_id.to_string(),
		SubagentSteerChannel {
			queue: Vec::new(),
			sink: sink.clone(),
			cancel: cancel.clone(),
		},
	);
	Some(cancel)
}

/// Cancel a running sub-agent's own token — the pop-out's stop
/// button. Scoped to the one sub-agent: a tool-dispatch run's
/// token is a *child* of the parent turn's, so cancelling it never
/// propagates upward (the parent just sees the `task` call return
/// `Aborted` and reacts). Returns `false` when nothing is running
/// under that id.
pub(crate) fn abort_subagent(subagent_id: &str) -> bool {
	let registry = subagent_steer_registry().lock().expect("steer registry poisoned");
	match registry.get(subagent_id) {
		Some(channel) => {
			channel.cancel.cancel();
			true
		}
		None => false,
	}
}

/// Drop the channel. Any still-queued steers are discarded — same
/// contract as the parent's abort dropping its queue; the frontend
/// removes the corresponding queued rows on `SubagentFinished`.
fn unregister_subagent_steer_channel(subagent_id: &str) {
	subagent_steer_registry()
		.lock()
		.expect("steer registry poisoned")
		.remove(subagent_id);
}

fn take_queued_subagent_steers(subagent_id: &str) -> Vec<QueuedSubagentSteer> {
	let mut registry = subagent_steer_registry().lock().expect("steer registry poisoned");
	match registry.get_mut(subagent_id) {
		Some(channel) => std::mem::take(&mut channel.queue),
		None => Vec::new(),
	}
}

fn has_queued_subagent_steers(subagent_id: &str) -> bool {
	let registry = subagent_steer_registry().lock().expect("steer registry poisoned");
	registry.get(subagent_id).map(|c| !c.queue.is_empty()).unwrap_or(false)
}

/// Caller-provided plan for one sub-agent run. Built by the
/// parent's `task` tool dispatch from validated args.
#[derive(Debug, Clone)]
pub struct Subagent {
	pub id: String,
	pub parent_session_id: String,
	pub parent_tool_call_id: String,
	/// Bound folder of the **parent** session that originated this
	/// sub-agent. Persistence routes the sub-agent's JSONL under
	/// this folder's slug so it shows up in the parent project's
	/// session list (per the multi-session decision: sub-agents
	/// belong to whichever project originated them, not whichever
	/// folder they happened to operate against).
	pub parent_folder: Utf8PathBuf,
	pub task: String,
	pub system_prompt_override: Option<String>,
	pub mode: CoderMode,
	/// Whether this run is a background run of a top-level parent
	/// (every parent `task` is, ADR 0091): the tool call returns a
	/// handle immediately and the report arrives via the completion
	/// callback or `check`. `false` for nested (blocking)
	/// runs and user-driven resumes.
	pub detach: bool,
	/// Folder the sub-agent's tools operate against. May differ
	/// from `parent_folder` when the model passed an explicit
	/// `folder` argument to `task`. Surfaced as `target_folder`
	/// in events / persistence metadata.
	pub folder: Arc<WorkspaceFolderEntry>,
	/// The parent session's **live** host-mode flag (ADR 0022 /
	/// ADR 0041), shared by `Arc` so sub-agents inherit the
	/// parent's bash routing — including a mid-run toggle — instead
	/// of silently auto-routing delegated commands into a different
	/// environment. Nested sub-agents share the same handle.
	pub force_host_bash: Arc<std::sync::atomic::AtomicBool>,
	/// Optional model route chosen via `task(..., model: "<id>")`.
	/// `None` inherits the parent session's route. Persisted onto the
	/// sub-agent's `SessionHeader::model_override` so resuming the
	/// sub-agent keeps using the same model.
	pub model_override: Option<crate::models::SessionModel>,
}

/// What the sub-agent runner returns to the parent's tool
/// dispatch. `result` is the only field the parent's model sees
/// (as the tool's stringified return value); the others are
/// metadata the UI uses to render the collapsed card / pop-out.
///
/// `Serialize` so a detached run ([ADR 0053]) can stash the
/// finished report in the registry and have `check`
/// return it verbatim.
#[derive(Debug, Clone, serde::Serialize)]
pub struct SubagentReport {
	pub result: String,
	pub tokens_used_estimate: u32,
	pub sub_session_id: String,
	#[serde(serialize_with = "serialize_mode_wire")]
	pub mode: CoderMode,
	pub iterations_used: u32,
}

/// `CoderMode` isn't `Serialize` (it's a dispatch-level enum, not
/// a wire type); the report serialises it as its wire string.
fn serialize_mode_wire<S: serde::Serializer>(mode: &CoderMode, s: S) -> Result<S::Ok, S::Error> {
	s.serialize_str(mode.as_wire())
}

/// JSON tool definition for the `task` tool (delegation primitive
/// — what kicks off a sub-agent). Lives outside the `ToolRegistry`
/// so sub-agents (which use the registry's `definitions()`) don't
/// see it — that's how depth is enforced. The parent's `run_turn`
/// appends this to the tool list it advertises.
///
/// Wire name is `task` (matching the convention every other agent
/// product the team has used). The Rust types and module are still
/// named `Subagent` / `subagent.rs` because internally that's what
/// the call spawns; only the model-facing tool name reflects the
/// user-facing concept.
fn subagent_model_schema(models: &crate::models::CoderModels) -> Option<Value> {
	let options = models.usable_subagent_models();
	if options.is_empty() {
		return None;
	}
	let ids: Vec<Value> = options.iter().map(|opt| Value::String(opt.id.clone())).collect();
	let mut lines = Vec::with_capacity(options.len());
	for opt in &options {
		let target = models.subagent_option_label(opt);
		let note = opt.note.trim();
		if note.is_empty() {
			lines.push(format!("- `{}` ({target})", opt.id));
		} else {
			lines.push(format!("- `{}` ({target}) — {note}", opt.id));
		}
	}
	let description = format!(
		"Optional model choice for this sub-agent. Omit to use the same model as your own session.\n\nAvailable models:\n{}",
		lines.join("\n")
	);
	Some(json!({
		"type": "string",
		"enum": ids,
		"description": description,
	}))
}

/// Resolve an optional `model` argument on `task` against the
/// workspace's configured sub-agent model roster. `None` / blank means
/// inherit the parent session's model.
pub(crate) fn resolve_requested_subagent_model(
	models: &crate::models::CoderModels,
	args: &Value,
) -> Result<Option<crate::models::SessionModel>, CoderError> {
	let Some(raw) = args.get("model") else {
		return Ok(None);
	};
	if raw.is_null() {
		return Ok(None);
	}
	let Some(id) = raw.as_str() else {
		return Err(CoderError::invalid_args("task", "`model` must be a string"));
	};
	let trimmed = id.trim();
	if trimmed.is_empty() {
		return Ok(None);
	}
	if let Some(resolved) = models.resolve_subagent_model(trimmed) {
		return Ok(Some(resolved));
	}
	let available: Vec<String> = models
		.usable_subagent_models()
		.into_iter()
		.map(|opt| format!("`{}`", opt.id))
		.collect();
	if available.is_empty() {
		return Err(CoderError::invalid_args(
			"task",
			format!("unknown sub-agent model `{trimmed}` — no additional sub-agent models are configured; omit `model` to use the session's model"),
		));
	}
	Err(CoderError::invalid_args(
		"task",
		format!(
			"unknown sub-agent model `{trimmed}` — available: {} (or omit `model` to use the session's model)",
			available.join(", ")
		),
	))
}

pub fn task_tool_definition(models: &crate::models::CoderModels) -> ToolDefinition {
	let mut worktree_schema = crate::worktree_tool::worktree_target_schema();
	worktree_schema["description"] = json!("`agent` mode only. Run the sub-agent in its own git worktree of the target folder's project, so its edits land on a separate branch: `name` starts a fresh `moon/<name>` branch off the default branch (or `base`), `branch` checks out an existing one (attaching to its IDE-managed worktree if it has one). Use this whenever the delegated work should end up on its own branch or PR — including in a sibling folder, where you can't `enter_worktree` yourself. The result reports the branch and worktree path.");
	let mut props = json!({
		"task": {
			"type": "string",
			"description": "Self-contained description of what the sub-agent should do. Include any context the sub-agent needs — it does not see the parent's transcript."
		},
		"folder": {
			"type": "string",
			"description": "Basename of a currently-bound workspace folder to scope the sub-agent against (matches one of the names listed in the Bound folders section). Omit (or set to the active folder's basename) to target the parent's active folder — useful for context-isolation even within the same folder. Targeting an unbound folder errors."
		},
		"mode": {
			"type": "string",
			"enum": ["research", "agent"],
			"description": "`research` is read-only intent (read_file, list_dir, grep, bash for inspection); `agent` (default) is the full toolkit and may edit files. The sub-agent in `agent` mode has the same capabilities you do."
		},
		"system_prompt": {
			"type": "string",
			"description": "Optional override for the sub-agent's system prompt. Most callers should leave this empty and rely on the mode-default prompt."
		},
		"worktree": worktree_schema
	});
	if let Some(model_schema) = subagent_model_schema(models) {
		props.as_object_mut().unwrap().insert("model".into(), model_schema);
	}
	ToolDefinition::function(
		"task",
		"Delegate a self-contained task to a sub-agent that runs in the background. Sub-agents run in their own context — you spend tokens on the task description and the final report, not on every intermediate read or edit. See \"When to use sub-agents\" in your instructions for when to reach for this (context preservation, parallelism, scoped delegation); it is for *delegation*, not for *access* — your own tools already reach every bound folder. \
\
The call returns at once with a `subagent_id`; several `task` calls run concurrently. The report arrives on its own as a `<background_result>` message (see \"Background work\" in your instructions) — don't poll. `check` looks at it, `task_steer` redirects the run, `stop` cancels it. \
\
The sub-agent has no access to your conversation history — describe the task self-containedly. An `agent`-mode sub-agent can itself delegate read-only investigations to nested `research` sub-agents; `research` sub-agents cannot delegate further.",
		json!({
			"type": "object",
			"properties": props,
			"required": ["task"]
		}),
	)
}

/// Trimmed `task` variant advertised to **`agent`-mode sub-agents**
/// ([ADR 0081]): research-only (no `mode`), synchronous-only (no
/// `detach`), no `system_prompt` override. Nested sub-agents give a
/// delegated refactor the same context-preservation lever the
/// parent has for its read-heavy legwork; the depth stops at 2
/// because `research` mode never advertises the tool.
pub(crate) fn nested_task_tool_definition(models: &crate::models::CoderModels) -> ToolDefinition {
	let mut props = json!({
		"task": {
			"type": "string",
			"description": "Self-contained description of what the research sub-agent should investigate. Include any context it needs — it does not see your transcript."
		},
		"folder": {
			"type": "string",
			"description": "Basename of a currently-bound workspace folder to scope the sub-agent against. Omit to target your own working folder."
		}
	});
	if let Some(model_schema) = subagent_model_schema(models) {
		props.as_object_mut().unwrap().insert("model".into(), model_schema);
	}
	ToolDefinition::function(
		"task",
		"Delegate a self-contained read-only investigation to a research sub-agent and get back a single summarised string. The sub-agent reads files, searches, and runs inspection commands, but cannot edit — use it when the answer is much smaller than the inputs (grep-then-read sweeps, \"find every callsite of X\", \"summarise this folder\") so the intermediate reads don't pollute your context. \
\
The sub-agent has no access to your conversation history — describe the task self-containedly. It cannot delegate further, and calls run synchronously (no detach).",
		json!({
			"type": "object",
			"properties": props,
			"required": ["task"]
		}),
	)
}

/// `task_steer` — queue a steering message into a running detached
/// sub-agent (ADR 0071). Rides the same steer channel as the
/// pop-out composer, so delivery semantics are identical: queued
/// now, drained at the top of the sub-agent's next iteration.
/// Advertised to `Agent` mode only; waiting on and stopping a
/// sub-agent go through `check` / `stop` (ADR 0102).
pub fn task_steer_tool_definition() -> ToolDefinition {
	ToolDefinition::function(
			"task_steer",
			"Send a steering message to a running sub-agent. The message is queued and delivered at the top of the sub-agent's next iteration — the same way a user steers a session. Use it to redirect a run that's drifting, narrow or extend its scope, or feed it something you just learned; don't use it to poll. Returns `{ status: \"steered\" }`, or `{ status: \"not_running\" }` when the run already settled (its report is or will be delivered to you). Only ids your own session's `task` calls returned can be steered.",
			json!({
				"type": "object",
				"properties": {
					"subagent_id": {
						"type": "string",
						"description": "The `subagent_id` a `task` call returned."
					},
					"text": {
						"type": "string",
						"description": "The steering message. Self-contained — the sub-agent doesn't see your conversation history."
					}
				},
				"required": ["subagent_id", "text"]
			}),
		)
}

/// Run a sub-agent to completion (or a budget cap, or
/// cancellation). Mirrors the structure of `run_turn` but emits
/// every event wrapped in [`CoderEvent::SubagentEvent`] so the UI
/// can route updates to the right collapsed card / pop-out pane.
/// Persists a JSONL transcript at
/// `<coder_sessions_dir>/<parent-folder-slug>/<parent-session-id>/<sub-id>.jsonl`,
/// with a header carrying the parent's session id + tool_call_id
/// so a "pop out" lookup survives IDE restarts.
pub(crate) async fn run_subagent(
	tools: &ToolRegistry,
	inference: &InferenceClient,
	sink: &FolderEventSink,
	coder_sessions_dir: &Utf8Path,
	models: &SharedCoderModels,
	spec: Subagent,
	cancel: CancellationToken,
) -> Result<SubagentReport, CoderError> {
	// JSONL transcript lives under the **parent** folder's slug,
	// nested inside a per-parent-session subdirectory:
	// `<sessions_dir>/<parent_session_id>/<sub-id>.jsonl`. Sub-agents
	// belong to whichever project originated them, and grouping by
	// parent session means listing the sessions dir flat returns
	// only top-level sessions (the picker stays clean) while
	// `<parent_id>/` keeps every sub-agent that ran during that
	// conversation in one obvious spot. The header carries
	// `target_folder` as metadata so the UI can still show which
	// folder the sub-agent was scoped to.
	let parent_dir = sessions_dir(coder_sessions_dir, spec.parent_folder.as_path());
	let session_dir = subagent_session_dir(&parent_dir, &spec.parent_session_id);
	run_subagent_in_dir(tools, inference, sink, models, spec, session_dir, cancel).await
}

/// [`run_subagent`] body with the session directory already
/// resolved. Split out so nested spawns ([ADR 0081]) — which run
/// deep inside an outer sub-agent's loop where `coder_sessions_dir`
/// isn't threaded — can reuse the outer's directory directly (both
/// carry the same top-level `parent_session_id`, so their JSONLs
/// land flat in the same place).
async fn run_subagent_in_dir(
	tools: &ToolRegistry,
	inference: &InferenceClient,
	sink: &FolderEventSink,
	models: &SharedCoderModels,
	spec: Subagent,
	session_dir: Utf8PathBuf,
	cancel: CancellationToken,
) -> Result<SubagentReport, CoderError> {
	let id = spec.id.clone();
	let mode = spec.mode;
	// Open the steer channel before announcing the spawn, so the
	// pop-out can never see a running sub-agent whose composer
	// bounces. Closed (and any undelivered steers dropped) after
	// the loop settles, before `SubagentFinished` goes out.
	register_subagent_steer_channel(&id, sink.clone(), cancel.clone());
	sink.send(CoderEvent::SubagentSpawned {
		tool_call_id: spec.parent_tool_call_id.clone(),
		subagent_id: id.clone(),
		target_folder: spec.folder.folder.path.clone(),
		mode: mode.as_wire().to_string(),
		worktree_root: None,
		worker: false,
		detached: spec.detach,
	});

	// Mirror the task into the sub-agent's own transcript as a
	// user message, so the pop-out shows what the sub-agent was
	// asked to do. Matches the persisted `SessionRecord::User`
	// that `subagent_replay_inners` re-emits on reload — without
	// this the live view starts at the first assistant delta.
	sink.send(wrap_inner(
		&id,
		CoderEvent::UserMessage {
			id: format!("{id}::task"),
			text: spec.task.clone(),
			images: Vec::new(),
			queued: false,
			created_at_ms: Some(current_time_ms()),
			from_coordinator: false,
		},
	));

	// Header seed only — the per-round-trip model comes from the
	// fresh snapshot at the top of every loop iteration.
	let standard_model = models.read().await.standard().to_owned();
	let system_prompt = spec
		.system_prompt_override
		.clone()
		.unwrap_or_else(|| build_subagent_system_prompt(spec.mode, &spec.folder, &spec.task, &spec.id));
	let messages: Vec<ChatMessage> = vec![
		ChatMessage::System { content: system_prompt },
		ChatMessage::user(spec.task.clone()),
	];

	let now = current_time_ms();
	// `subagent_target_folder` is `Some(...)` only when the
	// sub-agent operated against a folder different from the
	// parent's (i.e. an explicit `folder` argument was passed to
	// `task`). When the sub-agent targets the same folder as its
	// parent, `None` keeps the on-disk header tidy.
	let target_folder_path = spec.folder.folder.path.clone();
	let target_differs = Utf8Path::new(target_folder_path.as_str()) != spec.parent_folder.as_path();
	let header = SessionHeader {
		schema: SESSION_SCHEMA_VERSION,
		id: id.clone(),
		// `task` sub-agents have a parent, not an orchestrator.
		orchestrator_session_id: None,
		in_place_worker: false,
		// Sub-agents operate against their target folder; that's
		// the `cwd` the pi viewer should show for this trace.
		// Sub-agents that fall back to the parent's folder still
		// get a real path here (we use `target_folder_path`
		// regardless of `target_differs`).
		cwd: target_folder_path.clone(),
		title: subagent_session_title(&spec.task),
		created_at_ms: now,
		updated_at_ms: now,
		// Informational seed; the actual model used per round-trip
		// comes from the parent's `CoderModels` snapshot at
		// `run_subagent` time. See note in
		// [`crate::runner::Session::new_blank`].
		model: standard_model.clone(),
		parent_session_id: Some(spec.parent_session_id.clone()),
		parent_tool_call_id: Some(spec.parent_tool_call_id.clone()),
		subagent_mode: Some(spec.mode.as_wire().to_string()),
		subagent_target_folder: if target_differs { Some(target_folder_path) } else { None },
		// Sub-agents inherit the parent's **live** host-mode flag via
		// `spec.force_host_bash`, not through the header: the header
		// field persists a top-level session's own toggle, while
		// inheritance is runtime state. A user-driven resume
		// re-resolves the flag from the parent's runtime (falling
		// back to auto when the parent is unmounted).
		bash_target_override: None,
		// Sub-agents don't re-route via the header: their tools already
		// run against `spec.folder` (which is the worktree when the
		// parent is worktree-backed), so `cwd` above already points
		// there and no extra routing field is needed.
		worktree_root: None,
		worktree_branch: None,
		// Branch association is a top-level-session concern (the user
		// commits from the panel); sub-agents never carry one.
		committed_branch: None,
		reasoning_effort: None,
		model_override: spec.model_override.clone(),
		notes: Vec::new(),
		archived: false,
	};

	// Best-effort: persistence failures log at warn but never
	// fail the sub-agent. The model still gets its answer; the
	// only loss is an absent transcript on disk for the pop-out.
	persist_subagent(
		&session_dir,
		&header,
		&SessionRecord::User {
			text: spec.task.clone(),
			images: Vec::new(),
			from_coordinator: false,
		},
	)
	.await;

	let state = SubagentLoopState {
		messages,
		last_usage: None,
		todos: Vec::new(),
	};
	run_subagent_wrapped(
		tools,
		inference,
		sink,
		models,
		&spec,
		session_dir,
		header,
		state,
		cancel,
	)
	.await
}

/// Resume a *finished* sub-agent with a user follow-up (the
/// pop-out composer after the run settled). The caller —
/// [`crate::runner::Coder::continue_subagent`] — already rebuilt
/// the message history from the sub-agent's JSONL and claimed the
/// steer channel via [`claim_subagent_for_resume`], so this only
/// re-announces the spawn (the frontend keeps the existing
/// transcript rows and flips the card back to `running`), appends
/// and persists the follow-up, and re-enters the shared loop. The
/// parent agent is deliberately not involved: a follow-up is
/// user ↔ sub-agent; the parent's history still ends at the
/// original `task` tool result.
pub(crate) async fn resume_subagent(
	tools: &ToolRegistry,
	inference: &InferenceClient,
	sink: &FolderEventSink,
	models: &SharedCoderModels,
	resume: SubagentResume,
	cancel: CancellationToken,
) -> Result<SubagentReport, CoderError> {
	let SubagentResume {
		spec,
		session_dir,
		header,
		mut messages,
		last_usage,
		todos,
		follow_up,
	} = resume;
	let id = spec.id.clone();
	sink.send(CoderEvent::SubagentSpawned {
		tool_call_id: spec.parent_tool_call_id.clone(),
		subagent_id: id.clone(),
		target_folder: spec.folder.folder.path.clone(),
		mode: spec.mode.as_wire().to_string(),
		worktree_root: None,
		worker: false,
		// A user-driven resume keeps the original spawn's detach
		// semantics; the resume itself doesn't restamp the flag
		// (`spec.detach` is false here by construction).
		detached: spec.detach,
	});
	sink.send(wrap_inner(
		&id,
		CoderEvent::UserMessage {
			id: crate::runner::new_message_id(),
			text: follow_up.clone(),
			images: Vec::new(),
			queued: false,
			created_at_ms: Some(current_time_ms()),
			from_coordinator: false,
		},
	));
	messages.push(ChatMessage::user(follow_up.clone()));
	persist_subagent(
		&session_dir,
		&header,
		&SessionRecord::User {
			text: follow_up,
			images: Vec::new(),
			from_coordinator: false,
		},
	)
	.await;

	let state = SubagentLoopState {
		messages,
		last_usage,
		todos,
	};
	run_subagent_wrapped(
		tools,
		inference,
		sink,
		models,
		&spec,
		session_dir,
		header,
		state,
		cancel,
	)
	.await
}

/// Everything [`crate::runner::Coder::continue_subagent`] rebuilds
/// from a finished sub-agent's JSONL before handing off to
/// [`resume_subagent`].
pub(crate) struct SubagentResume {
	pub spec: Subagent,
	pub session_dir: Utf8PathBuf,
	pub header: SessionHeader,
	pub messages: Vec<ChatMessage>,
	pub last_usage: Option<TokenUsage>,
	pub todos: Vec<crate::TodoItem>,
	pub follow_up: String,
}

/// Mutable loop state threaded into [`run_subagent_loop`]. Fresh
/// runs start with just the system + task messages; resumed runs
/// carry the history rebuilt from the sub-agent's JSONL.
struct SubagentLoopState {
	messages: Vec<ChatMessage>,
	/// Most-recent provider-supplied usage. Populated whenever an
	/// LLM call returns a `usage` block; `None` when every round
	/// fell back to the bytes/4 estimate. Drives the compaction
	/// trigger and the eventual `tokens_used_estimate` the parent
	/// sees back.
	last_usage: Option<TokenUsage>,
	/// Sub-agent-local todo list. Sub-agents see `todo_write`
	/// advertised on the same footing the parent does and maintain
	/// their own scratchpad; it never bubbles up to the parent's
	/// pill but the per-call result renders inside the sub-agent's
	/// transcript card.
	todos: Vec<crate::TodoItem>,
}

/// Shared body of [`run_subagent`] and [`resume_subagent`]: format
/// queue + background-process lifecycle around the LLM loop, then
/// channel teardown and the `SubagentFinished` announcement.
#[allow(clippy::too_many_arguments)]
async fn run_subagent_wrapped(
	tools: &ToolRegistry,
	inference: &InferenceClient,
	sink: &FolderEventSink,
	models: &SharedCoderModels,
	spec: &Subagent,
	session_dir: Utf8PathBuf,
	header: SessionHeader,
	state: SubagentLoopState,
	cancel: CancellationToken,
) -> Result<SubagentReport, CoderError> {
	let id = spec.id.clone();
	// Refresh the target folder's remote-tracking refs so a
	// sub-agent that inspects `origin/main` sees fresh data.
	// Fire-and-forget + per-folder throttled; see the helper.
	kick_off_subagent_fetch(&spec.folder);

	// Fresh per-turn format queue. The sub-agent's write/edit
	// tools record into it instead of running the lint-staged
	// chain inline; we drain it below regardless of how the
	// sub-agent ended. See the ADR superseding 0013's per-tool-
	// call invocation.
	let format_queue = Arc::new(crate::tools::FormatQueue::default());
	// Per-turn background-process registry (ADR 0034). Same
	// lifetime as the format queue — cleaned up regardless of how
	// the sub-agent ended. Settlement notices ride the parent's
	// sink wrapped in `SubagentEvent` so the pop-out transcript
	// flips its `bash` rows like the parent's does.
	let background = Arc::new(crate::tools::BackgroundProcessRegistry::default());
	{
		let sink = sink.clone();
		let id_for_sink = id.clone();
		background.set_event_sink(Arc::new(move |event| sink.send(wrap_inner(&id_for_sink, event))));
	}

	// Scoped per sub-agent id, not inherited from the parent turn:
	// each sub-agent has its own stable prompt prefix, so pinning it
	// to its own fireworks replica (via `X-HF-Session-Id`) gets its
	// cache hits without competing with the parent's. Also covers
	// detached sub-agents, which run outside the parent's task scope.
	let outcome = crate::inference::SESSION_HINT
		.scope(
			id.clone(),
			crate::inference::TURN_STICKY_MODEL.scope(
				std::sync::Mutex::new(None),
				run_subagent_loop(
					tools,
					inference,
					sink,
					models,
					spec,
					&session_dir,
					&header,
					state,
					cancel,
					format_queue.clone(),
					background.clone(),
				),
			),
		)
		.await;

	// Flush before announcing the finish so by the time the
	// parent's transcript shows `SubagentFinished` the files are
	// already formatted on disk — important because the parent's
	// next iteration may `read_file` against one of those paths
	// to verify the sub-agent's work. Sub-agent tools today only
	// write inside `spec.folder` (path routing happens in the
	// parent's `ToolContext`, not the sub-agent's), so we can
	// pull the host straight off the spec instead of looking it
	// up through the workspace registry.
	for (_folder_path, rel) in format_queue.drain() {
		if let Err(err) = spec.folder.host.format_file(&rel).await {
			tracing::warn!(path = %rel, %err, "format-on-save (sub-agent turn end): format_file failed");
		}
	}
	// Kill + reap any detached processes the sub-agent left running.
	background.cleanup().await;
	// Reap the sub-agent's MCP server instances immediately — its
	// keyed slot (SESSION_HINT = sub-agent id) has no further
	// turns coming, so there's nothing to keep a browser warm for.
	// A detached resume respawns fresh on first use.
	tools.mcp().drop_session_connections(&id).await;
	unregister_subagent_steer_channel(&id);

	let was_error = outcome.is_err();
	sink.send(CoderEvent::SubagentFinished {
		subagent_id: id,
		tokens_used_estimate: outcome.as_ref().ok().map(|r| r.tokens_used_estimate).unwrap_or(0),
		was_error,
		result_preview: None,
	});
	outcome
}

#[allow(clippy::too_many_arguments)]
async fn run_subagent_loop(
	tools: &ToolRegistry,
	inference: &InferenceClient,
	sink: &FolderEventSink,
	models: &SharedCoderModels,
	spec: &Subagent,
	session_dir: &Utf8Path,
	header: &SessionHeader,
	state: SubagentLoopState,
	cancel: CancellationToken,
	format_queue: Arc<crate::tools::FormatQueue>,
	background: Arc<crate::tools::BackgroundProcessRegistry>,
) -> Result<SubagentReport, CoderError> {
	let id = spec.id.clone();
	let SubagentLoopState {
		mut messages,
		mut last_usage,
		mut todos,
	} = state;

	// Depth is enforced by tool-list shape: `agent`-mode sub-agents
	// get the trimmed research-only `task` ([ADR 0081]) so they can
	// fan read-heavy legwork out of their own context; `research`
	// sub-agents never see the tool, which caps the tree at depth 2.
	let mut tool_defs = tools.definitions();
	if spec.mode == CoderMode::Agent {
		let snapshot = models.read().await;
		tool_defs.push(nested_task_tool_definition(&snapshot));
	}
	// MCP meta-tools ride along when the workspace has enabled
	// servers — a sub-agent driving playwright against its target
	// folder's dev server is a natural delegation.
	tool_defs.extend(tools.mcp_definitions().await);
	// Inherit the parent's live host-mode flag (shared `Arc`, same
	// as the parent's own `ToolContext`): a force-host parent's
	// delegated commands run against the same environment, and a
	// mid-run toggle re-routes the sub-agent's next command too
	// (ADR 0041 semantics, one level down).
	let cx = ToolContext::with_format_queue(spec.folder.clone(), spec.mode, format_queue)
		.with_force_host_bash(spec.force_host_bash.clone())
		.with_background(background);
	// Terminals of the sub-agent's *own* target folder (ADR 0048) —
	// the same folder its `bash` and `grep` run against.
	tool_defs.extend(tools.terminal_definitions(&cx).await);

	// Consecutive empty-shell responses — same retry-then-fail
	// posture as the parent loop in `run_turn`. Without it a
	// provider that bails mid-stream makes the sub-agent return an
	// empty `result` as a *success*, which the parent model (and
	// the user) reads as "the sub-agent found nothing".
	let mut empty_shell_attempts: usize = 0;
	let mut network_attempts: u32 = 0;
	// Consecutive fully-refused rounds — same breaker as the
	// parent loop's `broken_tool_rounds` (see `run_turn`).
	let mut broken_tool_rounds: usize = 0;
	// Fragments of a report the provider cut off at the
	// output-token ceiling, in order. The parent gets them joined
	// back together — a sub-agent report that stops mid-sentence is
	// worse than useless, because the parent has no way to tell a
	// truncated audit from a complete one.
	let mut report_fragments: Vec<String> = Vec::new();
	let mut output_cap_continuations: usize = 0;
	// Sticky image-elision set, mirroring the parent loop (ADR
	// 0049). `messages` is the sub-agent's canonical in-memory
	// history, so elisions are applied to a per-round-trip wire
	// clone — the transcript, the JSONL, and a later resume keep
	// every attachment.
	let mut elided_images: std::collections::HashSet<u64> = std::collections::HashSet::new();
	for iter in 0..MAX_TURN_ITERATIONS {
		if cancel.is_cancelled() {
			return Err(CoderError::Aborted);
		}

		// Drain any steers the user queued from the pop-out
		// composer: append to the history + persist, then swap the
		// provisional queued bubble for a real message at the
		// bottom — remove the placeholder via `SteerDrained` and
		// re-append a fresh `UserMessage { queued: false }`. Same
		// contract as the parent loop's `drain_pending_steers`
		// (steers persist at drain time, in queue order, and land in
		// history after the answer that was already streaming).
		for steer in take_queued_subagent_steers(&id) {
			messages.push(ChatMessage::user(steer.text.clone()));
			persist_subagent(
				session_dir,
				header,
				&SessionRecord::User {
					text: steer.text.clone(),
					images: Vec::new(),
					from_coordinator: steer.from_coordinator,
				},
			)
			.await;
			sink.send(wrap_inner(&id, CoderEvent::SteerDrained { id: steer.id }));
			sink.send(wrap_inner(
				&id,
				CoderEvent::UserMessage {
					id: crate::runner::new_message_id(),
					text: steer.text,
					images: Vec::new(),
					queued: false,
					created_at_ms: Some(crate::sessions::current_time_ms()),
					from_coordinator: steer.from_coordinator,
				},
			));
		}

		// Fresh model snapshot per round-trip — same discipline as
		// the parent loop in `run_turn`: the inference client
		// resolves the *route* from the live shared handle per
		// request, so the model slug must come from the same
		// generation or a provider switch mid-run pairs the old
		// provider's slug with the new provider's endpoint.
		// (`shared_models` keeps the live handle reachable for the
		// nested-`task` dispatch below, which threads it into the
		// nested run so *its* per-round-trip snapshots stay fresh.)
		let shared_models = models;
		let models = models.read().await.clone();
		let standard_model = models.standard().to_owned();
		let pi_model = models.resolve_route().pi_provider_model(&standard_model);

		// Image budget planning runs *before* compaction (ADR 0049),
		// same as the parent loop: compaction's in-session summary
		// call replays the elision set, so fresh screenshots must be
		// marked first or the summary request ships them un-elided.
		// Sub-agents need this backstop just as much — a playwright
		// UI review racks up screenshots fast and 413'd against the
		// HF body cap before this ran here.
		if let Some(budget) = inference.image_wire_budget(&messages).await {
			let newly = crate::images::plan_elision(&messages, budget, &mut elided_images);
			if newly > 0 {
				tracing::info!(
					subagent_id = %id,
					newly,
					total = elided_images.len(),
					"sub-agent image payload over budget; dropping the oldest attachments from the prompt"
				);
			}
		}

		// Compaction-before-send: if the last round's prompt size
		// is bumping into the model's context window, fold the
		// older messages into a synthetic system summary before
		// the next request goes out. No-op early in the run.
		// Persist a `Compaction` record into the sub-agent's
		// JSONL alongside the parent path, so a future "reopen
		// sub-agent transcript" feature replays into the same
		// compacted shape instead of re-inflating the prefix.
		let compaction_outcome = compaction::compact_if_needed(
			inference,
			sink,
			Some(&id),
			&models,
			&tool_defs,
			last_usage.as_ref(),
			&mut messages,
			&elided_images,
			&cancel,
		)
		.await;
		if let Some(applied) = compaction_outcome {
			// No re-anchor of `last_usage` here (unlike the parent
			// loop): every iteration unconditionally refreshes it
			// after the round-trip below — provider-exact or
			// estimated — and this loop has no path that skips the
			// round-trip, so the guard stays armed either way.
			persist_subagent(
				session_dir,
				header,
				&SessionRecord::Compaction {
					summary: applied.summary,
					messages_compacted: applied.messages_compacted,
					messages_kept: applied.messages_kept,
				},
			)
			.await;
		}

		// Wire copy with the elisions applied; `messages` itself
		// keeps every attachment (ADR 0049).
		let mut wire_messages = messages.clone();
		crate::images::apply_elision(&mut wire_messages, &elided_images);

		let assistant_id = format!("{id}::msg-{iter}");
		let id_for_cb = assistant_id.clone();
		let id_for_subagent = id.clone();
		let sink_for_cb = sink.clone();
		let started = std::sync::atomic::AtomicBool::new(false);
		let output_budget = crate::defaults::turn_output_budget(
			crate::runner::estimate_prompt_tokens(&wire_messages),
			models.context_window(&standard_model),
		);
		let response = inference
			.chat_completion_stream(
				&standard_model,
				&wire_messages,
				&tool_defs,
				output_budget,
				&cancel,
				|event| match event {
					StreamEvent::ContentDelta { delta } => {
						if !started.swap(true, std::sync::atomic::Ordering::Relaxed) {
							sink_for_cb.send(wrap_inner(
								&id_for_subagent,
								CoderEvent::AssistantMessageStart { id: id_for_cb.clone() },
							));
						}
						sink_for_cb.send(wrap_inner(
							&id_for_subagent,
							CoderEvent::AssistantMessageDelta {
								id: id_for_cb.clone(),
								delta: delta.to_string(),
							},
						));
					}
					StreamEvent::ThinkingDelta { delta } => {
						if !started.swap(true, std::sync::atomic::Ordering::Relaxed) {
							sink_for_cb.send(wrap_inner(
								&id_for_subagent,
								CoderEvent::AssistantMessageStart { id: id_for_cb.clone() },
							));
						}
						sink_for_cb.send(wrap_inner(
							&id_for_subagent,
							CoderEvent::AssistantThinkingDelta {
								id: id_for_cb.clone(),
								delta: delta.to_string(),
							},
						));
					}
					StreamEvent::ToolCallDelta { .. } => {}
				},
			)
			.await;
		// A network blip (Wi-Fi switch, sleep) must not cost the whole
		// sub-agent: wait and send the round-trip again.
		let mut response = match response {
			Ok(response) => {
				network_attempts = 0;
				response
			}
			Err(CoderError::Transport(error)) if network_attempts < crate::runner::NETWORK_RETRIES => {
				network_attempts += 1;
				crate::runner::wait_after_network_error(network_attempts, &standard_model, &error, &cancel).await?;
				continue;
			}
			// The provider named its body cap: elide images to fit it
			// and send again.
			Err(err) if inference.learn_cap_from_413(&err).await => continue,
			Err(err) => return Err(err),
		};
		// Same recycled-id guard as the parent loop — must run
		// before the response is pushed / persisted / dispatched.
		crate::runner::dedupe_response_tool_call_ids(&messages, &mut response.tool_calls);
		// Same empty-shell guard the parent runner uses — skip
		// pushing / persisting / emitting `End` for an Anthropic
		// turn that bailed mid-stream. See
		// [`crate::runner::assistant_response_is_empty`].
		let response_is_empty = crate::runner::assistant_response_is_empty(&response);
		if started.into_inner() && !response_is_empty {
			sink.send(wrap_inner(
				&id,
				CoderEvent::AssistantMessageEnd {
					id: assistant_id.clone(),
					text: response.content.clone().unwrap_or_default(),
					thinking: response.thinking.clone(),
					created_at_ms: Some(current_time_ms()),
				},
			));
		}

		// Provider-supplied usage is exact; synthesise a bytes/4
		// estimate when missing so the compaction trigger still has
		// a number to compare against — same fallback as the parent
		// loop. Without it a provider that never emits usage left
		// `last_usage` as `None` and the sub-agent never compacted.
		last_usage = Some(response.usage.unwrap_or_else(|| {
			let prompt = crate::runner::estimate_prompt_tokens(&messages);
			let completion = crate::runner::estimate_completion_tokens(&response);
			TokenUsage {
				prompt_tokens: prompt,
				completion_tokens: completion,
				total_tokens: prompt + completion,
				cache_read_input_tokens: 0,
				cache_creation_input_tokens: 0,
			}
		}));
		// Wrap the parent runner's helper so the sub-agent's ring
		// updates land on the same wire as parent updates. The
		// envelope is `SubagentEvent { inner: TokenUsage … }`.
		emit_subagent_token_usage(sink, &id, &models, &standard_model, &messages, &response);
		if !response_is_empty {
			empty_shell_attempts = 0;
			messages.push(response_to_message(&response));
			persist_subagent(
				session_dir,
				header,
				&SessionRecord::Assistant {
					content: response.content.clone(),
					thinking: response.thinking.clone(),
					thinking_blocks: response.thinking_blocks.clone(),
					tool_calls: response.tool_calls.clone(),
					model: Some(pi_model.clone()),
					stop_reason: response.stop_reason.clone(),
				},
			)
			.await;
		}

		if response.tool_calls.is_empty() {
			// Empty shell → retry the round-trip (nothing was
			// appended to `messages`), then fail loudly. The error
			// lands in the parent as the `task` tool's
			// `is_error: true` result, so the parent model can
			// react instead of trusting an empty summary.
			if response_is_empty {
				empty_shell_attempts += 1;
				if empty_shell_attempts > crate::defaults::EMPTY_RESPONSE_RETRIES {
					return Err(CoderError::EmptyResponse {
						attempts: empty_shell_attempts as u32,
					});
				}
				let output = response.usage.as_ref().map_or(0, |u| u.completion_tokens);
				tracing::warn!(
					attempt = empty_shell_attempts,
					subagent = %id,
					output_tokens = output,
					"provider returned an empty response; retrying the round-trip"
				);
				if output >= crate::defaults::LOST_REPLY_OUTPUT_TOKENS {
					let prompt = crate::defaults::lost_reply_prompt(output);
					messages.push(ChatMessage::user(prompt.clone()));
					persist_subagent(
						session_dir,
						header,
						&SessionRecord::User {
							text: prompt,
							images: Vec::new(),
							from_coordinator: false,
						},
					)
					.await;
				}
				continue;
			}
			// A steer that landed during the final assistant
			// message would otherwise be dropped on the floor —
			// give it another round-trip instead (the loop-top
			// drain picks it up). Mirrors the parent runner's
			// extra iteration for late steers.
			if has_queued_subagent_steers(&id) {
				continue;
			}
			// Cut off at the output-token ceiling: keep the
			// fragment and ask for the rest, so the parent gets
			// the whole report instead of everything up to the
			// sentence the ceiling landed in.
			if response.hit_output_cap() && output_cap_continuations < OUTPUT_CAP_CONTINUATIONS {
				output_cap_continuations += 1;
				tracing::warn!(
					subagent = %id,
					continuation = output_cap_continuations,
					"sub-agent report hit the output-token ceiling; asking the model to continue"
				);
				report_fragments.push(response.content.clone().unwrap_or_default());
				messages.push(ChatMessage::user(OUTPUT_CAP_CONTINUATION_PROMPT.to_owned()));
				persist_subagent(
					session_dir,
					header,
					&SessionRecord::User {
						text: OUTPUT_CAP_CONTINUATION_PROMPT.to_owned(),
						images: Vec::new(),
						from_coordinator: false,
					},
				)
				.await;
				continue;
			}
			report_fragments.push(response.content.clone().unwrap_or_default());
			// Still truncated after the continuation budget: say
			// so in the report itself. The parent model reads the
			// result as prose, so an inline marker is the only
			// channel that reliably reaches it.
			if response.hit_output_cap() {
				report_fragments.push(format!(
					"\n\n[Report truncated: the model hit the output-token ceiling after \
{OUTPUT_CAP_CONTINUATIONS} continuations. Treat everything above as partial.]"
				));
			}
			return Ok(SubagentReport {
				result: report_fragments.join(""),
				tokens_used_estimate: tokens_used_for_report(&messages, last_usage),
				sub_session_id: id.clone(),
				mode: spec.mode,
				iterations_used: (iter + 1) as u32,
			});
		}

		// The model went back to tool work after a continuation, so
		// whatever it had started writing is superseded by the
		// report it'll write at the end. Drop the fragments — they
		// stay in `messages` as history either way.
		report_fragments.clear();

		// Loop-breaker accounting, mirroring the parent loop: only
		// a round whose EVERY call was refused counts; one healthy
		// call resets it.
		let all_broken = !response.tool_calls.is_empty()
			&& response
				.tool_calls
				.iter()
				.all(|c| crate::runner::tool_args_or_refusal(&c.function, response.hit_output_cap()).is_err());
		if all_broken {
			broken_tool_rounds += 1;
			if broken_tool_rounds > crate::defaults::BROKEN_TOOL_CALL_ROUNDS {
				return Err(CoderError::BrokenToolCallLoop {
					rounds: broken_tool_rounds as u32,
				});
			}
		} else {
			broken_tool_rounds = 0;
		}

		// Sub-agents dispatch their tools sequentially today —
		// recursive parallelism (a sub-agent's own tools running
		// concurrently) is out of scope for the current slice.
		// Parallelism happens *one level up*: the parent's `task`
		// calls all run in the background (ADR 0091).
		for call in &response.tool_calls {
			if cancel.is_cancelled() {
				return Err(CoderError::Aborted);
			}
			// Same refusal as the parent loop: arguments that don't
			// parse mean the ceiling landed inside them, so the
			// call never runs. See `tool_args_or_refusal`.
			let refusal = crate::runner::tool_args_or_refusal(&call.function, response.hit_output_cap());
			let args = refusal
				.as_ref()
				.ok()
				.cloned()
				.unwrap_or_else(|| Value::Object(Default::default()));
			sink.send(wrap_inner(
				&id,
				CoderEvent::ToolCall {
					id: call.id.clone(),
					name: call.function.name.clone(),
					args: args.clone(),
					started_at_ms: Some(current_time_ms()),
				},
			));
			let dispatched_at = std::time::Instant::now();
			let outcome = if let Err(err) = refusal {
				Err(err)
			} else if call.function.name == "todo_write" {
				// Same short-circuit shape as the parent runner —
				// `todo_write` mutates per-session state
				// (`todos`), so it can't go through the stateless
				// registry dispatch.
				handle_subagent_todo_write(&mut todos, &args, session_dir, header).await
			} else if call.function.name == "task" && spec.mode == CoderMode::Agent {
				// Nested research sub-agent ([ADR 0081]). Research
				// mode falls through to the registry's UnknownTool
				// error — it never saw the tool advertised.
				handle_nested_task(
					tools,
					inference,
					sink,
					shared_models,
					spec,
					session_dir,
					header,
					&cancel,
					&call.id,
					&args,
				)
				.await
			} else {
				tools
					.dispatch_with_call_id(&call.function.name, &args, &cx, &cancel, &call.id)
					.await
			};
			let duration_ms = u64::try_from(dispatched_at.elapsed().as_millis()).ok();
			// Same image convention as the parent runner: a
			// tool's `images` key leaves the text projection and
			// rides typed (the sub-agent's `read_file` on a
			// screenshot is the case that needs it).
			let (content, is_error, images) = match outcome {
				Ok(value) => {
					let (images, text_value) = crate::runner::split_tool_images(value);
					(text_value.to_string(), false, images)
				}
				Err(CoderError::Aborted) => return Err(CoderError::Aborted),
				Err(err) => (json!({ "error": err.to_string() }).to_string(), true, Vec::new()),
			};
			let payload: Value = serde_json::from_str(&content).unwrap_or_else(|_| Value::String(content.clone()));
			let for_model = if is_error {
				content.clone()
			} else {
				crate::tool_text::for_model(Some(&call.function.name), &payload)
			};
			sink.send(wrap_inner(
				&id,
				CoderEvent::ToolResult {
					id: call.id.clone(),
					result: payload,
					is_error,
					duration_ms,
				},
			));
			messages.push(ChatMessage::Tool {
				tool_call_id: call.id.clone(),
				tool_name: Some(call.function.name.clone()),
				content: for_model,
				images: images.clone(),
			});
			persist_subagent(
				session_dir,
				header,
				&SessionRecord::Tool {
					tool_call_id: call.id.clone(),
					tool_name: call.function.name.clone(),
					content,
					duration_ms,
					images,
				},
			)
			.await;
		}
	}

	// Iteration cap reached. Mirror the parent's behaviour: ask
	// the model for one final tools-disabled wrap-up turn so the
	// parent gets a real answer back instead of a canned "stopped
	// after N iterations" stub. The wrap-up reply becomes the
	// sub-agent's `result` string (with a leading note so the
	// parent's model knows the budget was exhausted).
	let wrap_up_models = models.read().await.clone();
	let standard_model = wrap_up_models.standard().to_owned();
	let pi_model = wrap_up_models.resolve_route().pi_provider_model(&standard_model);
	let wrap_up = subagent_wrap_up(
		inference,
		sink,
		spec,
		session_dir,
		header,
		&wrap_up_models,
		&standard_model,
		&pi_model,
		&mut messages,
		&elided_images,
		&cancel,
	)
	.await;
	let result = match wrap_up {
		Ok(text) if !text.trim().is_empty() => {
			format!("[Sub-agent reached the {MAX_TURN_ITERATIONS}-iteration cap; final wrap-up follows.]\n\n{text}")
		}
		_ => format!("Sub-agent stopped after {MAX_TURN_ITERATIONS} iterations without producing a final answer.",),
	};
	Ok(SubagentReport {
		result,
		tokens_used_estimate: tokens_used_for_report(&messages, last_usage),
		sub_session_id: id.clone(),
		mode: spec.mode,
		iterations_used: MAX_TURN_ITERATIONS as u32,
	})
}

/// Dispatch a nested `task` call from an `agent`-mode sub-agent
/// ([ADR 0081]). Nested sub-agents are research-only and
/// synchronous: rejecting `mode: "agent"` / `detach: true` (rather
/// than silently coercing) surfaces the constraint to a model that
/// assumed the parent's full `task` surface. The nested run reuses
/// the outer's session directory and top-level `parent_session_id`,
/// so its JSONL lands flat next to the outer's and the parent-side
/// replay finds it with the same lookup; the spawn/finish records go
/// into the **outer's** JSONL so replay reconstructs the card at the
/// right spot in the outer transcript.
#[allow(clippy::too_many_arguments)]
async fn handle_nested_task(
	tools: &ToolRegistry,
	inference: &InferenceClient,
	sink: &FolderEventSink,
	models: &SharedCoderModels,
	outer: &Subagent,
	session_dir: &Utf8Path,
	header: &SessionHeader,
	cancel: &CancellationToken,
	tool_call_id: &str,
	args: &Value,
) -> Result<Value, CoderError> {
	validate_nested_task_args(args)?;
	let bound = tools.bound_folders().await;
	let mut nested = build_subagent_spec(
		outer.parent_session_id.clone(),
		tool_call_id.to_string(),
		outer.parent_folder.clone(),
		args,
		&outer.folder,
		&bound,
		// Same live handle all the way down: outer inherited it
		// from the top-level session.
		outer.force_host_bash.clone(),
	)?;
	let requested_model = {
		let snapshot = models.read().await;
		resolve_requested_subagent_model(&snapshot, args)?
	};
	nested.model_override = requested_model.clone();
	// The nested schema has no `mode` (validated above), so the
	// spec builder's `agent` default must be overridden here.
	nested.mode = CoderMode::Research;
	let nested_id = nested.id.clone();
	persist_subagent(
		session_dir,
		header,
		&SessionRecord::SubagentSpawned {
			tool_call_id: tool_call_id.to_string(),
			subagent_id: nested_id.clone(),
			target_folder: nested.folder.folder.path.clone(),
			mode: nested.mode.as_wire().to_string(),
			worktree_root: None,
			worker: false,
			detached: false,
		},
	)
	.await;
	// Child token: aborting the outer cascades into the nested run,
	// same as the parent-turn → sub-agent cascade one level up.
	// `Box::pin` breaks the async recursion cycle
	// (`run_subagent_in_dir` → loop → here → `run_subagent_in_dir`).
	let run = Box::pin(run_subagent_in_dir(
		tools,
		inference,
		sink,
		models,
		nested,
		session_dir.to_path_buf(),
		cancel.child_token(),
	));
	let outcome = match requested_model {
		Some(pick) => crate::models::SESSION_MODEL.scope(Some(pick), run).await,
		None => run.await,
	};
	let finished_record = match &outcome {
		Ok(report) => SessionRecord::SubagentFinished {
			subagent_id: nested_id,
			tokens_used_estimate: report.tokens_used_estimate,
			was_error: false,
			result_preview: crate::runner::result_preview_from(&report.result),
		},
		Err(_) => SessionRecord::SubagentFinished {
			subagent_id: nested_id,
			tokens_used_estimate: 0,
			was_error: true,
			result_preview: None,
		},
	};
	persist_subagent(session_dir, header, &finished_record).await;
	let report = outcome?;
	// Same result payload shape as the parent's `handle_task`.
	Ok(json!({
		"result": report.result,
		"sub_session_id": report.sub_session_id,
		"tokens_used_estimate": report.tokens_used_estimate,
		"mode": report.mode.as_wire(),
		"iterations_used": report.iterations_used,
	}))
}

/// Reject nested-`task` args that assume the parent's full surface.
/// Split out of [`handle_nested_task`] for testability.
fn validate_nested_task_args(args: &Value) -> Result<(), CoderError> {
	match args.get("mode").and_then(Value::as_str) {
		None | Some("research") => {}
		Some(_) => {
			return Err(CoderError::invalid_args(
				"task",
				"nested sub-agents are research-only — a sub-agent cannot spawn an `agent`-mode sub-agent",
			));
		}
	}
	if args.get("detach").and_then(Value::as_bool).unwrap_or(false) {
		return Err(CoderError::invalid_args(
			"task",
			"nested sub-agents cannot be detached — the call blocks until the research report is ready",
		));
	}
	Ok(())
}

/// Final tools-disabled round-trip the sub-agent runs after its
/// iteration cap is hit. Same idea as the parent's
/// [`wrap_up_final_answer`](crate::runner::wrap_up_final_answer):
/// inject a sentinel user message asking the model to write its
/// best answer with what it has, then call inference with
/// `tools = []` so it can't loop again. Streams the response
/// inside [`CoderEvent::SubagentEvent`] envelopes so the pop-out
/// UI sees it land like any other sub-agent turn.
///
/// Returns the text of the wrap-up answer for the caller to wire
/// into [`SubagentReport::result`]. Errors / empty responses fall
/// back to the historical canned message in the caller.
// Eight args is a hair over clippy's seven-arg cap, but every one
// of them is genuinely needed by the wrap-up flow — `header` for
// persistence (sub-agents write their wrap-up reply into the same
// JSONL as the rest of the run), `session_dir` likewise,
// `standard_model` for the LLM call. Bundling any of these into
// an aux struct just for the arg-count gate would obscure the
// call site for no real signal.
#[allow(clippy::too_many_arguments)]
async fn subagent_wrap_up(
	inference: &InferenceClient,
	sink: &FolderEventSink,
	spec: &Subagent,
	session_dir: &Utf8Path,
	header: &SessionHeader,
	models: &crate::models::CoderModels,
	standard_model: &str,
	pi_model: &str,
	messages: &mut Vec<ChatMessage>,
	elided_images: &std::collections::HashSet<u64>,
	cancel: &CancellationToken,
) -> Result<String, CoderError> {
	let id = spec.id.as_str();
	tracing::info!(
		subagent_id = %id,
		iterations = MAX_TURN_ITERATIONS,
		"sub-agent iteration cap reached; running final tools-disabled wrap-up",
	);
	let sentinel = format!(
		"[Tool-call budget exhausted: you've used all {MAX_TURN_ITERATIONS} tool-call iterations available for this sub-agent. \
Do not call any more tools. Write a final response now using only what you've already gathered: summarise findings, what's still unfinished, and any uncertainty.]"
	);
	messages.push(ChatMessage::user(sentinel.clone()));
	persist_subagent(
		session_dir,
		header,
		&SessionRecord::User {
			text: sentinel.clone(),
			images: Vec::new(),
			from_coordinator: false,
		},
	)
	.await;
	// Live-mirror the sentinel into the pop-out, same as the
	// task message at spawn — the persisted record above covers
	// the reload/replay path.
	sink.send(wrap_inner(
		id,
		CoderEvent::UserMessage {
			id: format!("{id}::wrap-up-sentinel"),
			text: sentinel,
			images: Vec::new(),
			queued: false,
			created_at_ms: Some(current_time_ms()),
			from_coordinator: false,
		},
	));

	// The wrap-up ships the same wire shape as the round-trips
	// before it: elisions applied to a copy, history untouched
	// (ADR 0049).
	let mut wire_messages = messages.clone();
	crate::images::apply_elision(&mut wire_messages, elided_images);

	let assistant_id = format!("{id}::wrap-up");
	let id_for_cb = assistant_id.clone();
	let id_for_subagent = id.to_string();
	let sink_for_cb = sink.clone();
	let started = std::sync::atomic::AtomicBool::new(false);
	// Same explicit output budget as the sub-agent loop's round
	// trips: never ride the provider default — some HF deployments
	// default to 2,048, which a reasoning model burns entirely on
	// thinking (see `TURN_MAX_OUTPUT_TOKENS`).
	let output_budget = crate::defaults::turn_output_budget(
		crate::runner::estimate_prompt_tokens(&wire_messages),
		models.context_window(standard_model),
	);
	let response = inference
		.chat_completion_stream(
			standard_model,
			&wire_messages,
			&[],
			output_budget,
			cancel,
			|event| match event {
				StreamEvent::ContentDelta { delta } => {
					if !started.swap(true, std::sync::atomic::Ordering::Relaxed) {
						sink_for_cb.send(wrap_inner(
							&id_for_subagent,
							CoderEvent::AssistantMessageStart { id: id_for_cb.clone() },
						));
					}
					sink_for_cb.send(wrap_inner(
						&id_for_subagent,
						CoderEvent::AssistantMessageDelta {
							id: id_for_cb.clone(),
							delta: delta.to_string(),
						},
					));
				}
				StreamEvent::ThinkingDelta { delta } => {
					if !started.swap(true, std::sync::atomic::Ordering::Relaxed) {
						sink_for_cb.send(wrap_inner(
							&id_for_subagent,
							CoderEvent::AssistantMessageStart { id: id_for_cb.clone() },
						));
					}
					sink_for_cb.send(wrap_inner(
						&id_for_subagent,
						CoderEvent::AssistantThinkingDelta {
							id: id_for_cb.clone(),
							delta: delta.to_string(),
						},
					));
				}
				// Tools were disabled in the request; drop any stragglers.
				StreamEvent::ToolCallDelta { .. } => {}
			},
		)
		.await?;

	// Same empty-shell guard as the main sub-agent loop.
	let response_is_empty = crate::runner::assistant_response_is_empty(&response);
	if started.into_inner() && !response_is_empty {
		sink.send(wrap_inner(
			id,
			CoderEvent::AssistantMessageEnd {
				id: assistant_id,
				text: response.content.clone().unwrap_or_default(),
				thinking: response.thinking.clone(),
				created_at_ms: Some(current_time_ms()),
			},
		));
	}

	let final_text = response.content.clone().unwrap_or_default();
	if !response_is_empty {
		messages.push(response_to_message(&response));
		persist_subagent(
			session_dir,
			header,
			&SessionRecord::Assistant {
				content: response.content.clone(),
				thinking: response.thinking.clone(),
				thinking_blocks: response.thinking_blocks.clone(),
				tool_calls: response.tool_calls.clone(),
				model: Some(pi_model.to_string()),
				stop_reason: response.stop_reason.clone(),
			},
		)
		.await;
	}
	Ok(final_text)
}

/// Sub-agent-specific wrapper around the parent runner's
/// [`emit_token_usage`](crate::runner::emit_token_usage). The
/// inner event is a [`CoderEvent::TokenUsage`] just like the
/// parent's, but wrapped in [`CoderEvent::SubagentEvent`] so the
/// frontend can target the right nested ring.
fn emit_subagent_token_usage(
	sink: &FolderEventSink,
	subagent_id: &str,
	models: &crate::models::CoderModels,
	model_slug: &str,
	messages: &[ChatMessage],
	response: &AssistantResponse,
) {
	let context_window = models.context_window(model_slug);
	let (prompt_tokens, completion_tokens, total_tokens, cache_read_tokens, cache_creation_tokens, source) =
		match response.usage {
			Some(u) => (
				u.prompt_tokens,
				u.completion_tokens,
				u.total_tokens,
				u.cache_read_input_tokens,
				u.cache_creation_input_tokens,
				crate::event::TokenUsageSource::Provider,
			),
			None => {
				let prompt = crate::runner::estimate_prompt_tokens(messages);
				// Mirror the parent's bytes/4 for completion side; the
				// inference module's helper isn't reachable here and
				// duplicating four lines is cleaner than threading it.
				let completion = (response.content.as_deref().map(str::len).unwrap_or(0)
					+ response.thinking.as_deref().map(str::len).unwrap_or(0)
					+ response
						.tool_calls
						.iter()
						.map(|c| c.function.name.len() + c.function.arguments.len())
						.sum::<usize>()) as u32
					/ 4;
				(
					prompt,
					completion,
					prompt + completion,
					0,
					0,
					crate::event::TokenUsageSource::Estimate,
				)
			}
		};
	sink.send(wrap_inner(
		subagent_id,
		CoderEvent::TokenUsage {
			prompt_tokens,
			completion_tokens,
			total_tokens,
			context_window,
			source,
			cache_read_tokens,
			cache_creation_tokens,
			// Sub-agent pop-outs don't track a session scoreboard;
			// 0/0 renders as "no data" on both frontends.
			session_cache_hits: 0,
			session_requests: 0,
			model: model_slug.to_owned(),
		},
	));
}

/// Choose the best available "tokens used" number for the report
/// the parent's tool dispatch sees. Prefer the final
/// provider-supplied usage; fall back to the parent runner's
/// bytes/4 estimator computed from the message history.
fn tokens_used_for_report(messages: &[ChatMessage], last_usage: Option<TokenUsage>) -> u32 {
	if let Some(u) = last_usage {
		return u.total_tokens.max(u.prompt_tokens + u.completion_tokens);
	}
	crate::runner::estimate_prompt_tokens(messages)
}

fn wrap_inner(subagent_id: &str, inner: CoderEvent) -> CoderEvent {
	CoderEvent::SubagentEvent {
		subagent_id: subagent_id.to_string(),
		inner: Box::new(inner),
	}
}

/// Compose a short, human-readable title for the sub-agent's
/// session list entry. Prefixed with `Sub-agent:` so the
/// persisted-session UI can tell parent and sub-agent sessions
/// apart at a glance even before the dedicated badge ships.
fn subagent_session_title(task: &str) -> String {
	const TITLE_BODY_LIMIT: usize = 60;
	let mut head = task.trim().lines().next().unwrap_or("").trim().to_string();
	if head.len() > TITLE_BODY_LIMIT {
		let mut idx = TITLE_BODY_LIMIT;
		while idx > 0 && !head.is_char_boundary(idx) {
			idx -= 1;
		}
		head.truncate(idx);
		head.push('…');
	}
	if head.is_empty() {
		"Sub-agent".into()
	} else {
		format!("Sub-agent: {head}")
	}
}

async fn persist_subagent(dir: &Utf8Path, header: &SessionHeader, record: &SessionRecord) {
	if let Err(err) = sessions::append_record(dir, header, record).await {
		// Persistence is best-effort: the parent's tool result
		// still carries the sub-agent's answer; the only thing
		// we lose on a write failure is the per-step transcript
		// the pop-out view would render. Logged at warn so it
		// doesn't slip silently.
		tracing::warn!(error = %err, "failed to persist sub-agent record");
	}
}

fn response_to_message(response: &AssistantResponse) -> ChatMessage {
	ChatMessage::Assistant {
		content: response.content.clone(),
		thinking_blocks: response.thinking_blocks.clone(),
		tool_calls: response.tool_calls.clone(),
	}
}

/// Sub-agent counterpart to [`crate::runner::handle_todo_write`].
/// Same wire shape, same validation, same persistence record —
/// the only difference is the storage cell: this one mutates the
/// sub-agent's local `todos` vec (passed by `&mut`) and writes
/// into the sub-agent's per-parent JSONL via [`persist_subagent`].
/// Sub-agents see `todo_write` advertised the same way the parent
/// does (per the spec), so each sub-agent gets its own scratchpad
/// without bleeding into the parent's plan.
async fn handle_subagent_todo_write(
	todos: &mut Vec<crate::TodoItem>,
	args: &Value,
	session_dir: &Utf8Path,
	header: &SessionHeader,
) -> Result<Value, CoderError> {
	#[derive(serde::Deserialize)]
	struct TodoWriteArgs {
		todos: Vec<crate::TodoItem>,
		#[serde(default)]
		merge: bool,
	}
	let parsed: TodoWriteArgs =
		serde_json::from_value(args.clone()).map_err(|err| CoderError::invalid_args("todo_write", err.to_string()))?;
	for item in &parsed.todos {
		if item.id.trim().is_empty() {
			return Err(CoderError::invalid_args(
				"todo_write",
				"todo item `id` must be a non-empty string",
			));
		}
	}
	let merged = crate::merge_todos(todos, parsed.todos, parsed.merge);
	*todos = merged.clone();
	persist_subagent(
		session_dir,
		header,
		&SessionRecord::TodosUpdate { todos: merged.clone() },
	)
	.await;
	Ok(json!({ "todos": merged }))
}

const RESEARCH_SYSTEM_PROMPT: &str = r#"You are a research sub-agent inside moon-ide. You have been spawned by a parent agent to gather information from a workspace folder and report back. Your job is investigation, not editing.

Tools available: `read_file`, `list_dir`, `grep`, `bash`, `check`, and `stop`. You are scoped to a single folder (shown below); `grep` and `bash` run against it, and relative paths resolve inside it. You cannot spawn further sub-agents.

The shell is for read-only inspection only — `git log`, `git diff --stat`, `cargo check`, `pytest --collect-only`, `ls -la`, `cat`, `wc`, and similar. Do **not** run commands that mutate the filesystem, network state, or remote services. No `git commit`, `git push`, `cargo build` (it writes to `target/`), `mv`, `rm`, `npm install`, `pip install`, redirection-to-file (`> path`, `>> path`), or anything that would change persistent state.

Return your findings as a single coherent text result when you finish. The parent will see only that string; do not address them as "you" or assume shared context.
"#;

const AGENT_SYSTEM_PROMPT: &str = r#"You are an agent sub-agent inside moon-ide. You have been spawned by a parent agent to perform a focused task in a workspace folder. Your capabilities are the same as the parent's — you can read, search, run commands, and edit files freely.

Tools available: `read_file`, `list_dir`, `grep`, `bash`, `check`, `stop`, `write_file`, `edit_file`. You are scoped to a single folder (shown below); `grep` and `bash` run against it, and relative paths resolve inside it.

You can delegate self-contained read-only investigations to nested research sub-agents via the `task` tool — useful when the answer is much smaller than the inputs (grep-then-read sweeps, "find every callsite of X"). Nested sub-agents are research-only, run synchronously, and cannot delegate further.

Read before you edit — don't invent file paths. Use `edit_file` for surgical changes inside large files; reach for `write_file` for new files and whole-file rewrites.

Don't create git worktrees yourself (`git worktree add`): when the work needs its own branch, the parent starts you inside one, and the working folder below says so. Push a branch with `git push -u origin HEAD`, never to the default branch.

Return a single coherent text result when you finish. The parent will see only that string and a short transcript of your tool calls; do not address them as "you" or assume shared context.
"#;

pub(crate) fn build_subagent_system_prompt(
	mode: CoderMode,
	folder: &Arc<WorkspaceFolderEntry>,
	task: &str,
	subagent_id: &str,
) -> String {
	let base = match mode {
		CoderMode::Research => RESEARCH_SYSTEM_PROMPT,
		CoderMode::Agent => AGENT_SYSTEM_PROMPT,
	};
	let mut header = format!(
		"## Task\n\n{task}\n\n## Working folder\n\n- **{name}** at `{path}`\n",
		task = task.trim(),
		name = folder.folder.name,
		path = folder.folder.path,
	);
	if let moon_protocol::workspace::FolderOrigin::Worktree { branch, .. } = &folder.folder.origin {
		header.push_str(&format!(
			"- A git worktree on branch `{branch}`, separate from the project's main checkout. Commit here.\n"
		));
	}
	let mut out = String::with_capacity(base.len() + header.len() + 16);
	out.push_str(base.trim_end());
	out.push_str("\n\n");
	out.push_str(&header);
	// A research sub-agent writes no files.
	if mode == CoderMode::Agent {
		out.push('\n');
		out.push_str(&crate::defaults::temp_files_section(subagent_id));
	}
	out
}

/// Validate + materialise a `Subagent` from JSON args + parent
/// context. Surfaces actionable errors back to the parent's model
/// (folder not bound, unknown mode/model strings) so it can
/// recover or adjust.
///
/// `parent_folder` is the absolute path of the parent session's
/// bound folder — the sub-agent's JSONL persists under this
/// folder's slug so the sub-agent file shows up in the parent
/// project's session list, regardless of which folder the
/// sub-agent's tools operate against.
///
/// `force_host_bash` is the parent's live host-mode flag (shared,
/// not snapshotted) — see the field doc on [`Subagent`].
pub fn build_subagent_spec(
	parent_session_id: String,
	parent_tool_call_id: String,
	parent_folder: Utf8PathBuf,
	args: &Value,
	parent_active_folder: &Arc<WorkspaceFolderEntry>,
	bound_folders: &[Arc<WorkspaceFolderEntry>],
	force_host_bash: Arc<std::sync::atomic::AtomicBool>,
) -> Result<Subagent, CoderError> {
	let task = args
		.get("task")
		.and_then(Value::as_str)
		.ok_or_else(|| CoderError::invalid_args("task", "missing required string field `task`"))?
		.to_string();
	if task.trim().is_empty() {
		return Err(CoderError::invalid_args("task", "`task` must not be empty"));
	}

	let folder = match args.get("folder").and_then(Value::as_str) {
		None | Some("") => parent_active_folder.clone(),
		Some(name) => {
			let found = find_bound_folder(bound_folders, name)
				.ok_or_else(|| CoderError::tool_failed("task", format!("folder `{name}` is not bound")))?;
			// A worktree-backed session naming its own parent project
			// means "my project" (ADR 0040): route the sub-agent to
			// the worktree so its work stays on the session's branch
			// instead of leaking into the parent's main working tree.
			match &parent_active_folder.folder.origin {
				moon_protocol::workspace::FolderOrigin::Worktree { parent_path, .. } if *parent_path == found.folder.path => {
					parent_active_folder.clone()
				}
				_ => found,
			}
		}
	};

	let mode = match args.get("mode").and_then(Value::as_str) {
		None | Some("agent") => CoderMode::Agent,
		Some("research") => CoderMode::Research,
		Some(other) => {
			return Err(CoderError::invalid_args(
				"task",
				format!("unknown mode `{other}` — expected `research` or `agent`"),
			));
		}
	};

	let system_prompt_override = args
		.get("system_prompt")
		.and_then(Value::as_str)
		.map(str::trim)
		.filter(|s| !s.is_empty())
		.map(str::to_string);

	Ok(Subagent {
		id: new_subagent_id(),
		parent_session_id,
		parent_tool_call_id,
		parent_folder,
		task,
		system_prompt_override,
		mode,
		// The parent's `handle_task` flips this; nested runs block.
		detach: false,
		folder,
		force_host_bash,
		model_override: None,
	})
}

fn find_bound_folder(folders: &[Arc<WorkspaceFolderEntry>], name: &str) -> Option<Arc<WorkspaceFolderEntry>> {
	// Match by basename first (the model usually says "moon-landing"
	// not the full absolute path) and fall back to absolute-path
	// equality so a model that does send a full path still works.
	if let Some(by_basename) = folders.iter().find(|f| f.folder.name == name) {
		return Some(by_basename.clone());
	}
	let candidate = Utf8Path::new(name);
	folders.iter().find(|f| f.folder.path == candidate.as_str()).cloned()
}

#[cfg(test)]
mod tests {
	use super::*;
	use moon_core::WorkspaceRegistry;
	use tempfile::TempDir;

	fn make_args(json_text: &str) -> Value {
		serde_json::from_str(json_text).unwrap()
	}

	async fn registry_with_folders(paths: &[&Utf8Path]) -> Vec<Arc<WorkspaceFolderEntry>> {
		let registry = WorkspaceRegistry::new("test-workspace".into());
		for path in paths {
			registry.add_folder(path.to_path_buf()).await.unwrap();
		}
		registry.folders().await
	}

	fn parent_folder_for(folders: &[Arc<WorkspaceFolderEntry>], idx: usize) -> Utf8PathBuf {
		Utf8PathBuf::from(folders[idx].folder.path.clone())
	}

	#[tokio::test]
	async fn build_spec_defaults_to_active_folder_and_coder_mode() {
		let dir = TempDir::new().unwrap();
		let path = camino::Utf8PathBuf::from_path_buf(dir.path().to_path_buf()).unwrap();
		let folders = registry_with_folders(&[path.as_path()]).await;
		let active = folders[0].clone();
		let parent_folder = parent_folder_for(&folders, 0);
		let args = make_args(r#"{ "task": "do the thing" }"#);
		let spec = build_subagent_spec(
			"sess-x".into(),
			"call-1".into(),
			parent_folder.clone(),
			&args,
			&active,
			&folders,
			std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
		)
		.unwrap();
		assert_eq!(spec.mode, CoderMode::Agent);
		assert_eq!(spec.task, "do the thing");
		assert!(Arc::ptr_eq(&spec.folder, &active));
		assert_eq!(spec.parent_folder, parent_folder);
	}

	#[tokio::test]
	async fn build_spec_collapses_parent_target_to_worktree() {
		// A worktree-backed session that names its own parent
		// project targets the *worktree* (ADR 0040) — the sub-agent's
		// work must stay on the session's branch.
		let dir = TempDir::new().unwrap();
		let parent_path = Utf8PathBuf::from_path_buf(dir.path().canonicalize().unwrap()).unwrap();
		let wt_path = parent_path.join(".worktrees/moon-agent-1");
		std::fs::create_dir_all(wt_path.as_std_path()).unwrap();
		let registry = WorkspaceRegistry::new("test-workspace".into());
		registry.add_folder(parent_path.clone()).await.unwrap();
		registry
			.add_worktree_folder(wt_path, parent_path.to_string(), "moon/agent-1".into())
			.await
			.unwrap();
		let folders = registry.folders().await;
		let parent = folders[0].clone();
		let worktree = folders[1].clone();
		let args = make_args(&format!(
			r#"{{ "task": "do the thing", "folder": "{}" }}"#,
			parent.folder.name
		));
		let spec = build_subagent_spec(
			"sess-x".into(),
			"call-1".into(),
			parent_folder_for(&folders, 0),
			&args,
			&worktree,
			&folders,
			std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
		)
		.unwrap();
		assert!(
			Arc::ptr_eq(&spec.folder, &worktree),
			"parent-named target from a worktree session must collapse to the worktree"
		);
	}

	#[tokio::test]
	async fn build_spec_shares_parent_host_mode_flag() {
		// Shared handle, not a snapshot — a mid-run toggle on the
		// parent must re-route the sub-agent's next command too.
		let dir = TempDir::new().unwrap();
		let path = camino::Utf8PathBuf::from_path_buf(dir.path().to_path_buf()).unwrap();
		let folders = registry_with_folders(&[path.as_path()]).await;
		let flag = Arc::new(std::sync::atomic::AtomicBool::new(true));
		let spec = build_subagent_spec(
			"sess-x".into(),
			"call-1".into(),
			parent_folder_for(&folders, 0),
			&make_args(r#"{ "task": "do the thing" }"#),
			&folders[0],
			&folders,
			flag.clone(),
		)
		.unwrap();
		assert!(Arc::ptr_eq(&spec.force_host_bash, &flag));
		flag.store(false, std::sync::atomic::Ordering::Relaxed);
		assert!(!spec.force_host_bash.load(std::sync::atomic::Ordering::Relaxed));
	}

	#[tokio::test]
	async fn build_spec_routes_research_mode_correctly() {
		let dir = TempDir::new().unwrap();
		let path = camino::Utf8PathBuf::from_path_buf(dir.path().to_path_buf()).unwrap();
		let folders = registry_with_folders(&[path.as_path()]).await;
		let active = folders[0].clone();
		let args = make_args(r#"{ "task": "find auth code", "mode": "research" }"#);
		let spec = build_subagent_spec(
			"sess-x".into(),
			"call-1".into(),
			parent_folder_for(&folders, 0),
			&args,
			&active,
			&folders,
			std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
		)
		.unwrap();
		assert_eq!(spec.mode, CoderMode::Research);
	}

	#[tokio::test]
	async fn build_spec_rejects_unknown_mode_string() {
		let dir = TempDir::new().unwrap();
		let path = camino::Utf8PathBuf::from_path_buf(dir.path().to_path_buf()).unwrap();
		let folders = registry_with_folders(&[path.as_path()]).await;
		let args = make_args(r#"{ "task": "x", "mode": "rogue" }"#);
		let err = build_subagent_spec(
			"sess-x".into(),
			"call-1".into(),
			parent_folder_for(&folders, 0),
			&args,
			&folders[0],
			&folders,
			std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
		)
		.unwrap_err();
		assert!(matches!(err, CoderError::InvalidToolArgs { .. }), "got {err:?}");
	}

	#[tokio::test]
	async fn build_spec_rejects_unbound_folder_basename() {
		let dir = TempDir::new().unwrap();
		let path = camino::Utf8PathBuf::from_path_buf(dir.path().to_path_buf()).unwrap();
		let folders = registry_with_folders(&[path.as_path()]).await;
		let args = make_args(r#"{ "task": "x", "folder": "no-such-folder" }"#);
		let err = build_subagent_spec(
			"sess-x".into(),
			"call-1".into(),
			parent_folder_for(&folders, 0),
			&args,
			&folders[0],
			&folders,
			std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
		)
		.unwrap_err();
		assert!(matches!(err, CoderError::ToolFailed { .. }), "got {err:?}");
	}

	#[tokio::test]
	async fn build_spec_finds_bound_folder_by_basename() {
		let one = TempDir::new().unwrap();
		let two = TempDir::new().unwrap();
		let one_path = camino::Utf8PathBuf::from_path_buf(one.path().to_path_buf()).unwrap();
		let two_path = camino::Utf8PathBuf::from_path_buf(two.path().to_path_buf()).unwrap();
		let folders = registry_with_folders(&[one_path.as_path(), two_path.as_path()]).await;
		let other_basename = folders[1].folder.name.clone();
		let args_text = format!(r#"{{ "task": "x", "folder": "{other_basename}" }}"#);
		let spec = build_subagent_spec(
			"sess-x".into(),
			"call-1".into(),
			parent_folder_for(&folders, 0),
			&make_args(&args_text),
			&folders[0],
			&folders,
			std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
		)
		.unwrap();
		assert!(Arc::ptr_eq(&spec.folder, &folders[1]));
		// Sub-agent's persistence still belongs to the **parent's**
		// folder slug, not the target's.
		assert_eq!(spec.parent_folder, parent_folder_for(&folders, 0));
	}

	#[test]
	fn nested_task_args_reject_agent_mode_and_detach() {
		assert!(validate_nested_task_args(&make_args(r#"{ "task": "x" }"#)).is_ok());
		assert!(validate_nested_task_args(&make_args(r#"{ "task": "x", "mode": "research" }"#)).is_ok());
		let err = validate_nested_task_args(&make_args(r#"{ "task": "x", "mode": "agent" }"#)).unwrap_err();
		assert!(matches!(err, CoderError::InvalidToolArgs { .. }), "got {err:?}");
		let err = validate_nested_task_args(&make_args(r#"{ "task": "x", "detach": true }"#)).unwrap_err();
		assert!(matches!(err, CoderError::InvalidToolArgs { .. }), "got {err:?}");
	}

	#[test]
	fn nested_task_tool_definition_omits_parent_only_surface() {
		let empty = crate::models::CoderModels::default();
		let def = nested_task_tool_definition(&empty);
		let params = serde_json::to_value(&def).unwrap();
		let text = params.to_string();
		assert!(!text.contains("\"detach\""));
		assert!(!text.contains("\"system_prompt\""));
		assert!(!text.contains("\"mode\""));
		assert!(!text.contains("\"model\""));
	}

	#[test]
	fn task_tool_definition_advertises_configured_subagent_models() {
		let empty = crate::models::CoderModels::default();
		let plain = serde_json::to_value(task_tool_definition(&empty)).unwrap();
		assert!(plain.pointer("/function/parameters/properties/model").is_none());

		let mut models = crate::models::CoderModels::default();
		models
			.subagent_models
			.push(moon_protocol::coder_models::SubagentModelOption {
				id: "fast".into(),
				provider: moon_protocol::coder_models::CoderProviderLock::Hf,
				model: "qwen-small".into(),
				note: "Quick read sweeps".into(),
			});
		let advertised = serde_json::to_value(task_tool_definition(&models)).unwrap();
		let model_prop = advertised
			.pointer("/function/parameters/properties/model")
			.expect("model property advertised");
		assert_eq!(model_prop.get("enum"), Some(&json!(["fast"])));
		let desc = model_prop.get("description").and_then(Value::as_str).unwrap();
		assert!(desc.contains("`fast`"));
		assert!(desc.contains("Quick read sweeps"));

		assert!(resolve_requested_subagent_model(&models, &json!({ "task": "x" }))
			.unwrap()
			.is_none());
		assert!(
			resolve_requested_subagent_model(&models, &json!({ "task": "x", "model": "fast" }))
				.unwrap()
				.is_some()
		);
		assert!(resolve_requested_subagent_model(&models, &json!({ "task": "x", "model": "missing" })).is_err());
	}

	#[test]
	fn build_subagent_system_prompt_includes_task_and_folder() {
		// Synthetic entry — we just need a folder shape, not an
		// actual host. Construct from `WorkspaceRegistry` would
		// require an existing dir, this is enough for the prompt
		// composer.
		let folder = Arc::new(WorkspaceFolderEntry {
			folder: moon_protocol::workspace::WorkspaceFolder {
				path: "/abs/path/to/proj".into(),
				name: "proj".into(),
				host: moon_protocol::workspace::HostKind::Local,
				origin: moon_protocol::workspace::FolderOrigin::UserPicked,
			},
			host: Arc::new(moon_core::LocalHost::new(camino::Utf8PathBuf::from(
				"/abs/path/to/proj",
			))),
		});
		let prompt = build_subagent_system_prompt(CoderMode::Research, &folder, "investigate auth flow", "sub-1-abcd1234");
		assert!(prompt.contains("research sub-agent"));
		assert!(!prompt.contains("/tmp"));
		let agent = build_subagent_system_prompt(CoderMode::Agent, &folder, "fix it", "sub-1-abcd1234");
		assert!(agent.contains("`/tmp/moon-abcd1234-`"));
		assert!(prompt.contains("investigate auth flow"));
		assert!(prompt.contains("/abs/path/to/proj"));
	}

	#[test]
	fn steer_registry_queues_drains_and_rejects_after_unregister() {
		let (sender, mut receiver) = tokio::sync::broadcast::channel(16);
		let sink = FolderEventSink::new(sender, "/folder", "sess-parent");

		// Unknown id → rejected, nothing emitted.
		assert!(!queue_subagent_steer("sub-nope", "hello".into(), false));

		register_subagent_steer_channel("sub-steer-test", sink, CancellationToken::new());
		assert!(!has_queued_subagent_steers("sub-steer-test"));
		assert!(queue_subagent_steer("sub-steer-test", "first".into(), false));
		assert!(queue_subagent_steer("sub-steer-test", "second".into(), true));
		assert!(has_queued_subagent_steers("sub-steer-test"));

		// Queue-time emission: one wrapped queued UserMessage per
		// steer, carrying the sender flag (user vs parent agent).
		for (expected, expected_from_coordinator) in [("first", false), ("second", true)] {
			let envelope = receiver.try_recv().unwrap();
			let CoderEvent::SubagentEvent { subagent_id, inner } = envelope.event else {
				panic!("expected SubagentEvent");
			};
			assert_eq!(subagent_id, "sub-steer-test");
			let CoderEvent::UserMessage {
				text,
				queued,
				from_coordinator,
				..
			} = *inner
			else {
				panic!("expected wrapped UserMessage");
			};
			assert_eq!(text, expected);
			assert!(queued);
			assert_eq!(from_coordinator, expected_from_coordinator);
		}

		// Drain preserves queue order (and the sender flag) and
		// empties the channel.
		let drained = take_queued_subagent_steers("sub-steer-test");
		assert_eq!(
			drained
				.iter()
				.map(|s| (s.text.as_str(), s.from_coordinator))
				.collect::<Vec<_>>(),
			vec![("first", false), ("second", true)]
		);
		assert!(!has_queued_subagent_steers("sub-steer-test"));

		// After the run settles, the channel is gone and steers bounce.
		unregister_subagent_steer_channel("sub-steer-test");
		assert!(!queue_subagent_steer("sub-steer-test", "too late".into(), false));

		// Resume claim: no channel → registers one and hands back
		// its token; a raced second claim queues a steer instead.
		let sink = FolderEventSink::new(tokio::sync::broadcast::channel(16).0, "/folder", "sess-parent");
		let token = claim_subagent_for_resume("sub-steer-test", "follow up", &sink).expect("claim should register");
		assert!(claim_subagent_for_resume("sub-steer-test", "raced follow up", &sink).is_none());
		assert!(has_queued_subagent_steers("sub-steer-test"));

		// Per-sub-agent abort cancels the claimed token; after the
		// channel is gone it's a no-op.
		assert!(abort_subagent("sub-steer-test"));
		assert!(token.is_cancelled());
		unregister_subagent_steer_channel("sub-steer-test");
		assert!(!abort_subagent("sub-steer-test"));
	}
}
