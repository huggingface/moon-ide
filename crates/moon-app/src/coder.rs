//! Commands wrapping `moon-coder`. Loop events stream out on the
//! `coder:event` channel.

use camino::Utf8PathBuf;
use moon_coder::{
	AttachWorkerOutcome, CoderHandle, CoderStatus, DeviceCode, DisconnectWorkerOutcome, FleetMember, HfIdentity,
	ImageAttachment, PromptResponse, RerunToolOutcome, RevertedMessage, SessionSummary, UnqueuedSteer, WorkerLinkState,
};
use moon_core::app_state as app_state_store;
use moon_core::session as core_session;
use moon_protocol::coder_hub::{CoderHubBucket, HubNamespace, HubUploadAllSummary};
use moon_protocol::coder_mcp::{McpServerConfig, McpServerStatus};
use moon_protocol::coder_models::{
	ChatGptAccount, ChatGptDeviceCode, CoderModelSettings, CoderProviderConfig, CoderProviderLock, OpenRouterCredits,
	ProviderModelSummary, ProviderProbeResult, RouterModel,
};
use moon_protocol::coder_slack::{SlackConnection, SlackStatus, SlackWriteChannel};
use moon_protocol::MoonError;
use serde::Deserialize;

use std::sync::Arc;

use crate::events::EventSink;
use crate::AppCore;

/// Channel name the loop's events are emitted on. The frontend
/// listens via `getCurrent().listen('coder:event', ...)`. Mirrored in
/// `src/lib/coder.svelte.ts`.
pub const CODER_EVENT_CHANNEL: &str = "coder:event";

/// Spawn the long-running task that re-broadcasts the coder's
/// in-process broadcast channel onto the event sink. Called once
/// at app startup; the task lives for the entire process lifetime.
pub fn spawn_event_pump(events: Arc<dyn EventSink>, coder: CoderHandle) {
	let mut rx = coder.subscribe();
	tokio::spawn(async move {
		loop {
			match rx.recv().await {
				Ok(event) => {
					crate::events::emit(events.as_ref(), CODER_EVENT_CHANNEL, &event);
				}
				Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
					// Rare, since we sized the channel generously.
					// Logged so a flood is visible without crashing the
					// pump — the frontend resyncs from `coder_status`
					// on its next mount.
					tracing::warn!(missed = n, "coder event pump lagged");
				}
				Err(tokio::sync::broadcast::error::RecvError::Closed) => {
					tracing::info!("coder event channel closed; pump exiting");
					break;
				}
			}
		}
	});
}

/// Snapshot the coder's auth + busy state. Polled by the panel on
/// mount so reopens land in the right shape.
pub async fn coder_status(app: &AppCore) -> Result<CoderStatus, MoonError> {
	app.coder.status().await.map_err(MoonError::from)
}

/// Fetch the cached "Bound folders" description for `folder`
/// (absolute path matching `WorkspaceFolder.path`). Returns
/// `None` when the cache is cold or stale — the runner kicks off
/// regeneration on its next turn, and a `folder_summary_ready`
/// event will fire when it finishes. Used by the project bar
/// tooltip and sub-agent picker preview.
pub async fn coder_folder_summary(app: &AppCore, folder: String) -> Result<Option<String>, MoonError> {
	Ok(app.coder.folder_summary(&folder).await)
}

/// Kick off the HF device flow. Returns the user/device code pair
/// immediately. The frontend opens `verification_uri_complete` in
/// the system browser then calls [`coder_poll_device_code`] to wait
/// for the consent screen.
pub async fn coder_start_device_flow(app: &AppCore) -> Result<DeviceCode, MoonError> {
	app.coder.start_device_flow().await.map_err(MoonError::from)
}

/// Poll the token endpoint until the user approves / denies. Returns
/// the freshly-fetched [`HfIdentity`] on success. The future blocks
/// until completion; the frontend awaits with the modal still open.
pub async fn coder_poll_device_code(app: &AppCore, code: DeviceCode) -> Result<HfIdentity, MoonError> {
	app.coder.poll_device_code(code).await.map_err(MoonError::from)
}

/// Drop the keyring entry + the in-memory session. Idempotent.
pub async fn coder_sign_out(app: &AppCore) -> Result<(), MoonError> {
	app.coder.sign_out().await.map_err(MoonError::from)
}

/// Send one user message and start a turn. Non-blocking — the future
/// resolves once the turn has been spawned, then events stream over
/// the `coder:event` channel. Errors here mean the turn never
/// started (no auth, already-running turn, etc.).
///
/// Pins `last_session_by_folder` to the session the send landed in.
/// Two reasons:
///
/// 1. `new_session` doesn't persist a pointer — empty sessions
///    aren't on disk yet, so there's no id worth remembering until
///    the first record lands. Without this nudge, "create new
///    session → send → quit" leaves the pointer on whichever
///    previous session the user had open, and the next launch
///    hydrates the wrong transcript.
/// 2. If the previous pointer was stale (session deleted out-of-
///    band), `persist_last_session` here overwrites it. Combined
///    with the silent fall-through in `coder.svelte.ts`'
///    `#hydrateSession`, that turns the "host error: Aucun
///    fichier ou dossier de ce nom" stuck-error-row failure mode
///    into a self-healing one — the first send after a relaunch
///    refreshes the pointer for next time.
///
/// The pointer key + session id come from the `SendTarget` the
/// send itself resolved — **not** from re-reading the active folder
/// after the await. A user who hits Enter and immediately switches
/// projects would otherwise pin the message's session under the new
/// folder's key and leave the sending folder's pointer stale, so
/// switching back later landed on an older session.
///
/// `persist_last_session` is a cheap no-op when the pointer
/// already matches, so we don't bother gating it on "is the
/// pointer stale".
///
/// `session_id` is the session the panel's composer is bound to
/// (ADR 0066). Routing by id — instead of "the backend's visible
/// session" — closes the window where a send races an in-flight
/// `coder_open_session` (the backend pointer still names the
/// previous session while the panel already shows the new one) and
/// the persistent desync a *failed* open leaves behind. `None` (no
/// visible session yet — fresh folder) falls back to the visible-
/// session resolution, which mints a blank session on first use.
pub async fn coder_send(
	app: &AppCore,
	text: String,
	images: Vec<ImageAttachment>,
	session_id: Option<String>,
) -> Result<(), MoonError> {
	let target = match session_id {
		Some(id) => app.coder.send_to_as_user(&id, text, images).await,
		None => app.coder.send(text, images).await,
	}
	.map_err(MoonError::from)?;
	persist_last_session(&app.config_dir, target.pointer_key(), Some(target.session_id.clone())).await;
	Ok(())
}

/// Suggest a kebab-cased branch name based on the user's draft
/// commit message and the active folder's `git diff HEAD --stat`
/// summary. Used by the SCM panel's "Commit to new branch…" form
/// to populate the branch input. Falls back to an error string
/// the panel surfaces verbatim when the model is unreachable —
/// the user can still type a name manually.
pub async fn coder_suggest_branch_name(app: &AppCore, message: String) -> Result<String, MoonError> {
	let entry = app.workspaces.require_active_folder().await?;
	let diff = entry.host.git_diff_summary().await.unwrap_or_default();
	app
		.coder
		.suggest_branch_name(&message, &diff)
		.await
		.map_err(MoonError::from)
}

/// Suggest a one-line commit subject from the active folder's
/// `git diff HEAD` patch (capped to ~64 KB upstream) and whatever
/// the user has already typed in the composer. Used by the SCM
/// panel's sparkle button inset on the commit textarea. Errors
/// surface verbatim through the panel as a flash toast — the user
/// can still type the message manually.
pub async fn coder_suggest_commit_message(app: &AppCore, message: String) -> Result<String, MoonError> {
	let entry = app.workspaces.require_active_folder().await?;
	let diff = entry.host.git_diff_patch().await.unwrap_or_default();
	app
		.coder
		.suggest_commit_message(&message, &diff)
		.await
		.map_err(MoonError::from)
}

/// Translate a natural-language `request` into a single shell
/// command for a terminal's `Ctrl+K` prompt. `target_kind` is the
/// terminal's shell (`"host"` / `"container"`) and `cwd` its
/// working directory — passed from the frontend since the
/// terminal supervisor, not the workspace, owns that app. We
/// fold in the active folder's git branch + local branch names so
/// the model can resolve references like "the feat branch" or
/// "rebase onto main". The result is prefilled into the PTY line
/// (not executed); the user reviews it and presses Enter. Errors
/// surface verbatim through a terminal flash — the user can still
/// type the command manually.
pub async fn coder_suggest_terminal_command(
	app: &AppCore,
	request: String,
	target_kind: String,
	cwd: String,
) -> Result<String, MoonError> {
	let mut ctx = moon_coder::TerminalCommandContext {
		shell_kind: target_kind,
		cwd,
		..Default::default()
	};
	// Git context is best-effort: a non-git folder (or no active
	// folder at all) just means the model gets less to work with,
	// not a hard error — a Ctrl+K request might be a plain `ls`.
	if let Ok(entry) = app.workspaces.require_active_folder().await {
		if let Ok(branch) = entry.host.git_branch().await {
			ctx.git_branch = branch.name.unwrap_or_default();
		}
		if let Ok(branches) = entry.host.git_local_branches().await {
			ctx.git_branches = branches.join("\n");
		}
	}
	app
		.coder
		.suggest_terminal_command(&request, &ctx)
		.await
		.map_err(MoonError::from)
}

/// Cancel the **active folder's** running turn, if any.
/// Background turns running in other folders are left alone — the
/// user has to switch to them and stop manually if they want
/// (per the multi-session "agents keep running per project"
/// contract). Async because resolving the active folder + its
/// `FolderSession` map entry needs `await`.
pub async fn coder_abort(app: &AppCore) -> Result<(), MoonError> {
	app.coder.abort().await;
	Ok(())
}

/// Stop the background work that would wake a session — running
/// sub-agents and `notify` processes. The second Esc and the active
/// strip's "stop all" (ADR 0102). `None` = the visible session.
pub async fn coder_stop_background(app: &AppCore, session_id: Option<String>) -> Result<(), MoonError> {
	app.coder.stop_background(session_id.as_deref()).await;
	Ok(())
}

/// An image a coder reply embeds (`![](path)`), as a data URL —
/// resolved where the agent's `bash` runs, so container `/tmp` paths
/// work too.
pub async fn coder_read_image(app: &AppCore, path: String) -> Result<String, MoonError> {
	app.coder.read_image_data_url(&path).await.map_err(MoonError::from)
}

/// A session's running `notify` processes, for the active strip.
pub async fn coder_active_background_processes(
	app: &AppCore,
	session_id: String,
) -> Result<Vec<moon_coder::tools::ActiveProcess>, MoonError> {
	Ok(app.coder.active_background_processes(&session_id).await)
}

/// "Go now" on a previously-queued steer — the button on the
/// muted "queued" row in the transcript. Cancels the running turn
/// and lets the spawn loop drain the steer into a fresh turn.
/// Returns `false` (no-op) when `id` no longer matches a queued
/// steer — the runner already drained it at its last iteration
/// top.
pub async fn coder_drain_steer_now(app: &AppCore, id: String) -> Result<bool, MoonError> {
	Ok(app.coder.drain_steer_now(&id).await)
}

/// Pop a previously-queued steer (a `send` issued while a turn
/// was already running, sitting in `pending_steers`) by id and
/// return its `text` + `images` so the panel can repopulate the
/// composer. Returns `None` when the id no longer matches a
/// queued steer — by the time the user pressed `Up`, the runner
/// drained the queue at the top of the next iteration. Bound to
/// `ArrowUp` on an empty composer in the panel.
pub async fn coder_unqueue_steer(app: &AppCore, id: String) -> Result<Option<UnqueuedSteer>, MoonError> {
	Ok(app.coder.unqueue_steer(&id).await)
}

/// Send a message to a sub-agent from the pop-out composer.
/// Running → queues a mid-flight steer (the queued row lands via a
/// wrapped `user_message` event; the text reaches the model at the
/// sub-agent's next iteration top). Finished → resumes the
/// sub-agent with the text as a follow-up user message, without
/// involving the parent agent. Returns `false` when there's
/// nothing to continue (unknown id / no transcript on disk) — the
/// panel keeps the draft.
pub async fn coder_continue_subagent(app: &AppCore, subagent_id: String, text: String) -> Result<bool, MoonError> {
	Ok(app.coder.continue_subagent(&subagent_id, text).await?)
}

/// Stop one running sub-agent (the pop-out's stop button). Cancels
/// only that sub-agent's token — the parent turn and sibling
/// sub-agents keep running. Returns `false` when nothing is
/// running under that id.
pub async fn coder_abort_subagent(app: &AppCore, subagent_id: String) -> Result<bool, MoonError> {
	Ok(app.coder.abort_subagent(&subagent_id))
}

/// Resolve an in-flight `ask_user` prompt on the active folder's
/// visible session with the user's structured per-question answers.
/// `call_id` is the tool-call id the panel saw on the prompt's
/// `tool_call` event. Returns `false` (no-op) when there's no
/// matching parked prompt — the user already skipped it by sending a
/// composer message, the turn aborted, or the id is stale. Either
/// way the row settles off the `tool_result` event. The user can
/// always skip the prompt entirely by just sending a normal message
/// instead of answering — that path runs through `coder_send`.
pub async fn coder_respond_to_prompt(
	app: &AppCore,
	call_id: String,
	response: PromptResponse,
) -> Result<bool, MoonError> {
	Ok(app.coder.respond_to_prompt(&call_id, response).await)
}

/// Revert the active folder's visible session to just before its
/// `user_ordinal`-th user message (0-based, in transcript order),
/// dropping that message and everything after it from both disk
/// and the in-memory chat history. Returns the dropped prompt so
/// the panel's "edit & resend" can prefill the composer; a plain
/// "revert to here" ignores the payload. The backend re-emits the
/// trimmed transcript on the `coder:event` channel via the
/// `open_session` reload path, so the panel rebuilds its rows from
/// those events rather than from the return value. Refuses while a
/// turn is in flight.
pub async fn coder_revert_to_message(app: &AppCore, user_ordinal: usize) -> Result<RevertedMessage, MoonError> {
	app.coder.revert_to_message(user_ordinal).await.map_err(MoonError::from)
}

/// Replay the active folder's visible session from its
/// `user_ordinal`-th user message (0-based, transcript order):
/// truncate to just before that message (the same rewrite as
/// `coder_revert_to_message`) and immediately re-send the dropped
/// prompt verbatim. The "re-run this turn" gesture — edit-and-resend
/// without the composer round-trip. Auth-gates before the truncation
/// so a signed-out replay fails clean without rewriting the JSONL.
/// Refused while a turn is in flight. The trimmed transcript replays
/// on `coder:event` (via the `coder_revert_to_message` reload), then
/// the new turn's events stream as a normal send.
pub async fn coder_replay_from_message(app: &AppCore, user_ordinal: usize) -> Result<(), MoonError> {
	app
		.coder
		.replay_from_message(user_ordinal)
		.await
		.map_err(MoonError::from)
}

/// Resume the active folder's visible session from the assistant
/// message that issued `tool_call_id`: truncate the session to keep
/// everything up to and including that assistant message, drop its
/// tool results and everything after, then re-dispatch the kept
/// assistant's tool calls against the current workspace and continue
/// the turn loop. The "resume the tool-loop from this checkpoint"
/// gesture — the model isn't re-prompted for that round-trip; its
/// existing tool calls execute fresh and the loop continues with the
/// new results in context. Anchored on the persisted tool-call id
/// rather than a counted ordinal — the panel's visible-row count and
/// the backend's record count drift on tool-only assistant records
/// (a bare call with no prose renders tool rows but no assistant
/// row), which once swallowed ~40 messages of a coordinator session.
/// Auth-gates before the truncation. Refused while a turn is in
/// flight. The trimmed transcript replays on `coder:event` (via the
/// reload), then the re-dispatched tool calls stream as normal
/// `tool_call` / `tool_result` events.
pub async fn coder_resume_from_tool_call(app: &AppCore, tool_call_id: String) -> Result<(), MoonError> {
	app
		.coder
		.resume_from_tool_call(&tool_call_id)
		.await
		.map_err(MoonError::from)
}

/// Re-run the round-trip that failed in the active folder's visible
/// session — the retry affordance on a trailing error row. Nothing is
/// truncated: the error stays in the transcript and on disk, and the
/// retry's output appends below it. Auth-gates, refused while a turn
/// is in flight, and errors when the session has no messages to
/// retry against.
pub async fn coder_retry_last_turn(app: &AppCore) -> Result<(), MoonError> {
	app.coder.retry_last_turn().await.map_err(MoonError::from)
}

/// Manually reapply a recorded `write_file` / `edit_file` tool
/// call from the active folder's visible session. The recovery
/// affordance behind the per-row "re-apply" control: a user who
/// reset or clobbered a file can put the agent's edit back without
/// re-running the turn. Pure side-effect — the transcript and
/// JSONL are untouched. Errors when `tool_call_id` isn't a
/// reapplyable call (unknown id, a non-write tool) or when the
/// dispatch itself fails (e.g. an `edit_file` whose `find` no
/// longer matches the current file).
pub async fn coder_rerun_tool_call(app: &AppCore, tool_call_id: String) -> Result<RerunToolOutcome, MoonError> {
	app.coder.rerun_tool_call(tool_call_id).await.map_err(MoonError::from)
}

/// List persisted sessions for the active workspace folder. Empty
/// when the folder has none — including when no folder is active.
pub async fn coder_list_sessions(app: &AppCore) -> Result<Vec<SessionSummary>, MoonError> {
	app.coder.list_sessions().await.map_err(MoonError::from)
}

/// Session ids in the active folder with a turn currently in
/// flight. The panel reconciles its per-session "running" pips
/// from this on every sessions-list refresh — the pips are
/// otherwise purely event-driven, which misses turns that were
/// already running before the panel hydrated (a coordinator's
/// workers spawned while the user was elsewhere, a webview
/// reload, a lagged event pump).
pub async fn coder_running_sessions(app: &AppCore) -> Result<Vec<String>, MoonError> {
	Ok(app.coder.running_sessions_in(None).await)
}

/// Search the active folder's persisted sessions for a
/// case-insensitive substring across titles and transcript text
/// (user prompts, assistant text/thinking, tool calls/results).
/// Returns matching session ids; the panel filters its
/// already-loaded list client-side. Empty query → empty result.
pub async fn coder_search_sessions(app: &AppCore, query: String) -> Result<Vec<String>, MoonError> {
	app.coder.search_sessions(&query).await.map_err(MoonError::from)
}

/// Snapshot of the active in-memory session, if any. `None` for a
/// blank session — the panel uses this to decide between "show
/// the sessions list" and "show this session's transcript" on
/// mount.
pub async fn coder_active_session(app: &AppCore) -> Result<Option<SessionSummary>, MoonError> {
	Ok(app.coder.active_session().await)
}

/// The last-opened session id recorded for the **active workspace
/// folder** in `AppState.coder.last_session_by_folder`. `None` when
/// no entry exists (first visit, or the folder's last session was
/// deleted). The panel uses this as the preferred pick on a folder
/// switch, with mtime as the fallback — "last opened, else most
/// recent".
///
/// Keyed by the **actual** active folder path (worktree-aware),
/// matching `coder_open_session` / `coder_send` / `coder_delete_session`.
/// So switching between a parent and its worktree resolves to the
/// session the user last opened in *that* worktree context, not a
/// single shared id for the whole coder root.
pub async fn coder_last_opened_session(app: &AppCore) -> Result<Option<String>, MoonError> {
	let Some(folder) = active_folder_path(app).await else {
		return Ok(None);
	};
	let app = app_state_store::load(&app.config_dir).await?;
	Ok(app.coder.last_session_by_folder.get(&folder).cloned())
}

/// Drop the in-memory session and start a blank one. Doesn't
/// touch disk — empty sessions never write a file.
pub async fn coder_new_session(app: &AppCore) -> Result<SessionSummary, MoonError> {
	app.coder.new_session().await.map_err(MoonError::from)
}

/// Where `session_id` stands relative to a coordinator fleet (ADR 0052
/// / 0084): `none`, `attached`, or `disconnected` (cut, final turn
/// still running). Drives the session bar's disconnect / stop button.
pub async fn coder_worker_link_state(app: &AppCore, session_id: String) -> Result<WorkerLinkState, MoonError> {
	Ok(app.coder.worker_link_state(&session_id).await)
}

/// Unhook a coordinator-spawned worker from its orchestrator (ADR
/// 0052). The session keeps its transcript, branch, and worktree; an
/// in-flight turn runs to completion. Clicking again while already
/// disconnected cancels that turn ("stop it now"). Returns which of
/// those happened so the panel can toast accordingly.
pub async fn coder_disconnect_worker(app: &AppCore, session_id: String) -> Result<DisconnectWorkerOutcome, MoonError> {
	Ok(app.coder.disconnect_worker(&session_id).await)
}

/// Attach an existing session to `coordinator_id` as its worker (ADR
/// 0084) — the `/attach` composer command. Mounts either session
/// from disk when needed; refuses when the target is still attached
/// to another session, or when it would put a worker under a worker.
pub async fn coder_attach_worker(
	app: &AppCore,
	coordinator_id: String,
	session_id: String,
) -> Result<AttachWorkerOutcome, MoonError> {
	Ok(app.coder.attach_worker(&coordinator_id, &session_id).await?)
}

/// A coordinator's still-attached workers — the `/detach` picker when
/// typed in a coordinator (ADR 0084).
pub async fn coder_attached_workers(app: &AppCore, coordinator_id: String) -> Result<Vec<FleetMember>, MoonError> {
	Ok(app.coder.attached_workers(&coordinator_id).await)
}

/// Live snapshot of a session's detached background process (ADR
/// 0085): running status, exit code, log tail. The panel's live
/// tail polls this while the row is expanded — same registry the
/// model's `wait` reads.
pub async fn coder_read_background_process(
	app: &AppCore,
	session_id: String,
	id: String,
	tail_bytes: Option<usize>,
) -> Result<serde_json::Value, MoonError> {
	Ok(
		app
			.coder
			.read_background_process(&session_id, &id, tail_bytes.unwrap_or(8_000))
			.await?,
	)
}

/// Kill a session's detached background process — the panel's stop
/// affordance (ADR 0085). Same semantics as the model's
/// `stop` tool; the settlement event flips the row.
pub async fn coder_stop_background_process(
	app: &AppCore,
	session_id: String,
	id: String,
) -> Result<serde_json::Value, MoonError> {
	Ok(app.coder.stop_background_process(&session_id, &id).await?)
}

/// Result of [`coder_new_worktree_session`]: the new bound-folder
/// snapshot (so the frontend renders the nested worktree row) plus
/// the freshly-minted session to open.
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NewWorktreeSession {
	pub workspace: moon_protocol::workspace::Workspace,
	pub session: SessionSummary,
}

/// Start the agent a pull request is reviewed with (ADR 0124): a
/// session in the checkout of `branch`, which is found or made the
/// way "Check out in a worktree" does it, so the agent reads the pull
/// request's own code. The session is filed under the project at
/// `folder_path` and opens in its panel.
pub async fn coder_new_review_session(
	app: &AppCore,
	folder_path: String,
	branch: String,
) -> Result<NewWorktreeSession, MoonError> {
	let opened = crate::inbox::inbox_open_pr(app, folder_path, branch).await?;
	let session = app.coder.create_session_in_folder(&opened.folder_path).await?;
	Ok(NewWorktreeSession {
		workspace: opened.workspace,
		session,
	})
}

/// Create an isolated coder session in its own git worktree
/// (ADR 0028). Branches off the **active** folder's `HEAD`, checks
/// the branch out into a worktree under the workspace state dir,
/// binds that worktree as a nested folder, and mints a session
/// (filed under the parent) whose tools route to the worktree.
///
/// The active folder is unchanged — the user keeps working in the
/// parent and the new session opens in the parent's panel.
///
/// `base_branch` picks the worktree's branch:
/// - `None` → a fresh `moon/agent-<id>` off the parent's current
///   `HEAD` (the default "start clean" case).
/// - `Some(b)` → check out the **existing** branch `b` (local, or
///   DWIM-created from a remote of the same name, like `git switch`)
///   so an agent can work on it in isolation — the parent's checkout
///   is never touched, so other agents aren't disturbed.
pub async fn coder_new_worktree_session(
	app: &AppCore,
	base_branch: Option<String>,
) -> Result<NewWorktreeSession, MoonError> {
	// Delegates to `CoderHandle::create_worktree_session` (ADR 0030
	// Prerequisite #2 — promoted from a UI-only Tauri command to a
	// client-callable method so an in-process orchestrator agent can
	// mint workers via `spawn_worker` without going through the Tauri
	// command layer). `parent_folder: None` = UI-driven: the active folder at click
	// time is the parent, and the new session becomes visible.
	let (session, workspace) = app.coder.create_worktree_session(base_branch, None, None).await?;
	Ok(NewWorktreeSession { workspace, session })
}

/// Discard an isolated session's git worktree (ADR 0028): prune the
/// linked worktree via its **parent** repo and unbind the folder.
/// The branch is never deleted — it's the deliverable, left for a
/// PR. `force` passes `git worktree remove --force`, needed when the
/// worktree has uncommitted / untracked changes; the UI calls this
/// without force first and re-confirms before forcing.
///
/// Returns the updated workspace snapshot so the frontend drops the
/// nested folder row. Sessions still routed to the worktree fall
/// back to their parent folder on their next turn.
///
/// **Idempotent** (ADR 0044): when the checkout is already gone from
/// disk — an agent ran `git worktree remove` in a shell, someone
/// `rm -rf`'d it — there is nothing to remove, so this forgets the
/// stale git metadata and unbinds without erroring. Closing a folder
/// row must always make the row go away. A half-gone checkout (git
/// forgot it but ignored leftovers like `node_modules` survived) is
/// refused without `force` and deleted with it (ADR 0068).
pub async fn coder_discard_worktree(
	app: &AppCore,
	path: String,
	force: bool,
) -> Result<moon_protocol::workspace::Workspace, MoonError> {
	use moon_protocol::workspace::FolderOrigin;

	let entry = app
		.workspaces
		.folder_for_path(&path)
		.await
		.ok_or_else(|| MoonError::NotFound(format!("folder {path}")))?;
	let FolderOrigin::Worktree { parent_path, .. } = entry.folder.origin.clone() else {
		return Err(MoonError::invalid(format!("{path} is not a worktree folder")));
	};

	// The checkout always lives on the host under
	// `<parent>/.worktrees/<slug>` (ADR 0029) and is bind-mounted into
	// the container, so `discard_checkout`'s host-side liveness test
	// is valid under either shell target. It splits live / gone /
	// stale-leftover checkouts (ADR 0044 / ADR 0068), so a checkout
	// git already forgot still discards instead of erroring forever.
	let host_path = camino::Utf8Path::new(&path);
	let t0 = std::time::Instant::now();
	let mut t_container = t0;
	match app.workspaces.folder_for_path(&parent_path).await {
		Some(parent) => {
			// `git worktree remove` runs against the parent repo on its
			// active shell target. The worktree's relative links resolve
			// under either mount (ADR 0029), so we just pass the path for
			// that target: the in-container `/workspace/<parent>/.worktrees/…`
			// path when the workspace runs in a container, the host path
			// otherwise.
			let remove_path = if crate::container::workspace_container_running(app).await {
				moon_core::worktree::worktree_container_path(camino::Utf8Path::new(&parent_path), host_path)
					.unwrap_or_else(|| camino::Utf8PathBuf::from(&path))
			} else {
				camino::Utf8PathBuf::from(&path)
			};
			t_container = std::time::Instant::now();
			moon_core::worktree::discard_checkout(parent.host.as_ref(), host_path, &remove_path, force).await?;
		}
		None => {
			// Orphan worktree — its parent was removed from the workspace
			// (or never restored). When the parent repo still exists on
			// disk, prune through a transient host rooted at it so the
			// checkout + git metadata go away too; errors still propagate
			// so the UI's force-confirm flow works. When the parent repo
			// is gone from disk there's nothing to prune — just unbind.
			let parent_root = camino::Utf8PathBuf::from(&parent_path);
			if parent_root.is_dir() {
				let host = moon_core::host::LocalHost::new(parent_root);
				moon_core::worktree::discard_checkout(&host, host_path, host_path, force).await?;
			}
		}
	}
	let t_discard = std::time::Instant::now();
	app.workspaces.remove_folder(&path).await?;
	let snap = app.workspaces.snapshot().await;
	let t_end = std::time::Instant::now();
	app.logs.emit(
		"perf",
		moon_core::logs::LogLevel::Info,
		format!(
			"coder_discard_worktree container_check={}ms discard={}ms unbind={}ms total={}ms",
			(t_container - t0).as_millis(),
			(t_discard - t_container).as_millis(),
			(t_end - t_discard).as_millis(),
			(t_end - t0).as_millis(),
		),
	);
	Ok(snap)
}

/// Merge a worktree's branch into `base_branch` on the parent repo,
/// then prune the worktree, delete the branch, and unbind the folder
/// (ADR 0028). The worktree's commits are now in the base branch, so
/// neither the working copy nor the branch is needed anymore.
///
/// Runs on the **parent** folder's host: `git switch <base_branch>`
/// → `git merge --no-edit <worktree_branch>` →
/// `git worktree remove <path>` → `git branch -D <worktree_branch>`.
/// If the merge fails (conflicts, dirty tree, unknown ref) the error
/// propagates git's stderr verbatim and the worktree is left intact
/// so the user can resolve conflicts in the SCM panel and retry.
///
/// Sessions that were routed to the worktree have their
/// `worktree_root` / `worktree_branch` cleared so they seamlessly
/// continue on the parent folder's main tree (now on `base_branch`
/// with the merged changes).
///
/// Returns the updated workspace snapshot so the frontend drops the
/// nested folder row.
pub async fn coder_merge_and_remove_worktree(
	app: &AppCore,
	path: String,
	base_branch: String,
) -> Result<moon_protocol::workspace::Workspace, MoonError> {
	use moon_protocol::git::BranchSwitchTarget;
	use moon_protocol::workspace::FolderOrigin;

	let entry = app
		.workspaces
		.folder_for_path(&path)
		.await
		.ok_or_else(|| MoonError::NotFound(format!("folder {path}")))?;
	let FolderOrigin::Worktree {
		parent_path, branch, ..
	} = entry.folder.origin.clone()
	else {
		return Err(MoonError::invalid(format!("{path} is not a worktree folder")));
	};
	let parent = app
		.workspaces
		.folder_for_path(&parent_path)
		.await
		.ok_or_else(|| MoonError::invalid("the worktree's parent folder is not bound; can't merge"))?;

	// Switch the parent to the base branch, then merge the
	// worktree's branch into it. Both run on the parent's host so
	// they share the same git index lock.
	parent
		.host
		.branch_switch(&BranchSwitchTarget::Local {
			name: base_branch.clone(),
		})
		.await?;
	parent.host.git_merge_default_branch(&branch).await?;

	// Merge succeeded — clear worktree routing on affected sessions
	// *before* pruning the checkout so the next turn falls back to
	// the parent folder (now on base_branch with merged changes).
	app.coder.clear_worktree_sessions(&path).await;

	// Prune the worktree, delete the now-merged branch, and unbind.
	let remove_path = if crate::container::workspace_container_running(app).await {
		moon_core::worktree::worktree_container_path(camino::Utf8Path::new(&parent_path), camino::Utf8Path::new(&path))
			.unwrap_or_else(|| camino::Utf8PathBuf::from(&path))
	} else {
		camino::Utf8PathBuf::from(&path)
	};
	parent.host.git_worktree_remove(&remove_path, false).await?;
	// Best-effort branch deletion — the merge + worktree removal
	// already succeeded, so a branch-delete failure (e.g. git
	// refusing because the branch is checked out elsewhere) is
	// logged but not surfaced as a hard error.
	if let Err(err) = parent.host.git_delete_branch(&branch, true).await {
		tracing::warn!(?err, branch = %branch, "failed to delete merged worktree branch");
	}
	app.workspaces.remove_folder(&path).await?;
	Ok(app.workspaces.snapshot().await)
}

/// Move the active folder's visible coder session into its own git
/// worktree (ADR 0028) — the in-session counterpart to
/// `coder_new_worktree_session`. The conversation keeps its history
/// and stays in the same per-project session list; its tools just
/// start operating on an isolated branch from the next turn.
///
/// Branch choice prefers the **session's associated branch**
/// (`committed_branch` from the last commit made with this session
/// open) over the main tree's current branch:
/// - **session has an associated branch `B`**: the worktree checks out
///   `B`. The main tree is reset to the default branch only if it was
///   currently on `B` (freeing the main tree from the session's
///   branch); if the main tree is on something else, it's left alone
///   — the worktree becomes the isolated home for `B`.
/// - **no associated branch** + on a **non-default** branch `B`: the
///   worktree checks out `B` and the main tree is reset to the default
///   branch. Requires a clean tree.
/// - **no associated branch** + on the **default** branch (or detached
///   / no known default): a fresh `moon/agent-<id>` branch off `HEAD`;
///   the main tree is left as-is.
///
/// A **blank** session (nothing sent yet) has no work to carry, so it
/// gets exactly what the sessions-list button gives a new session
/// (ADR 0093): a fresh branch off the default branch, under the
/// project's `.worktrees/`, whichever checkout is active — no main-tree
/// reset, no clean-tree requirement.
pub async fn coder_move_session_to_worktree(app: &AppCore) -> Result<NewWorktreeSession, MoonError> {
	use moon_core::host::WorktreeBranch;

	use moon_protocol::workspace::FolderOrigin;

	// Bail before touching git if there's nothing movable, so we never
	// strand an orphaned worktree.
	if !app.coder.can_move_visible_session().await.map_err(MoonError::from)? {
		return Err(MoonError::invalid(
			"no movable session (none is open, or it already runs in a worktree)",
		));
	}
	let active = app.workspaces.require_active_folder().await?;
	let blank = app.coder.visible_session_is_blank().await.map_err(MoonError::from)?;
	let parent = match (&active.folder.origin, blank) {
		(FolderOrigin::Worktree { parent_path, .. }, true) => app
			.workspaces
			.folder_for_path(parent_path)
			.await
			.unwrap_or_else(|| active.clone()),
		(FolderOrigin::Worktree { .. }, false) => {
			return Err(MoonError::invalid("the active folder is already an isolated worktree"));
		}
		(FolderOrigin::UserPicked, _) => active.clone(),
	};
	let parent_path = parent.folder.path.clone();

	// Decide the branch + whether the main tree resets. Prefer the
	// session's associated branch (committed_branch) over the main
	// tree's current branch — so the worktree opens on the session's
	// own work, not whatever the main tree happens to be on (which
	// could be a different session's branch).
	let session_branch = app.coder.visible_session_branch().await.map_err(MoonError::from)?;
	let info = parent.host.git_branch().await?;
	let default = info
		.default_branch_remote_ref
		.as_deref()
		.and_then(|r| r.rsplit_once('/').map(|(_, b)| b.to_string()));
	let (spec, reset_to) = if blank {
		(
			WorktreeBranch::NewFrom {
				name: fresh_agent_branch(),
				start: None,
			},
			None,
		)
	} else if let Some(b) = &session_branch {
		// The session has an associated branch. Check it out in the
		// worktree. Only reset the main tree if it's currently on that
		// same branch (the main tree is being "freed" from it); if the
		// main tree is on something else, leave it — the worktree is the
		// isolated home for this branch now.
		let reset_to = if info.name.as_deref() == Some(b.as_str()) {
			default.clone()
		} else {
			None
		};
		(WorktreeBranch::Existing(b.clone()), reset_to)
	} else {
		match (&info.name, &default) {
			// No session branch, on a non-default branch: move it, reset main.
			(Some(b), Some(d)) if b != d => (WorktreeBranch::Existing(b.clone()), Some(d.clone())),
			// No session branch, on the default branch / detached / no
			// known default: fork fresh off HEAD.
			_ => (WorktreeBranch::New(fresh_agent_branch()), None),
		}
	};
	let branch = spec.name().to_string();

	// `<parent>/.worktrees/<branch-slug>` — inside the parent repo so it
	// rides the parent's bind mount (ADR 0029).
	let worktree_path = moon_core::worktree::free_worktree_dir(
		&camino::Utf8Path::new(&parent_path).join(moon_core::WORKTREES_DIR_NAME),
		&branch.replace('/', "-"),
	);
	if let Some(dir) = worktree_path.parent() {
		std::fs::create_dir_all(dir.as_std_path()).map_err(MoonError::from)?;
	}

	// Git work first (atomic switch + add under the git lock). If it
	// fails, the session and folder registry are untouched.
	parent
		.host
		.git_worktree_add_moving(&worktree_path, spec, reset_to)
		.await?;

	let wt_entry = app
		.workspaces
		.add_worktree_folder(worktree_path, parent_path, branch.clone())
		.await?;

	let session = app
		.coder
		.move_visible_session_to_worktree(wt_entry.folder.path.clone(), branch)
		.await
		.map_err(MoonError::from)?
		.ok_or_else(|| MoonError::invalid("no visible session to move"))?;

	let workspace = app.workspaces.snapshot().await;
	Ok(NewWorktreeSession { workspace, session })
}

/// `moon/agent-<id>` from the clock — the default name for a fresh
/// isolated-session branch.
fn fresh_agent_branch() -> String {
	let now_ms = std::time::SystemTime::now()
		.duration_since(std::time::UNIX_EPOCH)
		.map(|d| d.as_millis())
		.unwrap_or(0) as u64;
	format!("moon/agent-{:08x}", now_ms & 0xffff_ffff)
}

/// Tie the active folder's visible coder session to the branch its
/// work was just committed onto (ADR 0028). Resolves the current
/// `HEAD` branch — so it covers both "commit on new branch" and a
/// plain commit on the current branch — and stamps it on the session.
/// Returns the updated summary so the panel can show a "switch back
/// to this branch" chip; `None` when `HEAD` is detached or there's no
/// persisted session to tie (e.g. a manual commit with nothing open).
pub async fn coder_associate_branch(app: &AppCore) -> Result<Option<SessionSummary>, MoonError> {
	let Some(folder) = app.workspaces.active_folder().await else {
		return Ok(None);
	};
	let Some(branch) = folder.host.git_branch().await?.name else {
		return Ok(None);
	};
	app
		.coder
		.set_visible_session_branch(branch)
		.await
		.map_err(MoonError::from)
}

/// Set the per-session bash-target override for the active
/// folder's visible session. `force_host = true` pins this
/// session's `bash` / shell tool to the host machine even while
/// the workspace runs in a container; `false` restores auto.
/// Returns the resolved force-host app.
pub async fn coder_set_bash_target_override(app: &AppCore, force_host: bool) -> Result<bool, MoonError> {
	app
		.coder
		.set_bash_target_override(force_host)
		.await
		.map_err(MoonError::from)
}

/// Set the reasoning effort for the active folder's visible session
/// only; `None` follows the model settings' default.
pub async fn coder_set_session_reasoning_effort(app: &AppCore, effort: Option<String>) -> Result<(), MoonError> {
	app
		.coder
		.set_session_reasoning_effort(effort)
		.await
		.map_err(MoonError::from)
}

/// A finished sub-agent's transcript, for its card's pop-out: a
/// session's replay leaves those out.
pub async fn coder_subagent_transcript(
	app: &AppCore,
	session_id: String,
	subagent_id: String,
) -> Result<Vec<moon_coder::CoderEvent>, MoonError> {
	app
		.coder
		.subagent_transcript(&session_id, &subagent_id)
		.await
		.map_err(MoonError::from)
}

/// Replace the visible session's messages parked for later.
pub async fn coder_set_session_notes(
	app: &AppCore,
	notes: Vec<moon_coder::sessions::SessionNote>,
) -> Result<(), MoonError> {
	app.coder.set_session_notes(notes).await.map_err(MoonError::from)
}

/// Transcribe a base64 WAV clip recorded by the desktop side (the
/// composer's voice input).
pub async fn coder_transcribe(app: &AppCore, wav_base64: String) -> Result<String, MoonError> {
	let wav = base64::Engine::decode(&base64::engine::general_purpose::STANDARD, wav_base64.as_bytes())
		.map_err(|err| MoonError::invalid(format!("invalid audio: {err}")))?;
	app.coder.transcribe(wav).await.map_err(MoonError::from)
}

/// Set the standard model for the active folder's visible session
/// only; `None` follows the model settings.
pub async fn coder_set_session_model(app: &AppCore, model: Option<String>) -> Result<(), MoonError> {
	app.coder.set_session_model(model).await.map_err(MoonError::from)
}

/// Route the active folder's visible session through its own provider;
/// `None` follows the workspace's.
pub async fn coder_set_session_provider(
	app: &AppCore,
	provider: Option<moon_protocol::coder_models::CoderProviderLock>,
) -> Result<(), MoonError> {
	app.coder.set_session_provider(provider).await.map_err(MoonError::from)
}

/// Replace the in-memory session with the persisted one
/// identified by `id`. Backend emits `session_loaded` + per-record
/// replay events on the `coder:event` channel; the frontend reacts
/// to those rather than getting the records back inline.
pub async fn coder_open_session(app: &AppCore, id: String) -> Result<SessionSummary, MoonError> {
	let summary = app.coder.open_session(id).await.map_err(MoonError::from)?;
	// Pointer key from the opened session's own worktree context
	// (worktree path when it has one, else the coder root the open
	// resolved against) — not the raw active folder. Opening a
	// worktree session from the parent's list would otherwise
	// clobber the parent's pointer with a session that gets
	// filtered out on the next folder switch.
	let folder = match summary.worktree_root.clone() {
		Some(root) => Some(root),
		None => app.coder.coder_root_path().await,
	};
	if let Some(folder) = folder {
		persist_last_session(&app.config_dir, &folder, Some(summary.id.clone())).await;
	}
	Ok(summary)
}

/// Resolve the on-disk JSONL path of a session under the active
/// workspace folder. Frontend uses this to open the raw trace in
/// the editor via the host-direct file path (same mechanism as
/// `Ctrl+O` for files outside the workspace). Works for sub-agent
/// ids too — they share the parent folder's slug.
pub async fn coder_session_jsonl_path(app: &AppCore, id: String) -> Result<String, MoonError> {
	let path = app.coder.session_jsonl_path(id).await.map_err(MoonError::from)?;
	Ok(path.into_string())
}

/// Delete a persisted session for the active workspace folder.
/// Idempotent. Emits `session_list_changed` afterwards.
/// Rename a session from the desktop panel — same path as the
/// companion's title edit (`rename_session_in`): persisted as a
/// `TitleUpdate` record and broadcast, so the list and header update
/// from the event.
pub async fn coder_rename_session(app: &AppCore, id: String, title: String) -> Result<SessionSummary, MoonError> {
	app
		.coder
		.rename_session_in(None, id, title)
		.await
		.map_err(MoonError::from)
}

pub async fn coder_set_session_archived(
	app: &AppCore,
	id: String,
	archived: bool,
) -> Result<SessionSummary, MoonError> {
	app
		.coder
		.set_session_archived_in(None, id, archived)
		.await
		.map_err(MoonError::from)
}

pub async fn coder_delete_session(app: &AppCore, id: String) -> Result<(), MoonError> {
	app.coder.delete_session(id.clone()).await.map_err(MoonError::from)?;
	let folder = active_folder_path(app).await;
	if let Some(folder) = folder {
		let id_owned = id.clone();
		app_state_store::mutate(&app.config_dir, move |s| {
			if s.coder.last_session_by_folder.get(&folder).map(|v| v.as_str()) == Some(id_owned.as_str()) {
				s.coder.last_session_by_folder.remove(&folder);
			}
		})
		.await?;
	}
	Ok(())
}

/// Persist the last-opened session id for the given workspace
/// folder so a relaunch lands the user back in the right
/// transcript per project. Best-effort: a write failure logs but
/// doesn't fail the open call. `None` clears the entry (e.g. the
/// user just deleted the session).
async fn persist_last_session(config_dir: &camino::Utf8Path, folder: &str, id: Option<String>) {
	let folder_owned = folder.to_string();
	let result = app_state_store::mutate(config_dir, move |s| {
		let existing = s.coder.last_session_by_folder.get(&folder_owned).cloned();
		match (existing, id) {
			(Some(prev), Some(new)) if prev == new => {}
			(None, None) => {}
			(_, Some(new)) => {
				s.coder.last_session_by_folder.insert(folder_owned, new);
			}
			(_, None) => {
				s.coder.last_session_by_folder.remove(&folder_owned);
			}
		}
	})
	.await;
	if let Err(err) = result {
		tracing::warn!(error = %err, "could not persist last session id");
	}
}

/// Active workspace folder's absolute path, or `None` when the
/// workspace is empty / no folder is bound. Used by the
/// per-folder persistence helpers.
async fn active_folder_path(app: &AppCore) -> Option<String> {
	app
		.workspaces
		.active_folder()
		.await
		.map(|entry| entry.folder.path.clone())
}

/// Snapshot of the user's current model picks. The popover reads
/// this on open so it doesn't fall out of sync if a different
/// surface (or a future hotkey) wrote to AppState. Returns the
/// full picker state in one shot: HF picks, the active provider
/// id, the user-added providers list (each carrying its own
/// `has_api_key` flag, which is sourced from the keyring rather
/// than echoed from disk), and the per-workspace provider lock.
///
/// The `active_provider` field on the response is the
/// **effective** active provider (lock if pinned, else global
/// default) — i.e. what the runner is actually using. The
/// `provider_lock` field tells the picker whether the value
/// came from a workspace lock or the global. They never disagree
/// at the value level when the lock is set; the lock is just the
/// "where did this come from?" annotation the picker needs to
/// route writes correctly.
pub async fn coder_get_model_settings(app: &AppCore) -> Result<CoderModelSettings, MoonError> {
	get_model_settings_impl(app).await
}

/// The shared settings context for this process (dirs + workspace
/// id). The bodies of the settings commands moved to
/// `crate::settings` so the headless binary serves the exact
/// same behaviour; these helpers adapt `AppState` to it.
fn settings_context(app: &AppCore) -> crate::settings::SettingsContext {
	crate::settings::SettingsContext {
		config_dir: app.config_dir.clone(),
		workspaces_dir: app.workspaces_dir.clone(),
		workspace_id: app.workspace_id().map(str::to_owned),
	}
}

/// Body of [`coder_get_model_settings`] — see `crate::settings`.
pub(crate) async fn get_model_settings_impl(app: &AppCore) -> Result<CoderModelSettings, MoonError> {
	crate::settings::get_model_settings(&app.coder, &settings_context(app)).await
}

/// Read the per-workspace provider lock (see `crate::settings`).
async fn workspace_provider_lock(app: &AppCore) -> Option<CoderProviderLock> {
	crate::settings::workspace_provider_lock(&settings_context(app)).await
}

/// Apply `lock` to this workspace's `session.json` (see
/// `crate::settings`).
async fn write_workspace_provider_lock(app: &AppCore, lock: Option<CoderProviderLock>) -> Result<(), MoonError> {
	crate::settings::write_workspace_provider_lock(&settings_context(app), lock).await
}

/// Persist + apply the new picker settings. Writes through
/// AppState (so a relaunch sees the same picks) and pokes the
/// coder so the very next round-trip uses the new model +
/// bill_to + provider list. Slugs are already in their final
/// `model:provider` form because the picker concatenates on
/// click; the runner doesn't do any post-processing.
///
/// API keys do **not** travel through this command. The picker
/// uses `coder_set_provider_api_key` / `coder_clear_provider_api_key`
/// (per-id, keyring-backed) so secrets never round-trip through
/// AppState or the IPC layer's logging.
///
/// **Provider lock semantics**: when `settings.provider_lock` is
/// `Some(_)`, the workspace is pinned to the picked active
/// provider. The lock is persisted into `session.json` and the
/// runner is updated, but the global
/// `app_state_save` active provider is left
/// untouched — sibling workspaces keep their own behaviour. When
/// the lock is `None`, the previous behaviour applies: the
/// picked active provider becomes the new global default and any
/// prior lock on this workspace is cleared.
pub async fn coder_set_model_settings(app: &AppCore, settings: CoderModelSettings) -> Result<(), MoonError> {
	set_model_settings_impl(app, settings).await
}

/// Body of [`coder_set_model_settings`], shared with the bridge RPC
/// surface (`crate::bridge_rpc`) so a provider switch from the
/// companion applies + persists identically to one from the desktop
/// picker (runner poke, per-workspace lock in `session.json`, global
/// default in `app.json`).
pub(crate) async fn set_model_settings_impl(app: &AppCore, settings: CoderModelSettings) -> Result<(), MoonError> {
	crate::settings::set_model_settings(&app.coder, &settings_context(app), settings).await
}

/// Fetch the HF router's `/v1/models` catalog for the picker's
/// HF tab. Not gated on the persisted active route — the picker
/// lets the user flip between the HF tab and user-provider tabs
/// while editing, and a 500 on every HF tab visit while
/// OpenRouter is currently active would be wrong. User-provider
/// catalogs use `coder_list_provider_models`; the two
/// entrypoints exist because the wire shapes differ. One round
/// trip per call; the frontend caches the result for the
/// lifetime of the popover so flipping tabs doesn't re-hit the
/// network.
pub async fn coder_list_models(app: &AppCore) -> Result<Vec<RouterModel>, MoonError> {
	app.coder.list_models().await.map_err(MoonError::from)
}

/// Allocate a fresh opaque provider id. The picker's `Add provider`
/// modal calls this before any keyring / config write so the
/// keyring slot is addressable from the moment the user types a
/// key, even if they cancel out of the modal before saving.
/// Idempotent in the sense that a leaked id without any matching
/// state is harmless — nothing reads the keyring slot until the
/// provider config lands in `AppState`.
pub async fn coder_new_provider_id(app: &AppCore) -> Result<String, MoonError> {
	Ok(app.coder.new_provider_id())
}

/// Probe a `(base_url, api_key)` pair before the picker commits.
/// Surfaces the upstream HTTP failure verbatim on error so the
/// user can see "401 Unauthorized" / "couldn't reach host" / etc.
/// `api_key` empty = probe without an `Authorization` header
/// (local llama.cpp / Ollama).
#[derive(Debug, Deserialize)]
pub struct ProbeProviderArgs {
	pub base_url: String,
	#[serde(default)]
	pub api_key: String,
	/// Wire-shape hint for the probe. Anthropic uses
	/// `x-api-key` + `anthropic-version` headers and a different
	/// catalog endpoint; everything else (OpenRouter, custom
	/// OpenAI-compat) probes via `Authorization: Bearer …` against
	/// `/v1/models`. Defaults to `Custom` when missing so older
	/// frontends keep working.
	#[serde(default)]
	pub kind: moon_protocol::coder_models::ProviderKind,
}

pub async fn coder_probe_provider(app: &AppCore, args: ProbeProviderArgs) -> Result<ProviderProbeResult, MoonError> {
	let key = if args.api_key.is_empty() {
		None
	} else {
		Some(args.api_key.as_str())
	};
	app
		.coder
		.probe_provider(&args.base_url, args.kind, key)
		.await
		.map_err(MoonError::from)
}

/// Persist a per-provider API key in the OS keyring. Empty values
/// are rejected — same trap the Tavily key avoids: a silently-empty
/// entry would set `has_api_key: true` while every downstream
/// call 401s. After this returns Ok, the next request resolving
/// to this provider picks up the new key without rewiring.
#[derive(Debug, Deserialize)]
pub struct SetProviderApiKeyArgs {
	pub id: String,
	pub key: String,
}

pub async fn coder_set_provider_api_key(app: &AppCore, args: SetProviderApiKeyArgs) -> Result<(), MoonError> {
	app
		.coder
		.set_provider_api_key(&args.id, &args.key)
		.map_err(MoonError::from)?;
	app.coder.announce_model_settings_changed();
	Ok(())
}

/// Drop the keyring entry for a provider. Idempotent — fine to
/// call on a provider that never had a key (the local-vLLM case
/// where the user is just removing a stale entry).
pub async fn coder_clear_provider_api_key(app: &AppCore, id: String) -> Result<(), MoonError> {
	app.coder.clear_provider_api_key(&id).map_err(MoonError::from)?;
	app.coder.announce_model_settings_changed();
	Ok(())
}

/// Flat `/v1/models` catalog for a user-added provider. The
/// picker uses this instead of `coder_list_models` when a user
/// provider is active. Returns the OpenAI-compat `{id, owned_by}`
/// rows; the picker renders them as a flat searchable list
/// (no pricing / throughput — those aren't uniform across
/// OpenAI-compat servers).
///
/// Errors on network / 4xx / 5xx propagate verbatim. A 404 means
/// the server doesn't expose the catalog endpoint; the picker
/// shows "Catalog unavailable" and the user can still type a
/// model slug directly into the field.
pub async fn coder_list_provider_models(app: &AppCore, id: String) -> Result<Vec<ProviderModelSummary>, MoonError> {
	app.coder.list_provider_models(&id).await.map_err(MoonError::from)
}

/// Start a ChatGPT (Codex) device-code sign-in for a `chat_gpt`
/// provider (ADR 0101). Runs in the workspace process, so a remote
/// workspace signs in on the server.
pub async fn coder_chatgpt_start_login(app: &AppCore) -> Result<ChatGptDeviceCode, MoonError> {
	app.coder.chatgpt_start_login().await.map_err(MoonError::from)
}

/// Block until the user approves `code` (or it expires), then store
/// the tokens in provider `id`'s keyring slot.
pub async fn coder_chatgpt_finish_login(
	app: &AppCore,
	id: String,
	code: ChatGptDeviceCode,
) -> Result<ChatGptAccount, MoonError> {
	app
		.coder
		.chatgpt_finish_login(&id, &code)
		.await
		.map_err(MoonError::from)
}

/// Who a `chat_gpt` provider is signed in as; `None` when signed out.
pub async fn coder_chatgpt_account(app: &AppCore, id: String) -> Result<Option<ChatGptAccount>, MoonError> {
	Ok(app.coder.chatgpt_account(&id))
}

/// OpenRouter credit status for a provider: account balance from
/// `/credits`, per-key usage + optional spend cap from `/key`.
/// The picker shows it on the OpenRouter tab when a key is
/// configured. Errors (bad key, network, non-OpenRouter id)
/// propagate verbatim; the modal renders them as "unavailable".
pub async fn coder_openrouter_credits(app: &AppCore, id: String) -> Result<OpenRouterCredits, MoonError> {
	app.coder.openrouter_credits(&id).await.map_err(MoonError::from)
}

/// Plan usage (5 h / weekly windows) of a ChatGPT provider.
pub async fn coder_chatgpt_usage(
	app: &AppCore,
	id: String,
) -> Result<moon_protocol::coder_models::ChatGptUsage, MoonError> {
	app.coder.chatgpt_usage(&id).await.map_err(MoonError::from)
}

/// Side-channel persist of a brand-new provider entry. Used by
/// the `Add provider` modal so the new provider lands in
/// `AppState` and the runtime view *before* the user has had a
/// chance to flip it to active. The picker can call
/// `coder_set_model_settings` later with the full state, but
/// this commit-per-action shape keeps the "I clicked Save in
/// the Add modal, but cancelled the outer modal" path from
/// losing the provider.
///
/// The keyring entry, if any, was already written via
/// `coder_set_provider_api_key` against `config.id` before this
/// call — we don't take the key as a parameter here.
pub async fn coder_save_provider(app: &AppCore, config: CoderProviderConfig) -> Result<(), MoonError> {
	let (providers, global_active) = app_state_store::mutate(&app.config_dir, move |s| {
		let mut cfg = config.clone();
		// `has_api_key` is keyring-derived; never trust the caller.
		cfg.has_api_key = false;
		if let Some(existing) = s.coder.providers.iter_mut().find(|p| p.id == cfg.id) {
			*existing = cfg;
		} else {
			s.coder.providers.push(cfg);
		}
		(s.coder.providers.clone(), s.coder.active_provider.clone())
	})
	.await?;
	// A pinned workspace's effective provider isn't the global
	// `active`; if we forwarded the global verbatim, adding a new
	// provider in a locked workspace would silently flip the
	// runner off the lock. Resolve the lock first.
	let effective_active = match workspace_provider_lock(app).await {
		Some(CoderProviderLock::Hf) => None,
		Some(CoderProviderLock::User { id }) => Some(id),
		None => global_active,
	};
	app.coder.set_providers(providers, effective_active).await;
	app.coder.announce_model_settings_changed();
	Ok(())
}

/// Drop a provider entry from `AppState` and its keyring slot.
/// If the deleted provider was active, the runner falls back to
/// HF (the only always-available route). Idempotent: deleting an
/// unknown id is a no-op.
///
/// If this workspace's `coder_provider_lock` pinned the deleted
/// provider, clear it so the next read resolves the global default
/// without leaving a `tracing::warn!` per turn for the orphaned
/// lock. Sibling workspaces that pinned the same id (other OS
/// processes) get the warn-and-fallback path on their next boot —
/// we don't reach across processes to clean their `session.json`.
pub async fn coder_delete_provider(app: &AppCore, id: String) -> Result<(), MoonError> {
	// Drop the keyring entry first; even if the AppState write
	// fails, we don't want the credential to outlive the config.
	let _ = app.coder.clear_provider_api_key(&id);
	let id_for_state = id.clone();
	let (providers, global_active, subagent_models) = app_state_store::mutate(&app.config_dir, move |s| {
		s.coder.providers.retain(|p| p.id != id_for_state);
		if s.coder.active_provider.as_deref() == Some(id_for_state.as_str()) {
			s.coder.active_provider = None;
		}
		s.coder
			.subagent_models
			.retain(|opt| !matches!(&opt.provider, CoderProviderLock::User { id } if id == &id_for_state));
		(
			s.coder.providers.clone(),
			s.coder.active_provider.clone(),
			s.coder.subagent_models.clone(),
		)
	})
	.await?;
	let workspace_lock = workspace_provider_lock(app).await;
	let lock_pointed_at_deleted =
		matches!(&workspace_lock, Some(CoderProviderLock::User { id: locked }) if locked == &id);
	if lock_pointed_at_deleted {
		write_workspace_provider_lock(app, None).await?;
	}
	// Recompute the effective active provider: the lock — if it
	// survived the deletion — still wins over the global default.
	// Without this, deleting an unrelated provider (Y) while
	// pinned to X would silently flip the runner from X to the
	// global active, which could be HF or anything else.
	let effective_active = if lock_pointed_at_deleted {
		global_active
	} else {
		match workspace_lock {
			Some(CoderProviderLock::Hf) => None,
			Some(CoderProviderLock::User { id }) => Some(id),
			None => global_active,
		}
	};
	app.coder.set_providers(providers, effective_active).await;
	app.coder.set_subagent_models(subagent_models).await;
	app.coder.announce_model_settings_changed();
	Ok(())
}

/// `true` iff a Tavily API key is stored in the OS keyring. The
/// model-settings popover reads this on mount so it can render the
/// "set a key" / "key configured" state correctly. Cheap sync read
/// of the in-memory cache — no keyring round-trip.
pub async fn coder_web_search_configured(app: &AppCore) -> Result<bool, MoonError> {
	Ok(app.coder.web_search_configured())
}

// ---------- HF Hub bucket sync commands ----------

/// Namespaces the user can create a bucket under: their own
/// login plus every org they belong to. Populates the connect
/// modal's dropdown. Driven off the cached OAuth identity, so
/// the modal opens instantly.
pub async fn coder_hub_list_namespaces(app: &AppCore) -> Result<Vec<HubNamespace>, MoonError> {
	app.coder.hub_sync().list_namespaces().await.map_err(MoonError::from)
}

/// Read the current workspace's Hub binding (if any). Cheap
/// `session.json` read; the picker uses this on mount to render
/// the "Connected to …" / "Connect" affordance.
pub async fn coder_hub_get_binding(app: &AppCore) -> Result<Option<CoderHubBucket>, MoonError> {
	let Some(id) = app.workspace_id() else {
		return Ok(None);
	};
	let session = core_session::load(&app.workspaces_dir, id).await?;
	Ok(session.coder_hub_bucket)
}

/// Provision a new bucket on the Hub, write the README, and bind
/// it to the active workspace. `autosync` defaults to `false`;
/// the modal nudges the user to flip it on but never auto-flips.
pub async fn coder_hub_create_bucket(
	app: &AppCore,
	namespace: String,
	name: String,
	private: bool,
) -> Result<CoderHubBucket, MoonError> {
	let Some(id) = app.workspace_id() else {
		return Err(MoonError::invalid("no workspace bound to this process"));
	};
	let id = id.to_owned();
	let workspace_label = workspace_display_label(app, &id).await.unwrap_or_else(|| name.clone());
	let bucket = app
		.coder
		.hub_sync()
		.create_bucket(&namespace, &name, private, &workspace_label)
		.await?;
	let mut session = core_session::load(&app.workspaces_dir, &id).await?;
	session.coder_hub_bucket = Some(bucket.clone());
	core_session::save(&app.workspaces_dir, &id, &session).await?;
	Ok(bucket)
}

/// Flip autosync on or off for the active workspace's binding.
/// No-op (returns `Ok`) when there's no binding — the modal
/// shouldn't surface the toggle in that case, but guarding here
/// keeps the IPC contract uniform across UI states.
pub async fn coder_hub_set_autosync(app: &AppCore, enabled: bool) -> Result<(), MoonError> {
	let Some(id) = app.workspace_id() else {
		return Ok(());
	};
	let id = id.to_owned();
	let mut session = core_session::load(&app.workspaces_dir, &id).await?;
	let Some(bucket) = session.coder_hub_bucket.as_mut() else {
		return Ok(());
	};
	if bucket.autosync == enabled {
		return Ok(());
	}
	bucket.autosync = enabled;
	core_session::save(&app.workspaces_dir, &id, &session).await
}

/// Drop the workspace's Hub binding (does not delete the bucket
/// on the Hub — that's a separate web-UI action). Clears the
/// in-flight upload cache too.
pub async fn coder_hub_disconnect(app: &AppCore) -> Result<(), MoonError> {
	let Some(id) = app.workspace_id() else {
		return Ok(());
	};
	let id = id.to_owned();
	let mut session = core_session::load(&app.workspaces_dir, &id).await?;
	if session.coder_hub_bucket.is_none() {
		return Ok(());
	}
	session.coder_hub_bucket = None;
	core_session::save(&app.workspaces_dir, &id, &session).await
}

/// Push one session JSONL to the bound bucket. Used by the row
/// "Upload" affordance and the header "Sync all" button. Always
/// available, regardless of `autosync`. Emits
/// `coder:event` envelopes (`HubSyncStarted` / `HubSyncFinished`)
/// for live UI app.
pub async fn coder_hub_upload_session(app: &AppCore, session_id: String) -> Result<(), MoonError> {
	let Some(id) = app.workspace_id() else {
		return Err(MoonError::invalid("no workspace bound to this process"));
	};
	let id = id.to_owned();
	let Some(folder) = app.coder.active_folder().await else {
		return Err(MoonError::invalid("no active workspace folder"));
	};
	let folder_path = Utf8PathBuf::from(folder);
	app
		.coder
		.hub_sync()
		.upload_session(&id, &folder_path, &session_id)
		.await
		.map_err(MoonError::from)
}

/// Push every local top-level session JSONL across every folder
/// bound to this workspace, batching one `xet-write-token` fetch
/// and one `/batch` POST across the whole set. Skips sessions
/// whose local JSONL is already at the length the `uploaded`
/// marker recorded — Xet would dedup the bytes anyway, but we
/// also save the round-trip. Emits per-session
/// `HubSyncStarted` / `HubSyncFinished` so the panel's row
/// decorations animate in lockstep.
pub async fn coder_hub_upload_all_sessions(app: &AppCore) -> Result<HubUploadAllSummary, MoonError> {
	if app.workspace_id().is_none() {
		return Err(MoonError::invalid("no workspace bound to this process"));
	}
	app.coder.hub_upload_all_sessions().await.map_err(MoonError::from)
}

/// Build the Hub web-viewer URL for `session_id` under the
/// active folder. Resolves to
/// `https://huggingface.co/buckets/<ns>/<name>/tree/<folder-slug>/<id>.jsonl`
/// — same `<folder-slug>/<id>.jsonl` layout the runner uses for
/// the upload path, so this matches whatever's actually on the
/// Hub.
///
/// Errors with a typed `Invalid` when the workspace has no bucket
/// connected (the panel should not surface the affordance in that
/// case; this is a defence-in-depth check) or when there's no
/// active folder. Doesn't check whether the file actually exists
/// on the Hub — the per-row affordance is gated on the local
/// `uploaded` marker, which is enough.
pub async fn coder_hub_session_url(app: &AppCore, session_id: String) -> Result<String, MoonError> {
	let Some(id) = app.workspace_id() else {
		return Err(MoonError::invalid("no workspace bound to this process"));
	};
	let id = id.to_owned();
	let session = core_session::load(&app.workspaces_dir, &id).await?;
	let Some(bucket) = session.coder_hub_bucket else {
		return Err(MoonError::invalid(
			"no Hugging Face bucket connected for this workspace",
		));
	};
	let Some(folder) = app.coder.active_folder().await else {
		return Err(MoonError::invalid("no active workspace folder"));
	};
	let folder_path = Utf8PathBuf::from(folder);
	let path_in_bucket = moon_coder::hub_sync::bucket_path_for(&folder_path, &session_id);
	Ok(format!(
		"https://huggingface.co/buckets/{namespace}/{name}/tree/{path}",
		namespace = bucket.namespace,
		name = bucket.name,
		path = path_in_bucket,
	))
}

/// Helper: best-effort human label for the workspace, used to seed
/// the HF Hub bucket README.
///
/// Preference order:
///
/// 1. The workspace's display `name` from the global catalog
///    (`AppState.workspaces[id].name`) — what the user typed at
///    workspace-create time and what's labelled on the picker.
///    The right answer for a multi-folder workspace.
/// 2. The active folder's basename — a fallback for pre-catalog
///    bootstraps where the catalog hasn't been populated yet
///    (early launch, dev path). Worse than (1) for multi-folder
///    workspaces but better than an empty README header.
/// 3. `None` — caller falls back to the bucket name itself.
async fn workspace_display_label(app: &AppCore, workspace_id: &str) -> Option<String> {
	if let Ok(app_state) = moon_core::app_state::load(&app.config_dir).await {
		if let Some(meta) = app_state.workspaces.iter().find(|m| m.id == workspace_id) {
			let trimmed = meta.name.trim();
			if !trimmed.is_empty() {
				return Some(trimmed.to_string());
			}
		}
	}
	let folder = app.coder.active_folder().await?;
	let path = Utf8PathBuf::from(folder);
	path.file_name().map(|s| s.to_string())
}

/// Persist a new Tavily API key. Trimmed at the runner; empty
/// values are rejected. After this returns Ok, the next agent
/// turn will see `web_search` in its tool list.
pub async fn coder_set_web_search_key(app: &AppCore, key: String) -> Result<(), MoonError> {
	app.coder.set_web_search_key(&key).map_err(MoonError::from)
}

/// Drop the Tavily key from the keyring. Idempotent.
pub async fn coder_clear_web_search_key(app: &AppCore) -> Result<(), MoonError> {
	app.coder.clear_web_search_key().map_err(MoonError::from)
}

/// The user's own instructions for the agent in this workspace, as
/// the settings dialog edits them.
pub async fn coder_get_workspace_instructions(app: &AppCore) -> Result<String, MoonError> {
	app.coder.workspace_instructions().await
}

/// Replace them. Every session's system prompt carries the text from
/// its next turn on; empty removes it.
pub async fn coder_set_workspace_instructions(app: &AppCore, text: String) -> Result<(), MoonError> {
	app.coder.set_workspace_instructions(&text).await
}

/// The Slack workspace this workspace's agents can read (ADR 0122),
/// if it has a token, and the scopes a token needs. Errors when Slack
/// no longer accepts the stored one.
pub async fn coder_slack_status(app: &AppCore) -> Result<SlackStatus, MoonError> {
	app
		.coder
		.slack()
		.status()
		.await
		.map_err(|err| MoonError::invalid(err.to_string()))
}

/// Check a Slack user token and keep it for this workspace, in the OS
/// keyring. The next agent turn sees the `slack_*` tools.
pub async fn coder_slack_connect(app: &AppCore, token: String) -> Result<SlackConnection, MoonError> {
	app
		.coder
		.slack()
		.connect(&token)
		.await
		.map_err(|err| MoonError::invalid(err.to_string()))
}

/// Forget this workspace's Slack token. Idempotent.
pub async fn coder_slack_disconnect(app: &AppCore) -> Result<(), MoonError> {
	app
		.coder
		.slack()
		.disconnect()
		.map_err(|err| MoonError::invalid(err.to_string()))
}

/// Save this workspace's allowed writable Slack channels (for
/// `slack_post`), resolving missing channel names from Slack when
/// connected and persisting into `session.json`.
pub async fn coder_slack_set_write_channels(
	app: &AppCore,
	channels: Vec<SlackWriteChannel>,
) -> Result<SlackStatus, MoonError> {
	let cleaned = app
		.coder
		.slack()
		.resolve_and_set_write_channels(channels)
		.await
		.map_err(|err| MoonError::invalid(err.to_string()))?;
	if let Some(id) = app.workspace_id() {
		let mut session = core_session::load(&app.workspaces_dir, id).await?;
		session.coder_slack_write_channels = cleaned;
		core_session::save(&app.workspaces_dir, id, &session).await?;
	}
	app
		.coder
		.slack()
		.status()
		.await
		.map_err(|err| MoonError::invalid(err.to_string()))
}

/// The workspace's MCP server list: presets + custom entries,
/// each with its per-workspace enabled flag. Cheap `session.json`
/// read; no workspace bound degrades to the preset list with
/// everything disabled so the settings section can still render.
pub async fn coder_mcp_servers(app: &AppCore) -> Result<Vec<McpServerStatus>, MoonError> {
	let Some(id) = app.workspace_id() else {
		return Ok(moon_coder::mcp::server_rows(&Default::default()));
	};
	let session = core_session::load(&app.workspaces_dir, id).await?;
	Ok(moon_coder::mcp::server_rows(&session.coder_mcp))
}

/// Flip one server's enabled flag for the active workspace. The
/// next agent turn advertises (or stops advertising) the MCP
/// meta-tools accordingly. Disabling also kills the server's live
/// connection so the child process doesn't linger.
pub async fn coder_mcp_set_enabled(app: &AppCore, id: String, enabled: bool) -> Result<(), MoonError> {
	let Some(workspace_id) = app.workspace_id() else {
		return Err(MoonError::invalid("no workspace bound to this process"));
	};
	let workspace_id = workspace_id.to_owned();
	let mut session = core_session::load(&app.workspaces_dir, &workspace_id).await?;
	let known = moon_coder::mcp::server_rows(&session.coder_mcp);
	if !known.iter().any(|row| row.config.id == id) {
		return Err(MoonError::invalid(format!("unknown MCP server `{id}`")));
	}
	let currently = session.coder_mcp.enabled.iter().any(|e| e == &id);
	if currently == enabled {
		return Ok(());
	}
	if enabled {
		session.coder_mcp.enabled.push(id.clone());
	} else {
		session.coder_mcp.enabled.retain(|e| e != &id);
		app.coder.mcp_drop_connection(&id).await;
	}
	core_session::save(&app.workspaces_dir, &workspace_id, &session).await
}

#[derive(Deserialize)]
pub struct AddMcpServerArgs {
	pub label: String,
	pub command: String,
	#[serde(default)]
	pub args: Vec<String>,
	#[serde(default)]
	pub env: std::collections::BTreeMap<String, String>,
	#[serde(default)]
	pub description: String,
}

/// Add a custom MCP server to the active workspace and enable it
/// immediately — adding one is a statement of intent to use it.
/// Returns the refreshed row list.
pub async fn coder_mcp_add_custom(app: &AppCore, server: AddMcpServerArgs) -> Result<Vec<McpServerStatus>, MoonError> {
	let Some(workspace_id) = app.workspace_id() else {
		return Err(MoonError::invalid("no workspace bound to this process"));
	};
	let workspace_id = workspace_id.to_owned();
	let config = McpServerConfig {
		id: moon_coder::mcp::new_custom_id(),
		label: server.label.trim().to_string(),
		command: server.command.trim().to_string(),
		args: server.args,
		env: server.env,
		description: server.description.trim().to_string(),
	};
	moon_coder::mcp::validate_custom(&config)?;
	let mut session = core_session::load(&app.workspaces_dir, &workspace_id).await?;
	session.coder_mcp.enabled.push(config.id.clone());
	session.coder_mcp.custom.push(config);
	core_session::save(&app.workspaces_dir, &workspace_id, &session).await?;
	Ok(moon_coder::mcp::server_rows(&session.coder_mcp))
}

/// Remove a custom MCP server (presets aren't removable — disable
/// them instead). Kills any live connection. Returns the refreshed
/// row list.
pub async fn coder_mcp_remove_custom(app: &AppCore, id: String) -> Result<Vec<McpServerStatus>, MoonError> {
	let Some(workspace_id) = app.workspace_id() else {
		return Err(MoonError::invalid("no workspace bound to this process"));
	};
	let workspace_id = workspace_id.to_owned();
	let mut session = core_session::load(&app.workspaces_dir, &workspace_id).await?;
	if !session.coder_mcp.custom.iter().any(|c| c.id == id) {
		return Err(MoonError::invalid(format!("no custom MCP server `{id}`")));
	}
	session.coder_mcp.custom.retain(|c| c.id != id);
	session.coder_mcp.enabled.retain(|e| e != &id);
	app.coder.mcp_drop_connection(&id).await;
	core_session::save(&app.workspaces_dir, &workspace_id, &session).await?;
	Ok(moon_coder::mcp::server_rows(&session.coder_mcp))
}

crate::commands! {
	coder_status([app]),
	coder_folder_summary([app] folder: String),
	coder_start_device_flow([app]),
	coder_poll_device_code([app] code: DeviceCode),
	coder_sign_out([app]),
	coder_send([app] text: String, images: Vec<ImageAttachment>, session_id: Option<String>),
	coder_suggest_branch_name([app] message: String),
	coder_suggest_commit_message([app] message: String),
	coder_suggest_terminal_command([app] request: String, target_kind: String, cwd: String),
	coder_abort([app]),
	coder_stop_background([app] session_id: Option<String>),
	coder_read_image([app] path: String),
	coder_active_background_processes([app] session_id: String),
	coder_drain_steer_now([app] id: String),
	coder_unqueue_steer([app] id: String),
	coder_continue_subagent([app] subagent_id: String, text: String),
	coder_abort_subagent([app] subagent_id: String),
	coder_respond_to_prompt([app] call_id: String, response: PromptResponse),
	coder_revert_to_message([app] user_ordinal: usize),
	coder_replay_from_message([app] user_ordinal: usize),
	coder_resume_from_tool_call([app] tool_call_id: String),
	coder_retry_last_turn([app]),
	coder_rerun_tool_call([app] tool_call_id: String),
	coder_list_sessions([app]),
	coder_running_sessions([app]),
	coder_search_sessions([app] query: String),
	coder_active_session([app]),
	coder_last_opened_session([app]),
	coder_new_session([app]),
	coder_worker_link_state([app] session_id: String),
	coder_disconnect_worker([app] session_id: String),
	coder_attach_worker([app] coordinator_id: String, session_id: String),
	coder_attached_workers([app] coordinator_id: String),
	coder_read_background_process([app] session_id: String, id: String, tail_bytes: Option<usize>),
	coder_stop_background_process([app] session_id: String, id: String),
	coder_new_worktree_session([app] base_branch: Option<String>),
	coder_new_review_session([app] folder_path: String, branch: String),
	coder_discard_worktree([app] path: String, force: bool),
	coder_merge_and_remove_worktree([app] path: String, base_branch: String),
	coder_move_session_to_worktree([app]),
	coder_associate_branch([app]),
	coder_set_bash_target_override([app] force_host: bool),
	coder_set_session_reasoning_effort([app] effort: Option<String>),
	coder_set_session_notes([app] notes: Vec<moon_coder::sessions::SessionNote>),
	coder_subagent_transcript([app] session_id: String, subagent_id: String),
	coder_set_session_model([app] model: Option<String>),
	coder_set_session_provider([app] provider: Option<moon_protocol::coder_models::CoderProviderLock>),
	coder_transcribe([app] wav_base64: String),
	coder_open_session([app] id: String),
	coder_session_jsonl_path([app] id: String),
	coder_rename_session([app] id: String, title: String),
	coder_set_session_archived([app] id: String, archived: bool),
	coder_delete_session([app] id: String),
	coder_get_model_settings([app]),
	coder_set_model_settings([app] settings: CoderModelSettings),
	coder_list_models([app]),
	coder_new_provider_id([app]),
	coder_probe_provider([app] args: ProbeProviderArgs),
	coder_set_provider_api_key([app] args: SetProviderApiKeyArgs),
	coder_clear_provider_api_key([app] id: String),
	coder_list_provider_models([app] id: String),
	coder_openrouter_credits([app] id: String),
	coder_chatgpt_usage([app] id: String),
	coder_chatgpt_start_login([app]),
	coder_chatgpt_finish_login([app] id: String, code: ChatGptDeviceCode),
	coder_chatgpt_account([app] id: String),
	coder_save_provider([app] config: CoderProviderConfig),
	coder_delete_provider([app] id: String),
	coder_web_search_configured([app]),
	coder_hub_list_namespaces([app]),
	coder_hub_get_binding([app]),
	coder_hub_create_bucket([app] namespace: String, name: String, private: bool),
	coder_hub_set_autosync([app] enabled: bool),
	coder_hub_disconnect([app]),
	coder_hub_upload_session([app] session_id: String),
	coder_hub_upload_all_sessions([app]),
	coder_hub_session_url([app] session_id: String),
	coder_set_web_search_key([app] key: String),
	coder_clear_web_search_key([app]),
	coder_get_workspace_instructions([app]),
	coder_set_workspace_instructions([app] text: String),
	coder_slack_status([app]),
	coder_slack_connect([app] token: String),
	coder_slack_disconnect([app]),
	coder_slack_set_write_channels([app] channels: Vec<SlackWriteChannel>),
	coder_mcp_servers([app]),
	coder_mcp_set_enabled([app] id: String, enabled: bool),
	coder_mcp_add_custom([app] server: AddMcpServerArgs),
	coder_mcp_remove_custom([app] id: String),
}
