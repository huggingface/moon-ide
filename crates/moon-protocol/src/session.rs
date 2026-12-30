//! UI session state — the bag of "what was on screen last time" we
//! persist between launches: which folders, which one was active,
//! which tabs in each.
//!
//! This is **not** user-configurable like `Settings`. It is owned by
//! the frontend; the backend just stores and returns it. We type it
//! instead of using opaque JSON so cross-version mistakes show up at
//! compile time. Per AGENTS.md "no premature migrations": we change
//! this freely until the roadmap is done.

use std::collections::BTreeMap;

use crate::coder_hub::CoderHubBucket;
use crate::coder_mcp::CoderMcpWorkspaceConfig;
use crate::coder_models::CoderProviderLock;
use crate::coder_slack::SlackWriteChannel;
use crate::git::{CompareBaseline, PrListScope};
use crate::ports::ForwardedPort;
use crate::review::{ReviewComment, ReviewedFile};
use crate::terminal::{AgentTerminal, TerminalTarget};
use crate::workspace::FolderOrigin;
use serde::{Deserialize, Serialize};
use ts_rs::TS;

/// Serde default for fields that are true unless the user turned
/// them off — `#[serde(default)]` alone would fill `false`.
fn default_true() -> bool {
	true
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, TS, PartialEq, Eq)]
#[ts(export)]
#[serde(rename_all = "lowercase")]
pub enum SplitSide {
	Left,
	Right,
}

/// One folder's slice of UI state. Multiple of these live inside a
/// [`WorkspaceSession`] — the user's tabs/active-pane state is per
/// folder, swapping when the active bar changes. Phase 2.5 ships
/// multi-folder UX; before that, this list always had exactly one
/// entry but the wire shape stays the same.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export)]
#[serde(default)]
pub struct FolderSession {
	/// Absolute path of the folder on the host. Used to re-bind the
	/// folder on next launch and to invalidate stale entries when the
	/// user opens a different folder.
	pub folder_path: String,
	/// Tabs open in the left pane, in tab order. May reference files
	/// that no longer exist; the frontend filters those out at restore
	/// time.
	pub open_files_left: Vec<String>,
	/// Tabs open in the right pane, in tab order. Empty when no split
	/// is active. The two lists are independent — a file can live in
	/// one pane, both, or neither (VSCode/Zed convention).
	pub open_files_right: Vec<String>,
	/// Active tab on the left pane, if any. Must appear in `open_files_left`.
	pub active_left: Option<String>,
	/// Active tab on the right pane, if any. `None` when the split is
	/// closed; `Some` only makes sense alongside `has_split = true`.
	pub active_right: Option<String>,
	pub has_split: bool,
	pub focused_side: SplitSide,
	/// Branch-switcher PR-section filter for this folder. Persisted
	/// per folder so flipping to "Participating" on a busy
	/// monorepo doesn't drag a sleepy side-project's palette into
	/// participating-only mode too. Defaults to
	/// [`PrListScope::All`] for fresh sessions and for sessions
	/// written by older builds (`#[serde(default)]`).
	pub pr_scope: PrListScope,
	/// SCM compare baseline for this folder. `Default` makes the
	/// file tree, change gutter, and diff view show "what this
	/// branch / PR changes versus main"; `Head` is the regular
	/// "what's modified since the last commit". Persisted per
	/// folder for the same reason as `pr_scope`.
	pub compare_baseline: CompareBaseline,
	/// Hide whitespace-only changes in the merge surfaces (review
	/// tab, working-tree diff). Default-on: a fresh review is far
	/// more often hurt by reindent churn (agent refactors,
	/// formatter flips) than by missing a whitespace-only delta,
	/// and the banner pill says when the lens is on. Persisted per
	/// folder for the same reason as `compare_baseline`.
	#[serde(default = "default_true")]
	pub ignore_whitespace: bool,
	/// Local-first review-comment drafts for this folder (Phase
	/// 5.7). Persisted until published to a GitHub PR and then
	/// cleared. `#[serde(default)]` on the struct fills an empty
	/// vec for sessions written by older builds.
	pub review_comments: Vec<ReviewComment>,
	/// Per-file "Viewed" marks for this folder (Phase 5.7).
	/// Pinned to the ticked version's blob SHA; the frontend
	/// drops stale entries on git-status refresh. Never published.
	pub reviewed_files: Vec<ReviewedFile>,
	/// How this folder came to be bound (ADR 0028). Persisted so a
	/// worktree-backed coder session's checkout is re-bound as a
	/// nested worktree folder on next launch rather than promoted to
	/// a plain top-level folder. Defaults to
	/// [`FolderOrigin::UserPicked`] for folders written by older
	/// builds.
	pub origin: FolderOrigin,
}

/// Dummy `Default` so `#[serde(default)]` on the struct can fill
/// in a fresh `FolderSession` if the on-disk JSON is missing
/// fields. Per AGENTS.md "no premature migrations": on disk we
/// rely on field-level defaults and tolerate missing fields,
/// rather than write migration code.
impl Default for FolderSession {
	fn default() -> Self {
		Self {
			folder_path: String::new(),
			open_files_left: Vec::new(),
			open_files_right: Vec::new(),
			active_left: None,
			active_right: None,
			has_split: false,
			focused_side: SplitSide::Left,
			pr_scope: PrListScope::default(),
			compare_baseline: CompareBaseline::default(),
			ignore_whitespace: true,
			review_comments: Vec::new(),
			reviewed_files: Vec::new(),
			origin: FolderOrigin::default(),
		}
	}
}

/// Persisted UI session for one workspace. Holds one
/// [`FolderSession`] per bound folder, plus a pointer to which folder
/// was active at last save. Lives at
/// `<workspaces_dir>/<id>/session.json` from Phase 7.5 onward —
/// previously it was `AppState.last_session` in the global
/// `state.json`, and the IDE wipes that legacy slot on first run.
#[derive(Debug, Clone, Default, Serialize, Deserialize, TS)]
#[ts(export)]
#[serde(default)]
pub struct WorkspaceSession {
	/// Folders bound into the workspace, in insertion order — same
	/// order the folder bars render in.
	pub folders: Vec<FolderSession>,
	/// Absolute path of the active folder, if any. Must match one of
	/// `folders[].folder_path` when set.
	pub active_folder_path: Option<String>,
	/// Per-workspace lock on the coder's active provider. When set,
	/// the runner ignores
	/// [`crate::app_state::CoderAppState::active_provider`] for
	/// this workspace and uses the locked value — so toggling the
	/// global default from another workspace's modal doesn't bleed
	/// into a workspace the user pinned. `None` (the default) means
	/// "follow the global active_provider, just like before".
	///
	/// This is per-workspace because a single user often runs
	/// different repos against different providers (e.g. one repo
	/// always against Anthropic for cache-friendliness, another
	/// happily flipping between HF and OpenRouter). Storing the
	/// lock here rather than in `AppState` keeps the global default
	/// genuinely global while letting individual workspaces opt out.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	#[ts(optional, type = "CoderProviderLock | null")]
	pub coder_provider_lock: Option<CoderProviderLock>,
	/// User-declared host-to-dev port forwards. Each entry is
	/// served by the workspace's proxy sidecar
	/// (`moon-ws-<id>-ports-1`); the sidecar is recreated
	/// whenever this list changes — the dev container itself
	/// stays untouched, so terminals + any in-flight
	/// `bun dev` survive port edits.
	///
	/// Empty list = no sidecar running. Persisted in
	/// `session.json` so the user's per-workspace mappings
	/// (workspace A: `3000 -> 3000`; workspace B:
	/// `3001 -> 3000`) survive restarts and don't fight over
	/// the host's port space across workspaces. See
	/// [`crate::ports`] for the wire shape.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub forwarded_ports: Vec<ForwardedPort>,
	/// HF Hub bucket bound to this workspace, if any. When set,
	/// the runner pushes session JSONLs to the bucket on
	/// `TurnEnded` (autosync) or on the user's explicit "Upload"
	/// click (manual). See [`crate::coder_hub`] for the
	/// destination shape (`<namespace>/<name>` on the Hub) and
	/// the per-session `uploaded` cache. `None` (the default)
	/// means "no Hub binding; sessions stay local".
	#[serde(default, skip_serializing_if = "Option::is_none")]
	#[ts(optional, type = "CoderHubBucket | null")]
	pub coder_hub_bucket: Option<CoderHubBucket>,
	/// Per-workspace MCP server state: which servers (preset or
	/// custom) are enabled here, plus any user-defined custom
	/// servers. Backend-managed like the other coder fields —
	/// `session_save`'s merge keeps the on-disk value through
	/// frontend persist ticks; the `coder_mcp_*` commands are the
	/// only writers. See [`crate::coder_mcp`].
	#[serde(default, skip_serializing_if = "CoderMcpWorkspaceConfig::is_empty")]
	pub coder_mcp: CoderMcpWorkspaceConfig,
	/// The user's own instructions for the agent in this workspace,
	/// added to every session's system prompt ("keep PR descriptions
	/// short"). Backend-managed: `coder_set_workspace_instructions`
	/// is the only writer.
	#[serde(default, skip_serializing_if = "String::is_empty")]
	pub coder_instructions: String,
	/// Per-folder "this folder's `docker-compose.yml` project was
	/// `Running` when the IDE quit last time" map, keyed by the
	/// folder's absolute path. `AppCore::stop_all` populates
	/// this immediately before issuing `docker compose stop` for
	/// each folder; on next launch,
	/// `AppCore::auto_resume_project_composes` reads it and
	/// brings the marked folders back up with `compose up -d`.
	///
	/// Cleared (for a folder) by Stop / Down clicks in the UI so
	/// quitting from a deliberately-stopped state doesn't
	/// auto-resurrect the project. Backend-managed: the
	/// `session_save` merge in `commands::session` keeps the
	/// on-disk value through frontend persist ticks. A missing
	/// entry, or `false`, means "don't auto-start"; that's also
	/// what happens after a corrupt-session fallback, which is
	/// the right safe default.
	#[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
	pub compose_auto_resume: BTreeMap<String, bool>,
	/// Terminal tabs to re-spawn on next launch, in tab order.
	/// Each entry is a *recipe* — target, owning folder, and the
	/// shell-history line the terminal last ran — not a live PTY
	/// (the process dies with the IDE). The frontend snapshots
	/// this on every persist tick and replays it on launch by
	/// spawning fresh shells with each command prefilled.
	///
	/// Per-workspace by necessity: a `container` terminal names
	/// this workspace's `moon-ws-<id>-dev-1` and each `folder`
	/// belongs to this workspace's bound set. Keeping the list
	/// in `session.json` (not the machine-global `state.json`)
	/// is what stops workspace A's terminals from leaking into
	/// workspace B. See [ADR
	/// 0050](../../specs/decisions/0050-terminal-persistence-and-restart.md).
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub terminals: Vec<PersistedTerminal>,
	/// What the user told the GitHub inbox (ADR 0112). Frontend-owned.
	/// Per-workspace because the inbox is: it lists this workspace's
	/// repositories, and two workspaces' windows saving one shared
	/// list would drop each other's snoozes.
	#[serde(default, skip_serializing_if = "InboxState::is_empty")]
	pub inbox: InboxState,
	/// Coder sessions the user dismissed from the sessions list's
	/// "Needs you" group (ADR 0114). Frontend-owned.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub dismissed_coder_sessions: Vec<DismissedCoderSession>,
	/// Open GitHub pull requests observed on bound worktree branches,
	/// keyed by the worktree's host path. Backend-managed: `session_save`
	/// preserves the on-disk map. Lets worktree auto-cleanup tell
	/// "was open and just merged/closed" apart from "was already closed
	/// or merged when first seen", including across IDE restarts.
	#[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
	pub worktree_open_prs: BTreeMap<String, WorktreeTrackedPr>,
	/// Slack channels this workspace's agents are allowed to post to
	/// via `slack_post`. Backend-managed: `session_save` preserves the
	/// on-disk list; `coder_slack_set_write_channels` is the writer.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub coder_slack_write_channels: Vec<SlackWriteChannel>,
}

/// An open GitHub PR seen on a bound worktree branch
/// ([`WorkspaceSession::worktree_open_prs`]).
#[derive(Debug, Clone, Serialize, Deserialize, TS, PartialEq, Eq)]
#[ts(export)]
pub struct WorktreeTrackedPr {
	/// `owner/name`.
	pub repo: String,
	pub branch: String,
	pub number: u32,
}

/// Inbox slice of [`WorkspaceSession`]: what the user told the inbox,
/// as opposed to what GitHub says.
#[derive(Debug, Clone, Default, Serialize, Deserialize, TS, PartialEq, Eq)]
#[ts(export)]
#[serde(default)]
pub struct InboxState {
	/// Authors whose open PRs the inbox lists: logins, or bots as
	/// `name[bot]`.
	pub watched_authors: Vec<String>,
	/// Items hidden until a time. Expired entries are dropped by the
	/// frontend on its next save.
	pub snoozed: Vec<InboxSnooze>,
	/// The inbox tab is open: it is the first tab of every folder
	/// until closed.
	pub tab_open: bool,
	/// The list is shown by group rather than flat.
	pub group_by_topic: bool,
	/// Groups the model made (ADR 0119), and which pull request is in
	/// which. Kept so a pull request stays where it was put.
	pub groups: Vec<crate::inbox::InboxGroup>,
	pub grouped: Vec<crate::inbox::InboxGroupAssignment>,
}

impl InboxState {
	pub fn is_empty(&self) -> bool {
		*self == Self::default()
	}
}

#[derive(Debug, Clone, Serialize, Deserialize, TS, PartialEq, Eq)]
#[ts(export)]
pub struct InboxSnooze {
	/// [`crate::inbox::InboxItem::id`].
	pub id: String,
	/// RFC 3339 instant the item comes back.
	pub until: String,
}

/// A coder session whose failed / interrupted / finished state the
/// user has seen and set aside. It holds only while the session's
/// `updated_at_ms` is still `updated_at_ms`: new activity brings the
/// session back.
#[derive(Debug, Clone, Serialize, Deserialize, TS, PartialEq, Eq)]
#[ts(export)]
pub struct DismissedCoderSession {
	pub id: String,
	#[ts(type = "number")]
	pub updated_at_ms: i64,
}

/// One terminal tab's restore recipe. See
/// [`WorkspaceSession::terminals`].
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct PersistedTerminal {
	/// Where the shell runs (host + cwd, or container + cwd) — fixed
	/// at open time, same identity the live tab carries.
	pub target: TerminalTarget,
	/// Bound folder the terminal was opened for (host path), or
	/// `None` for a folder-less `$HOME` shell. Recorded so the
	/// restored terminal registers under the same project for the
	/// coder's `list_terminals` / `read_terminal` tools (ADR 0048).
	pub folder: Option<String>,
	/// The shell-history line recorded for this terminal — what the
	/// user would get from one up-arrow in that shell. Prefilled at
	/// the restored shell's prompt (not executed). `None` when
	/// nothing was ever run.
	pub command: Option<String>,
	/// Set for a terminal an agent opened (ADR 0090), so the
	/// restored tab keeps its title and badge and agents can still
	/// restart it.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub agent: Option<AgentTerminal>,
}
