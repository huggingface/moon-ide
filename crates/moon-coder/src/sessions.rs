//! Session persistence for the coder agent.
//!
//! Each session is a JSONL file at
//! `<XDG_DATA_HOME>/moon-ide/coder-sessions/<project-slug>/<id>.jsonl`.
//! The first line is a header carrying metadata (id, title,
//! timestamps, model); every subsequent line is one append-only
//! [`SessionRecord`] capturing user input, assistant output, or
//! tool I/O.
//!
//! ## Why a global data dir, not the project tree
//!
//! Storing sessions inside the project tree puts them under
//! version control by default and on the user's laptop rather
//! than tied to their account. Both wrong: sessions are personal
//! scratch / history, not project artefacts. The layout sits
//! next to compose state under `<XDG_DATA_HOME>/moon-ide/`, with
//! a `<project-slug>/` subdirectory derived deterministically
//! from the absolute folder path so the same project always
//! maps to the same directory across launches and across
//! teammates' machines maps to *different* directories (their
//! absolute paths differ).
//!
//! ## Project slug
//!
//! `<basename>-<8-char FNV-1a hex>`. Basename keeps the directory
//! readable when the user goes spelunking; the hex suffix
//! disambiguates two folders that happen to share a basename
//! (`projects/api` vs `clients/foo/api`). FNV-1a is small,
//! deterministic, and pure-Rust — `sha2` would be overkill for
//! eight bytes of disambiguation.
//!
//! ## Lazy persistence
//!
//! A freshly-created session has no file on disk yet — we write
//! the header on the first record append. That way "spam the +
//! button" doesn't litter the directory with empty sessions.
//! Once the first user message is committed, every subsequent
//! event flushes immediately so a crash mid-turn loses at most
//! the last in-flight chunk.

use std::str::FromStr;
use std::time::{SystemTime, UNIX_EPOCH};

use camino::{Utf8Path, Utf8PathBuf};
use serde::{Deserialize, Serialize};
use tokio::fs::OpenOptions;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use crate::error::CoderError;
use crate::inference::ToolCall;

/// On-disk schema version for the JSONL header. Bumped when the
/// header or record shape changes incompatibly. Per AGENTS.md "no
/// premature migrations" we don't ship migration code; sessions
/// from older schemas are surfaced as parse errors at load time
/// (the panel falls back to the empty state and logs a warning).
///
/// `2` introduced the pi-mono compatible wire shape (single
/// `{type:"session", id, cwd, ...}` header + `{type:"message",
/// message:{role:...}}` envelopes per record). `3` picks up the
/// per-line / per-message field additions from pi's current
/// session format: a `timestamp` on every body line (ISO-8601 on
/// the entry envelope, Unix-ms inside each message), `toolName`
/// on tool-result messages, and `stopReason` on assistant
/// messages. We deliberately do **not** adopt pi's tree structure
/// (`id` / `parentId` linking) — Moon sessions are linear, with
/// no in-place branching, so the tree fields would be dead
/// weight. Moon-specific records (title updates, todo snapshots,
/// sub-agent metadata, standalone usage) still ride in pi
/// `custom` rows with no `content`, which the trace viewer
/// silently skips. See [`record_to_pi_wire`] / [`pi_wire_to_records`]
/// for the boundary.
///
/// `4` adds the optional `worktree_root` / `worktree_branch` header
/// fields for worktree-backed sessions (ADR 0028). They elide when
/// absent, so an ordinary session's header is byte-identical to a
/// schema-3 header apart from the version number. `5` adds the
/// optional `committed_branch` — the branch a session's work was
/// committed onto, so the panel can offer a one-click jump back to it
/// (ADR 0028). Also elides when absent.
/// `6` carried a top-level `mode` (ADR 0030), retired by ADR 0125:
/// a header still holding one loads, the key ignored.
pub const SESSION_SCHEMA_VERSION: u32 = 6;

/// File extension on every session file.
const SESSION_EXT: &str = "jsonl";

/// JSONL header — first line of every session file. Must be the
/// first record because the [`load_summary`] fast path stops after
/// reading exactly one line.
///
/// On disk the header is rendered into the pi-mono wire shape:
/// `{"type":"session","version":3,"id":...,"timestamp":...,
/// "cwd":...,...}`. We keep the in-memory struct using the
/// existing field names (so call sites and tests don't churn);
/// the manual `Serialize` / `Deserialize` impls translate at the
/// boundary. `type` and `version` are pi-required keys; `cwd` is
/// what the pi harness in moon-landing keys off when sniffing the
/// header line in [detect.ts] (the trace viewer rejects sessions
/// without a string `cwd`). The rest are Moon-IDE-specific and
/// happily co-exist on the same row since pi's zod schemas don't
/// `.strict()` unknown keys.
///
/// Sub-agent sessions reuse this same struct with the optional
/// `parent_*` / `subagent_mode` fields populated. Top-level
/// (parent) sessions leave them `None`; the optional fields are
/// elided from JSON when absent so a sub-agent-free transcript
/// stays clean.
#[derive(Debug, Clone)]
pub struct SessionHeader {
	pub schema: u32,
	pub id: String,
	/// Absolute path of the workspace folder this session is
	/// bound to. Populated at first-persistence time (the runner
	/// sets it when `Coder::send` writes the first record). Pi's
	/// detector requires this to be a non-empty string; we
	/// satisfy that by binding before any append.
	pub cwd: String,
	/// Human-readable title. Auto-derived from the first user
	/// prompt at create time (`session_title_from_prompt`), then
	/// optionally overwritten by the auto-rename pass after the
	/// first turn completes (which appends a [`SessionRecord::TitleUpdate`]
	/// record so a re-open replays the rename).
	pub title: String,
	pub created_at_ms: i64,
	pub updated_at_ms: i64,
	/// Model the session was started with. Stored once at the
	/// header and then echoed onto session metadata; doesn't bind
	/// individual turns (Phase 6.4 will add per-session model
	/// override that lives here).
	pub model: String,
	/// Parent session id, when this header describes a sub-agent
	/// session. `None` for top-level (user-driven) sessions.
	pub parent_session_id: Option<String>,
	/// `tool_call_id` of the parent's `task` call that produced
	/// this sub-agent. Lets the UI's "pop out" affordance resolve
	/// the sub-agent's transcript across IDE restarts.
	pub parent_tool_call_id: Option<String>,
	/// Wire string ("research" / "agent") of the mode the
	/// sub-agent ran under. `None` for top-level sessions; mirrors
	/// `CoderMode::as_wire()` so the frontend reads it verbatim.
	pub subagent_mode: Option<String>,
	/// Absolute path of the folder the sub-agent's tools operated
	/// against. May differ from the parent's bound folder (which
	/// owns the JSONL on disk) when the parent passed an explicit
	/// `folder` argument to `task`. `None` for top-level sessions
	/// and for sub-agent sessions that targeted the same folder as
	/// their parent.
	pub subagent_target_folder: Option<String>,
	/// Coordinator session that spawned this worker (ADR 0030 /
	/// ADR 0065). Persisted so a process restart can re-link the
	/// fleet: the in-memory registry + dispatch feeder die with the
	/// process, and this field lets a remounted worker find its
	/// orchestrator again (the orchestrator side rebuilds from its
	/// own `SubagentSpawned` / `WorkerDetached` records). `None`
	/// for every non-worker session.
	pub orchestrator_session_id: Option<String>,
	/// A coordinator's worker spawned to work directly in a bound
	/// folder (ADR 0070), as opposed to one whose worktree was later
	/// removed: both have no `worktree_root`, but only the first may
	/// land by committing in the folder.
	pub in_place_worker: bool,
	/// Per-session escape hatch for where the coder's `bash` /
	/// shell tools run. `None` is the default ("auto"): `bash`
	/// routes to the workspace shell container when it's running,
	/// else to the host — the historical behaviour. `Some(ForceHost)`
	/// pins this session's `bash` / shell tool to the host machine
	/// even while the workspace runs in a container, so an agent
	/// can inspect the host Docker daemon, host networking, etc.
	/// File tools (`read_file` / `edit_file`) are unaffected —
	/// they're already host-direct through the container bind mount.
	/// Format-on-save is also unaffected: it follows the global
	/// shell resolver and operates on the same bind-mounted bytes
	/// regardless, so the override deliberately doesn't relocate it
	/// (avoids a wider `WorkspaceHost::format_file` signature change
	/// for a diagnostic escape hatch). Per session, not per
	/// workspace:
	/// diagnosing host-side state is a property of one
	/// conversation, and concurrent sessions in the same folder can
	/// each pick independently. Persisted so re-opening a session
	/// restores the choice; a fresh session always starts `None`.
	pub bash_target_override: Option<BashTargetOverride>,
	/// Absolute path of the git worktree this session's tools run
	/// against (ADR 0028). `None` for an ordinary session, which
	/// drives its parent folder's main working tree. When set, the
	/// runner routes `cx.folder` to the worktree while the session
	/// stays filed under `cwd` (the parent folder) for persistence
	/// and the sessions list. Falls back to the parent if the
	/// worktree isn't bound (e.g. before startup re-binding lands).
	pub worktree_root: Option<String>,
	/// Branch the [`worktree_root`](Self::worktree_root) checkout is
	/// on. Informational — surfaced as a badge on the session row.
	/// `None` whenever `worktree_root` is.
	pub worktree_branch: Option<String>,
	/// Branch this (regular, main-tree) session's work was committed
	/// onto — set whenever the user commits with this session visible,
	/// to whatever branch `HEAD` lands on (a fresh "commit on new
	/// branch", or a plain commit on the current branch). Lets the
	/// panel offer a one-click `git switch` back to a past session's
	/// branch (ADR 0028). Most-recent-commit wins. `None` until the
	/// session's work is first committed; unused for worktree sessions
	/// (their branch is [`worktree_branch`](Self::worktree_branch)).
	pub committed_branch: Option<String>,
	/// Per-session reasoning effort, overriding the model settings'
	/// default for this session's turns only. `None` follows the
	/// default.
	pub reasoning_effort: Option<String>,
	/// Per-session standard model, overriding the model settings' pick
	/// while the provider it was chosen under is active. `None`
	/// follows the default.
	pub model_override: Option<crate::models::SessionModel>,
	/// Messages the user parked to send later. Kept with the session,
	/// never sent to the model until the user sends one.
	pub notes: Vec<SessionNote>,
	/// Set once a turn of this session ran in the `claude` CLI: every
	/// later turn does too, resuming the same Claude Code session
	/// (ADR 0131).
	pub claude_code: Option<ClaudeCodeSession>,
	/// User archived this session to get finished conversations out of
	/// the main list without deleting them. Cleared automatically if a
	/// new message is sent to the session.
	pub archived: bool,
}

/// The Claude Code side of a session (`SessionHeader::claude_code`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaudeCodeSession {
	/// Provider whose sign-in runs the turns.
	pub provider_id: String,
	/// Claude Code's own session id, resumed by the next turn.
	pub session_id: String,
}

/// A message parked for later (`SessionHeader::notes`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionNote {
	pub id: String,
	pub text: String,
}

/// Per-session override for the `bash` tool's execution target.
///
/// Only one non-default variant today — `ForceHost`. We don't have
/// a `ForceContainer`: "auto" already prefers the container when
/// it's running, and forcing the container while it's down only
/// produces errors. If a concrete need for it shows up, add it
/// then. The wire string (`"host"`) is part of the session-header
/// JSON and the IPC payload — keep it in sync with
/// `src/lib/protocol.ts` and `tools::BASH_TARGET_HOST`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BashTargetOverride {
	/// Force `bash` / shell tools onto the host machine regardless
	/// of container state.
	ForceHost,
}

impl BashTargetOverride {
	/// Wire string used in the session header JSON and IPC.
	pub fn as_wire(self) -> &'static str {
		match self {
			BashTargetOverride::ForceHost => "host",
		}
	}

	/// Parse a wire string back into an override. Anything that
	/// isn't a recognised force-target (including `"auto"` and the
	/// empty string) maps to `None` = the auto default, so a stray
	/// or future value degrades to historical behaviour rather than
	/// erroring a session load.
	pub fn from_wire(s: &str) -> Option<Self> {
		match s {
			"host" => Some(BashTargetOverride::ForceHost),
			_ => None,
		}
	}
}

const PI_SESSION_TYPE: &str = "session";
const PI_MESSAGE_TYPE: &str = "message";
const PI_COMPACTION_TYPE: &str = "compaction";

const CUSTOM_TYPE_TITLE_UPDATE: &str = "moon_title_update";
/// The session header as it is now. The file's first line is the
/// header it was created with; a change (a bash-target override, a
/// worktree attached or cleared) is appended as one of these rather
/// than rewriting the file, and the last one wins on read.
const CUSTOM_TYPE_HEADER: &str = "moon_header";
const CUSTOM_TYPE_TODOS_UPDATE: &str = "moon_todos_update";
const CUSTOM_TYPE_SUBAGENT_SPAWNED: &str = "moon_subagent_spawned";
const CUSTOM_TYPE_SUBAGENT_FINISHED: &str = "moon_subagent_finished";
const CUSTOM_TYPE_USAGE: &str = "moon_usage";
const CUSTOM_TYPE_ERROR: &str = "moon_error";
const CUSTOM_TYPE_TURN_DIFF: &str = "moon_turn_diff";
const CUSTOM_TYPE_WORKER_DETACHED: &str = "moon_worker_detached";
const CUSTOM_TYPE_SUMMARY: &str = "moon_summary";

impl Serialize for SessionHeader {
	fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
	where
		S: serde::Serializer,
	{
		use serde::ser::SerializeMap;
		let mut map = serializer.serialize_map(None)?;
		map.serialize_entry("type", PI_SESSION_TYPE)?;
		map.serialize_entry("version", &self.schema)?;
		map.serialize_entry("id", &self.id)?;
		map.serialize_entry("timestamp", &iso8601_utc_ms(self.created_at_ms))?;
		map.serialize_entry("cwd", &self.cwd)?;
		map.serialize_entry("title", &self.title)?;
		map.serialize_entry("created_at_ms", &self.created_at_ms)?;
		map.serialize_entry("updated_at_ms", &self.updated_at_ms)?;
		map.serialize_entry("model", &self.model)?;
		if let Some(v) = &self.parent_session_id {
			map.serialize_entry("parent_session_id", v)?;
		}
		if let Some(v) = &self.parent_tool_call_id {
			map.serialize_entry("parent_tool_call_id", v)?;
		}
		if let Some(v) = &self.subagent_mode {
			map.serialize_entry("subagent_mode", v)?;
		}
		if let Some(v) = &self.subagent_target_folder {
			map.serialize_entry("subagent_target_folder", v)?;
		}
		if let Some(v) = &self.orchestrator_session_id {
			map.serialize_entry("orchestrator_session_id", v)?;
		}
		if self.in_place_worker {
			map.serialize_entry("in_place_worker", &true)?;
		}
		if let Some(v) = &self.bash_target_override {
			map.serialize_entry("bash_target_override", v.as_wire())?;
		}
		if let Some(v) = &self.reasoning_effort {
			map.serialize_entry("reasoning_effort", v)?;
		}
		if let Some(v) = &self.model_override {
			map.serialize_entry("model_override", v)?;
		}
		if !self.notes.is_empty() {
			map.serialize_entry("notes", &self.notes)?;
		}
		if let Some(v) = &self.claude_code {
			map.serialize_entry("claude_code", v)?;
		}
		if let Some(v) = &self.worktree_root {
			map.serialize_entry("worktree_root", v)?;
		}
		if let Some(v) = &self.worktree_branch {
			map.serialize_entry("worktree_branch", v)?;
		}
		if let Some(v) = &self.committed_branch {
			map.serialize_entry("committed_branch", v)?;
		}
		if self.archived {
			map.serialize_entry("archived", &true)?;
		}
		map.end()
	}
}

impl<'de> Deserialize<'de> for SessionHeader {
	fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
	where
		D: serde::Deserializer<'de>,
	{
		#[derive(Deserialize)]
		struct Raw {
			#[serde(rename = "type", default)]
			_kind: Option<String>,
			#[serde(default)]
			version: Option<u32>,
			#[serde(default)]
			schema: Option<u32>,
			id: String,
			#[serde(default)]
			cwd: Option<String>,
			#[serde(default)]
			title: String,
			#[serde(default)]
			created_at_ms: i64,
			#[serde(default)]
			updated_at_ms: i64,
			#[serde(default)]
			model: String,
			#[serde(default)]
			parent_session_id: Option<String>,
			#[serde(default)]
			parent_tool_call_id: Option<String>,
			#[serde(default)]
			subagent_mode: Option<String>,
			#[serde(default)]
			subagent_target_folder: Option<String>,
			#[serde(default)]
			orchestrator_session_id: Option<String>,
			#[serde(default)]
			in_place_worker: bool,
			#[serde(default)]
			bash_target_override: Option<String>,
			#[serde(default)]
			reasoning_effort: Option<String>,
			#[serde(default)]
			model_override: Option<crate::models::SessionModel>,
			#[serde(default)]
			notes: Vec<SessionNote>,
			#[serde(default)]
			claude_code: Option<ClaudeCodeSession>,
			#[serde(default)]
			worktree_root: Option<String>,
			#[serde(default)]
			worktree_branch: Option<String>,
			#[serde(default)]
			committed_branch: Option<String>,
			#[serde(default)]
			archived: bool,
		}
		let raw = Raw::deserialize(deserializer)?;
		Ok(SessionHeader {
			schema: raw.version.or(raw.schema).unwrap_or(SESSION_SCHEMA_VERSION),
			id: raw.id,
			cwd: raw.cwd.unwrap_or_default(),
			title: raw.title,
			created_at_ms: raw.created_at_ms,
			updated_at_ms: raw.updated_at_ms,
			model: raw.model,
			parent_session_id: raw.parent_session_id,
			parent_tool_call_id: raw.parent_tool_call_id,
			subagent_mode: raw.subagent_mode,
			subagent_target_folder: raw.subagent_target_folder,
			orchestrator_session_id: raw.orchestrator_session_id,
			in_place_worker: raw.in_place_worker,
			bash_target_override: raw
				.bash_target_override
				.as_deref()
				.and_then(BashTargetOverride::from_wire),
			worktree_root: raw.worktree_root,
			worktree_branch: raw.worktree_branch,
			committed_branch: raw.committed_branch,
			reasoning_effort: raw.reasoning_effort,
			model_override: raw.model_override,
			notes: raw.notes,
			claude_code: raw.claude_code,
			archived: raw.archived,
		})
	}
}

/// Format milliseconds-since-Unix-epoch as `YYYY-MM-DDTHH:MM:SS.sssZ`
/// (RFC 3339 / pi-friendly). Pure-stdlib (no `chrono` / `time`)
/// because moon-coder already pulls in enough crates; the algorithm
/// is Howard Hinnant's civil-from-days routine adapted to i64.
pub(crate) fn iso8601_utc_ms(ms: i64) -> String {
	let secs = ms.div_euclid(1000);
	let sub_ms = ms.rem_euclid(1000) as u32;
	let days = secs.div_euclid(86_400);
	let secs_of_day = secs.rem_euclid(86_400);
	let hour = (secs_of_day / 3600) as u32;
	let minute = ((secs_of_day % 3600) / 60) as u32;
	let second = (secs_of_day % 60) as u32;

	let z = days + 719_468;
	let era = z.div_euclid(146_097);
	let doe = (z - era * 146_097) as u32;
	let yoe = (doe.saturating_sub(doe / 1460) + doe / 36_524 - doe / 146_096) / 365;
	let y = i64::from(yoe) + era * 400;
	let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
	let mp = (5 * doy + 2) / 153;
	let d = doy - (153 * mp + 2) / 5 + 1;
	let m = if mp < 10 { mp + 3 } else { mp - 9 };
	let year = if m <= 2 { y + 1 } else { y };

	format!("{year:04}-{m:02}-{d:02}T{hour:02}:{minute:02}:{second:02}.{sub_ms:03}Z")
}

/// Convert one [`SessionRecord`] to its pi-mono wire shape — the
/// JSON object we actually write to disk. The returned value is a
/// **single** JSONL row: either a pi `message` envelope, a
/// top-level `compaction` row, or a `custom` envelope wrapping a
/// Moon-specific record.
///
/// `Usage` records are folded onto the most recently appended
/// `assistant` line by [`try_fold_usage_into_last_assistant`] in
/// `append_record`; this function is only reached for a `Usage`
/// when there's no prior assistant on disk (a rare edge case —
/// e.g. a sub-agent that streams a `Usage` before its first
/// `Assistant` lands), in which case we emit a `moon_usage` custom
/// row so the data still round-trips on reload.
pub(crate) fn record_to_pi_wire(
	record: &SessionRecord,
	header: &SessionHeader,
	timestamp_ms: i64,
) -> serde_json::Value {
	match record {
		SessionRecord::User {
			text,
			images,
			from_coordinator,
		} => {
			let mut msg = pi_user_message(text, images);
			// Extra field pi viewers ignore; elided when false so
			// ordinary transcripts stay byte-identical.
			if *from_coordinator {
				if let Some(obj) = msg.as_object_mut() {
					obj.insert("fromCoordinator".into(), serde_json::json!(true));
				}
			}
			pi_message_envelope(msg, timestamp_ms)
		}
		SessionRecord::Assistant {
			content,
			thinking,
			thinking_blocks,
			tool_calls,
			model,
			stop_reason,
		} => pi_message_envelope(
			pi_assistant_message(
				content.as_deref(),
				thinking.as_deref(),
				thinking_blocks,
				tool_calls,
				header,
				model.as_deref(),
				stop_reason.as_deref(),
			),
			timestamp_ms,
		),
		SessionRecord::Tool {
			tool_call_id,
			tool_name,
			content,
			duration_ms,
			images,
		} => pi_message_envelope(
			pi_tool_result_message(tool_call_id, tool_name, content, *duration_ms, images),
			timestamp_ms,
		),
		SessionRecord::Compaction {
			summary,
			messages_compacted,
			messages_kept,
		} => pi_compaction_row(summary, *messages_compacted, *messages_kept, timestamp_ms),
		SessionRecord::TitleUpdate { title } => pi_message_envelope(
			pi_custom_message(CUSTOM_TYPE_TITLE_UPDATE, serde_json::json!({ "title": title })),
			timestamp_ms,
		),
		SessionRecord::TodosUpdate { todos } => pi_message_envelope(
			pi_custom_message(CUSTOM_TYPE_TODOS_UPDATE, serde_json::json!({ "todos": todos })),
			timestamp_ms,
		),
		SessionRecord::SubagentSpawned {
			tool_call_id,
			subagent_id,
			target_folder,
			mode,
			worktree_root,
			worker,
			detached,
		} => pi_message_envelope(
			pi_custom_message(
				CUSTOM_TYPE_SUBAGENT_SPAWNED,
				serde_json::json!({
					"tool_call_id": tool_call_id,
					"subagent_id": subagent_id,
					"target_folder": target_folder,
					"mode": mode,
					"worktree_root": worktree_root,
					"worker": worker,
					"detached": detached,
				}),
			),
			timestamp_ms,
		),
		SessionRecord::WorkerDetached { worker_id } => pi_message_envelope(
			pi_custom_message(
				CUSTOM_TYPE_WORKER_DETACHED,
				serde_json::json!({ "worker_id": worker_id }),
			),
			timestamp_ms,
		),
		SessionRecord::SubagentFinished {
			subagent_id,
			tokens_used_estimate,
			was_error,
			result_preview,
		} => pi_message_envelope(
			pi_custom_message(
				CUSTOM_TYPE_SUBAGENT_FINISHED,
				serde_json::json!({
					"subagent_id": subagent_id,
					"tokens_used_estimate": tokens_used_estimate,
					"was_error": was_error,
					"result_preview": result_preview,
				}),
			),
			timestamp_ms,
		),
		SessionRecord::Usage {
			prompt_tokens,
			completion_tokens,
			total_tokens,
			cache_read_input_tokens,
			cache_creation_input_tokens,
		} => pi_message_envelope(
			pi_custom_message(
				CUSTOM_TYPE_USAGE,
				pi_usage_details(
					*prompt_tokens,
					*completion_tokens,
					*total_tokens,
					*cache_read_input_tokens,
					*cache_creation_input_tokens,
				),
			),
			timestamp_ms,
		),
		SessionRecord::Error { message } => pi_message_envelope(
			pi_custom_message(CUSTOM_TYPE_ERROR, serde_json::json!({ "message": message })),
			timestamp_ms,
		),
		SessionRecord::TurnDiff { files, diff } => pi_message_envelope(
			pi_custom_message(
				CUSTOM_TYPE_TURN_DIFF,
				serde_json::json!({ "files": files, "diff": diff }),
			),
			timestamp_ms,
		),
		SessionRecord::SummaryState {
			title,
			last_error,
			interrupted,
			bytes_len,
			header,
		} => pi_message_envelope(
			pi_custom_message(
				CUSTOM_TYPE_SUMMARY,
				serde_json::json!({
					"title": title,
					"last_error": last_error,
					"interrupted": interrupted,
					"bytes_len": bytes_len,
					"header": header,
				}),
			),
			timestamp_ms,
		),
	}
}

/// Wrap a pi `message` payload in its JSONL row envelope. Stamps
/// the row twice, mirroring pi's current format: an ISO-8601
/// `timestamp` on the envelope (pi's `SessionEntryBase.timestamp`)
/// and a Unix-millisecond `timestamp` inside the message object
/// (pi's per-message `timestamp`). Both come from the same instant
/// — the moment [`append_record`] flushes the row.
fn pi_message_envelope(mut inner: serde_json::Value, timestamp_ms: i64) -> serde_json::Value {
	if let Some(obj) = inner.as_object_mut() {
		obj.insert("timestamp".into(), serde_json::json!(timestamp_ms));
	}
	serde_json::json!({
		"type": PI_MESSAGE_TYPE,
		"timestamp": iso8601_utc_ms(timestamp_ms),
		"message": inner,
	})
}

fn pi_user_message(text: &str, images: &[crate::inference::ImageAttachment]) -> serde_json::Value {
	if images.is_empty() {
		return serde_json::json!({
			"role": "user",
			"content": text,
		});
	}
	let mut content: Vec<serde_json::Value> = Vec::with_capacity(images.len() + 1);
	if !text.is_empty() {
		content.push(serde_json::json!({ "type": "text", "text": text }));
	}
	for image in images {
		let (data, mime) = strip_data_url_prefix(&image.data_url, &image.mime);
		content.push(serde_json::json!({
			"type": "image",
			"data": data,
			"mimeType": mime,
		}));
	}
	serde_json::json!({
		"role": "user",
		"content": content,
	})
}

/// Strip a leading `data:<mime>;base64,` prefix off `data_url`.
/// Pi's `ImageContent` keeps the raw base64 in `data` and the
/// mime type in `mimeType`; the trace viewer reconstructs the
/// full data URL via [`getBase64ImageDataUrl`]. We preserve the
/// in-memory `data_url` exactly on round-trip by re-prefixing
/// during reload (see [`pi_wire_to_record`]).
fn strip_data_url_prefix<'a>(data_url: &'a str, mime: &'a str) -> (&'a str, &'a str) {
	if let Some(rest) = data_url.strip_prefix("data:") {
		if let Some(comma_idx) = rest.find(',') {
			let header_part = &rest[..comma_idx];
			let body = &rest[comma_idx + 1..];
			let header_mime = header_part.split(';').next().unwrap_or(mime);
			let mime_to_keep = if header_mime.is_empty() { mime } else { header_mime };
			return (body, mime_to_keep);
		}
	}
	(data_url, mime)
}

fn pi_assistant_message(
	content: Option<&str>,
	thinking: Option<&str>,
	thinking_blocks: &[crate::inference::ThinkingBlock],
	tool_calls: &[ToolCall],
	header: &SessionHeader,
	record_model: Option<&str>,
	stop_reason: Option<&str>,
) -> serde_json::Value {
	let mut blocks: Vec<serde_json::Value> = Vec::new();
	// Signed Anthropic reasoning blocks (when present) own the
	// thinking content: each one becomes a pi `thinking` /
	// `redacted_thinking` content block carrying its opaque
	// `signature` / `data` alongside the human-readable summary, so
	// the round-trip survives reload and we can replay it verbatim.
	// Otherwise fall back to the plain `thinking` summary string the
	// non-Anthropic providers produce.
	// Opaque provider state (ChatGPT's Responses output, OpenRouter's
	// reasoning details) is written whatever else is: it carries no
	// readable summary of its own.
	use crate::inference::ThinkingBlock;
	let opaque = |b: &&ThinkingBlock| {
		matches!(
			b,
			ThinkingBlock::ResponsesOutput { .. } | ThinkingBlock::ReasoningDetails { .. }
		)
	};
	let signed_thinking = thinking_blocks.iter().any(|b| !opaque(&b));
	if !signed_thinking {
		if let Some(thinking) = thinking {
			if !thinking.is_empty() {
				blocks.push(serde_json::json!({
					"type": "thinking",
					"thinking": thinking,
				}));
			}
		}
		for block in thinking_blocks.iter().filter(opaque) {
			blocks.push(pi_thinking_block(block));
		}
	} else {
		for block in thinking_blocks {
			blocks.push(pi_thinking_block(block));
		}
	}
	if let Some(text) = content {
		if !text.is_empty() {
			blocks.push(serde_json::json!({
				"type": "text",
				"text": text,
			}));
		}
	}
	for call in tool_calls {
		blocks.push(pi_tool_call_block(call));
	}
	// Prefer the record's stamp (what actually served the round-
	// trip) over the session header's seed (set once at session
	// creation, never updated when the user flips providers).
	// Falling back to the header keeps historical sessions
	// rendering with their best-available guess.
	let model_source = record_model.unwrap_or(header.model.as_str());
	let (provider, model) = split_provider_model(model_source);
	let mut message = serde_json::Map::new();
	message.insert("role".into(), serde_json::Value::String("assistant".into()));
	message.insert("content".into(), serde_json::Value::Array(blocks));
	if let Some(p) = provider {
		message.insert("provider".into(), serde_json::Value::String(p.to_string()));
	}
	if !model.is_empty() {
		message.insert("model".into(), serde_json::Value::String(model.to_string()));
	}
	if let Some(reason) = stop_reason {
		if !reason.is_empty() {
			message.insert("stopReason".into(), serde_json::Value::String(reason.to_string()));
		}
	}
	serde_json::Value::Object(message)
}

/// Render one tool call as a pi `toolCall` content block. The
/// model's `arguments` field is a JSON-string on the wire (because
/// the OpenAI chat-completions schema serialises it that way);
/// pi-mono expects a parsed `arguments` object, so we parse here
/// and fall back to a single-key `{ "_raw": <string> }` on parse
/// failure (rare — a malformed `arguments` would already have
/// broken the dispatch loop anyway, but we'd rather round-trip
/// faithfully than panic).
/// Render one signed/redacted reasoning block as a pi content
/// block. The summary text rides in the standard `thinking` field
/// (so the pi viewer renders it); the opaque `signature` / `data`
/// ride in moon-specific sibling fields the viewer ignores but
/// [`parse_pi_thinking_block`] reads back on reload.
fn pi_thinking_block(block: &crate::inference::ThinkingBlock) -> serde_json::Value {
	use crate::inference::ThinkingBlock;
	match block {
		ThinkingBlock::Thinking { thinking, signature } => serde_json::json!({
			"type": "thinking",
			"thinking": thinking,
			"signature": signature,
		}),
		ThinkingBlock::RedactedThinking { data } => serde_json::json!({
			"type": "redacted_thinking",
			"data": data,
		}),
		// Its own block type rather than a `thinking` block: the
		// summary already rides in the plain `thinking` block, and
		// the viewer skips types it doesn't know.
		ThinkingBlock::ResponsesOutput { model, items } => serde_json::json!({
			"type": "responses_output",
			"model": model,
			"items": items,
		}),
		ThinkingBlock::ReasoningDetails { items } => serde_json::json!({
			"type": "reasoning_details",
			"items": items,
		}),
	}
}

/// Inverse of [`pi_thinking_block`]: reconstruct a signed/redacted
/// reasoning block from a pi `thinking` / `redacted_thinking`
/// content block. Returns `None` for a plain summary-only thinking
/// block (no `signature`) — those carry no replayable signature and
/// stay in the human-readable `thinking` string instead.
fn parse_pi_thinking_block(block: &serde_json::Value) -> Option<crate::inference::ThinkingBlock> {
	use crate::inference::ThinkingBlock;
	match block.get("type").and_then(|v| v.as_str()) {
		Some("redacted_thinking") => Some(ThinkingBlock::RedactedThinking {
			data: block
				.get("data")
				.and_then(|v| v.as_str())
				.unwrap_or_default()
				.to_string(),
		}),
		Some("thinking") => {
			let signature = block.get("signature").and_then(|v| v.as_str())?;
			Some(ThinkingBlock::Thinking {
				thinking: block
					.get("thinking")
					.and_then(|v| v.as_str())
					.unwrap_or_default()
					.to_string(),
				signature: signature.to_string(),
			})
		}
		_ => None,
	}
}

fn pi_tool_call_block(call: &ToolCall) -> serde_json::Value {
	let args = match serde_json::from_str::<serde_json::Value>(&call.function.arguments) {
		Ok(v) => v,
		Err(_) => serde_json::json!({ "_raw": call.function.arguments }),
	};
	let mut block = serde_json::json!({
		"type": "toolCall",
		"id": call.id,
		"name": call.function.name,
		"arguments": args,
	});
	if let Some(extra) = &call.extra_content {
		block["extraContent"] = extra.clone();
	}
	block
}

/// Split a `"provider/model"`-shaped header model string into its
/// `(Some("provider"), "model")` parts. Models without a slash
/// (custom / local) return `(None, full_string)`. Mirrors pi's
/// own provider rendering: `${provider}/${model}` in the trace
/// viewer's model label.
fn split_provider_model(model: &str) -> (Option<&str>, &str) {
	if let Some((provider, rest)) = model.split_once('/') {
		(Some(provider), rest)
	} else {
		(None, model)
	}
}

fn pi_tool_result_message(
	tool_call_id: &str,
	tool_name: &str,
	content: &str,
	duration_ms: Option<u64>,
	images: &[crate::inference::ImageAttachment],
) -> serde_json::Value {
	let is_error = looks_like_tool_error(content);
	let mut message = serde_json::Map::new();
	message.insert("role".into(), serde_json::Value::String("toolResult".into()));
	message.insert("toolCallId".into(), serde_json::Value::String(tool_call_id.to_string()));
	if !tool_name.is_empty() {
		message.insert("toolName".into(), serde_json::Value::String(tool_name.to_string()));
	}
	if let Some(ms) = duration_ms {
		message.insert("durationMs".into(), serde_json::Value::from(ms));
	}
	let mut blocks = vec![serde_json::json!({ "type": "text", "text": content })];
	for image in images {
		let (data, mime) = strip_data_url_prefix(&image.data_url, &image.mime);
		blocks.push(serde_json::json!({ "type": "image", "mimeType": mime, "data": data }));
	}
	message.insert("content".into(), serde_json::Value::Array(blocks));
	message.insert("isError".into(), serde_json::Value::Bool(is_error));
	serde_json::Value::Object(message)
}

/// Heuristic: did this tool result represent an error condition?
/// Currently true for our own interrupted-tool sentinel and for
/// any JSON object whose only key is `"error"` (the shape the
/// `bash` / `edit_file` tools use when they hard-fail). Mirrors
/// what the panel does to decide whether to paint the tool row
/// red, so the pi viewer's red badge matches our own.
fn looks_like_tool_error(content: &str) -> bool {
	if content == INTERRUPTED_TOOL_RESULT_JSON {
		return true;
	}
	let Ok(serde_json::Value::Object(map)) = serde_json::from_str::<serde_json::Value>(content) else {
		return false;
	};
	map.len() == 1 && map.contains_key("error")
}

fn pi_compaction_row(
	summary: &str,
	messages_compacted: u32,
	messages_kept: u32,
	timestamp_ms: i64,
) -> serde_json::Value {
	serde_json::json!({
		"type": PI_COMPACTION_TYPE,
		"timestamp": iso8601_utc_ms(timestamp_ms),
		"summary": summary,
		"details": { "messages_compacted": messages_compacted, "messages_kept": messages_kept },
	})
}

fn pi_custom_message(custom_type: &str, details: serde_json::Value) -> serde_json::Value {
	serde_json::json!({
		"role": "custom",
		"customType": custom_type,
		"display": false,
		"details": details,
	})
}

/// Usage as it rides folded onto an assistant message: keys
/// match the pi schema (`input` / `output` / `cacheRead` /
/// `cacheWrite` / `totalTokens`). Cache fields are omitted when
/// zero so non-caching providers still produce slim assistant
/// lines.
fn pi_usage_block(
	prompt_tokens: u32,
	completion_tokens: u32,
	total_tokens: u32,
	cache_read_input_tokens: u32,
	cache_creation_input_tokens: u32,
) -> serde_json::Value {
	let mut map = serde_json::Map::new();
	map.insert("input".into(), serde_json::json!(prompt_tokens));
	map.insert("output".into(), serde_json::json!(completion_tokens));
	map.insert("totalTokens".into(), serde_json::json!(total_tokens));
	if cache_read_input_tokens > 0 {
		map.insert("cacheRead".into(), serde_json::json!(cache_read_input_tokens));
	}
	if cache_creation_input_tokens > 0 {
		map.insert("cacheWrite".into(), serde_json::json!(cache_creation_input_tokens));
	}
	serde_json::Value::Object(map)
}

/// Usage as it rides on a stand-alone `custom` row (no prior
/// assistant to fold onto). Same numbers, identical key names so
/// `pi_wire_to_record` reads both shapes through one code path.
fn pi_usage_details(
	prompt_tokens: u32,
	completion_tokens: u32,
	total_tokens: u32,
	cache_read_input_tokens: u32,
	cache_creation_input_tokens: u32,
) -> serde_json::Value {
	pi_usage_block(
		prompt_tokens,
		completion_tokens,
		total_tokens,
		cache_read_input_tokens,
		cache_creation_input_tokens,
	)
}

/// Parse one pi-wire JSONL row back into `SessionRecord`s. A
/// single row maps to:
///
/// - `0` records: the pi header line, unknown row types, or pi
///   message roles we don't understand (e.g. `branchSummary`).
///   Returned as an empty `Vec` so the caller can `extend` past
///   the row without special-casing `None`.
/// - `1` record: the common case — `user`, `toolResult`,
///   `compaction`, and most `custom` rows.
/// - `2` records: an `assistant` row carrying a folded `usage`
///   block, which we re-split into the [`SessionRecord::Assistant`]
///   that wrote it plus the [`SessionRecord::Usage`] that rode
///   along. Restoring the split keeps every downstream consumer
///   (replay, context-usage ring) wired the same way it was in
///   schema 1, where Usage was always a stand-alone record.
pub(crate) fn pi_wire_to_records(value: &serde_json::Value) -> Vec<SessionRecord> {
	let Some(row_type) = value.get("type").and_then(|v| v.as_str()) else {
		return Vec::new();
	};
	if row_type == PI_COMPACTION_TYPE {
		let summary = value
			.get("summary")
			.and_then(|v| v.as_str())
			.unwrap_or_default()
			.to_string();
		let messages_compacted = value
			.get("details")
			.and_then(|d| d.get("messages_compacted"))
			.and_then(|v| v.as_u64())
			.unwrap_or(0) as u32;
		let messages_kept = value
			.get("details")
			.and_then(|d| d.get("messages_kept"))
			.and_then(|v| v.as_u64())
			.unwrap_or(0) as u32;
		return vec![SessionRecord::Compaction {
			summary,
			messages_compacted,
			messages_kept,
		}];
	}
	if row_type != PI_MESSAGE_TYPE {
		return Vec::new();
	}
	let Some(msg) = value.get("message") else {
		return Vec::new();
	};
	let role = msg.get("role").and_then(|v| v.as_str()).unwrap_or("");
	match role {
		"user" => parse_pi_user(msg).map(|r| vec![r]).unwrap_or_default(),
		"assistant" => parse_pi_assistant(msg),
		"toolResult" => parse_pi_tool_result(msg).map(|r| vec![r]).unwrap_or_default(),
		"custom" => parse_pi_custom(msg).map(|r| vec![r]).unwrap_or_default(),
		_ => Vec::new(),
	}
}

fn parse_pi_user(msg: &serde_json::Value) -> Option<SessionRecord> {
	let content = msg.get("content")?;
	let from_coordinator = msg.get("fromCoordinator").and_then(|v| v.as_bool()).unwrap_or(false);
	if let Some(text) = content.as_str() {
		return Some(SessionRecord::User {
			text: text.to_string(),
			images: Vec::new(),
			from_coordinator,
		});
	}
	let blocks = content.as_array()?;
	let mut texts: Vec<String> = Vec::new();
	let mut images: Vec<crate::inference::ImageAttachment> = Vec::new();
	for block in blocks {
		let block_type = block.get("type").and_then(|v| v.as_str()).unwrap_or("");
		match block_type {
			"text" => {
				if let Some(t) = block.get("text").and_then(|v| v.as_str()) {
					texts.push(t.to_string());
				}
			}
			"image" => {
				let data = block.get("data").and_then(|v| v.as_str()).unwrap_or("");
				let mime = block
					.get("mimeType")
					.and_then(|v| v.as_str())
					.unwrap_or("image/png")
					.to_string();
				// As stored: the history sent to the model fits its images
				// when it is rebuilt (`images::for_model`), so a load
				// doesn't transcode every screenshot of the transcript.
				images.push(crate::inference::ImageAttachment {
					data_url: format!("data:{mime};base64,{data}"),
					mime,
				});
			}
			_ => {}
		}
	}
	Some(SessionRecord::User {
		text: texts.join("\n"),
		images,
		from_coordinator,
	})
}

fn parse_pi_assistant(msg: &serde_json::Value) -> Vec<SessionRecord> {
	let Some(blocks) = msg.get("content").and_then(|v| v.as_array()) else {
		return Vec::new();
	};
	let mut texts: Vec<String> = Vec::new();
	let mut thinkings: Vec<String> = Vec::new();
	let mut thinking_blocks: Vec<crate::inference::ThinkingBlock> = Vec::new();
	let mut tool_calls: Vec<ToolCall> = Vec::new();
	for block in blocks {
		let block_type = block.get("type").and_then(|v| v.as_str()).unwrap_or("");
		match block_type {
			"text" => {
				if let Some(t) = block.get("text").and_then(|v| v.as_str()) {
					texts.push(t.to_string());
				}
			}
			"thinking" | "redacted_thinking" => {
				// A signed (or redacted) Anthropic block round-trips as
				// a replayable `ThinkingBlock`; a plain summary-only
				// block (no signature) just feeds the human-readable
				// `thinking` string.
				if let Some(t) = block.get("thinking").and_then(|v| v.as_str()) {
					thinkings.push(t.to_string());
				}
				if let Some(parsed) = parse_pi_thinking_block(block) {
					thinking_blocks.push(parsed);
				}
			}
			"responses_output" | "reasoning_details" => {
				if let Ok(parsed) = serde_json::from_value(block.clone()) {
					thinking_blocks.push(parsed);
				}
			}
			"toolCall" => {
				let id = block.get("id").and_then(|v| v.as_str()).unwrap_or_default().to_string();
				let name = block
					.get("name")
					.and_then(|v| v.as_str())
					.unwrap_or_default()
					.to_string();
				let args_value = block
					.get("arguments")
					.cloned()
					.unwrap_or(serde_json::Value::Object(Default::default()));
				let arguments = if let Some(raw) = args_value.get("_raw").and_then(|v| v.as_str()) {
					raw.to_string()
				} else {
					serde_json::to_string(&args_value).unwrap_or_else(|_| "{}".into())
				};
				tool_calls.push(ToolCall {
					id,
					kind: "function".into(),
					function: crate::inference::FunctionCall { name, arguments },
					extra_content: block.get("extraContent").cloned(),
				});
			}
			_ => {}
		}
	}
	let content = if texts.is_empty() { None } else { Some(texts.join("\n")) };
	let thinking = if thinkings.is_empty() {
		None
	} else {
		Some(thinkings.join("\n"))
	};
	// Empty-shell assistant rows — `{"role":"assistant","content":[]}`
	// with no thinking, no text, no tool calls — were written by
	// earlier versions whenever a provider bailed mid-stream or
	// streamed only a usage chunk. Re-inflating one into a
	// `ChatMessage::Assistant { content: None, tool_calls: [] }`
	// poisons the next prompt on Anthropic (`text content blocks
	// must contain non-whitespace text`) the moment the user
	// reopens the session and sends. Drop the record on load —
	// the surrounding `Usage` block (if any) still lands. The
	// runner now refuses to persist these in the first place, so
	// this only matters for sessions on disk from before the fix.
	let is_empty_shell = content.as_deref().map(|t| t.trim().is_empty()).unwrap_or(true)
		&& thinking.as_deref().map(|t| t.trim().is_empty()).unwrap_or(true)
		&& tool_calls.is_empty();
	let mut out: Vec<SessionRecord> = Vec::with_capacity(2);
	if !is_empty_shell {
		// Reconstruct the `provider/model` stamp from the pi-mono
		// `provider` + `model` fields, when both are present —
		// preserves the real route across reload so a later
		// re-persist (e.g. orphan recovery) doesn't downgrade
		// the record to the session header's seed.
		let provider = msg.get("provider").and_then(|v| v.as_str());
		let model_field = msg.get("model").and_then(|v| v.as_str());
		let model = match (provider, model_field) {
			(Some(p), Some(m)) => Some(format!("{p}/{m}")),
			(None, Some(m)) => Some(m.to_string()),
			_ => None,
		};
		let stop_reason = msg.get("stopReason").and_then(|v| v.as_str()).map(str::to_string);
		out.push(SessionRecord::Assistant {
			content,
			thinking,
			thinking_blocks,
			tool_calls,
			model,
			stop_reason,
		});
	}
	if let Some(usage) = msg.get("usage").and_then(parse_pi_usage_block) {
		out.push(usage);
	}
	out
}

fn parse_pi_tool_result(msg: &serde_json::Value) -> Option<SessionRecord> {
	let tool_call_id = msg.get("toolCallId").and_then(|v| v.as_str())?.to_string();
	let tool_name = msg
		.get("toolName")
		.and_then(|v| v.as_str())
		.unwrap_or_default()
		.to_string();
	let content = msg.get("content").and_then(|v| v.as_array());
	let mut text_parts: Vec<String> = Vec::new();
	let mut images: Vec<crate::inference::ImageAttachment> = Vec::new();
	if let Some(blocks) = content {
		for block in blocks {
			match block.get("type").and_then(|v| v.as_str()) {
				Some("text") => {
					if let Some(t) = block.get("text").and_then(|v| v.as_str()) {
						text_parts.push(t.to_string());
					}
				}
				Some("image") => {
					let data = block.get("data").and_then(|v| v.as_str()).unwrap_or("");
					let mime = block
						.get("mimeType")
						.and_then(|v| v.as_str())
						.unwrap_or("image/png")
						.to_string();
					// As stored, like a user message's images.
					images.push(crate::inference::ImageAttachment {
						data_url: format!("data:{mime};base64,{data}"),
						mime,
					});
				}
				_ => {}
			}
		}
	}
	Some(SessionRecord::Tool {
		tool_call_id,
		tool_name,
		content: text_parts.join("\n"),
		duration_ms: msg.get("durationMs").and_then(|v| v.as_u64()),
		images,
	})
}

fn parse_pi_custom(msg: &serde_json::Value) -> Option<SessionRecord> {
	let custom_type = msg.get("customType").and_then(|v| v.as_str())?;
	let details = msg.get("details").cloned().unwrap_or(serde_json::Value::Null);
	match custom_type {
		CUSTOM_TYPE_TITLE_UPDATE => {
			let title = details
				.get("title")
				.and_then(|v| v.as_str())
				.unwrap_or_default()
				.to_string();
			Some(SessionRecord::TitleUpdate { title })
		}
		CUSTOM_TYPE_TODOS_UPDATE => {
			let todos: Vec<crate::TodoItem> = serde_json::from_value(
				details
					.get("todos")
					.cloned()
					.unwrap_or(serde_json::Value::Array(Vec::new())),
			)
			.unwrap_or_default();
			Some(SessionRecord::TodosUpdate { todos })
		}
		CUSTOM_TYPE_SUBAGENT_SPAWNED => Some(SessionRecord::SubagentSpawned {
			tool_call_id: details
				.get("tool_call_id")
				.and_then(|v| v.as_str())
				.unwrap_or_default()
				.to_string(),
			subagent_id: details
				.get("subagent_id")
				.and_then(|v| v.as_str())
				.unwrap_or_default()
				.to_string(),
			target_folder: details
				.get("target_folder")
				.and_then(|v| v.as_str())
				.unwrap_or_default()
				.to_string(),
			mode: details
				.get("mode")
				.and_then(|v| v.as_str())
				.unwrap_or_default()
				.to_string(),
			worktree_root: details
				.get("worktree_root")
				.and_then(|v| v.as_str())
				.filter(|s| !s.is_empty())
				.map(|s| s.to_string()),
			worker: details.get("worker").and_then(|v| v.as_bool()).unwrap_or(false),
			detached: details.get("detached").and_then(|v| v.as_bool()).unwrap_or(false),
		}),
		CUSTOM_TYPE_WORKER_DETACHED => Some(SessionRecord::WorkerDetached {
			worker_id: details
				.get("worker_id")
				.and_then(|v| v.as_str())
				.unwrap_or_default()
				.to_string(),
		}),
		CUSTOM_TYPE_SUBAGENT_FINISHED => Some(SessionRecord::SubagentFinished {
			subagent_id: details
				.get("subagent_id")
				.and_then(|v| v.as_str())
				.unwrap_or_default()
				.to_string(),
			tokens_used_estimate: details
				.get("tokens_used_estimate")
				.and_then(|v| v.as_u64())
				.unwrap_or(0) as u32,
			was_error: details.get("was_error").and_then(|v| v.as_bool()).unwrap_or(false),
			result_preview: details
				.get("result_preview")
				.and_then(|v| v.as_str())
				.map(str::to_string),
		}),
		CUSTOM_TYPE_USAGE => parse_pi_usage_block(&details),
		CUSTOM_TYPE_ERROR => Some(SessionRecord::Error {
			message: details
				.get("message")
				.and_then(|v| v.as_str())
				.unwrap_or_default()
				.to_string(),
		}),
		CUSTOM_TYPE_TURN_DIFF => Some(SessionRecord::TurnDiff {
			files: details
				.get("files")
				.and_then(|v| v.as_array())
				.map(|arr| arr.iter().filter_map(|v| v.as_str()).map(str::to_string).collect())
				.unwrap_or_default(),
			diff: details
				.get("diff")
				.and_then(|v| v.as_str())
				.unwrap_or_default()
				.to_string(),
		}),
		CUSTOM_TYPE_SUMMARY => Some(SessionRecord::SummaryState {
			title: details
				.get("title")
				.and_then(|v| v.as_str())
				.unwrap_or_default()
				.to_string(),
			last_error: details.get("last_error").and_then(|v| v.as_bool()).unwrap_or(false),
			interrupted: details.get("interrupted").and_then(|v| v.as_bool()).unwrap_or(false),
			bytes_len: details.get("bytes_len").and_then(|v| v.as_u64()).unwrap_or(0),
			header: details
				.get("header")
				.and_then(|h| serde_json::from_value::<SessionHeader>(h.clone()).ok())
				.map(Box::new),
		}),
		_ => None,
	}
}

fn parse_pi_usage_block(value: &serde_json::Value) -> Option<SessionRecord> {
	let prompt_tokens = value.get("input").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
	let completion_tokens = value.get("output").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
	let total_tokens = value
		.get("totalTokens")
		.and_then(|v| v.as_u64())
		.unwrap_or_else(|| u64::from(prompt_tokens + completion_tokens)) as u32;
	let cache_read_input_tokens = value.get("cacheRead").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
	let cache_creation_input_tokens = value.get("cacheWrite").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
	Some(SessionRecord::Usage {
		prompt_tokens,
		completion_tokens,
		total_tokens,
		cache_read_input_tokens,
		cache_creation_input_tokens,
	})
}

/// One append-only record in the JSONL body. Tagged enum so each
/// line is self-describing — the loader doesn't need to track
/// state to decide what kind of record comes next.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SessionRecord {
	/// One user prompt landed. `images` is the data-URL form of
	/// any pictures pasted into the composer with the prompt;
	/// empty for the vast majority of turns and elided from the
	/// JSONL line in that case so a no-image transcript stays
	/// trivially diffable.
	User {
		text: String,
		#[serde(default, skip_serializing_if = "Vec::is_empty")]
		images: Vec<crate::inference::ImageAttachment>,
		/// `true` when a coordinator sent this into one of its
		/// workers (`spawn_worker` seed / `steer_worker`) rather
		/// than the human typing it. Mirrors
		/// [`crate::event::CoderEvent::UserMessage::from_coordinator`];
		/// elided when `false` so ordinary transcripts stay
		/// byte-identical.
		#[serde(default, skip_serializing_if = "std::ops::Not::not")]
		from_coordinator: bool,
	},
	/// One assistant turn completed. Carries the canonical full
	/// content + reasoning trace + any tool calls the model
	/// emitted. Both `content` and `thinking` are `None` when the
	/// turn was tool-only / reasoning-disabled.
	Assistant {
		#[serde(default, skip_serializing_if = "Option::is_none")]
		content: Option<String>,
		#[serde(default, skip_serializing_if = "Option::is_none")]
		thinking: Option<String>,
		/// Signed/redacted Anthropic reasoning blocks, preserved so a
		/// reopened session can replay them on the next tool round-trip
		/// (the Messages API rejects a tool turn whose preceding
		/// assistant message dropped its thinking block). Empty for
		/// every non-Anthropic provider. See
		/// [`crate::inference::ThinkingBlock`].
		#[serde(default, skip_serializing_if = "Vec::is_empty")]
		thinking_blocks: Vec<crate::inference::ThinkingBlock>,
		#[serde(default, skip_serializing_if = "Vec::is_empty")]
		tool_calls: Vec<ToolCall>,
		/// Provider/model slug that actually served this round-
		/// trip, in `provider/model` form (e.g. `anthropic/claude-
		/// sonnet-4.5`). Stamped on the pi-mono assistant row in
		/// place of the session header's seed model so the trace
		/// viewer shows the real route per turn — the header's
		/// `model` is only the **session creation** seed and stays
		/// frozen even when the user flips providers mid-session.
		///
		/// `None` only for sessions on disk from before this
		/// field shipped, in which case `pi_assistant_message`
		/// falls back to `header.model` (the old behaviour). The
		/// in-memory runner always populates it.
		#[serde(default, skip_serializing_if = "Option::is_none")]
		model: Option<String>,
		/// Provider-reported stop reason, normalised to pi's
		/// `stopReason` vocabulary (`stop` | `length` | `toolUse` |
		/// `error` | `aborted`) by
		/// [`crate::inference::normalize_stop_reason`]. Stamped on
		/// the pi assistant row so the trace viewer can label why
		/// the turn ended. `None` only for records on disk from
		/// before this field shipped; the runner always populates
		/// it.
		#[serde(default, skip_serializing_if = "Option::is_none")]
		stop_reason: Option<String>,
	},
	/// One tool result fed back to the model. `tool_call_id`
	/// matches the `id` on the parent [`SessionRecord::Assistant`]
	/// record's `tool_calls`. `tool_name` is the function name of
	/// that call, persisted so the pi `toolResult` row carries a
	/// `toolName` (the trace viewer labels results by it) without
	/// a second lookup against the assistant record. Empty only
	/// for synthetic interrupted-tool sentinels and records on
	/// disk from before this field shipped.
	Tool {
		tool_call_id: String,
		#[serde(default)]
		tool_name: String,
		content: String,
		/// Wall-clock execution time of the tool call in
		/// milliseconds, measured by the dispatcher. Replayed into
		/// the panel's tool-row duration on reopen — without it
		/// every historical row reads "0ms" (the frontend can only
		/// diff its own event arrival times, which are back-to-back
		/// during replay). `None` for records from before this
		/// field shipped and for synthetic interrupted-tool
		/// sentinels.
		#[serde(default, skip_serializing_if = "Option::is_none")]
		duration_ms: Option<u64>,
		/// Images the tool returned (screenshots, an image file
		/// the model read), persisted as pi `image` content blocks
		/// so a reopened session can re-send them to the provider.
		#[serde(default, skip_serializing_if = "Vec::is_empty")]
		images: Vec<crate::inference::ImageAttachment>,
	},
	/// The session title changed mid-stream. Replayed on reopen so
	/// the auto-renamed title sticks across launches without a
	/// rewrite-the-header-in-place dance.
	TitleUpdate { title: String },
	/// Provider-supplied token usage from the round-trip that
	/// just landed. Appended after every parent-loop call whose
	/// response carried a `usage` chunk; absent for round-trips
	/// where the provider didn't emit usage (we don't bother
	/// persisting bytes/4 estimates — they're recomputable from
	/// the message history). On reopen, the last `Usage` record
	/// drives the post-replay `TokenUsage` event so the panel's
	/// context-usage ring shows provider-exact figures from the
	/// moment the session re-mounts, instead of a bytes/4
	/// estimate that often lands 20–30 % off. Cache fields only
	/// emitted when non-zero (Anthropic via OpenRouter).
	///
	/// Sub-agents share the same JSONL machinery and persist their
	/// own Usage records into their per-parent subdir, but the
	/// "open session" path doesn't load sub-agent files (the
	/// reload is top-level only) so those records are inert until
	/// somebody adds a sub-agent restore path. Persisting them
	/// today still costs nothing and pays off the moment that path
	/// lands.
	Usage {
		prompt_tokens: u32,
		completion_tokens: u32,
		total_tokens: u32,
		#[serde(default, skip_serializing_if = "u32_is_zero")]
		cache_read_input_tokens: u32,
		#[serde(default, skip_serializing_if = "u32_is_zero")]
		cache_creation_input_tokens: u32,
	},
	/// One auto-compaction pass landed. The runtime folds the
	/// older message prefix into a synthetic system message
	/// holding `summary`; this record is the on-disk twin so
	/// replay reaches the same in-memory shape. Without it,
	/// reopening a long session re-inflates the full
	/// pre-compaction transcript and the next turn instantly
	/// trips the provider's context-length cap.
	///
	/// `messages_compacted` is how many messages the live pass
	/// folded (`messages[1..cutoff]`). `messages_kept` is how
	/// many trailing messages rode through unchanged (the recent
	/// user turns and their replies, `messages[cutoff..]`).
	/// Replay needs `messages_kept`: it rebuilds the full
	/// transcript linearly, then folds everything *except* the
	/// last `messages_kept` messages, which reproduces the live
	/// cutoff exactly. Without it replay would drain the whole
	/// prefix and silently drop the recent turns the live pass
	/// deliberately retained.
	Compaction {
		summary: String,
		messages_compacted: u32,
		messages_kept: u32,
	},
	/// Snapshot of the session's todo list after one `todo_write`
	/// call. Append-only: each call writes one record carrying the
	/// **full** post-merge list (the same list the model sees as
	/// the tool result, so on-disk and in-context never drift).
	///
	/// On replay the last `TodosUpdate` wins; intermediate ones
	/// are read but discarded. The list is small (a few items at
	/// most), and replay throws them away anyway, so the on-disk
	/// cost is negligible compared to the simplicity of "tool
	/// result == record body".
	///
	/// The record is **not** wired into the post-replay event
	/// stream as a synthetic event: the panel reconstructs its
	/// `coder.todos` bucket from the same `tool_result` payloads
	/// it sees during replay (the runner re-emits them as
	/// [`crate::CoderEvent::ToolResult`]), so we don't need a
	/// dedicated `TodosLoaded` event for the empty-list case
	/// either — an unset bucket renders the same "no list" pill.
	TodosUpdate { todos: Vec<crate::TodoItem> },
	/// One sub-agent was spawned by this session. Mirrors
	/// [`crate::CoderEvent::SubagentSpawned`] one-to-one so replay
	/// can re-emit the same event without re-deriving anything.
	///
	/// Without this record, reopening a session that had spawned
	/// sub-agents leaves the parent transcript with bare `task`
	/// tool rows and no inline summary card — the user can't get
	/// to the sub-agent's transcript at all because the panel
	/// keys the pop-out off `subagentSummaries`, which only ever
	/// got populated from the live event stream.
	SubagentSpawned {
		tool_call_id: String,
		subagent_id: String,
		target_folder: String,
		mode: String,
		/// Worktree folder path when the spawned entity runs in its
		/// own worktree. Absent for `task` sub-agents and in-place
		/// workers (`spawn_worker` with `worktree: false`).
		#[serde(default, skip_serializing_if = "Option::is_none")]
		worktree_root: Option<String>,
		/// `true` for a coordinator worker (`spawn_worker`). The
		/// restart-time fleet rebuild folds on this flag — not on
		/// `worktree_root.is_some()`, which in-place workers lack
		/// (ADR 0070, superseding ADR 0065's discriminator note).
		#[serde(default, skip_serializing_if = "std::ops::Not::not")]
		worker: bool,
		/// `true` for a detached `task` spawn ([ADR 0053]). Kept on
		/// the record so a reloaded parent re-badges the card
		/// "detached" without re-deriving it. Absent for synchronous
		/// spawns.
		#[serde(default, skip_serializing_if = "std::ops::Not::not")]
		detached: bool,
	},
	/// A coordinator worker left this orchestrator's fleet
	/// (ADR 0065): explicit user disconnect (ADR 0052), a
	/// `land_worker` / `close_worker`, or a spawn whose seed send failed and was
	/// rolled back. Appended to the **coordinator's** JSONL so a
	/// restart-time fleet rebuild (fold of `SubagentSpawned` with a
	/// `worktree_root` minus these) doesn't resurrect the link.
	WorkerDetached { worker_id: String },
	/// One sub-agent finished (success or error). Mirrors
	/// [`crate::CoderEvent::SubagentFinished`] plus a
	/// `result_preview` field so the collapsed card on the
	/// reloaded parent transcript can show the sub-agent's final
	/// answer without us also having to lazy-load the sub-agent's
	/// own JSONL just to read its last assistant message.
	SubagentFinished {
		subagent_id: String,
		tokens_used_estimate: u32,
		was_error: bool,
		/// First non-empty trimmed assistant message from the
		/// sub-agent's transcript. `Some(...)` for clean exits;
		/// `None` for errors / abort with no produced text. Two-
		/// line cap is enforced by the panel CSS — we persist the
		/// full preview string here so a future "show full
		/// preview" UI doesn't need a re-derivation pass.
		#[serde(default, skip_serializing_if = "Option::is_none")]
		result_preview: Option<String>,
	},
	/// A turn failed with a non-recoverable backend error — auth
	/// gone bad mid-stream, a decode error from the router, a 400
	/// from an unpaired / malformed tool call, etc. Persisted so
	/// the error survives a session reopen: without it, the on-
	/// disk transcript ends at the last successful record and the
	/// failure is invisible to anyone debugging from the JSONL
	/// later (the UI toast vanished the moment the panel closed or
	/// reloaded). The record carries the provider's error string
	/// verbatim; replay re-emits a [`crate::CoderEvent::Error`]
	/// so the reopened transcript shows the failure inline.
	///
	/// The record rides in a pi `custom` row (`display:false`,
	/// `moon_error`) alongside the other moon-specific records.
	/// It does **not** shape the in-memory `messages` slice on
	/// reload: an error is terminal for the turn it ended, not
	/// part of the chat history the next turn sends to the model.
	Error { message: String },
	/// Per-turn working-tree diff (ADR 0030). Emitted at turn end,
	/// carrying the files the agent's `write_file` / `edit_file`
	/// tools touched (the format queue's file set) and the unified
	/// diff of the working tree against the baseline SHA captured
	/// at turn start (`git stash create` + HEAD fallback). Stored in
	/// the JSONL so reload, the companion app, and an orchestrator's
	/// `observe_worker` can all read it without re-running git.
	///
	/// A metadata record, like `Error` / `Usage` / `TodosUpdate` —
	/// it does **not** shape the in-memory `messages` slice on
	/// reload. The diff is a review artifact, not chat history.
	/// Empty `diff` when nothing changed (read-only turn, or the
	/// agent's writes were identical to the baseline).
	TurnDiff { files: Vec<String>, diff: String },
	/// Snapshot of the sessions-list fold (`title` / `last_error` /
	/// `interrupted`), appended when a turn settles so
	/// [`list_sessions`] can answer from a tail read instead of
	/// re-parsing the whole transcript. `bytes_len` is the JSONL's
	/// byte length at the moment this record was written (i.e. the
	/// offset just past its own trailing newline): a later append
	/// grows the file past it, a truncation rewrites the file — both
	/// make a stale `bytes_len` mismatch the on-disk size, which the
	/// reader uses to fall back to the full fold. This is an
	/// append-only-log trailer: the newest `SummaryState` whose
	/// `bytes_len` matches the file size is authoritative.
	///
	/// Like the other metadata records it does **not** shape the
	/// in-memory `messages` slice on reload, and it never matches
	/// session search (it's a list-index optimisation, not content).
	SummaryState {
		title: String,
		last_error: bool,
		interrupted: bool,
		bytes_len: u64,
		/// The header as it was when the trailer was written, so the
		/// fast path doesn't read a stale one off line 1. `None` on
		/// trailers written before it was carried.
		header: Option<Box<SessionHeader>>,
	},
}

fn u32_is_zero(n: &u32) -> bool {
	*n == 0
}

/// JSON content used as the synthetic `Tool` result when replay
/// detects an interrupted tool call. Kept small + parseable so
/// the panel renders a clean error row and the model — if the
/// user resumes the session — sees an unambiguous "this tool
/// didn't run" signal it can react to instead of a hung promise.
///
/// Both `open_session` (top-level transcript) and
/// `replay_subagent_spawned` (sub-agent transcripts) rely on
/// this string; the panel detects "looks like an error" via the
/// `{"error": "…"}`-only-key shape (see `emit_replay_events`).
pub const INTERRUPTED_TOOL_RESULT_JSON: &str = r#"{"error":"Interrupted before tool completed."}"#;

/// Walk `records` and return the tool-call ids that an Assistant
/// record emitted but no later `Tool` record acknowledged.
///
/// In the wild, this happens when the user stops the coder mid-
/// tool (Ctrl+C, panel close, IDE quit) — the Assistant record
/// hits disk before the tool dispatcher returns, but the
/// matching `Tool` record never gets appended. Without recovery,
/// the panel re-renders the row as "running" forever and the
/// model rejects the next turn (most providers strict-validate
/// "every assistant tool_call has a matching tool message").
///
/// Returned in iteration order so callers can preserve "tool
/// results follow their assistant message" when threading the
/// orphans back into a rebuilt `messages` slice. Cheap: O(N) one
/// pass with a small `HashSet`.
pub fn orphan_tool_call_ids(records: &[SessionRecord]) -> Vec<String> {
	let mut completed: std::collections::HashSet<&str> = std::collections::HashSet::new();
	for record in records {
		if let SessionRecord::Tool { tool_call_id, .. } = record {
			completed.insert(tool_call_id.as_str());
		}
	}
	let mut orphans: Vec<String> = Vec::new();
	for record in records {
		if let SessionRecord::Assistant { tool_calls, .. } = record {
			for call in tool_calls {
				if !completed.contains(call.id.as_str()) {
					orphans.push(call.id.clone());
				}
			}
		}
	}
	orphans
}

/// Rewrite provider-recycled tool-call ids so every id is unique
/// across the whole record list. Some OpenAI-compat providers mint
/// ids that are only unique *within one assistant message*
/// (`bash:0`, `bash:1`, …, the counter resetting on every
/// message; seen live from Kimi-K3 via Baseten). The transcript
/// reducer, orphan recovery, and `find_recorded_tool_call` all
/// treat the id as session-wide identity, so a recycled id makes
/// every later call with it invisible in the panel (the reducer's
/// upsert matches the old, already-finished row and drops the
/// event) and ambiguous to id-keyed lookups.
///
/// Collisions get a `-dupN` suffix (alphanumeric-safe so
/// Anthropic's id charset stays satisfied). `Tool` and
/// `SubagentSpawned` records pair with the *latest* prior use of
/// their original id, matching the live pairing order.
pub fn dedupe_record_tool_call_ids(records: &mut [SessionRecord]) {
	let mut used: std::collections::HashSet<String> = std::collections::HashSet::new();
	// original id → the unique id its latest occurrence was
	// remapped to. Identity mapping entries are stored too so a
	// `Tool` record's lookup is one probe either way.
	let mut latest: std::collections::HashMap<String, String> = std::collections::HashMap::new();
	for record in records.iter_mut() {
		match record {
			SessionRecord::Assistant { tool_calls, .. } => {
				for call in tool_calls.iter_mut() {
					let unique = unique_tool_call_id(&call.id, &used);
					used.insert(unique.clone());
					latest.insert(std::mem::replace(&mut call.id, unique.clone()), unique);
				}
			}
			SessionRecord::Tool { tool_call_id, .. } | SessionRecord::SubagentSpawned { tool_call_id, .. } => {
				if let Some(mapped) = latest.get(tool_call_id) {
					if mapped != tool_call_id {
						mapped.clone_into(tool_call_id);
					}
				}
			}
			_ => {}
		}
	}
}

/// `id` itself when it's still free, otherwise the first
/// `{id}-dupN` (N ≥ 2) not yet in `used`. Shared by the load-time
/// record pass above and the runner's live-response pass.
pub(crate) fn unique_tool_call_id(id: &str, used: &std::collections::HashSet<String>) -> String {
	if !used.contains(id) {
		return id.to_owned();
	}
	let mut n = 2usize;
	loop {
		let candidate = format!("{id}-dup{n}");
		if !used.contains(&candidate) {
			return candidate;
		}
		n += 1;
	}
}

/// Of the orphaned tool-call ids from [`orphan_tool_call_ids`], return
/// those that are `ask_user` calls — the only kind safe to re-dispatch
/// across a process restart. Every other tool has side effects
/// (`bash`, file writes, sub-agent spawns) we must not blindly replay;
/// `ask_user` is pure parking, so re-running it just re-parks the
/// prompt and the card re-renders interactive for the user to answer.
///
/// Because `ask_user` blocks the turn until the user answers, at most
/// one is ever in flight at a time — the orphan tail. Returns the
/// cloned [`ToolCall`]s so [`crate::runner::Coder::open_session`] can
/// hand them to the turn loop's `resume_tool_calls` path. Empty unless
/// *every* orphan is an `ask_user` call: a mixed tail (one `ask_user`
/// plus one `bash`, say) falls back to the interrupted-result path —
/// we never partially resume.
pub fn orphaned_ask_user_calls(records: &[SessionRecord]) -> Vec<ToolCall> {
	let orphans = orphan_tool_call_ids(records);
	if orphans.is_empty() {
		return Vec::new();
	}
	let mut orphan_set: std::collections::HashSet<&str> = orphans.iter().map(String::as_str).collect();
	let mut resumed: Vec<ToolCall> = Vec::with_capacity(orphans.len());
	for record in records {
		if let SessionRecord::Assistant { tool_calls, .. } = record {
			for call in tool_calls {
				if orphan_set.remove(call.id.as_str()) {
					if call.function.name != "ask_user" {
						return Vec::new();
					}
					resumed.push(call.clone());
				}
			}
		}
	}
	resumed
}

/// Lightweight summary used by the panel's session list. Avoids
/// loading every record off disk when the user just wants to pick
/// a session.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionSummary {
	pub id: String,
	pub title: String,
	pub created_at_ms: i64,
	pub updated_at_ms: i64,
	/// Absolute path of the git worktree this session's tools run
	/// against (ADR 0028). `None` for an ordinary session, which
	/// drives its parent folder's main working tree. The frontend
	/// uses this to auto-switch the visible session when the user
	/// selects a worktree folder in the folder bar.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub worktree_root: Option<String>,
	/// Branch of the git worktree this session runs in, when it's a
	/// worktree-backed (isolated) session (ADR 0028). `None` for an
	/// ordinary session. Lets the sessions list badge the row.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub worktree_branch: Option<String>,
	/// Branch this session's work was committed onto (ADR 0028), for
	/// the session list's one-click "switch back to this branch"
	/// chip. `None` until the session's work is committed.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub committed_branch: Option<String>,
	/// The coordinator that spawned this session, for a worker
	/// (header's `orchestrator_session_id`). Lets the folder bar mark
	/// activity that a coordinator launched apart from the user's own.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub orchestrator_session_id: Option<String>,
	/// True when the newest *conversational* record is a persisted
	/// turn error (`moon_error`) — i.e. the session's last turn
	/// failed and nothing has been said since. Lets the sessions
	/// list badge failed sessions so the user knows which ones to
	/// retry (a coordinator fleet especially: workers that died on
	/// a rate limit look identical to finished ones otherwise).
	/// Cleared implicitly by any later user/assistant/tool record.
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub last_error: bool,
	/// True when the newest conversational record leaves the turn
	/// unfinished — a `User` with no answer, an `Assistant` whose
	/// tool calls never got results, or a `Tool` result with no
	/// follow-up response. That's the on-disk shape of a turn
	/// killed by a restart (or a user abort). Paired with the
	/// retry endpoint it powers "relaunch interrupted sessions":
	/// the list badges them and opening one offers a retry. The
	/// runner clears this for sessions whose turn is *currently
	/// running* — a live turn writes the same partial shapes.
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub interrupted: bool,
	/// True when the user archived this session to tuck finished work
	/// out of the main list without deleting it.
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub archived: bool,
}

/// Full load: header + every record in order. Used when the user
/// opens a session and we need to replay events into the panel
/// + reconstruct the chat history for the runner.
pub struct LoadedSession {
	pub header: SessionHeader,
	pub records: Vec<SessionRecord>,
	/// Per-record creation time in Unix-ms, aligned 1:1 with
	/// `records` (a single JSONL line that fans out to two records
	/// — an assistant row carrying a folded `usage` block — stamps
	/// both with the line's timestamp). Read off the persisted
	/// `timestamp` field; falls back to the header's creation time
	/// for pre-timestamp (schema < 3) lines. Used by the replay
	/// path to stamp the historical `created_at_ms` onto the
	/// reconstructed `UserMessage` / `AssistantMessageEnd` events so
	/// a reopened session shows real per-message times.
	pub record_timestamps: Vec<i64>,
}

/// Resolve the sessions directory for one workspace folder under
/// the global coder-sessions root. Doesn't create the directory —
/// that happens lazily when the first session writes its header.
///
/// `coder_sessions_root` is the per-machine
/// `<XDG_DATA_HOME>/moon-ide/coder-sessions/` directory, owned by
/// the Tauri layer; `folder_root` is the absolute workspace
/// folder path the session is bound to.
pub fn sessions_dir(coder_sessions_root: &Utf8Path, folder_root: &Utf8Path) -> Utf8PathBuf {
	coder_sessions_root.join(project_slug(folder_root))
}

/// Per-parent-session directory for sub-agent transcripts. Every
/// sub-agent spawned under `<sessions_dir>/<parent_session_id>.jsonl`
/// persists its own JSONL into
/// `<sessions_dir>/<parent_session_id>/<sub-id>.jsonl`.
///
/// Created lazily when the first sub-agent for that parent writes
/// its header (`persist_subagent` calls `create_dir_all`). The
/// subdir is empty for sessions that never spawned anything, and
/// absent for sessions where no spawn ever fired — so a flat
/// listing of `<sessions_dir>/` plus the `*.jsonl` extension
/// filter naturally excludes sub-agents from the session picker.
pub fn subagent_session_dir(sessions_dir: &Utf8Path, parent_session_id: &str) -> Utf8PathBuf {
	sessions_dir.join(parent_session_id)
}

/// Deterministic short slug for a workspace folder: the basename
/// suffixed with an 8-char FNV-1a hash of the canonical path.
/// Same folder → same slug across launches; different folders →
/// different slugs even when their basenames collide.
pub fn project_slug(folder_root: &Utf8Path) -> String {
	let raw = folder_root.as_str();
	let basename = folder_root.file_name().unwrap_or("project");
	let safe_basename = sanitise_basename(basename);
	let hash = fnv1a32_hex(raw);
	format!("{safe_basename}-{hash}")
}

/// Strip basename characters that would break a directory name on
/// the host filesystem (`/`, `\`, control chars). Everything else
/// passes through verbatim — sessions live on the user's own
/// machine and we don't need to be aggressive.
fn sanitise_basename(s: &str) -> String {
	let cleaned: String = s
		.chars()
		.map(|c| {
			if c.is_control() || c == '/' || c == '\\' {
				'_'
			} else {
				c
			}
		})
		.collect();
	if cleaned.is_empty() {
		"project".to_string()
	} else {
		cleaned
	}
}

/// FNV-1a 32-bit hex hash. Eight characters of disambiguation;
/// not cryptographic, but the only collision case we care about
/// is "two folders whose basename happens to match", and the
/// chance of a 32-bit collision there is well under one in a
/// hundred million.
fn fnv1a32_hex(s: &str) -> String {
	const FNV_OFFSET: u32 = 0x811c_9dc5;
	const FNV_PRIME: u32 = 0x0100_0193;
	let mut h: u32 = FNV_OFFSET;
	for b in s.bytes() {
		h ^= u32::from(b);
		h = h.wrapping_mul(FNV_PRIME);
	}
	format!("{h:08x}")
}

/// Generate a fresh session id. Prefixed with the local-date so
/// sorting by id roughly matches sorting by creation time, which
/// helps when staring at a `ls` of the sessions directory.
pub fn new_session_id() -> String {
	let ts = current_time_ms();
	let random: u32 = rand_suffix();
	format!("sess-{:013}-{:08x}", ts, random)
}

/// Generate a session id that embeds a human-readable `slug` — used for
/// coordinator-spawned workers, whose branch / worktree / title already
/// carry the worker's `name` (ADR 0042). The id becomes
/// `sess-<slug>-<ts>-<rand>`, so a dispatch packet, a `list_workers`
/// row, or a `ls` of the sessions directory reads
/// `sess-fix-login-redirect-…` instead of an opaque `sess-<digits>-…`.
///
/// `slug` is expected to already be git-ref-safe (the worker branch slug
/// is slugged to `[a-z0-9-]` at spawn); we re-sanitize defensively so a
/// stray caller can't smuggle a path separator into the transcript
/// filename. Uniqueness still comes from the timestamp + random suffix —
/// the slug is a label, not a key, so two same-named workers get
/// distinct ids. The id remains the stable tool / registry key; the
/// embedded name is purely for human and LLM readability.
pub fn new_named_session_id(slug: &str) -> String {
	let ts = current_time_ms();
	let random: u32 = rand_suffix();
	let clean: String = slug
		.chars()
		.map(|c| {
			if c.is_ascii_alphanumeric() || c == '-' {
				c.to_ascii_lowercase()
			} else {
				'-'
			}
		})
		.collect();
	let clean = clean.trim_matches('-');
	// Cap the label so the transcript filename stays reasonable; the id
	// is a filename component.
	let label: String = clean.chars().take(40).collect();
	let label = label.trim_end_matches('-');
	if label.is_empty() {
		return new_session_id();
	}
	format!("sess-{label}-{ts:013}-{random:08x}")
}

/// Truncate a freshly-sent prompt into a title. We keep the first
/// non-empty line, drop trailing whitespace, cap at ~60 chars on a
/// word boundary. Doesn't try hard — the auto-rename pass replaces
/// this within a few seconds.
///
/// The prompt may carry a trailing `<context>...</context>` block
/// produced by `Ctrl+L` attachments on the frontend (see
/// `renderPromptWithAttachments` in `coder.svelte.ts`). That block
/// is for the model only — it would surface as a literal
/// `<context>` title here when the user sent an attachment-only
/// message (empty prose + selections). Strip it before picking
/// the first line so the fallback title is either real prose or
/// empty (caller renders `(untitled)` for empty).
pub fn session_title_from_prompt(prompt: &str) -> String {
	const MAX_TITLE_CHARS: usize = 60;
	let cleaned = strip_trailing_context_block(prompt);
	let first_line = cleaned
		.lines()
		.find(|l| !l.trim().is_empty())
		.map(str::trim)
		.unwrap_or("");
	if first_line.is_empty() {
		return String::new();
	}
	if first_line.chars().count() <= MAX_TITLE_CHARS {
		return first_line.to_string();
	}
	let mut out = String::with_capacity(MAX_TITLE_CHARS);
	for ch in first_line.chars().take(MAX_TITLE_CHARS) {
		out.push(ch);
	}
	// Trim back to the previous space if we cut mid-word — looks
	// less ragged than `"… implem"`.
	if let Some(idx) = out.rfind(' ') {
		if idx > MAX_TITLE_CHARS / 2 {
			out.truncate(idx);
		}
	}
	out.push('…');
	out
}

/// Peel a trailing `<context>...</context>` block off `prompt`.
/// Permissive: any `<context>` followed (eventually) by
/// `</context>` at end-of-text counts. Returns the original
/// borrow when no such block exists, so callers don't pay an
/// allocation for the common no-attachment case.
fn strip_trailing_context_block(prompt: &str) -> &str {
	let trimmed = prompt.trim_end();
	if !trimmed.ends_with("</context>") {
		return prompt;
	}
	let Some(open_idx) = trimmed.rfind("<context>") else {
		return prompt;
	};
	&prompt[..open_idx]
}

/// List every **top-level** session in `dir`. Returns summaries
/// sorted by `updated_at_ms` descending — the most-recently-touched
/// session is the most-likely-wanted one when the panel mounts.
/// Missing directory yields an empty list, not an error: a fresh
/// workspace just has no sessions yet.
///
/// Sub-agent transcripts live in per-parent subdirectories
/// (`<dir>/<parent-session-id>/<sub-id>.jsonl`), so a flat read of
/// `dir` filtered to `*.jsonl` files naturally excludes them. The
/// subdirectories themselves don't have the `.jsonl` extension and
/// fall through the filter without a special prefix check. To
/// reach a sub-agent's transcript, use the pop-out card on the
/// parent's session or [`Runner::session_jsonl_path`] (which
/// scans the parent subdirs for a matching `sub-*` id).
pub async fn list_sessions(dir: &Utf8Path) -> Result<Vec<SessionSummary>, CoderError> {
	if !tokio::fs::try_exists(dir.as_std_path()).await.unwrap_or(false) {
		return Ok(Vec::new());
	}
	let mut read_dir = tokio::fs::read_dir(dir.as_std_path()).await.map_err(CoderError::from)?;
	let mut paths: Vec<Utf8PathBuf> = Vec::new();
	while let Some(entry) = read_dir.next_entry().await.map_err(CoderError::from)? {
		let path = entry.path();
		if path.extension().and_then(|s| s.to_str()) != Some(SESSION_EXT) {
			continue;
		}
		if let Ok(p) = Utf8PathBuf::from_path_buf(path) {
			paths.push(p);
		}
	}
	// Read summaries concurrently (bounded): each `load_summary` is
	// mostly filesystem I/O (header + tail window for settled
	// sessions, full fold for the rest), so serialising them leaves
	// the round-trip latency on the table for every session in the
	// folder — which is the whole cost of the sessions list over the
	// remote bridge.
	use futures_util::stream::StreamExt;
	const MAX_PARALLEL: usize = 8;
	let mut summaries: Vec<SessionSummary> = futures_util::stream::iter(paths.into_iter().map(|p| async move {
		let res = load_summary(&p).await;
		(p, res)
	}))
	.buffer_unordered(MAX_PARALLEL)
	.filter_map(|(p, res)| async move {
		match res {
			Ok(summary) => Some(summary),
			Err(err) => {
				tracing::warn!(error = %err, path = %p, "skipping unreadable session file");
				None
			}
		}
	})
	.collect()
	.await;
	summaries.sort_by_key(|s| std::cmp::Reverse(s.updated_at_ms));
	Ok(summaries)
}

/// Search every top-level session in `dir` for a case-insensitive
/// substring and return the matching session ids (no particular
/// order — the panel filters its already-sorted list by id, so
/// ordering here would be redundant work). Powers the session
/// list's search box.
///
/// Matches against the *parsed* records — user prompts, assistant
/// text and titles (see [`record_matches`]) — never the raw JSONL bytes.
/// A raw scan would false-positive on base64 image payloads and
/// signed thinking blocks, whose alphabets contain most short
/// query strings. Each file is scanned line-by-line and abandoned
/// at the first match, so the common "query narrows to a few
/// sessions" case doesn't pay for full transcripts. Unreadable
/// files are skipped with a warning, same policy as
/// [`list_sessions`]. Empty / whitespace-only queries yield an
/// empty result — the caller shouldn't be filtering at all then.
pub async fn search_sessions(dir: &Utf8Path, query: &str) -> Result<Vec<String>, CoderError> {
	let needle = query.trim().to_lowercase();
	if needle.is_empty() {
		return Ok(Vec::new());
	}
	if !tokio::fs::try_exists(dir.as_std_path()).await.unwrap_or(false) {
		return Ok(Vec::new());
	}
	let mut read_dir = tokio::fs::read_dir(dir.as_std_path()).await.map_err(CoderError::from)?;
	let mut ids: Vec<String> = Vec::new();
	while let Some(entry) = read_dir.next_entry().await.map_err(CoderError::from)? {
		let path = entry.path();
		if path.extension().and_then(|s| s.to_str()) != Some(SESSION_EXT) {
			continue;
		}
		let utf8 = match Utf8PathBuf::from_path_buf(path) {
			Ok(p) => p,
			Err(_) => continue,
		};
		let Some(id) = utf8.file_stem() else {
			continue;
		};
		match session_matches(&utf8, &needle).await {
			Ok(true) => ids.push(id.to_string()),
			Ok(false) => {}
			Err(err) => {
				tracing::warn!(error = %err, path = %utf8, "skipping unreadable session file in search");
			}
		}
	}
	Ok(ids)
}

/// Does one session file's title or transcript contain `needle`
/// (already lowercased)? Streams the file and returns at the first
/// hit. Broken lines are tolerated the same way [`load_summary`]
/// tolerates them — a crash mid-write shouldn't hide the session
/// from search.
async fn session_matches(path: &Utf8Path, needle: &str) -> Result<bool, CoderError> {
	let file = tokio::fs::File::open(path.as_std_path())
		.await
		.map_err(CoderError::from)?;
	let mut reader = BufReader::new(file);
	let mut header_line = String::new();
	reader.read_line(&mut header_line).await.map_err(CoderError::from)?;
	if let Ok(header) = serde_json::from_str::<SessionHeader>(header_line.trim_end()) {
		if header.title.to_lowercase().contains(needle) {
			return Ok(true);
		}
	}
	let mut line = String::new();
	loop {
		line.clear();
		let read = reader.read_line(&mut line).await.map_err(CoderError::from)?;
		if read == 0 {
			return Ok(false);
		}
		let trimmed = line.trim();
		if trimmed.is_empty() {
			continue;
		}
		let Ok(value) = serde_json::from_str::<serde_json::Value>(trimmed) else {
			continue;
		};
		if pi_wire_to_records(&value).iter().any(|r| record_matches(r, needle)) {
			return Ok(true);
		}
	}
}

/// The record-level match predicate behind [`search_sessions`]: the
/// conversation itself — user prompts, assistant prose — plus title
/// renames (the list shows titles). Reasoning, tool calls and tool
/// results are left out: they mention nearly every path and
/// identifier, so any code-ish query matched most sessions.
fn record_matches(record: &SessionRecord, needle: &str) -> bool {
	let contains = |s: &str| s.to_lowercase().contains(needle);
	match record {
		SessionRecord::User { text, .. } => contains(text),
		SessionRecord::Assistant { content, .. } => content.as_deref().is_some_and(contains),
		SessionRecord::TitleUpdate { title } => contains(title),
		_ => false,
	}
}

/// Read the JSONL header line of a session file and project it onto
/// a [`SessionSummary`]. Also scans the rest of the file for
/// [`SessionRecord::TitleUpdate`] entries and folds the last one
/// into the returned title — without that pass, the auto-rename
/// (which only appends a `TitleUpdate` record rather than rewriting
/// the header in place) would never surface in the sessions list,
/// leaving the user staring at the truncated-prompt fallback even
/// after the rename pass finished and persisted a real title.
///
/// `updated_at_ms` comes from the file's **mtime**, not the header.
/// The transcript is append-only and the header is written once at
/// creation, so the header's own `updated_at_ms` is frozen at
/// first-persistence time — a session that received follow-up
/// messages would sort back to its creation slot on reopen if we
/// trusted it. mtime is "last write to the file", which is exactly
/// the activity signal we want, and it's free: every `append_record`
/// touches it. We keep the header field for the in-process live
/// bump + re-sort (`Coder::send` / the frontend), but on a
/// cold read from disk mtime is authoritative. Fall back to the
/// header value if the mtime can't be converted (pre-1970 / clock
/// skew shouldn't happen, but we don't want to crash a list-load).
///
/// Full-file scan is acceptable here: session files are append-only
/// and small (typically a few hundred lines), and the list view
/// runs once per relaunch / once per `SessionListChanged` event.
/// We tolerate broken trailing lines (incomplete final record from
/// a crash mid-write) rather than refuse the whole summary.
/// The header a `moon_header` row carries, if `value` is one.
fn header_update(value: &serde_json::Value) -> Option<SessionHeader> {
	let msg = value.get("message")?;
	if msg.get("customType").and_then(|v| v.as_str()) != Some(CUSTOM_TYPE_HEADER) {
		return None;
	}
	serde_json::from_value(msg.get("details")?.clone()).ok()
}

pub async fn load_summary(path: &Utf8Path) -> Result<SessionSummary, CoderError> {
	let file = tokio::fs::File::open(path.as_std_path())
		.await
		.map_err(CoderError::from)?;
	let meta = file.metadata().await.ok();
	let mtime_ms = meta.as_ref().and_then(file_mtime_ms);
	let file_len = meta.map(|m| m.len());
	let mut reader = BufReader::new(file);
	let mut header_line = String::new();
	reader.read_line(&mut header_line).await.map_err(CoderError::from)?;
	let mut header: SessionHeader = serde_json::from_str(header_line.trim_end()).map_err(|err| {
		CoderError::decode(
			path.as_str(),
			format!("could not parse session header: {err}; raw_len={}", header_line.len()),
		)
	})?;

	// Fast path: a settled turn appends a `SummaryState` trailer
	// whose `bytes_len` anchors the file size it was computed at.
	// When the newest trailer's anchor still matches the on-disk
	// size, its fold is authoritative and the transcript body never
	// gets parsed. Any append (a new turn's first record) or
	// truncation (revert / resume rewrites) breaks the anchor, and
	// old sessions predate trailers entirely — all fall through to
	// the full fold below.
	if let Some(len) = file_len {
		if let Some(summary) = read_summary_state_trailer(path, len, &header).await {
			if let Some(current) = summary.3 {
				header = *current;
			}
			return Ok(SessionSummary {
				id: header.id,
				title: summary.0,
				created_at_ms: header.created_at_ms,
				updated_at_ms: mtime_ms.unwrap_or(header.updated_at_ms),
				worktree_root: header.worktree_root,
				worktree_branch: header.worktree_branch,
				committed_branch: header.committed_branch,
				orchestrator_session_id: header.orchestrator_session_id,
				last_error: summary.1,
				interrupted: summary.2,
				archived: header.archived,
			});
		}
	}

	let (last_error, interrupted) = fold_summary_state(&mut reader, &mut header).await?;
	Ok(SessionSummary {
		id: header.id,
		title: header.title,
		created_at_ms: header.created_at_ms,
		updated_at_ms: mtime_ms.unwrap_or(header.updated_at_ms),
		worktree_root: header.worktree_root,
		worktree_branch: header.worktree_branch,
		committed_branch: header.committed_branch,
		orchestrator_session_id: header.orchestrator_session_id,
		last_error,
		interrupted,
		archived: header.archived,
	})
}

/// Fold the transcript body for the sessions-list summary state —
/// the pre-trailer scan, still the fallback for files without a
/// valid `SummaryState` anchor. Reads the remaining lines of
/// `reader` (positioned just past the header) and updates `header`
/// in place on header and title updates. Returns
/// `(last_error, interrupted)`.
async fn fold_summary_state(
	reader: &mut BufReader<tokio::fs::File>,
	header: &mut SessionHeader,
) -> Result<(bool, bool), CoderError> {
	let mut line = String::new();
	let mut last_error = false;
	let mut interrupted = false;
	loop {
		line.clear();
		let read = reader.read_line(&mut line).await.map_err(CoderError::from)?;
		if read == 0 {
			break;
		}
		let trimmed = line.trim();
		if trimmed.is_empty() {
			continue;
		}
		let Ok(value) = serde_json::from_str::<serde_json::Value>(trimmed) else {
			continue;
		};
		// Classify from the raw Value rather than `pi_wire_to_records`:
		// the typed conversion builds `ImageAttachment`s (base64 copies)
		// for every tool-result image in the transcript, which dominates
		// the fold on image-heavy sessions. The summary only needs the
		// record kind, a title, and whether an assistant has tool_calls —
		// none of which touch the payload.
		let msg = value.get("message").unwrap_or(&value);
		let role = msg.get("role").and_then(|v| v.as_str()).unwrap_or("");
		match role {
			"user" => {
				last_error = false;
				interrupted = true;
			}
			"assistant" => {
				last_error = false;
				// Tool calls pending → the turn expected to continue; a
				// plain answer settles it. The pi-mono assistant message
				// carries tool calls as `content` blocks of type
				// `toolCall`.
				let has_tool_calls = msg
					.get("content")
					.and_then(|c| c.as_array())
					.map(|blocks| {
						blocks
							.iter()
							.any(|b| b.get("type").and_then(|v| v.as_str()) == Some("toolCall"))
					})
					.unwrap_or(false);
				interrupted = has_tool_calls;
			}
			"toolResult" => {
				last_error = false;
				interrupted = true;
			}
			"custom" => match msg.get("customType").and_then(|v| v.as_str()) {
				Some(CUSTOM_TYPE_HEADER) => {
					if let Some(current) = header_update(&value) {
						*header = current;
					}
				}
				Some(CUSTOM_TYPE_TITLE_UPDATE) => {
					if let Some(title) = msg.get("details").and_then(|d| d.get("title")).and_then(|v| v.as_str()) {
						header.title = title.to_string();
					}
				}
				Some(CUSTOM_TYPE_ERROR) => {
					last_error = true;
					// A persisted error is a *settled* end state —
					// surfaced via `last_error`, not both flags.
					interrupted = false;
				}
				_ => {}
			},
			_ => {
				// A compaction row (`type` at the envelope top level).
				if value.get("type").and_then(|v| v.as_str()) == Some(PI_COMPACTION_TYPE) {
					last_error = false;
				}
			}
		}
	}
	Ok((last_error, interrupted))
}

/// Read the newest `SummaryState` trailer whose `bytes_len` anchor
/// still matches the file's on-disk size. Scans a small tail window
/// (the trailer is written at settlement, so it sits at the very
/// end; the window only has to cover the trailer plus whatever a
/// crash left half-appended after it). Returns
/// `(title, last_error, interrupted, header)` on a valid anchor, `None` to
/// fall back to the full fold.
async fn read_summary_state_trailer(
	path: &Utf8Path,
	file_len: u64,
	header: &SessionHeader,
) -> Option<(String, bool, bool, Option<Box<SessionHeader>>)> {
	// 8 KiB is generous for one summary line (a title is a handful
	// of words); a crash-torn tail beyond that just falls back.
	const TAIL_WINDOW: u64 = 8 * 1024;
	let start = file_len.saturating_sub(TAIL_WINDOW);
	use tokio::io::{AsyncReadExt, AsyncSeekExt};
	let mut file = tokio::fs::File::open(path.as_std_path()).await.ok()?;
	file.seek(std::io::SeekFrom::Start(start)).await.ok()?;
	let mut buf = String::new();
	file.read_to_string(&mut buf).await.ok()?;
	// The window may open mid-line; drop the first partial line.
	let body = if start > 0 {
		match buf.find('\n') {
			Some(i) => &buf[i + 1..],
			None => return None,
		}
	} else {
		&buf[..]
	};
	// Newest trailer wins: scan the window's lines back to front.
	for line in body.lines().rev() {
		let trimmed = line.trim();
		if trimmed.is_empty() {
			continue;
		}
		let Ok(value) = serde_json::from_str::<serde_json::Value>(trimmed) else {
			continue;
		};
		for record in pi_wire_to_records(&value) {
			if let SessionRecord::SummaryState {
				title,
				last_error,
				interrupted,
				bytes_len,
				header: current,
			} = record
			{
				if bytes_len == file_len {
					let title = if title.is_empty() { header.title.clone() } else { title };
					return Some((title, last_error, interrupted, current));
				}
				// A trailer whose anchor no longer matches is stale
				// (appends landed after it); newer lines may still
				// hold a valid one, so keep scanning.
			}
		}
	}
	None
}

/// File mtime as unix milliseconds. The on-disk authority for a
/// session's "last activity" — the header's own `updated_at_ms` is
/// frozen at creation (transcript is append-only, header written
/// once), so reopen ordering and the restored header both key off
/// this instead. `None` only on a missing file or a pre-epoch /
/// clock-skew mtime we can't represent, in which case callers fall
/// back to the frozen header value.
fn file_mtime_ms(meta: &std::fs::Metadata) -> Option<i64> {
	meta
		.modified()
		.ok()
		.and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
		.and_then(|d| i64::try_from(d.as_millis()).ok())
}

/// Full read: every JSONL line into [`SessionRecord`]s.
pub async fn load(dir: &Utf8Path, id: &str) -> Result<LoadedSession, CoderError> {
	let path = session_path(dir, id);
	let file = tokio::fs::File::open(path.as_std_path())
		.await
		.map_err(CoderError::from)?;
	let mtime_ms = file.metadata().await.ok().as_ref().and_then(file_mtime_ms);
	let mut reader = BufReader::new(file);
	let mut header_line = String::new();
	reader.read_line(&mut header_line).await.map_err(CoderError::from)?;
	let mut header: SessionHeader = serde_json::from_str(header_line.trim_end())
		.map_err(|err| CoderError::decode(path.as_str(), format!("could not parse session header: {err}")))?;
	let mut records: Vec<SessionRecord> = Vec::new();
	let mut record_timestamps: Vec<i64> = Vec::new();
	let mut line = String::new();
	loop {
		line.clear();
		let n = reader.read_line(&mut line).await.map_err(CoderError::from)?;
		if n == 0 {
			break;
		}
		let trimmed = line.trim_end();
		if trimmed.is_empty() {
			continue;
		}
		match serde_json::from_str::<serde_json::Value>(trimmed) {
			Ok(value) => {
				if let Some(current) = header_update(&value) {
					header = current;
					continue;
				}
				let line_ts = wire_line_timestamp_ms(&value).unwrap_or(header.created_at_ms);
				for rec in pi_wire_to_records(&value) {
					if let SessionRecord::TitleUpdate { title } = &rec {
						header.title = title.clone();
					}
					records.push(rec);
					record_timestamps.push(line_ts);
				}
			}
			Err(err) => {
				tracing::warn!(error = %err, path = %path, "skipping unreadable session record");
			}
		}
	}
	// Transcripts written while a provider was recycling
	// tool-call ids (per-message `bash:0` counters) carry
	// session-wide collisions; uniquify at the parse choke point
	// so every consumer — replay, orphan recovery, resume,
	// truncation rewrites — sees unambiguous ids.
	dedupe_record_tool_call_ids(&mut records);
	// Override the frozen header timestamp with the file's mtime so
	// the restored in-memory session + the `session_loaded` event
	// agree with the sessions-list ordering (also mtime-derived).
	if let Some(mtime_ms) = mtime_ms {
		header.updated_at_ms = mtime_ms;
	}
	Ok(LoadedSession {
		header,
		records,
		record_timestamps,
	})
}

/// Pull the creation timestamp (Unix-ms) off one pi-wire JSONL
/// row, reading the per-message `timestamp` (the number we write on
/// every message). Returns `None` for rows without one — compaction
/// rows (no `message`, and they don't surface a per-row time in the
/// UI) and pre-timestamp (schema < 3) lines — so the caller falls
/// back to the header's creation time.
fn wire_line_timestamp_ms(value: &serde_json::Value) -> Option<i64> {
	value
		.get("message")
		.and_then(|m| m.get("timestamp"))
		.and_then(|v| v.as_i64())
}

/// Append one record to a session's JSONL file. Creates the file
/// (and the parent directory) on the first call so callers don't
/// need to special-case "first write".
///
/// `Usage` records get special-cased: if the previous appended
/// line on disk is an `assistant` pi-message, we rewrite that
/// line in place to fold the usage block onto it (matching
/// pi-mono's on-disk shape). If no prior assistant exists (rare
/// — only seen when a sub-agent emits Usage before its first
/// Assistant), we fall back to a stand-alone `moon_usage` custom
/// row so the data still round-trips on reload.
/// Milliseconds since the Unix epoch, clamped at 0 if the clock
/// is somehow before 1970. Used to stamp every appended record.
fn now_ms() -> i64 {
	SystemTime::now()
		.duration_since(UNIX_EPOCH)
		.map(|d| d.as_millis() as i64)
		.unwrap_or(0)
}

/// Per-file append serialization. Concurrent appends to the same
/// session JSONL are real: a parallel sub-agent batch persists one
/// `SubagentSpawned` record per sub-agent into the *parent's* file
/// from separate tasks, racing each other (and the parent turn's
/// own appends). Unserialized, the record body and its trailing
/// newline interleave across writers and produce `}{`-joined lines
/// plus stray blank lines that the reader then skips with a warn —
/// observed live. The map grows one entry per session file touched
/// per process lifetime, which is bounded and small.
fn append_lock_for(path: &Utf8Path) -> std::sync::Arc<tokio::sync::Mutex<()>> {
	use std::collections::HashMap;
	use std::sync::{Arc, Mutex, OnceLock};
	static LOCKS: OnceLock<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>> = OnceLock::new();
	let map = LOCKS.get_or_init(Mutex::default);
	let mut guard = map.lock().expect("session append lock map poisoned");
	guard.entry(path.to_string()).or_default().clone()
}

pub async fn append_record(dir: &Utf8Path, header: &SessionHeader, record: &SessionRecord) -> Result<(), CoderError> {
	let path = session_path(dir, &header.id);
	let lock = append_lock_for(&path);
	let _append_guard = lock.lock().await;
	if let Some(parent) = path.parent() {
		tokio::fs::create_dir_all(parent.as_std_path())
			.await
			.map_err(CoderError::from)?;
	}
	let exists = tokio::fs::try_exists(path.as_std_path()).await.unwrap_or(false);

	if exists
		&& matches!(record, SessionRecord::Usage { .. })
		&& try_fold_usage_into_last_assistant(&path, record).await?
	{
		return Ok(());
	}

	let mut file = OpenOptions::new()
		.create(true)
		.append(true)
		.open(path.as_std_path())
		.await
		.map_err(CoderError::from)?;
	// One buffer, one write: even with the per-file lock, keeping
	// the record and its newline in a single `write_all` means a
	// crash or racing writer can never tear a line in half.
	let mut buf = String::new();
	if !exists {
		buf.push_str(&serde_json::to_string(header).map_err(CoderError::from)?);
		buf.push('\n');
	}
	let wire = record_to_pi_wire(record, header, now_ms());
	buf.push_str(&serde_json::to_string(&wire).map_err(CoderError::from)?);
	buf.push('\n');
	file.write_all(buf.as_bytes()).await.map_err(CoderError::from)?;
	file.flush().await.map_err(CoderError::from)?;
	Ok(())
}

/// Append a [`SessionRecord::SummaryState`] trailer, folding the
/// session's current title + settled flags into the log so the next
/// [`list_sessions`] can read it from the tail instead of re-parsing
/// the transcript. Called at turn settlement (complete / abort /
/// error) once the session's on-disk shape is final for the pause.
///
/// `bytes_len` must encode the file's length *including this record
/// itself* — a self-reference. The record is the only line being
/// appended, so the length is `size_before + len(serialised line)`;
/// the serialised line's own length depends on the digit count of
/// `bytes_len`, which we converge with a small fixpoint loop (digit
/// counts are stable for any realistic file size — a session JSONL
/// crosses a power of 10 at most a handful of times, and each pass
/// absorbs one digit).
///
/// Best-effort: a write failure leaves the next list-load to the
/// full-fold fallback, never a hard error.
pub async fn append_summary_state(dir: &Utf8Path, header: &SessionHeader) -> Result<(), CoderError> {
	// The fold's two flags live in the transcript records (not the
	// in-memory session), so recompute them from disk with the same
	// fold `load_summary` falls back to: it reads the rows' kinds and
	// never parses their payloads.
	let path = session_path(dir, &header.id);
	let mut folded = header.clone();
	let (last_error, interrupted) = match tokio::fs::File::open(path.as_std_path()).await {
		Ok(file) => {
			let mut reader = BufReader::new(file);
			let mut first = String::new();
			reader.read_line(&mut first).await.map_err(CoderError::from)?;
			fold_summary_state(&mut reader, &mut folded).await?
		}
		// Nothing persisted yet: a trailer must not create the file.
		Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
		Err(err) => return Err(err.into()),
	};
	let title = folded.title.clone();
	// What this process holds is newer than anything on disk.
	let current = Box::new(SessionHeader {
		title: title.clone(),
		..header.clone()
	});

	let lock = append_lock_for(&path);
	let _append_guard = lock.lock().await;
	if let Some(parent) = path.parent() {
		tokio::fs::create_dir_all(parent.as_std_path())
			.await
			.map_err(CoderError::from)?;
	}
	let exists = tokio::fs::try_exists(path.as_std_path()).await.unwrap_or(false);
	let mut file = OpenOptions::new()
		.create(true)
		.append(true)
		.open(path.as_std_path())
		.await
		.map_err(CoderError::from)?;
	let size_before = if exists {
		file.metadata().await.map(|m| m.len()).unwrap_or(0)
	} else {
		0
	};

	// Header rides in the same buffer when the file is fresh — the
	// anchor must count those bytes too.
	let header_bytes = if exists {
		0
	} else {
		serde_json::to_string(header).map_err(CoderError::from)?.len() + 1
	};
	let prefix_len = size_before + header_bytes as u64;

	// Fixpoint: `bytes_len = prefix_len + len(line(bytes_len))`.
	let mut bytes_len = prefix_len;
	let mut line = String::new();
	for _ in 0..8 {
		let record = SessionRecord::SummaryState {
			title: title.clone(),
			last_error,
			interrupted,
			bytes_len,
			header: Some(current.clone()),
		};
		let wire = record_to_pi_wire(&record, header, now_ms());
		line = serde_json::to_string(&wire).map_err(CoderError::from)?;
		line.push('\n');
		let next = prefix_len + line.len() as u64;
		if next == bytes_len {
			break;
		}
		bytes_len = next;
	}

	let mut buf = String::new();
	if !exists {
		buf.push_str(&serde_json::to_string(header).map_err(CoderError::from)?);
		buf.push('\n');
	}
	buf.push_str(&line);
	file.write_all(buf.as_bytes()).await.map_err(CoderError::from)?;
	file.flush().await.map_err(CoderError::from)?;
	Ok(())
}

/// Record a changed header (a bash-target override flipped, a
/// worktree attached or cleared) so a reload restores it. Appended
/// as a `moon_header` row, never written over line 1: the file is
/// only ever appended to, whatever its size. A session not yet on
/// disk carries its header in memory and writes it with its first
/// record, so there is nothing to do for one.
pub async fn append_header(dir: &Utf8Path, header: &SessionHeader) -> Result<(), CoderError> {
	let path = session_path(dir, &header.id);
	let lock = append_lock_for(&path);
	let _append_guard = lock.lock().await;
	if !tokio::fs::try_exists(path.as_std_path()).await.unwrap_or(false) {
		return Ok(());
	}
	let details = serde_json::to_value(header).map_err(CoderError::from)?;
	let wire = pi_message_envelope(pi_custom_message(CUSTOM_TYPE_HEADER, details), now_ms());
	let mut line = serde_json::to_string(&wire).map_err(CoderError::from)?;
	line.push('\n');
	let mut file = OpenOptions::new()
		.append(true)
		.open(path.as_std_path())
		.await
		.map_err(CoderError::from)?;
	file.write_all(line.as_bytes()).await.map_err(CoderError::from)?;
	file.flush().await.map_err(CoderError::from)?;
	Ok(())
}

/// Try to fold a `Usage` record into the last appended assistant
/// line on disk. Returns `Ok(true)` when the fold landed and the
/// caller should skip writing a stand-alone row; `Ok(false)`
/// when the last line wasn't an assistant message (no fold
/// possible — caller falls back to the regular append path).
///
/// Reads the file fully (session JSONLs are small, a few KB to
/// a few hundred KB), finds the last line, parses it, mutates
/// the embedded assistant message to add `usage`, then truncates
/// the file back to the line start and rewrites just that line.
/// The truncate-and-rewrite avoids the in-place line-length
/// problem that would otherwise require shifting bytes around.
async fn try_fold_usage_into_last_assistant(path: &Utf8Path, usage: &SessionRecord) -> Result<bool, CoderError> {
	let SessionRecord::Usage {
		prompt_tokens,
		completion_tokens,
		total_tokens,
		cache_read_input_tokens,
		cache_creation_input_tokens,
	} = usage
	else {
		return Ok(false);
	};

	let content = tokio::fs::read_to_string(path.as_std_path())
		.await
		.map_err(CoderError::from)?;
	let bytes = content.as_bytes();
	if bytes.is_empty() {
		return Ok(false);
	}
	let trailing_newline = bytes.ends_with(b"\n");
	let end = if trailing_newline { bytes.len() - 1 } else { bytes.len() };
	if end == 0 {
		return Ok(false);
	}
	let start = bytes[..end]
		.iter()
		.rposition(|&b| b == b'\n')
		.map(|p| p + 1)
		.unwrap_or(0);
	let last_line = &content[start..end];

	let mut parsed: serde_json::Value = match serde_json::from_str(last_line) {
		Ok(v) => v,
		Err(_) => return Ok(false),
	};
	if parsed.get("type").and_then(|v| v.as_str()) != Some(PI_MESSAGE_TYPE) {
		return Ok(false);
	}
	let Some(message) = parsed.get_mut("message").and_then(|v| v.as_object_mut()) else {
		return Ok(false);
	};
	if message.get("role").and_then(|v| v.as_str()) != Some("assistant") {
		return Ok(false);
	}
	if message.contains_key("usage") {
		return Ok(false);
	}

	message.insert(
		"usage".into(),
		pi_usage_block(
			*prompt_tokens,
			*completion_tokens,
			*total_tokens,
			*cache_read_input_tokens,
			*cache_creation_input_tokens,
		),
	);

	let new_line = serde_json::to_string(&parsed).map_err(CoderError::from)?;
	let mut file = OpenOptions::new()
		.write(true)
		.open(path.as_std_path())
		.await
		.map_err(CoderError::from)?;
	use tokio::io::AsyncSeekExt;
	file.set_len(start as u64).await.map_err(CoderError::from)?;
	file
		.seek(std::io::SeekFrom::Start(start as u64))
		.await
		.map_err(CoderError::from)?;
	file.write_all(new_line.as_bytes()).await.map_err(CoderError::from)?;
	file.write_all(b"\n").await.map_err(CoderError::from)?;
	file.flush().await.map_err(CoderError::from)?;
	Ok(true)
}

/// Rewrite a session's JSONL to drop the `user_ordinal`-th user
/// prompt and everything after it, powering the panel's "revert
/// to this message" / "edit and resend" affordances.
///
/// `user_ordinal` is 0-based over [`SessionRecord::User`] records
/// in transcript order — the same order the panel renders its
/// `user` rows, so the Nth user bubble maps to the Nth user
/// record without needing a stable per-message id on disk (the
/// runner mints those fresh on every replay). Steers count as
/// user records, matching how they render.
///
/// Returns the dropped user prompt (`text` + `images`) so the
/// caller can prefill the composer for an edit-and-resend, plus
/// the surviving records so the runner can rebuild its in-memory
/// `messages` without a second disk read. Errors with
/// [`CoderError::Internal`] when `user_ordinal` is out of range
/// (no such user record) or the file doesn't exist.
///
/// The file is rewritten from the header plus the surviving
/// records re-serialised one line each. Folded `usage` blocks
/// come back off [`load`] as stand-alone [`SessionRecord::Usage`]
/// records, so re-serialising them stand-alone round-trips
/// cleanly through the next [`load`].
#[derive(Debug)]
pub struct RevertResult {
	pub dropped_text: String,
	pub dropped_images: Vec<crate::inference::ImageAttachment>,
	pub surviving: Vec<SessionRecord>,
}

/// Result of [`truncate_before_assistant_record`]: the kept
/// `Assistant`'s `tool_calls` ready for re-dispatch. The runner
/// re-dispatches them against the current workspace and continues
/// the turn loop.
#[derive(Debug)]
pub struct ResumeResult {
	pub resume_tool_calls: Vec<ToolCall>,
}

/// Total `User` records in a session's on-disk transcript. The
/// windowed frontends can't count this from their loaded rows (the
/// window clips the head), so from-end gestures translate through
/// this instead.
pub async fn count_user_records(dir: &Utf8Path, id: &str) -> Result<usize, CoderError> {
	let LoadedSession { records, .. } = load(dir, id).await?;
	Ok(
		records
			.iter()
			.filter(|r| matches!(r, SessionRecord::User { .. }))
			.count(),
	)
}

/// Assistant records a resume can target: only those carrying tool
/// calls, matching exactly what
/// [`truncate_before_assistant_record`] indexes. Counting *all*
/// assistant records here would skew the from-end translation by
/// however many plain answers the session holds — the resume then
/// lands on the wrong checkpoint (or errors as out-of-range).
/// Position of the assistant record that issued `tool_call_id`
/// within the *resumable* set (assistants carrying tool calls) —
/// the ordinal [`truncate_before_assistant_record`] expects.
/// `None` when no record claims that id. Anchoring on the id keeps
/// callers out of the counting business entirely.
pub async fn resumable_ordinal_of_tool_call(
	dir: &Utf8Path,
	id: &str,
	tool_call_id: &str,
) -> Result<Option<usize>, CoderError> {
	let LoadedSession { records, .. } = load(dir, id).await?;
	let mut seen = 0usize;
	for record in &records {
		let SessionRecord::Assistant { tool_calls, .. } = record else {
			continue;
		};
		if tool_calls.is_empty() {
			continue;
		}
		if tool_calls.iter().any(|c| c.id == tool_call_id) {
			return Ok(Some(seen));
		}
		seen += 1;
	}
	Ok(None)
}

pub async fn count_resumable_assistant_records(dir: &Utf8Path, id: &str) -> Result<usize, CoderError> {
	let LoadedSession { records, .. } = load(dir, id).await?;
	Ok(
		records
			.iter()
			.filter(|r| matches!(r, SessionRecord::Assistant { tool_calls, .. } if !tool_calls.is_empty()))
			.count(),
	)
}

pub async fn truncate_before_user_record(
	dir: &Utf8Path,
	header: &SessionHeader,
	user_ordinal: usize,
) -> Result<RevertResult, CoderError> {
	let path = session_path(dir, &header.id);
	if !tokio::fs::try_exists(path.as_std_path()).await.unwrap_or(false) {
		return Err(CoderError::Internal(
			"session has no on-disk transcript to revert".into(),
		));
	}
	// Rolling single backup before the destructive rewrite. Cheap
	// insurance: a caller-side ordinal bug (a windowed frontend
	// counting wrong — happened live, cost a 3000-message session)
	// must never be able to destroy a transcript unrecoverably.
	// `.bak` doesn't match `SESSION_EXT`, so listings skip it.
	let backup = path.with_extension("jsonl.bak");
	if let Err(err) = tokio::fs::copy(path.as_std_path(), backup.as_std_path()).await {
		tracing::warn!(error = %err, "revert: could not write pre-truncate backup; aborting");
		return Err(CoderError::Internal(
			"could not write the pre-revert backup; refusing to truncate".into(),
		));
	}
	let LoadedSession { records, .. } = load(dir, &header.id).await?;

	let mut seen = 0usize;
	let mut cut: Option<usize> = None;
	for (idx, record) in records.iter().enumerate() {
		if matches!(record, SessionRecord::User { .. }) {
			if seen == user_ordinal {
				cut = Some(idx);
				break;
			}
			seen += 1;
		}
	}
	let Some(cut) = cut else {
		return Err(CoderError::Internal(format!(
			"revert target out of range: session has {seen} user message(s), asked for #{user_ordinal}"
		)));
	};

	let (dropped_text, dropped_images) = match &records[cut] {
		SessionRecord::User { text, images, .. } => (text.clone(), images.clone()),
		// Unreachable: `cut` was chosen on a `User` match above.
		_ => (String::new(), Vec::new()),
	};

	let surviving: Vec<SessionRecord> = records.into_iter().take(cut).collect();

	// Re-stamp surviving records with the rewrite instant: the
	// in-memory `SessionRecord`s don't carry their original
	// per-line timestamps (we don't parse them back), and revert
	// already re-bakes the prefix — replay mints fresh row ids and
	// the file's mtime moves — so a refreshed timestamp is
	// consistent with that. The fidelity loss only touches the
	// rare edit-and-resend path.
	let rewritten_at = now_ms();
	let mut out = String::new();
	out.push_str(&serde_json::to_string(header).map_err(CoderError::from)?);
	out.push('\n');
	for record in &surviving {
		let wire = record_to_pi_wire(record, header, rewritten_at);
		out.push_str(&serde_json::to_string(&wire).map_err(CoderError::from)?);
		out.push('\n');
	}
	tokio::fs::write(path.as_std_path(), out.as_bytes())
		.await
		.map_err(CoderError::from)?;

	Ok(RevertResult {
		dropped_text,
		dropped_images,
		surviving,
	})
}

/// Truncate the session JSONL to keep everything up to **and
/// including** the `assistant_ordinal`-th `Assistant` record, but
/// **drop** the `Tool` records that immediately follow it (its tool
/// results) and everything after. Returns the kept `Assistant`'s
/// `tool_calls` so the runner can re-dispatch them against the
/// current workspace — the "resume the tool-loop from this
/// checkpoint" gesture.
///
/// Unlike [`truncate_before_user_record`], the cut target is an
/// `Assistant` record and the surviving prefix **includes** it. The
/// matching `Tool` records are deliberately dropped: re-dispatching
/// the tool calls produces fresh `Tool` records with current results,
/// which is the whole point. Keeping the stale ones would feed the
/// model out-of-date tool outputs on the next round-trip.
///
/// Only `Assistant` records with non-empty `tool_calls` are valid
/// anchors — resuming from a tool-call-less assistant is meaningless
/// (the turn already ended there). Returns `CoderError::Internal` if
/// the ordinal is out of range or the target has no tool calls.
pub async fn truncate_before_assistant_record(
	dir: &Utf8Path,
	header: &SessionHeader,
	assistant_ordinal: usize,
) -> Result<ResumeResult, CoderError> {
	let path = session_path(dir, &header.id);
	if !tokio::fs::try_exists(path.as_std_path()).await.unwrap_or(false) {
		return Err(CoderError::Internal(
			"session has no on-disk transcript to resume".into(),
		));
	}
	let LoadedSession { records, .. } = load(dir, &header.id).await?;

	// Find the Nth Assistant record with non-empty tool_calls.
	let mut seen = 0usize;
	let mut cut: Option<usize> = None;
	for (idx, record) in records.iter().enumerate() {
		if let SessionRecord::Assistant { tool_calls, .. } = record {
			if !tool_calls.is_empty() {
				if seen == assistant_ordinal {
					cut = Some(idx);
					break;
				}
				seen += 1;
			}
		}
	}
	let Some(cut) = cut else {
		return Err(CoderError::Internal(format!(
			"resume target out of range: session has {seen} assistant message(s) with tool calls, asked for #{assistant_ordinal}"
		)));
	};

	// Extract the kept Assistant's tool_calls for re-dispatch.
	let resume_tool_calls = match &records[cut] {
		SessionRecord::Assistant { tool_calls, .. } => tool_calls.clone(),
		// Unreachable: `cut` was chosen on an Assistant match above.
		_ => Vec::new(),
	};

	// Surviving = records[0..=cut] — everything up to and including
	// the target Assistant. The Tool records that followed it
	// (records[cut+1..]) are dropped along with everything else.
	let surviving: Vec<SessionRecord> = records.into_iter().take(cut + 1).collect();

	let rewritten_at = now_ms();
	let mut out = String::new();
	out.push_str(&serde_json::to_string(header).map_err(CoderError::from)?);
	out.push('\n');
	for record in &surviving {
		let wire = record_to_pi_wire(record, header, rewritten_at);
		out.push_str(&serde_json::to_string(&wire).map_err(CoderError::from)?);
		out.push('\n');
	}
	tokio::fs::write(path.as_std_path(), out.as_bytes())
		.await
		.map_err(CoderError::from)?;

	Ok(ResumeResult { resume_tool_calls })
}

/// Delete a session file plus its sub-agent subdirectory (if any).
/// Idempotent — a missing file or subdir is not an error so the
/// UI's "delete then refresh" flow is well-defined even when two
/// windows race. The subdir cleanup is best-effort: a partial
/// failure logs at warn but doesn't block the JSONL deletion.
pub async fn delete(dir: &Utf8Path, id: &str) -> Result<(), CoderError> {
	let path = session_path(dir, id);
	match tokio::fs::remove_file(path.as_std_path()).await {
		Ok(()) => {}
		Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
		Err(err) => return Err(CoderError::from(err)),
	}
	let subagents = subagent_session_dir(dir, id);
	match tokio::fs::remove_dir_all(subagents.as_std_path()).await {
		Ok(()) => {}
		Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
		Err(err) => {
			tracing::warn!(
				error = %err,
				path = %subagents,
				"could not remove sub-agent subdirectory; leaving on disk",
			);
		}
	}
	Ok(())
}

pub fn session_path(dir: &Utf8Path, id: &str) -> Utf8PathBuf {
	dir.join(format!("{id}.{SESSION_EXT}"))
}

/// Find a sub-agent's JSONL by id, scanning the per-parent
/// subdirectories under `dir`. Returns `None` if `dir` doesn't
/// exist, no subdirectory contains a matching file, or `id`
/// doesn't have the `sub-` prefix (in which case the caller
/// should use [`session_path`] directly). Used by the
/// "open trace" affordance — the IPC takes a single id and
/// doesn't know the parent ahead of time. Cheap because the
/// scan is bounded by the number of parent sessions in the
/// project (a few dozen at most), and each subdir is checked
/// with a single `try_exists`.
pub async fn find_subagent_session(dir: &Utf8Path, id: &str) -> Option<Utf8PathBuf> {
	if !id.starts_with("sub-") {
		return None;
	}
	let mut read_dir = tokio::fs::read_dir(dir.as_std_path()).await.ok()?;
	while let Some(entry) = read_dir.next_entry().await.ok().flatten() {
		let path = entry.path();
		if !path.is_dir() {
			continue;
		}
		let utf8 = Utf8PathBuf::from_path_buf(path).ok()?;
		let candidate = session_path(&utf8, id);
		if tokio::fs::try_exists(candidate.as_std_path()).await.unwrap_or(false) {
			return Some(candidate);
		}
	}
	None
}

pub fn current_time_ms() -> i64 {
	SystemTime::now()
		.duration_since(UNIX_EPOCH)
		.map(|d| d.as_millis() as i64)
		.unwrap_or(0)
}

fn rand_suffix() -> u32 {
	// Cheap "random enough" suffix — we only want collision-free
	// ids within one millisecond, and the timestamp prefix already
	// covers most of that. Uses the system-clock nanos as a
	// pseudo-random seed; xor-shift makes the trailing digits
	// move when calls land in the same millisecond.
	let nanos = SystemTime::now()
		.duration_since(UNIX_EPOCH)
		.map(|d| d.subsec_nanos())
		.unwrap_or(0);
	let mut x = nanos ^ 0x9e37_79b1;
	x ^= x.wrapping_shl(13);
	x ^= x.wrapping_shr(17);
	x ^= x.wrapping_shl(5);
	x
}

/// Helper for parsing user-supplied ids. Doesn't validate the
/// random suffix — only rejects trivially malformed strings (`/`
/// in the id would let the caller climb out of the sessions dir).
pub fn validate_session_id(id: &str) -> Result<(), CoderError> {
	if id.is_empty() {
		return Err(CoderError::invalid_args("session id", "empty"));
	}
	if id.contains('/') || id.contains('\\') || id.contains("..") {
		return Err(CoderError::invalid_args(
			"session id",
			"must not contain path separators",
		));
	}
	Ok(())
}

impl FromStr for SessionRecord {
	type Err = serde_json::Error;
	fn from_str(s: &str) -> Result<Self, Self::Err> {
		serde_json::from_str(s)
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn title_short_prompt_is_kept_verbatim() {
		let title = session_title_from_prompt("rename moon-agent → moon-remote");
		assert_eq!(title, "rename moon-agent → moon-remote");
	}

	#[test]
	fn title_long_prompt_truncates_on_word_boundary() {
		let prompt = "implement bucket sync with progress reporting and a status pip in the bottom right";
		let title = session_title_from_prompt(prompt);
		assert!(title.ends_with('…'));
		assert!(title.len() <= 70); // 60 chars + UTF-8 ellipsis padding
		assert!(!title.contains("…progress")); // shouldn't cut mid-word
	}

	#[test]
	fn title_strips_trailing_context_block() {
		// Prose plus an attachment block — title takes the prose line,
		// not `<context>` from the trailing wrapper.
		let prompt = "Refactor this for clarity.\n\n<context>\n<code_selection path=\"src/foo.ts\" lines=\"10-20\">\nbody\n</code_selection>\n</context>";
		let title = session_title_from_prompt(prompt);
		assert_eq!(title, "Refactor this for clarity.");
	}

	#[test]
	fn title_attachment_only_send_returns_empty() {
		// Empty prose, attachment-only send. With the context block
		// stripped there's nothing else; caller falls back to its
		// own "(untitled)" rendering and the auto-rename pass
		// produces a real title once the first turn finishes.
		let prompt = "<context>\n<code_selection path=\"src/foo.ts\" lines=\"10-20\">\nbody\n</code_selection>\n</context>";
		let title = session_title_from_prompt(prompt);
		assert_eq!(title, "");
	}

	#[test]
	fn title_keeps_inline_context_word() {
		// Only a *trailing* `</context>` triggers the stripper. A
		// user asking literal questions about the word "context"
		// keeps their prose intact.
		let title = session_title_from_prompt("What does <context> mean here?");
		assert_eq!(title, "What does <context> mean here?");
	}

	#[test]
	fn title_uses_first_non_blank_line() {
		let title = session_title_from_prompt("\n\n  do the thing  \n\nmore stuff");
		assert_eq!(title, "do the thing");
	}

	#[test]
	fn validate_session_id_rejects_path_traversal() {
		assert!(validate_session_id("../../etc/passwd").is_err());
		assert!(validate_session_id("a/b").is_err());
		assert!(validate_session_id("").is_err());
		assert!(validate_session_id("sess-12345-abcdef").is_ok());
	}

	#[test]
	fn named_session_id_embeds_a_sanitised_label() {
		let id = new_named_session_id("fix-login-redirect");
		assert!(id.starts_with("sess-fix-login-redirect-"), "got: {id}");
		assert!(
			validate_session_id(&id).is_ok(),
			"named id must stay filename-safe: {id}"
		);

		// Path separators and unsafe chars are flattened, case lowered.
		let id = new_named_session_id("Foo/Bar Baz");
		assert!(!id.contains('/'), "no path separator survives: {id}");
		assert!(validate_session_id(&id).is_ok(), "got: {id}");

		// Same name still yields distinct ids (timestamp + random suffix).
		assert_ne!(new_named_session_id("dup"), new_named_session_id("dup"));

		// A slug that sanitises to nothing falls back to the plain id.
		let fallback = new_named_session_id("///");
		assert!(fallback.starts_with("sess-"), "got: {fallback}");
		assert!(validate_session_id(&fallback).is_ok());
	}

	fn make_test_header(id: &str) -> SessionHeader {
		SessionHeader {
			schema: SESSION_SCHEMA_VERSION,
			id: id.into(),
			orchestrator_session_id: None,
			in_place_worker: false,
			cwd: "/tmp/test".into(),
			title: format!("{id} title"),
			created_at_ms: 1_700_000_000_000,
			updated_at_ms: 1_700_000_000_000,
			model: "test-provider/test-model".into(),
			parent_session_id: None,
			parent_tool_call_id: None,
			subagent_mode: None,
			subagent_target_folder: None,
			bash_target_override: None,
			worktree_root: None,
			worktree_branch: None,
			committed_branch: None,
			reasoning_effort: None,
			model_override: None,
			notes: Vec::new(),
			claude_code: None,
			archived: false,
		}
	}

	#[tokio::test]
	async fn write_then_read_round_trip() {
		// Round-trip a session through the JSONL writer + reader
		// to make sure the pi wire shape survives serialise +
		// deserialise.
		let tmp = tempfile::tempdir().unwrap();
		let dir = Utf8PathBuf::from_path_buf(tmp.path().to_path_buf()).unwrap();
		let header = make_test_header("sess-test");
		append_record(
			&dir,
			&header,
			&SessionRecord::User {
				text: "hi".into(),
				images: Vec::new(),
				from_coordinator: false,
			},
		)
		.await
		.unwrap();
		append_record(
			&dir,
			&header,
			&SessionRecord::Assistant {
				content: Some("hey".into()),
				thinking: None,
				thinking_blocks: vec![],
				tool_calls: Vec::new(),
				model: None,
				stop_reason: None,
			},
		)
		.await
		.unwrap();
		append_record(
			&dir,
			&header,
			&SessionRecord::TitleUpdate {
				title: "renamed by auto-pass".into(),
			},
		)
		.await
		.unwrap();
		let loaded = load(&dir, "sess-test").await.unwrap();
		assert_eq!(loaded.header.title, "renamed by auto-pass");
		assert_eq!(loaded.records.len(), 3);

		// Regression: `load_summary` must surface the latest
		// `TitleUpdate` too. Before this fix it returned the
		// stale truncated-prompt title, and the sessions list
		// in the panel showed `<context>` / `@path:line-line …`
		// even after the auto-rename pass had persisted a real
		// title.
		let summary_path = session_path(&dir, "sess-test");
		let summary = load_summary(&summary_path).await.unwrap();
		assert_eq!(summary.title, "renamed by auto-pass");
		assert_eq!(summary.id, "sess-test");
	}

	/// Append a settled transcript (user → assistant answer, no tool
	/// calls), then the summary trailer, and return the session dir.
	async fn settled_session_with_trailer(id: &str) -> (tempfile::TempDir, Utf8PathBuf, SessionHeader) {
		let tmp = tempfile::tempdir().unwrap();
		let dir = Utf8PathBuf::from_path_buf(tmp.path().to_path_buf()).unwrap();
		let header = make_test_header(id);
		append_record(
			&dir,
			&header,
			&SessionRecord::User {
				text: "hi".into(),
				images: Vec::new(),
				from_coordinator: false,
			},
		)
		.await
		.unwrap();
		append_record(
			&dir,
			&header,
			&SessionRecord::Assistant {
				content: Some("hey".into()),
				thinking: None,
				thinking_blocks: vec![],
				tool_calls: Vec::new(),
				model: None,
				stop_reason: None,
			},
		)
		.await
		.unwrap();
		append_summary_state(&dir, &header).await.unwrap();
		(tmp, dir, header)
	}

	#[tokio::test]
	async fn summary_trailer_read_on_fast_path() {
		let (_tmp, dir, header) = settled_session_with_trailer("sess-fast").await;
		let path = session_path(&dir, "sess-fast");

		let summary = load_summary(&path).await.unwrap();
		assert_eq!(summary.id, "sess-fast");
		assert_eq!(summary.title, header.title);
		assert!(!summary.last_error);
		// Settled assistant answer (no pending tool calls) → not interrupted.
		assert!(!summary.interrupted);

		// The trailer's `bytes_len` anchors the file size at write time.
		let file_len = std::fs::metadata(path.as_std_path()).unwrap().len();
		let tail = std::fs::read_to_string(path.as_std_path()).unwrap();
		let last = tail.lines().last().unwrap();
		let value: serde_json::Value = serde_json::from_str(last).unwrap();
		let records = pi_wire_to_records(&value);
		let Some(SessionRecord::SummaryState { bytes_len, .. }) = records.first() else {
			panic!("expected a SummaryState trailer, got {records:?}");
		};
		assert_eq!(*bytes_len, file_len, "trailer must anchor the on-disk size");
	}

	#[tokio::test]
	async fn summary_trailer_stale_after_append_falls_back_to_fold() {
		let (_tmp, dir, header) = settled_session_with_trailer("sess-stale").await;
		let path = session_path(&dir, "sess-stale");

		// A new turn appends a user record — the trailer's anchor no
		// longer matches the file size.
		append_record(
			&dir,
			&header,
			&SessionRecord::User {
				text: "again".into(),
				images: Vec::new(),
				from_coordinator: false,
			},
		)
		.await
		.unwrap();

		let summary = load_summary(&path).await.unwrap();
		// Fallback fold: the trailing user message marks the session
		// interrupted (the turn never settled).
		assert!(summary.interrupted);
		assert!(!summary.last_error);
		assert_eq!(summary.title, header.title);
	}

	#[tokio::test]
	async fn summary_trailer_survives_rename_refresh() {
		let (_tmp, dir, header) = settled_session_with_trailer("sess-rename").await;
		let path = session_path(&dir, "sess-rename");

		// Rename: append the TitleUpdate, then refresh the trailer
		// exactly as `rename_session_in` does.
		append_record(
			&dir,
			&header,
			&SessionRecord::TitleUpdate {
				title: "fresh title".into(),
			},
		)
		.await
		.unwrap();
		let mut renamed = header.clone();
		renamed.title = "fresh title".into();
		append_summary_state(&dir, &renamed).await.unwrap();

		let summary = load_summary(&path).await.unwrap();
		assert_eq!(summary.title, "fresh title");
		// Still anchored on the *latest* size, not the first trailer's.
		let file_len = std::fs::metadata(path.as_std_path()).unwrap().len();
		let tail = std::fs::read_to_string(path.as_std_path()).unwrap();
		let last = tail.lines().last().unwrap();
		let value: serde_json::Value = serde_json::from_str(last).unwrap();
		let Some(SessionRecord::SummaryState { bytes_len, .. }) = pi_wire_to_records(&value).first().cloned() else {
			panic!("expected a SummaryState trailer");
		};
		assert_eq!(bytes_len, file_len);
	}

	#[tokio::test]
	async fn summary_falls_back_to_fold_without_trailer() {
		// A session written before trailers existed: plain records,
		// no `SummaryState` — the fold path must still answer exactly
		// as it always has.
		let tmp = tempfile::tempdir().unwrap();
		let dir = Utf8PathBuf::from_path_buf(tmp.path().to_path_buf()).unwrap();
		let header = make_test_header("sess-old");
		append_record(
			&dir,
			&header,
			&SessionRecord::User {
				text: "hi".into(),
				images: Vec::new(),
				from_coordinator: false,
			},
		)
		.await
		.unwrap();
		append_record(&dir, &header, &SessionRecord::Error { message: "boom".into() })
			.await
			.unwrap();

		let path = session_path(&dir, "sess-old");
		let summary = load_summary(&path).await.unwrap();
		assert!(summary.last_error);
		assert!(!summary.interrupted);
	}

	#[tokio::test]
	async fn truncation_rewrites_invalidate_the_trailer() {
		let (_tmp, dir, header) = settled_session_with_trailer("sess-trunc").await;
		let path = session_path(&dir, "sess-trunc");

		// Revert the only user message: full rewrite drops the trailer
		// line entirely (the rewrite re-serialises the surviving
		// records, and SummaryState isn't among them).
		let _revert = truncate_before_user_record(&dir, &header, 0).await.unwrap();
		// The file now holds just the header; a fresh user+answer
		// settles it again, and a new trailer anchors.
		append_record(
			&dir,
			&header,
			&SessionRecord::User {
				text: "retry".into(),
				images: Vec::new(),
				from_coordinator: false,
			},
		)
		.await
		.unwrap();
		append_record(
			&dir,
			&header,
			&SessionRecord::Assistant {
				content: Some("ok".into()),
				thinking: None,
				thinking_blocks: vec![],
				tool_calls: Vec::new(),
				model: None,
				stop_reason: None,
			},
		)
		.await
		.unwrap();
		append_summary_state(&dir, &header).await.unwrap();

		let summary = load_summary(&path).await.unwrap();
		assert_eq!(summary.title, header.title);
		assert!(!summary.interrupted);
		let file_len = std::fs::metadata(path.as_std_path()).unwrap().len();
		let tail = std::fs::read_to_string(path.as_std_path()).unwrap();
		let last = tail.lines().last().unwrap();
		let value: serde_json::Value = serde_json::from_str(last).unwrap();
		let Some(SessionRecord::SummaryState { bytes_len, .. }) = pi_wire_to_records(&value).first().cloned() else {
			panic!("expected a SummaryState trailer after re-settle");
		};
		assert_eq!(bytes_len, file_len);
	}

	#[test]
	fn bash_target_override_omitted_when_none_and_round_trips_force_host() {
		// Auto (None) must not emit the key — keeps headers byte-clean
		// for the common case and avoids churn on existing sessions.
		let mut header = make_test_header("sess-bto");
		assert_eq!(header.bash_target_override, None);
		let json = serde_json::to_string(&header).unwrap();
		assert!(
			!json.contains("bash_target_override"),
			"auto sessions must omit the override key, got {json}"
		);

		// ForceHost serialises as the `"host"` wire string and reloads.
		header.bash_target_override = Some(BashTargetOverride::ForceHost);
		let json = serde_json::to_string(&header).unwrap();
		assert!(json.contains("\"bash_target_override\":\"host\""), "got {json}");
		let back: SessionHeader = serde_json::from_str(&json).unwrap();
		assert_eq!(back.bash_target_override, Some(BashTargetOverride::ForceHost));
		assert!(!json.contains("reasoning_effort"), "got {json}");
		header.reasoning_effort = Some("high".into());
		let json = serde_json::to_string(&header).unwrap();
		let with_effort: SessionHeader = serde_json::from_str(&json).unwrap();
		assert_eq!(with_effort.reasoning_effort.as_deref(), Some("high"));

		// An unrecognised / future value degrades to auto rather than
		// erroring the load.
		let weird = json.replace("\"host\"", "\"someday-container\"");
		let back: SessionHeader = serde_json::from_str(&weird).unwrap();
		assert_eq!(back.bash_target_override, None);
	}

	#[tokio::test]
	async fn resume_anchor_maps_tool_call_id_to_resumable_ordinal() {
		let dir = tempfile::tempdir().unwrap();
		let dir = Utf8Path::from_path(dir.path()).unwrap();
		let header = make_test_header("sess-anchor");
		let call = |id: &str| crate::inference::ToolCall {
			id: id.to_owned(),
			kind: "function".to_owned(),
			function: crate::inference::FunctionCall {
				name: "read_file".to_owned(),
				arguments: "{}".to_owned(),
			},
			extra_content: None,
		};
		// A plain answer between two tool-calling assistants: the
		// ordinal must skip it (that mismatch is what broke resumes
		// from scrolled-back history).
		for record in [
			SessionRecord::Assistant {
				content: Some("first".into()),
				tool_calls: vec![call("call-a")],
				thinking_blocks: Vec::new(),
				thinking: None,
				model: None,
				stop_reason: None,
			},
			SessionRecord::Assistant {
				content: Some("plain answer".into()),
				tool_calls: Vec::new(),
				thinking_blocks: Vec::new(),
				thinking: None,
				model: None,
				stop_reason: None,
			},
			SessionRecord::Assistant {
				content: Some("second".into()),
				tool_calls: vec![call("call-b")],
				thinking_blocks: Vec::new(),
				thinking: None,
				model: None,
				stop_reason: None,
			},
		] {
			append_record(dir, &header, &record).await.unwrap();
		}
		assert_eq!(
			resumable_ordinal_of_tool_call(dir, &header.id, "call-a").await.unwrap(),
			Some(0)
		);
		assert_eq!(
			resumable_ordinal_of_tool_call(dir, &header.id, "call-b").await.unwrap(),
			Some(1)
		);
		assert_eq!(
			resumable_ordinal_of_tool_call(dir, &header.id, "nope").await.unwrap(),
			None
		);
	}

	#[tokio::test]
	async fn header_changes_are_appended_and_win_on_load() {
		let tmp = tempfile::tempdir().unwrap();
		let dir = Utf8PathBuf::from_path_buf(tmp.path().to_path_buf()).unwrap();
		let mut header = make_test_header("sess-rewrite");
		append_record(
			&dir,
			&header,
			&SessionRecord::User {
				text: "hi".into(),
				images: Vec::new(),
				from_coordinator: false,
			},
		)
		.await
		.unwrap();

		let path = session_path(&dir, "sess-rewrite");
		let before = tokio::fs::read_to_string(path.as_std_path()).await.unwrap();

		header.bash_target_override = Some(BashTargetOverride::ForceHost);
		header.worktree_branch = Some("moon/x".into());
		append_header(&dir, &header).await.unwrap();

		// Appended, never rewritten: what was there is untouched.
		let after = tokio::fs::read_to_string(path.as_std_path()).await.unwrap();
		assert!(after.starts_with(&before), "the file was rewritten");

		let loaded = load(&dir, "sess-rewrite").await.unwrap();
		assert_eq!(loaded.header.bash_target_override, Some(BashTargetOverride::ForceHost));
		assert_eq!(loaded.records.len(), 1, "a header row is not a record");

		// The sessions list sees it, folding the body or reading the
		// trailer a settled turn leaves.
		let folded = load_summary(&path).await.unwrap();
		assert_eq!(folded.worktree_branch.as_deref(), Some("moon/x"));
		append_summary_state(&dir, &header).await.unwrap();
		let trailed = load_summary(&path).await.unwrap();
		assert_eq!(trailed.worktree_branch.as_deref(), Some("moon/x"));
	}

	#[tokio::test]
	async fn summary_updated_at_tracks_file_mtime_not_frozen_header() {
		// The header's `updated_at_ms` is frozen at creation
		// (header written once, transcript append-only). A
		// follow-up record bumps the file's mtime but never the
		// header, so `load_summary` must derive recency from mtime
		// to sort the session by real activity on reopen.
		let tmp = tempfile::tempdir().unwrap();
		let dir = Utf8PathBuf::from_path_buf(tmp.path().to_path_buf()).unwrap();
		let header = make_test_header("sess-mtime");
		let frozen = header.updated_at_ms;
		append_record(
			&dir,
			&header,
			&SessionRecord::User {
				text: "first".into(),
				images: Vec::new(),
				from_coordinator: false,
			},
		)
		.await
		.unwrap();

		// A second append a few ms later advances the mtime past
		// the frozen header value.
		tokio::time::sleep(std::time::Duration::from_millis(20)).await;
		append_record(
			&dir,
			&header,
			&SessionRecord::User {
				text: "second".into(),
				images: Vec::new(),
				from_coordinator: false,
			},
		)
		.await
		.unwrap();

		let summary = load_summary(&session_path(&dir, "sess-mtime")).await.unwrap();
		// mtime is "now-ish", which is far past the make_test_header
		// frozen 2023 timestamp — proves we didn't read the header.
		assert!(
			summary.updated_at_ms > frozen,
			"summary updated_at_ms {} should exceed frozen header {}",
			summary.updated_at_ms,
			frozen
		);
	}

	#[tokio::test]
	async fn append_header_is_a_noop_for_unpersisted_session() {
		let tmp = tempfile::tempdir().unwrap();
		let dir = Utf8PathBuf::from_path_buf(tmp.path().to_path_buf()).unwrap();
		let header = make_test_header("sess-absent");
		// No file on disk yet — must not error or create one.
		append_header(&dir, &header).await.unwrap();
		assert!(!tokio::fs::try_exists(session_path(&dir, "sess-absent").as_std_path())
			.await
			.unwrap());
	}

	#[tokio::test]
	async fn header_emits_type_session_with_cwd() {
		// pi-mono's `detect.ts` keys off `type === "session" &&
		// typeof id === "string" && typeof cwd === "string"`.
		// The header line we write must satisfy all three or the
		// Hub trace viewer won't recognise the file at all.
		let tmp = tempfile::tempdir().unwrap();
		let dir = Utf8PathBuf::from_path_buf(tmp.path().to_path_buf()).unwrap();
		let mut header = make_test_header("sess-pi-header");
		header.cwd = "/workspace/moon-ide".into();
		append_record(
			&dir,
			&header,
			&SessionRecord::User {
				text: "hi".into(),
				images: Vec::new(),
				from_coordinator: false,
			},
		)
		.await
		.unwrap();
		let body = tokio::fs::read_to_string(session_path(&dir, "sess-pi-header").as_std_path())
			.await
			.unwrap();
		let header_line = body.lines().next().expect("header line");
		let parsed: serde_json::Value = serde_json::from_str(header_line).unwrap();
		assert_eq!(parsed["type"], "session");
		assert_eq!(parsed["id"], "sess-pi-header");
		assert_eq!(parsed["cwd"], "/workspace/moon-ide");
		assert_eq!(parsed["version"], SESSION_SCHEMA_VERSION);
		assert!(parsed["timestamp"].is_string());

		let loaded = load(&dir, "sess-pi-header").await.unwrap();
		assert_eq!(loaded.header.cwd, "/workspace/moon-ide");
		assert_eq!(loaded.header.schema, SESSION_SCHEMA_VERSION);
	}

	#[tokio::test]
	async fn user_record_round_trips_through_pi_wire() {
		let tmp = tempfile::tempdir().unwrap();
		let dir = Utf8PathBuf::from_path_buf(tmp.path().to_path_buf()).unwrap();
		let header = make_test_header("sess-user");
		append_record(
			&dir,
			&header,
			&SessionRecord::User {
				text: "hello".into(),
				images: Vec::new(),
				from_coordinator: false,
			},
		)
		.await
		.unwrap();
		let body = tokio::fs::read_to_string(session_path(&dir, "sess-user").as_std_path())
			.await
			.unwrap();
		let user_line = body.lines().nth(1).expect("user line present");
		let parsed: serde_json::Value = serde_json::from_str(user_line).unwrap();
		assert_eq!(parsed["type"], "message");
		assert_eq!(parsed["message"]["role"], "user");
		assert_eq!(parsed["message"]["content"], "hello");

		let loaded = load(&dir, "sess-user").await.unwrap();
		match &loaded.records[0] {
			SessionRecord::User { text, images, .. } => {
				assert_eq!(text, "hello");
				assert!(images.is_empty());
			}
			other => panic!("expected user record, got {other:?}"),
		}
	}

	#[tokio::test]
	async fn coordinator_mark_round_trips_through_pi_wire() {
		// A coordinator-sent worker message keeps its
		// `from_coordinator` mark across persist + reload; an
		// ordinary user line carries no extra field at all.
		let tmp = tempfile::tempdir().unwrap();
		let dir = Utf8PathBuf::from_path_buf(tmp.path().to_path_buf()).unwrap();
		let header = make_test_header("sess-coord");
		append_record(
			&dir,
			&header,
			&SessionRecord::User {
				text: "fix the login redirect".into(),
				images: Vec::new(),
				from_coordinator: true,
			},
		)
		.await
		.unwrap();
		let body = tokio::fs::read_to_string(session_path(&dir, "sess-coord").as_std_path())
			.await
			.unwrap();
		let user_line = body.lines().nth(1).expect("user line present");
		let parsed: serde_json::Value = serde_json::from_str(user_line).unwrap();
		assert_eq!(parsed["message"]["fromCoordinator"], true);

		let loaded = load(&dir, "sess-coord").await.unwrap();
		match &loaded.records[0] {
			SessionRecord::User { from_coordinator, .. } => assert!(*from_coordinator),
			other => panic!("expected user record, got {other:?}"),
		}
	}

	#[tokio::test]
	async fn image_attachments_strip_data_url_prefix() {
		// Pi's `ImageContent` stores raw base64 in `data` and
		// the mime type in `mimeType`. We must strip our
		// `data:<mime>;base64,` prefix on write so the viewer
		// can call `getBase64ImageDataUrl(data, mimeType)`; on
		// read we re-prefix so the in-memory `data_url` stays
		// exactly what the composer produced.
		let tmp = tempfile::tempdir().unwrap();
		let dir = Utf8PathBuf::from_path_buf(tmp.path().to_path_buf()).unwrap();
		let header = make_test_header("sess-img");
		append_record(
			&dir,
			&header,
			&SessionRecord::User {
				text: "look at this".into(),
				images: vec![crate::inference::ImageAttachment {
					data_url: "data:image/png;base64,AAAA".into(),
					mime: "image/png".into(),
				}],
				from_coordinator: false,
			},
		)
		.await
		.unwrap();
		let body = tokio::fs::read_to_string(session_path(&dir, "sess-img").as_std_path())
			.await
			.unwrap();
		let user_line = body.lines().nth(1).expect("user line present");
		let parsed: serde_json::Value = serde_json::from_str(user_line).unwrap();
		let content = parsed["message"]["content"].as_array().expect("array");
		assert_eq!(content.len(), 2);
		assert_eq!(content[0]["type"], "text");
		assert_eq!(content[0]["text"], "look at this");
		assert_eq!(content[1]["type"], "image");
		assert_eq!(content[1]["data"], "AAAA");
		assert_eq!(content[1]["mimeType"], "image/png");

		let loaded = load(&dir, "sess-img").await.unwrap();
		match &loaded.records[0] {
			SessionRecord::User { text, images, .. } => {
				assert_eq!(text, "look at this");
				assert_eq!(images.len(), 1);
				assert_eq!(images[0].data_url, "data:image/png;base64,AAAA");
				assert_eq!(images[0].mime, "image/png");
			}
			other => panic!("expected user record, got {other:?}"),
		}
	}

	#[tokio::test]
	async fn assistant_with_thinking_text_and_tool_calls_emits_pi_blocks_in_order() {
		// The pi viewer renders blocks in the order they appear
		// in the message's `content` array. We emit thinking →
		// text → toolCall* so the reasoning panel surfaces
		// before the answer, and tool calls follow the answer
		// (matching the pi-mono coding-agent's own ordering).
		let tmp = tempfile::tempdir().unwrap();
		let dir = Utf8PathBuf::from_path_buf(tmp.path().to_path_buf()).unwrap();
		let header = make_test_header("sess-assistant");
		append_record(
			&dir,
			&header,
			&SessionRecord::Assistant {
				content: Some("here's a plan".into()),
				thinking: Some("let me think".into()),
				thinking_blocks: vec![],
				model: None,
				stop_reason: None,
				tool_calls: vec![ToolCall {
					id: "call-1".into(),
					kind: "function".into(),
					function: crate::inference::FunctionCall {
						name: "bash".into(),
						arguments: r#"{"command":"ls"}"#.into(),
					},
					extra_content: None,
				}],
			},
		)
		.await
		.unwrap();

		let body = tokio::fs::read_to_string(session_path(&dir, "sess-assistant").as_std_path())
			.await
			.unwrap();
		let assistant_line = body.lines().nth(1).expect("assistant line present");
		let parsed: serde_json::Value = serde_json::from_str(assistant_line).unwrap();
		assert_eq!(parsed["type"], "message");
		assert_eq!(parsed["message"]["role"], "assistant");
		let blocks = parsed["message"]["content"].as_array().expect("blocks");
		assert_eq!(blocks.len(), 3);
		assert_eq!(blocks[0]["type"], "thinking");
		assert_eq!(blocks[0]["thinking"], "let me think");
		assert_eq!(blocks[1]["type"], "text");
		assert_eq!(blocks[1]["text"], "here's a plan");
		assert_eq!(blocks[2]["type"], "toolCall");
		assert_eq!(blocks[2]["id"], "call-1");
		assert_eq!(blocks[2]["name"], "bash");
		assert_eq!(blocks[2]["arguments"]["command"], "ls");
		// provider / model derived from `header.model`.
		assert_eq!(parsed["message"]["provider"], "test-provider");
		assert_eq!(parsed["message"]["model"], "test-model");

		let loaded = load(&dir, "sess-assistant").await.unwrap();
		match &loaded.records[0] {
			SessionRecord::Assistant {
				content,
				thinking,
				thinking_blocks: _,
				tool_calls,
				model: _,
				stop_reason: _,
			} => {
				assert_eq!(content.as_deref(), Some("here's a plan"));
				assert_eq!(thinking.as_deref(), Some("let me think"));
				assert_eq!(tool_calls.len(), 1);
				assert_eq!(tool_calls[0].id, "call-1");
				assert_eq!(tool_calls[0].function.name, "bash");
				// Args round-trip as a compact JSON object string.
				let reparsed: serde_json::Value = serde_json::from_str(&tool_calls[0].function.arguments).unwrap();
				assert_eq!(reparsed["command"], "ls");
			}
			other => panic!("expected assistant record, got {other:?}"),
		}
	}

	#[tokio::test]
	async fn usage_folds_onto_prior_assistant_line() {
		// pi-mono carries the round-trip's `Usage` on the
		// `usage` field of its assistant message, not as a
		// stand-alone row. Our append path must fold a Usage
		// record onto the prior assistant line on disk; the
		// in-memory shape stays "Assistant followed by Usage"
		// so every existing consumer (replay, context-usage
		// ring) keeps working.
		let tmp = tempfile::tempdir().unwrap();
		let dir = Utf8PathBuf::from_path_buf(tmp.path().to_path_buf()).unwrap();
		let header = make_test_header("sess-usage-fold");
		append_record(
			&dir,
			&header,
			&SessionRecord::Assistant {
				content: Some("done".into()),
				thinking: None,
				thinking_blocks: vec![],
				tool_calls: Vec::new(),
				model: None,
				stop_reason: None,
			},
		)
		.await
		.unwrap();
		append_record(
			&dir,
			&header,
			&SessionRecord::Usage {
				prompt_tokens: 100,
				completion_tokens: 20,
				total_tokens: 120,
				cache_read_input_tokens: 80,
				cache_creation_input_tokens: 10,
			},
		)
		.await
		.unwrap();

		let body = tokio::fs::read_to_string(session_path(&dir, "sess-usage-fold").as_std_path())
			.await
			.unwrap();
		let lines: Vec<&str> = body.lines().collect();
		// Header + assistant — no stand-alone usage row.
		assert_eq!(lines.len(), 2, "usage should fold, not append a new line: {body}");
		let assistant_line = lines[1];
		let parsed: serde_json::Value = serde_json::from_str(assistant_line).unwrap();
		let usage = &parsed["message"]["usage"];
		assert_eq!(usage["input"], 100);
		assert_eq!(usage["output"], 20);
		assert_eq!(usage["totalTokens"], 120);
		assert_eq!(usage["cacheRead"], 80);
		assert_eq!(usage["cacheWrite"], 10);

		let loaded = load(&dir, "sess-usage-fold").await.unwrap();
		// In-memory: Assistant + Usage, same shape as schema 1.
		assert_eq!(loaded.records.len(), 2);
		assert!(matches!(loaded.records[0], SessionRecord::Assistant { .. }));
		match &loaded.records[1] {
			SessionRecord::Usage {
				prompt_tokens,
				completion_tokens,
				total_tokens,
				cache_read_input_tokens,
				cache_creation_input_tokens,
			} => {
				assert_eq!(*prompt_tokens, 100);
				assert_eq!(*completion_tokens, 20);
				assert_eq!(*total_tokens, 120);
				assert_eq!(*cache_read_input_tokens, 80);
				assert_eq!(*cache_creation_input_tokens, 10);
			}
			other => panic!("expected Usage, got {other:?}"),
		}
	}

	#[tokio::test]
	async fn usage_without_caching_omits_cache_keys_on_disk() {
		let tmp = tempfile::tempdir().unwrap();
		let dir = Utf8PathBuf::from_path_buf(tmp.path().to_path_buf()).unwrap();
		let header = make_test_header("sess-usage-plain");
		append_record(
			&dir,
			&header,
			&SessionRecord::Assistant {
				content: Some("ok".into()),
				thinking: None,
				thinking_blocks: vec![],
				tool_calls: Vec::new(),
				model: None,
				stop_reason: None,
			},
		)
		.await
		.unwrap();
		append_record(
			&dir,
			&header,
			&SessionRecord::Usage {
				prompt_tokens: 1234,
				completion_tokens: 56,
				total_tokens: 1290,
				cache_read_input_tokens: 0,
				cache_creation_input_tokens: 0,
			},
		)
		.await
		.unwrap();
		let body = tokio::fs::read_to_string(session_path(&dir, "sess-usage-plain").as_std_path())
			.await
			.unwrap();
		let assistant_line = body.lines().nth(1).expect("assistant line present");
		assert!(assistant_line.contains(r#""input":1234"#));
		assert!(!assistant_line.contains("cacheRead"));
		assert!(!assistant_line.contains("cacheWrite"));

		let loaded = load(&dir, "sess-usage-plain").await.unwrap();
		match &loaded.records[1] {
			SessionRecord::Usage {
				cache_read_input_tokens,
				cache_creation_input_tokens,
				..
			} => {
				assert_eq!(*cache_read_input_tokens, 0);
				assert_eq!(*cache_creation_input_tokens, 0);
			}
			other => panic!("expected Usage, got {other:?}"),
		}
	}

	#[tokio::test]
	async fn title_update_round_trips_via_custom() {
		let tmp = tempfile::tempdir().unwrap();
		let dir = Utf8PathBuf::from_path_buf(tmp.path().to_path_buf()).unwrap();
		let header = make_test_header("sess-title");
		append_record(
			&dir,
			&header,
			&SessionRecord::TitleUpdate {
				title: "renamed".into(),
			},
		)
		.await
		.unwrap();
		let body = tokio::fs::read_to_string(session_path(&dir, "sess-title").as_std_path())
			.await
			.unwrap();
		let title_line = body.lines().nth(1).expect("title line");
		let parsed: serde_json::Value = serde_json::from_str(title_line).unwrap();
		assert_eq!(parsed["type"], "message");
		assert_eq!(parsed["message"]["role"], "custom");
		assert_eq!(parsed["message"]["customType"], CUSTOM_TYPE_TITLE_UPDATE);
		assert_eq!(parsed["message"]["display"], false);
		assert_eq!(parsed["message"]["details"]["title"], "renamed");

		let loaded = load(&dir, "sess-title").await.unwrap();
		match &loaded.records[0] {
			SessionRecord::TitleUpdate { title } => assert_eq!(title, "renamed"),
			other => panic!("expected TitleUpdate, got {other:?}"),
		}
	}

	#[tokio::test]
	async fn todos_update_round_trips_via_custom() {
		let tmp = tempfile::tempdir().unwrap();
		let dir = Utf8PathBuf::from_path_buf(tmp.path().to_path_buf()).unwrap();
		let header = make_test_header("sess-todos");
		let todos = vec![
			crate::TodoItem {
				id: "t1".into(),
				content: "first".into(),
				status: crate::TodoStatus::Completed,
			},
			crate::TodoItem {
				id: "t2".into(),
				content: "second".into(),
				status: crate::TodoStatus::Pending,
			},
		];
		append_record(&dir, &header, &SessionRecord::TodosUpdate { todos: todos.clone() })
			.await
			.unwrap();
		let body = tokio::fs::read_to_string(session_path(&dir, "sess-todos").as_std_path())
			.await
			.unwrap();
		let line = body.lines().nth(1).expect("todos line");
		let parsed: serde_json::Value = serde_json::from_str(line).unwrap();
		assert_eq!(parsed["message"]["customType"], CUSTOM_TYPE_TODOS_UPDATE);
		assert_eq!(parsed["message"]["display"], false);
		let written_todos = parsed["message"]["details"]["todos"].as_array().expect("todos");
		assert_eq!(written_todos.len(), 2);

		let loaded = load(&dir, "sess-todos").await.unwrap();
		match &loaded.records[0] {
			SessionRecord::TodosUpdate { todos: out } => {
				assert_eq!(out.len(), 2);
				assert_eq!(out[0].id, "t1");
				assert_eq!(out[0].status, crate::TodoStatus::Completed);
				assert_eq!(out[1].status, crate::TodoStatus::Pending);
			}
			other => panic!("expected TodosUpdate, got {other:?}"),
		}
	}

	#[tokio::test]
	async fn error_record_round_trips_via_custom() {
		// A terminal turn error persists as a `moon_error` custom
		// row and reloads as `SessionRecord::Error` so the reopened
		// transcript shows the failure inline instead of trailing
		// off at the last successful record.
		let tmp = tempfile::tempdir().unwrap();
		let dir = Utf8PathBuf::from_path_buf(tmp.path().to_path_buf()).unwrap();
		let header = make_test_header("sess-error");
		append_record(
			&dir,
			&header,
			&SessionRecord::Error {
				message: "router 400: invalid tool arguments".into(),
			},
		)
		.await
		.unwrap();
		let body = tokio::fs::read_to_string(session_path(&dir, "sess-error").as_std_path())
			.await
			.unwrap();
		let line = body.lines().nth(1).expect("error line");
		let parsed: serde_json::Value = serde_json::from_str(line).unwrap();
		assert_eq!(parsed["message"]["customType"], CUSTOM_TYPE_ERROR);
		assert_eq!(parsed["message"]["display"], false);
		assert_eq!(
			parsed["message"]["details"]["message"],
			"router 400: invalid tool arguments"
		);

		let loaded = load(&dir, "sess-error").await.unwrap();
		match &loaded.records[0] {
			SessionRecord::Error { message } => {
				assert_eq!(message, "router 400: invalid tool arguments");
			}
			other => panic!("expected Error, got {other:?}"),
		}
	}

	#[tokio::test]
	async fn compaction_emits_top_level_pi_compaction_row() {
		// Compaction rides as its own top-level pi row (not a
		// message envelope), matching pi-mono's session log
		// shape so the trace viewer renders the compaction
		// banner without us having to wrap it in a custom row.
		let tmp = tempfile::tempdir().unwrap();
		let dir = Utf8PathBuf::from_path_buf(tmp.path().to_path_buf()).unwrap();
		let header = make_test_header("sess-compaction");
		append_record(
			&dir,
			&header,
			&SessionRecord::Compaction {
				summary: "earlier turns: refactored foo into bar".into(),
				messages_compacted: 42,
				messages_kept: 12,
			},
		)
		.await
		.unwrap();
		let body = tokio::fs::read_to_string(session_path(&dir, "sess-compaction").as_std_path())
			.await
			.unwrap();
		let comp_line = body.lines().nth(1).expect("compaction line");
		let parsed: serde_json::Value = serde_json::from_str(comp_line).unwrap();
		assert_eq!(parsed["type"], "compaction");
		assert_eq!(parsed["summary"], "earlier turns: refactored foo into bar");
		assert_eq!(parsed["details"]["messages_compacted"], 42);
		assert_eq!(parsed["details"]["messages_kept"], 12);

		let loaded = load(&dir, "sess-compaction").await.unwrap();
		match &loaded.records[0] {
			SessionRecord::Compaction {
				summary,
				messages_compacted,
				messages_kept,
			} => {
				assert_eq!(summary, "earlier turns: refactored foo into bar");
				assert_eq!(*messages_compacted, 42);
				assert_eq!(*messages_kept, 12);
			}
			other => panic!("expected Compaction, got {other:?}"),
		}
	}

	#[tokio::test]
	async fn tool_result_emits_pi_tool_result_envelope() {
		let tmp = tempfile::tempdir().unwrap();
		let dir = Utf8PathBuf::from_path_buf(tmp.path().to_path_buf()).unwrap();
		let header = make_test_header("sess-tool");
		append_record(
			&dir,
			&header,
			&SessionRecord::Tool {
				tool_call_id: "call-1".into(),
				tool_name: String::new(),
				content: r#"{"stdout":"ok"}"#.into(),
				duration_ms: None,
				images: Vec::new(),
			},
		)
		.await
		.unwrap();
		append_record(
			&dir,
			&header,
			&SessionRecord::Tool {
				tool_call_id: "call-2".into(),
				tool_name: String::new(),
				content: INTERRUPTED_TOOL_RESULT_JSON.into(),
				duration_ms: None,
				images: Vec::new(),
			},
		)
		.await
		.unwrap();
		let body = tokio::fs::read_to_string(session_path(&dir, "sess-tool").as_std_path())
			.await
			.unwrap();
		let lines: Vec<&str> = body.lines().collect();
		let ok_line: serde_json::Value = serde_json::from_str(lines[1]).unwrap();
		assert_eq!(ok_line["message"]["role"], "toolResult");
		assert_eq!(ok_line["message"]["toolCallId"], "call-1");
		assert_eq!(ok_line["message"]["isError"], false);
		assert_eq!(ok_line["message"]["content"][0]["text"], r#"{"stdout":"ok"}"#);

		let err_line: serde_json::Value = serde_json::from_str(lines[2]).unwrap();
		assert_eq!(err_line["message"]["isError"], true);

		let loaded = load(&dir, "sess-tool").await.unwrap();
		match &loaded.records[0] {
			SessionRecord::Tool {
				tool_call_id,
				content,
				tool_name: _,
				duration_ms: _,
				images: _,
			} => {
				assert_eq!(tool_call_id, "call-1");
				assert_eq!(content, r#"{"stdout":"ok"}"#);
			}
			other => panic!("expected Tool, got {other:?}"),
		}
		match &loaded.records[1] {
			SessionRecord::Tool { content, .. } => {
				assert_eq!(content, INTERRUPTED_TOOL_RESULT_JSON);
			}
			other => panic!("expected Tool, got {other:?}"),
		}
	}

	#[tokio::test]
	async fn worker_detached_and_orchestrator_link_round_trip() {
		let tmp = tempfile::tempdir().unwrap();
		let dir = Utf8PathBuf::from_path_buf(tmp.path().to_path_buf()).unwrap();
		let mut header = make_test_header("sess-worker");
		header.orchestrator_session_id = Some("sess-coordinator".into());
		append_record(
			&dir,
			&header,
			&SessionRecord::WorkerDetached {
				worker_id: "w-1".into(),
			},
		)
		.await
		.unwrap();
		let loaded = load(&dir, "sess-worker").await.unwrap();
		// The header field survives the round trip (ADR 0065)…
		assert_eq!(
			loaded.header.orchestrator_session_id.as_deref(),
			Some("sess-coordinator")
		);
		// …and so does the detach record.
		assert!(matches!(
			loaded.records.as_slice(),
			[SessionRecord::WorkerDetached { worker_id }] if worker_id == "w-1"
		));
	}

	#[tokio::test]
	async fn subagent_records_round_trip_via_custom() {
		let tmp = tempfile::tempdir().unwrap();
		let dir = Utf8PathBuf::from_path_buf(tmp.path().to_path_buf()).unwrap();
		let header = make_test_header("sess-sub");
		append_record(
			&dir,
			&header,
			&SessionRecord::SubagentSpawned {
				tool_call_id: "call-1".into(),
				subagent_id: "sub-x".into(),
				target_folder: "/workspace/api".into(),
				mode: "agent".into(),
				worktree_root: None,
				// In-place worker shape (ADR 0070): the flag — not a
				// worktree_root — must survive the pi round-trip, or
				// the fleet rebuild loses the worker on restart.
				worker: true,
				detached: false,
			},
		)
		.await
		.unwrap();
		append_record(
			&dir,
			&header,
			&SessionRecord::SubagentFinished {
				subagent_id: "sub-x".into(),
				tokens_used_estimate: 1234,
				was_error: false,
				result_preview: Some("did it".into()),
			},
		)
		.await
		.unwrap();
		let loaded = load(&dir, "sess-sub").await.unwrap();
		assert_eq!(loaded.records.len(), 2);
		match &loaded.records[0] {
			SessionRecord::SubagentSpawned {
				tool_call_id,
				subagent_id,
				target_folder,
				mode,
				worktree_root,
				worker,
				detached,
			} => {
				assert_eq!(tool_call_id, "call-1");
				assert_eq!(subagent_id, "sub-x");
				assert_eq!(target_folder, "/workspace/api");
				assert_eq!(mode, "agent");
				assert_eq!(*worktree_root, None);
				assert!(*worker);
				assert!(!*detached);
			}
			other => panic!("expected SubagentSpawned, got {other:?}"),
		}
		match &loaded.records[1] {
			SessionRecord::SubagentFinished {
				subagent_id,
				tokens_used_estimate,
				was_error,
				result_preview,
			} => {
				assert_eq!(subagent_id, "sub-x");
				assert_eq!(*tokens_used_estimate, 1234);
				assert!(!*was_error);
				assert_eq!(result_preview.as_deref(), Some("did it"));
			}
			other => panic!("expected SubagentFinished, got {other:?}"),
		}
	}

	#[tokio::test]
	async fn list_sessions_skips_subagent_jsonl() {
		// Sub-agent transcripts live under per-parent subdirectories
		// (`<dir>/<parent-id>/<sub-id>.jsonl`). Listing the flat
		// directory should return only top-level sessions; the
		// subdirectory itself doesn't have the `.jsonl` extension
		// and falls through the filter.
		let tmp = tempfile::tempdir().unwrap();
		let dir = Utf8PathBuf::from_path_buf(tmp.path().to_path_buf()).unwrap();

		let parent_header = make_test_header("sess-parent");
		append_record(
			&dir,
			&parent_header,
			&SessionRecord::User {
				text: "hi".into(),
				images: Vec::new(),
				from_coordinator: false,
			},
		)
		.await
		.unwrap();

		let sub_dir = subagent_session_dir(&dir, "sess-parent");
		let mut sub_header = make_test_header("sub-child");
		sub_header.parent_session_id = Some("sess-parent".into());
		sub_header.parent_tool_call_id = Some("call-1".into());
		sub_header.subagent_mode = Some("agent".into());
		append_record(
			&sub_dir,
			&sub_header,
			&SessionRecord::User {
				text: "do thing".into(),
				images: Vec::new(),
				from_coordinator: false,
			},
		)
		.await
		.unwrap();

		let listed = list_sessions(&dir).await.unwrap();
		assert_eq!(listed.len(), 1, "list should hide sub-agent transcripts");
		assert_eq!(listed[0].id, "sess-parent");

		let found = find_subagent_session(&dir, "sub-child").await;
		assert_eq!(found, Some(session_path(&sub_dir, "sub-child")));
		let not_found = find_subagent_session(&dir, "sess-parent").await;
		assert_eq!(not_found, None);
	}

	#[tokio::test]
	async fn search_sessions_matches_transcript_text_case_insensitively() {
		let tmp = tempfile::tempdir().unwrap();
		let dir = Utf8PathBuf::from_path_buf(tmp.path().to_path_buf()).unwrap();

		let bridge = make_test_header("sess-bridge");
		append_record(
			&dir,
			&bridge,
			&SessionRecord::User {
				text: "wire the Bridge RPC into the panel".into(),
				images: Vec::new(),
				from_coordinator: false,
			},
		)
		.await
		.unwrap();

		let other = make_test_header("sess-other");
		append_record(
			&dir,
			&other,
			&SessionRecord::User {
				text: "rename the folder bar".into(),
				images: Vec::new(),
				from_coordinator: false,
			},
		)
		.await
		.unwrap();

		// Assistant-only mention in a third session (no user prompt hit).
		let assistant = make_test_header("sess-assistant");
		append_record(
			&dir,
			&assistant,
			&SessionRecord::Assistant {
				content: Some("the bridge socket lives under instance.sock".into()),
				thinking: None,
				thinking_blocks: Vec::new(),
				tool_calls: Vec::new(),
				model: None,
				stop_reason: None,
			},
		)
		.await
		.unwrap();

		// Bridge only in reasoning / tool traffic: not a hit.
		let tooling = make_test_header("sess-tooling");
		append_record(
			&dir,
			&tooling,
			&SessionRecord::Assistant {
				content: Some("looking".into()),
				thinking: Some("maybe the bridge".into()),
				thinking_blocks: Vec::new(),
				tool_calls: Vec::new(),
				model: None,
				stop_reason: None,
			},
		)
		.await
		.unwrap();
		append_record(
			&dir,
			&tooling,
			&SessionRecord::Tool {
				tool_call_id: "call-1".into(),
				tool_name: "read_file".into(),
				content: "crates/moon-bridge/src/main.rs".into(),
				duration_ms: None,
				images: Vec::new(),
			},
		)
		.await
		.unwrap();

		let mut hits = search_sessions(&dir, "BRIDGE").await.unwrap();
		hits.sort();
		assert_eq!(hits, vec!["sess-assistant".to_string(), "sess-bridge".to_string()]);

		// Empty / whitespace query filters nothing.
		assert!(search_sessions(&dir, "  ").await.unwrap().is_empty());
		// Title matches count too ("sess-other title" header).
		let title_hits = search_sessions(&dir, "sess-other title").await.unwrap();
		assert_eq!(title_hits, vec!["sess-other".to_string()]);
	}

	#[tokio::test]
	async fn delete_session_removes_subagent_subdir() {
		let tmp = tempfile::tempdir().unwrap();
		let dir = Utf8PathBuf::from_path_buf(tmp.path().to_path_buf()).unwrap();

		let parent_header = make_test_header("sess-parent");
		append_record(
			&dir,
			&parent_header,
			&SessionRecord::User {
				text: "hi".into(),
				images: Vec::new(),
				from_coordinator: false,
			},
		)
		.await
		.unwrap();
		let sub_dir = subagent_session_dir(&dir, "sess-parent");
		let mut sub_header = make_test_header("sub-child");
		sub_header.parent_session_id = Some("sess-parent".into());
		sub_header.parent_tool_call_id = Some("call-1".into());
		sub_header.subagent_mode = Some("agent".into());
		append_record(
			&sub_dir,
			&sub_header,
			&SessionRecord::User {
				text: "x".into(),
				images: Vec::new(),
				from_coordinator: false,
			},
		)
		.await
		.unwrap();

		delete(&dir, "sess-parent").await.unwrap();

		assert!(!tokio::fs::try_exists(session_path(&dir, "sess-parent").as_std_path())
			.await
			.unwrap());
		assert!(!tokio::fs::try_exists(sub_dir.as_std_path()).await.unwrap());
	}

	#[test]
	fn iso8601_utc_ms_formats_epoch_zero() {
		assert_eq!(iso8601_utc_ms(0), "1970-01-01T00:00:00.000Z");
	}

	#[test]
	fn iso8601_utc_ms_formats_known_timestamp() {
		// 2024-01-15T12:34:56.789Z (validated against an
		// independent computation).
		let ms = 1_705_322_096_789;
		assert_eq!(iso8601_utc_ms(ms), "2024-01-15T12:34:56.789Z");
	}

	#[test]
	fn split_provider_model_handles_slashed_and_plain() {
		assert_eq!(
			split_provider_model("anthropic/claude-sonnet-4.5"),
			(Some("anthropic"), "claude-sonnet-4.5")
		);
		assert_eq!(split_provider_model("local-model"), (None, "local-model"));
	}

	#[test]
	fn strip_data_url_prefix_recovers_raw_base64() {
		let (data, mime) = strip_data_url_prefix("data:image/png;base64,AAAA", "image/png");
		assert_eq!(data, "AAAA");
		assert_eq!(mime, "image/png");
		// No prefix → passthrough.
		let (data, mime) = strip_data_url_prefix("AAAA", "image/png");
		assert_eq!(data, "AAAA");
		assert_eq!(mime, "image/png");
	}

	#[test]
	fn looks_like_tool_error_detects_error_shapes() {
		assert!(looks_like_tool_error(INTERRUPTED_TOOL_RESULT_JSON));
		assert!(looks_like_tool_error(r#"{"error":"boom"}"#));
		assert!(!looks_like_tool_error(r#"{"stdout":"ok"}"#));
		assert!(!looks_like_tool_error("plain text"));
		assert!(!looks_like_tool_error(r#"{"error":"boom","stderr":""}"#));
	}

	#[test]
	fn project_slug_is_deterministic_and_disambiguates() {
		let a = Utf8PathBuf::from("/home/me/code/moon-ide");
		let b = Utf8PathBuf::from("/srv/projects/moon-ide");
		// Same path → same slug, every run.
		assert_eq!(project_slug(&a), project_slug(&a));
		// Different paths with the same basename → different
		// slugs (the FNV suffix disambiguates).
		assert_eq!(a.file_name(), b.file_name());
		assert_ne!(project_slug(&a), project_slug(&b));
	}

	fn make_tool_call(id: &str, name: &str) -> ToolCall {
		ToolCall {
			id: id.into(),
			kind: "function".into(),
			function: crate::inference::FunctionCall {
				name: name.into(),
				arguments: "{}".into(),
			},
			extra_content: None,
		}
	}

	#[test]
	fn dedupe_record_tool_call_ids_uniquifies_recycled_ids() {
		// The Kimi-via-Baseten shape: per-message `bash:0` /
		// `bash:1` counters, so the same id recurs across
		// assistant records. Each later occurrence gets a
		// suffix; each Tool record pairs with the latest prior
		// use of its original id.
		let mut records = vec![
			SessionRecord::Assistant {
				content: None,
				thinking: None,
				thinking_blocks: vec![],
				tool_calls: vec![make_tool_call("bash:0", "bash"), make_tool_call("bash:1", "bash")],
				model: None,
				stop_reason: None,
			},
			SessionRecord::Tool {
				tool_call_id: "bash:0".into(),
				tool_name: "bash".into(),
				content: "{}".into(),
				duration_ms: None,
				images: Vec::new(),
			},
			SessionRecord::Assistant {
				content: None,
				thinking: None,
				thinking_blocks: vec![],
				tool_calls: vec![make_tool_call("bash:0", "bash")],
				model: None,
				stop_reason: None,
			},
			SessionRecord::Tool {
				tool_call_id: "bash:0".into(),
				tool_name: "bash".into(),
				content: "{}".into(),
				duration_ms: None,
				images: Vec::new(),
			},
		];
		dedupe_record_tool_call_ids(&mut records);
		let SessionRecord::Assistant { tool_calls: first, .. } = &records[0] else {
			panic!()
		};
		assert_eq!(first[0].id, "bash:0");
		assert_eq!(first[1].id, "bash:1");
		let SessionRecord::Tool { tool_call_id, .. } = &records[1] else {
			panic!()
		};
		assert_eq!(tool_call_id, "bash:0");
		let SessionRecord::Assistant { tool_calls: second, .. } = &records[2] else {
			panic!()
		};
		assert_eq!(second[0].id, "bash:0-dup2");
		let SessionRecord::Tool { tool_call_id, .. } = &records[3] else {
			panic!()
		};
		assert_eq!(tool_call_id, "bash:0-dup2");
		// Post-dedupe, pairing is exact: the only orphan is
		// `bash:1` (the second call of the first batch, whose
		// result this fixture never includes). Pre-fix, both
		// later `bash:0` occurrences silently shadowed the first.
		assert_eq!(orphan_tool_call_ids(&records), vec!["bash:1".to_string()]);
	}

	#[test]
	fn dedupe_record_tool_call_ids_leaves_unique_ids_alone() {
		let mut records = vec![
			SessionRecord::Assistant {
				content: None,
				thinking: None,
				thinking_blocks: vec![],
				tool_calls: vec![make_tool_call("call-a", "bash")],
				model: None,
				stop_reason: None,
			},
			SessionRecord::Tool {
				tool_call_id: "call-a".into(),
				tool_name: "bash".into(),
				content: "{}".into(),
				duration_ms: None,
				images: Vec::new(),
			},
		];
		dedupe_record_tool_call_ids(&mut records);
		let SessionRecord::Assistant { tool_calls, .. } = &records[0] else {
			panic!()
		};
		assert_eq!(tool_calls[0].id, "call-a");
		let SessionRecord::Tool { tool_call_id, .. } = &records[1] else {
			panic!()
		};
		assert_eq!(tool_call_id, "call-a");
	}

	#[test]
	fn dedupe_record_tool_call_ids_remaps_subagent_spawned_reference() {
		let mut records = vec![
			SessionRecord::Assistant {
				content: None,
				thinking: None,
				thinking_blocks: vec![],
				tool_calls: vec![make_tool_call("task:0", "task")],
				model: None,
				stop_reason: None,
			},
			SessionRecord::SubagentSpawned {
				tool_call_id: "task:0".into(),
				subagent_id: "sub-1".into(),
				target_folder: String::new(),
				mode: "agent".into(),
				worktree_root: None,
				worker: false,
				detached: false,
			},
			SessionRecord::Assistant {
				content: None,
				thinking: None,
				thinking_blocks: vec![],
				tool_calls: vec![make_tool_call("task:0", "task")],
				model: None,
				stop_reason: None,
			},
			SessionRecord::SubagentSpawned {
				tool_call_id: "task:0".into(),
				subagent_id: "sub-2".into(),
				target_folder: String::new(),
				mode: "agent".into(),
				worktree_root: None,
				worker: false,
				detached: false,
			},
		];
		dedupe_record_tool_call_ids(&mut records);
		let SessionRecord::SubagentSpawned {
			tool_call_id,
			subagent_id,
			..
		} = &records[1]
		else {
			panic!()
		};
		assert_eq!((tool_call_id.as_str(), subagent_id.as_str()), ("task:0", "sub-1"));
		let SessionRecord::SubagentSpawned {
			tool_call_id,
			subagent_id,
			..
		} = &records[3]
		else {
			panic!()
		};
		assert_eq!((tool_call_id.as_str(), subagent_id.as_str()), ("task:0-dup2", "sub-2"));
	}

	#[test]
	fn orphan_tool_call_ids_returns_empty_when_every_call_has_a_result() {
		let records = vec![
			SessionRecord::User {
				text: "hi".into(),
				images: Vec::new(),
				from_coordinator: false,
			},
			SessionRecord::Assistant {
				content: None,
				thinking: None,
				thinking_blocks: vec![],
				tool_calls: vec![make_tool_call("call-a", "bash")],
				model: None,
				stop_reason: None,
			},
			SessionRecord::Tool {
				tool_call_id: "call-a".into(),
				tool_name: String::new(),
				content: r#"{"stdout":"ok"}"#.into(),
				duration_ms: None,
				images: Vec::new(),
			},
		];
		assert!(orphan_tool_call_ids(&records).is_empty());
	}

	#[test]
	fn orphan_tool_call_ids_finds_interrupted_tail() {
		// Common shape: user prompted, model emitted two
		// tool_calls in one Assistant message, the dispatcher
		// got through the first one and the user pressed Stop
		// before the second returned.
		let records = vec![
			SessionRecord::User {
				text: "go".into(),
				images: Vec::new(),
				from_coordinator: false,
			},
			SessionRecord::Assistant {
				content: None,
				thinking: None,
				thinking_blocks: vec![],
				tool_calls: vec![make_tool_call("call-a", "bash"), make_tool_call("call-b", "bash")],
				model: None,
				stop_reason: None,
			},
			SessionRecord::Tool {
				tool_call_id: "call-a".into(),
				tool_name: String::new(),
				content: r#"{"stdout":"a"}"#.into(),
				duration_ms: None,
				images: Vec::new(),
			},
		];
		assert_eq!(orphan_tool_call_ids(&records), vec!["call-b".to_string()]);
	}

	#[test]
	fn orphan_tool_call_ids_handles_multiple_assistant_turns() {
		// Two complete turns followed by a third orphan turn.
		// The completed turns shouldn't show up as orphans even
		// though their tool_calls came earlier in the stream.
		let records = vec![
			SessionRecord::Assistant {
				content: None,
				thinking: None,
				thinking_blocks: vec![],
				tool_calls: vec![make_tool_call("call-a", "bash")],
				model: None,
				stop_reason: None,
			},
			SessionRecord::Tool {
				tool_call_id: "call-a".into(),
				tool_name: String::new(),
				content: "{}".into(),
				duration_ms: None,
				images: Vec::new(),
			},
			SessionRecord::Assistant {
				content: None,
				thinking: None,
				thinking_blocks: vec![],
				tool_calls: vec![make_tool_call("call-b", "read_file")],
				model: None,
				stop_reason: None,
			},
			SessionRecord::Tool {
				tool_call_id: "call-b".into(),
				tool_name: String::new(),
				content: "{}".into(),
				duration_ms: None,
				images: Vec::new(),
			},
			SessionRecord::Assistant {
				content: None,
				thinking: None,
				thinking_blocks: vec![],
				tool_calls: vec![make_tool_call("call-c", "bash")],
				model: None,
				stop_reason: None,
			},
		];
		assert_eq!(orphan_tool_call_ids(&records), vec!["call-c".to_string()]);
	}

	#[test]
	fn orphan_tool_call_ids_ignores_text_only_assistant_turns() {
		// Plain "ask the model a question, get an answer back"
		// — no tool_calls anywhere. Must return empty.
		let records = vec![
			SessionRecord::User {
				text: "what time is it".into(),
				images: Vec::new(),
				from_coordinator: false,
			},
			SessionRecord::Assistant {
				content: Some("I don't know".into()),
				thinking: None,
				thinking_blocks: vec![],
				tool_calls: Vec::new(),
				model: None,
				stop_reason: None,
			},
		];
		assert!(orphan_tool_call_ids(&records).is_empty());
	}

	#[test]
	fn orphaned_ask_user_calls_resumes_a_parked_prompt() {
		// The reopen-after-quit shape: the model emitted an
		// `ask_user` call, the user never answered it, and the
		// process exited before the tool returned. The Assistant
		// record carries the call (with its args) but no `Tool`
		// record follows it — a resumable orphan.
		let records = vec![
			SessionRecord::User {
				text: "ask me".into(),
				images: Vec::new(),
				from_coordinator: false,
			},
			SessionRecord::Assistant {
				content: None,
				thinking: None,
				thinking_blocks: vec![],
				tool_calls: vec![make_tool_call("call-a", "ask_user")],
				model: None,
				stop_reason: None,
			},
		];
		let calls = orphaned_ask_user_calls(&records);
		assert_eq!(calls.len(), 1);
		assert_eq!(calls[0].id, "call-a");
		assert_eq!(calls[0].function.name, "ask_user");
	}

	#[test]
	fn orphaned_ask_user_calls_empty_when_no_orphans() {
		// A completed ask_user round-trip: the Assistant record is
		// followed by its `Tool` result. Nothing to resume.
		let records = vec![
			SessionRecord::Assistant {
				content: None,
				thinking: None,
				thinking_blocks: vec![],
				tool_calls: vec![make_tool_call("call-a", "ask_user")],
				model: None,
				stop_reason: None,
			},
			SessionRecord::Tool {
				tool_call_id: "call-a".into(),
				tool_name: String::new(),
				content: r#"{"status":"answered"}"#.into(),
				duration_ms: None,
				images: Vec::new(),
			},
		];
		assert!(orphaned_ask_user_calls(&records).is_empty());
	}

	#[test]
	fn orphaned_ask_user_calls_refuses_mixed_tail() {
		// A mixed orphan tail — one `ask_user` plus one `bash` —
		// must NOT be partially resumed: re-running `bash` would
		// have side effects we can't safely replay. Fall back to
		// the interrupted-result path (empty here = "no resumable
		// calls"; the caller treats the ids as plain orphans).
		let records = vec![SessionRecord::Assistant {
			content: None,
			thinking: None,
			thinking_blocks: vec![],
			tool_calls: vec![make_tool_call("call-a", "ask_user"), make_tool_call("call-b", "bash")],
			model: None,
			stop_reason: None,
		}];
		assert!(orphaned_ask_user_calls(&records).is_empty());
	}

	#[test]
	fn empty_shell_assistant_row_drops_on_load() {
		// An assistant envelope written by an older runner that
		// landed `{"role":"assistant","content":[]}` on disk
		// after the provider bailed mid-stream. Reinflating one
		// into `ChatMessage::Assistant { content: None, tool_calls:
		// [] }` poisons the next prompt on Anthropic (`text
		// content blocks must contain non-whitespace text`).
		// The load path must drop it so reopened sessions stay
		// sendable.
		let envelope = serde_json::json!({
			"type": "message",
			"message": {
				"role": "assistant",
				"content": [],
				"provider": "anthropic",
				"model": "claude-sonnet-4.5",
				"usage": { "input": 100, "output": 0, "totalTokens": 100 },
			},
		});
		let records = pi_wire_to_records(&envelope);
		// Drop the assistant row, keep the usage block.
		assert_eq!(records.len(), 1);
		assert!(matches!(records[0], SessionRecord::Usage { .. }));
	}

	#[test]
	fn whitespace_only_assistant_row_drops_on_load() {
		// Same shape, but the empty shell came back as a single
		// whitespace text block instead of `content: []`. Anthropic
		// rejects both the same way; the load path treats them
		// identically.
		let envelope = serde_json::json!({
			"type": "message",
			"message": {
				"role": "assistant",
				"content": [{ "type": "text", "text": "   \n\t" }],
			},
		});
		let records = pi_wire_to_records(&envelope);
		assert!(records.is_empty(), "expected drop, got {records:?}");
	}

	#[test]
	fn assistant_with_only_tool_calls_survives_load() {
		// Tool-only assistant turns (no text, no thinking) are
		// legitimate and must keep round-tripping. Only the
		// fully-empty shell gets dropped.
		let envelope = serde_json::json!({
			"type": "message",
			"message": {
				"role": "assistant",
				"content": [{
					"type": "toolCall",
					"id": "call-1",
					"name": "bash",
					"arguments": { "command": "ls" },
				}],
			},
		});
		let records = pi_wire_to_records(&envelope);
		assert_eq!(records.len(), 1);
		match &records[0] {
			SessionRecord::Assistant {
				content,
				thinking,
				thinking_blocks: _,
				tool_calls,
				model,
				stop_reason: _,
			} => {
				assert!(content.is_none());
				assert!(thinking.is_none());
				assert_eq!(tool_calls.len(), 1);
				assert_eq!(tool_calls[0].id, "call-1");
				assert!(model.is_none());
			}
			other => panic!("expected Assistant, got {other:?}"),
		}
	}

	#[test]
	fn assistant_model_stamp_round_trips_through_pi_wire() {
		// The runner stamps `provider/model` (e.g.
		// `anthropic/claude-sonnet-4.5`) into the record. Pi-mono
		// renders it as separate `provider` + `model` fields on
		// the assistant envelope; on reload we glue them back
		// together. End-to-end: the value the runner persisted
		// is the value the next load reconstructs.
		let header = make_test_header("sess-model-stamp");
		let record = SessionRecord::Assistant {
			content: Some("hello".into()),
			thinking: None,
			thinking_blocks: vec![],
			tool_calls: Vec::new(),
			model: Some("anthropic/claude-sonnet-4.5".into()),
			stop_reason: None,
		};
		let wire = record_to_pi_wire(&record, &header, 0);
		// Sanity: pi envelope split the stamp into the conventional fields.
		let msg = wire.get("message").unwrap();
		assert_eq!(msg.get("provider").and_then(|v| v.as_str()), Some("anthropic"));
		assert_eq!(msg.get("model").and_then(|v| v.as_str()), Some("claude-sonnet-4.5"));
		// Round-trip back through the loader.
		let records = pi_wire_to_records(&wire);
		match &records[0] {
			SessionRecord::Assistant { model, .. } => {
				assert_eq!(model.as_deref(), Some("anthropic/claude-sonnet-4.5"));
			}
			other => panic!("expected Assistant, got {other:?}"),
		}
	}

	#[test]
	fn pi_wire_stamps_timestamps_tool_name_and_stop_reason() {
		// Schema 3 picked up pi's per-line / per-message field
		// additions. Pin them on the wire shape: an ISO-8601
		// `timestamp` on the envelope, a Unix-ms `timestamp` inside
		// the message, `stopReason` on the assistant message, and
		// `toolName` on the tool-result message.
		let header = make_test_header("sess-v3-fields");
		let ts: i64 = 1_700_000_000_123;

		let assistant = SessionRecord::Assistant {
			content: Some("done".into()),
			thinking: None,
			thinking_blocks: vec![],
			tool_calls: Vec::new(),
			model: Some("anthropic/claude-sonnet-4.5".into()),
			stop_reason: Some("toolUse".into()),
		};
		let wire = record_to_pi_wire(&assistant, &header, ts);
		assert_eq!(
			wire.get("timestamp").and_then(|v| v.as_str()),
			Some("2023-11-14T22:13:20.123Z"),
			"envelope carries the ISO-8601 timestamp"
		);
		let msg = wire.get("message").unwrap();
		assert_eq!(
			msg.get("timestamp").and_then(|v| v.as_i64()),
			Some(ts),
			"message carries the Unix-ms timestamp"
		);
		assert_eq!(msg.get("stopReason").and_then(|v| v.as_str()), Some("toolUse"));
		// stopReason survives the reload round-trip.
		match &pi_wire_to_records(&wire)[0] {
			SessionRecord::Assistant { stop_reason, .. } => {
				assert_eq!(stop_reason.as_deref(), Some("toolUse"));
			}
			other => panic!("expected Assistant, got {other:?}"),
		}

		let tool = SessionRecord::Tool {
			tool_call_id: "call-1".into(),
			tool_name: "read_file".into(),
			content: r#"{"ok":true}"#.into(),
			duration_ms: Some(1234),
			images: Vec::new(),
		};
		let wire = record_to_pi_wire(&tool, &header, ts);
		let msg = wire.get("message").unwrap();
		assert_eq!(msg.get("toolName").and_then(|v| v.as_str()), Some("read_file"));
		assert_eq!(msg.get("durationMs").and_then(|v| v.as_u64()), Some(1234));
		match &pi_wire_to_records(&wire)[0] {
			SessionRecord::Tool {
				tool_name, duration_ms, ..
			} => {
				assert_eq!(tool_name, "read_file");
				assert_eq!(*duration_ms, Some(1234));
			}
			other => panic!("expected Tool, got {other:?}"),
		}
	}

	#[test]
	fn tool_images_round_trip_through_pi_wire() {
		// A tool result carrying an image persists the pixels as
		// pi `image` content blocks (not as base64 in the text)
		// and a reload rebuilds the typed attachment, so a
		// reopened session re-sends the screenshot to the model.
		use crate::inference::ImageAttachment;
		let header = make_test_header("sess-tool-img");
		let ts = 1_700_000_000_000i64;
		let record = SessionRecord::Tool {
			tool_call_id: "call-9".into(),
			tool_name: "mcp_call".into(),
			content: r#"{"content":"[image/png image attached — ~1 kB]"}"#.into(),
			duration_ms: None,
			images: vec![ImageAttachment {
				data_url: "data:image/png;base64,QUJD".into(),
				mime: "image/png".into(),
			}],
		};
		let wire = record_to_pi_wire(&record, &header, ts);
		let msg = wire.get("message").unwrap();
		let blocks = msg.get("content").and_then(|v| v.as_array()).unwrap();
		assert_eq!(blocks.len(), 2, "text + image blocks");
		assert_eq!(blocks[1].get("type").and_then(|v| v.as_str()), Some("image"));
		assert_eq!(blocks[1].get("mimeType").and_then(|v| v.as_str()), Some("image/png"));
		assert_eq!(blocks[1].get("data").and_then(|v| v.as_str()), Some("QUJD"));

		match &pi_wire_to_records(&wire)[0] {
			SessionRecord::Tool { images, content, .. } => {
				assert_eq!(images.len(), 1);
				assert_eq!(images[0].data_url, "data:image/png;base64,QUJD");
				assert_eq!(images[0].mime, "image/png");
				assert_eq!(content, r#"{"content":"[image/png image attached — ~1 kB]"}"#);
			}
			other => panic!("expected Tool, got {other:?}"),
		}
	}

	#[test]
	fn signed_thinking_blocks_round_trip_through_pi_wire() {
		// A reopened session that was mid-tool-loop on a thinking
		// model must replay the signed/redacted reasoning blocks
		// verbatim, or the next round-trip 400s. Pin the persist →
		// reload round-trip end-to-end.
		use crate::inference::ThinkingBlock;
		let header = make_test_header("sess-thinking");
		let record = SessionRecord::Assistant {
			content: None,
			thinking: Some("let me think".into()),
			thinking_blocks: vec![
				ThinkingBlock::Thinking {
					thinking: "let me think".into(),
					signature: "sig-xyz".into(),
				},
				ThinkingBlock::RedactedThinking { data: "opaque".into() },
			],
			tool_calls: vec![ToolCall {
				id: "toolu_1".into(),
				kind: "function".into(),
				function: crate::inference::FunctionCall {
					name: "bash".into(),
					arguments: r#"{"cmd":"ls"}"#.into(),
				},
				extra_content: None,
			}],
			model: Some("anthropic/claude-fable-5".into()),
			stop_reason: None,
		};
		let wire = record_to_pi_wire(&record, &header, 0);
		let records = pi_wire_to_records(&wire);
		match &records[0] {
			SessionRecord::Assistant { thinking_blocks, .. } => {
				assert_eq!(thinking_blocks.len(), 2, "both reasoning blocks survive reload");
				assert!(
					matches!(&thinking_blocks[0], ThinkingBlock::Thinking { signature, .. } if signature == "sig-xyz"),
					"signed thinking block preserves its signature"
				);
				assert!(
					matches!(&thinking_blocks[1], ThinkingBlock::RedactedThinking { data } if data == "opaque"),
					"redacted block preserves its opaque data"
				);
			}
			other => panic!("expected Assistant, got {other:?}"),
		}
	}

	#[test]
	fn plain_summary_thinking_does_not_round_trip_as_replayable_block() {
		// Non-Anthropic providers (or legacy rows) carry only a
		// human-readable `thinking` string with no signature. That
		// must NOT reconstruct into a replayable `ThinkingBlock` —
		// there's no signature to replay, and emitting one would 400.
		let header = make_test_header("sess-plain-thinking");
		let record = SessionRecord::Assistant {
			content: Some("the answer".into()),
			thinking: Some("some reasoning".into()),
			thinking_blocks: vec![],
			tool_calls: Vec::new(),
			model: Some("hf/deepseek".into()),
			stop_reason: None,
		};
		let wire = record_to_pi_wire(&record, &header, 0);
		let records = pi_wire_to_records(&wire);
		match &records[0] {
			SessionRecord::Assistant {
				thinking,
				thinking_blocks,
				..
			} => {
				assert_eq!(thinking.as_deref(), Some("some reasoning"));
				assert!(
					thinking_blocks.is_empty(),
					"summary-only thinking carries no replayable block"
				);
			}
			other => panic!("expected Assistant, got {other:?}"),
		}
	}

	/// Build a two-turn transcript on disk and return its dir +
	/// header. Turn 1: user "first" → assistant. Turn 2: user
	/// "second" → assistant. Used by the revert tests below.
	async fn make_two_turn_session(id: &str) -> (tempfile::TempDir, Utf8PathBuf, SessionHeader) {
		let tmp = tempfile::tempdir().unwrap();
		let dir = Utf8PathBuf::from_path_buf(tmp.path().to_path_buf()).unwrap();
		let header = make_test_header(id);
		for (user, assistant) in [("first", "reply-1"), ("second", "reply-2")] {
			append_record(
				&dir,
				&header,
				&SessionRecord::User {
					text: user.into(),
					images: Vec::new(),
					from_coordinator: false,
				},
			)
			.await
			.unwrap();
			append_record(
				&dir,
				&header,
				&SessionRecord::Assistant {
					content: Some(assistant.into()),
					thinking: None,
					thinking_blocks: vec![],
					tool_calls: Vec::new(),
					model: None,
					stop_reason: None,
				},
			)
			.await
			.unwrap();
		}
		(tmp, dir, header)
	}

	#[tokio::test]
	async fn truncate_before_user_record_drops_second_turn() {
		let (_tmp, dir, header) = make_two_turn_session("sess-revert").await;
		// Revert to the second user message (ordinal 1): keep
		// turn 1 (user + assistant), drop turn 2.
		let result = truncate_before_user_record(&dir, &header, 1).await.unwrap();
		assert_eq!(result.dropped_text, "second");
		assert_eq!(result.surviving.len(), 2);

		let reloaded = load(&dir, "sess-revert").await.unwrap();
		assert_eq!(reloaded.records.len(), 2);
		assert!(matches!(&reloaded.records[0], SessionRecord::User { text, .. } if text == "first"));
		assert!(
			matches!(&reloaded.records[1], SessionRecord::Assistant { content, .. } if content.as_deref() == Some("reply-1"))
		);
		// Header is preserved verbatim.
		assert_eq!(reloaded.header.id, "sess-revert");
	}

	#[tokio::test]
	async fn truncate_before_user_record_first_message_empties_transcript() {
		let (_tmp, dir, header) = make_two_turn_session("sess-revert-all").await;
		let result = truncate_before_user_record(&dir, &header, 0).await.unwrap();
		assert_eq!(result.dropped_text, "first");
		assert!(result.surviving.is_empty());

		let reloaded = load(&dir, "sess-revert-all").await.unwrap();
		assert!(reloaded.records.is_empty());
		// The file still exists with just its header line, so a
		// subsequent send appends rather than re-writing a header.
		assert!(
			tokio::fs::try_exists(session_path(&dir, "sess-revert-all").as_std_path())
				.await
				.unwrap()
		);
	}

	#[tokio::test]
	async fn truncate_before_user_record_rejects_out_of_range() {
		let (_tmp, dir, header) = make_two_turn_session("sess-revert-oob").await;
		// Only 2 user messages (ordinals 0, 1); ordinal 2 is out
		// of range.
		let err = truncate_before_user_record(&dir, &header, 2).await.unwrap_err();
		assert!(matches!(err, CoderError::Internal(_)), "got {err:?}");
		// The transcript is untouched on the error path.
		let reloaded = load(&dir, "sess-revert-oob").await.unwrap();
		assert_eq!(reloaded.records.len(), 4);
	}

	#[test]
	fn a_header_from_the_coordinator_mode_days_still_loads() {
		let header = make_test_header("sess-old-coord");
		let mut json: serde_json::Value = serde_json::to_value(&header).unwrap();
		json["mode"] = serde_json::json!("coordinator");
		let back: SessionHeader = serde_json::from_value(json).unwrap();
		assert_eq!(back.id, "sess-old-coord");
		assert!(!serde_json::to_string(&back).unwrap().contains("\"mode\""));
	}

	#[test]
	fn a_tool_call_keeps_its_provider_data_on_disk() {
		let call = ToolCall {
			id: "c1".into(),
			kind: "function".into(),
			function: crate::inference::FunctionCall {
				name: "read_file".into(),
				arguments: "{}".into(),
			},
			extra_content: Some(serde_json::json!({ "google": { "thought_signature": "sig==" } })),
		};
		let block = pi_tool_call_block(&call);
		let msg = serde_json::json!({ "role": "assistant", "content": [block] });
		let records = parse_pi_assistant(&msg);
		let Some(SessionRecord::Assistant { tool_calls, .. }) = records.first() else {
			panic!("expected an assistant record, got {records:?}");
		};
		assert_eq!(tool_calls[0].extra_content, call.extra_content);
	}

	#[test]
	fn opaque_reasoning_is_kept_on_disk_beside_the_readable_thinking() {
		let header = make_test_header("sess-opaque");
		let details = crate::inference::ThinkingBlock::ReasoningDetails {
			items: vec![serde_json::json!({ "type": "reasoning.encrypted", "data": "sig==" })],
		};
		let msg = pi_assistant_message(
			Some("done"),
			Some("thought about it"),
			std::slice::from_ref(&details),
			&[],
			&header,
			None,
			None,
		);
		let records = parse_pi_assistant(&msg);
		let Some(SessionRecord::Assistant {
			thinking,
			thinking_blocks,
			..
		}) = records.first()
		else {
			panic!("expected an assistant record, got {records:?}");
		};
		assert_eq!(thinking.as_deref(), Some("thought about it"));
		assert_eq!(thinking_blocks, &vec![details]);
	}

	#[tokio::test]
	async fn parked_notes_ride_the_header_and_survive_a_reload() {
		let tmp = tempfile::tempdir().unwrap();
		let dir = Utf8PathBuf::from_path_buf(tmp.path().to_path_buf()).unwrap();
		let mut header = make_test_header("sess-notes");
		append_record(
			&dir,
			&header,
			&SessionRecord::User {
				text: "hi".into(),
				images: Vec::new(),
				from_coordinator: false,
			},
		)
		.await
		.unwrap();
		header.notes = vec![SessionNote {
			id: "n1".into(),
			text: "run the full suite after the refactor".into(),
		}];
		append_header(&dir, &header).await.unwrap();
		let loaded = load(&dir, "sess-notes").await.unwrap();
		assert_eq!(loaded.header.notes, header.notes);
		assert_eq!(loaded.records.len(), 1, "a note is not a record");
	}
}
