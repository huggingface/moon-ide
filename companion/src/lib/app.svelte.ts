// App state for the companion PWA. Svelte 5 runes, single shared
// store (same convention as the desktop app's `state.svelte.ts`).
//
// The companion can fully drive coder sessions: list, open, create,
// delete, send prompts, abort, answer ask_user prompts, and render
// the full event stream (thinking, tool calls with args, diffs, token
// usage, sub-agents, compaction, session metadata).

import { forgetAll, ideFor, parsePairLink, type PairLink } from './e2e';
import { BridgeSocket, clearConnection, loadConnection, type Connection } from './transport';

/** The relay's answer to a device token it doesn't hold
 * (`moon-bridge` `check_token`). */
const UNKNOWN_DEVICE_TOKEN = 'unknown device token';

// Wire shapes mirror the bridge's read-only method results, which in
// turn mirror moon-coder / moon-core types. Kept minimal — only the
// fields the UI renders.
export type WorkspaceFolder = {
	path: string;
	name: string;
	/** `{ kind: "user_picked" }` or `{ kind: "worktree", … }` —
	 * worktree folders are hidden from the phone's project switcher
	 * (they share their parent project's session list, ADR 0028). */
	origin?: { kind: string };
};

export type WorkspaceSnapshot = {
	id: string;
	folders: WorkspaceFolder[];
	active_folder: string | null;
};

export type WorkspaceListing = {
	id: string;
	name: string;
	last_active_at: number | null;
	live: boolean;
	/** Owning IDE's id (empty = local-carrier / this machine).
	 * Phase 14, ADR 0031 — the switcher groups by this. */
	ide?: string;
};

export type CoderStatus = {
	signed_in: boolean;
};

/** One MCP server row (preset like playwright, or a custom entry),
 * mirror of `McpServerStatus`. Only the fields the phone renders. */
export type McpServerRow = {
	id: string;
	label: string;
	command: string;
	args: string[];
	preset: boolean;
	enabled: boolean;
};

/** One service of a compose project (`docker compose ps`, plus
 *  config-declared services with no container yet — synthetic
 *  `raw_state: 'absent'`, typically compose-profile-gated). */
export type ServiceStatus = {
	name: string;
	raw_state: string;
	exit_code: number;
	health: string;
	networkless: boolean;
	/** Compose profiles the service is gated behind; empty for
	 *  ordinary services. */
	profiles: string[];
};

export type ContainerStatus = {
	state: 'absent' | 'creating' | 'running' | 'paused' | 'stopped' | 'failed';
	services: ServiceStatus[];
};

/** A background lifecycle action in flight (or the last one's
 * outcome), from `container_status`. Mutations return immediately —
 * the phone polls this to follow progress. */
export type ContainerAction = {
	action: string;
	folder?: string;
	service?: string;
	started_at_ms: number;
	finished: boolean;
	error?: string;
};

/** `coder_session_bash_target` reply. */
export type SessionBashTarget = {
	target: 'host' | 'container';
	force_host: boolean;
};

/** `container_status` reply: the shell container's snapshot plus
 * the action registry. */
export type ContainerSnapshot = {
	status: ContainerStatus;
	action?: ContainerAction;
};

/** Per-folder compose project snapshot (`project_compose_status`). */
export type ProjectComposeStatus = {
	folder_path: string;
	/** null = the folder has no compose file at its root. */
	compose_file: string | null;
	project_name: string | null;
	status: ContainerStatus;
};

/** One user-added provider (mirror of `CoderProviderConfig`; only
 * the fields the phone renders, the rest round-trips untouched). */
export type ProviderEntry = {
	id: string;
	label: string;
	kind?: string;
	base_url?: string;
	subagent_model?: SubagentModelPick | null;
	has_api_key?: boolean;
	[key: string]: unknown;
};

/** One window of a plan's usage (mirror of `ChatGptUsageWindow`). */
export type PlanUsageWindow = { used_percent: number; window_seconds?: number | null; resets_at?: number | null };

/** Plan usage of a ChatGPT provider (mirror of `ChatGptUsage`). */
export type PlanUsage = {
	primary?: PlanUsageWindow | null;
	secondary?: PlanUsageWindow | null;
	limit_reached: boolean;
};

/** Per-workspace provider lock (mirror of `CoderProviderLock`). */
export type ProviderLock = { kind: 'hf' } | { kind: 'user'; id: string };

/** SCM status for a bound folder (mirrors the bridge's
 * `workspace_scm_status` response — itself a composite of
 * `GitBranchInfo` + `git_status_entries`, folded the same way
 * `fs_git_change_summary` / the coordinator's `workspace_scm_status`
 * tool fold: untracked → added, conflicted → modified). */
type ScmStatus = {
	/** Repo web base (e.g. `https://github.com/owner/repo`) from the
	 * folder's origin/upstream remote; absent for unrecognised
	 * hosts / older IDE builds. Drives `#123` transcript autolinks. */
	remote_url?: string | null;
	/** Optional on the wire: an older enrolled IDE, or a folder
	 * whose SCM probe failed, can return a status with no `branch`
	 * object. The card renders only when it's present (and `changes`
	 * / `files` still apply for the commit list). */
	branch?: {
		name: string | null;
		head_short_sha: string | null;
		has_upstream: boolean;
		ahead: number;
		behind: number;
		/** e.g. "origin/main"; null when there's no remote default. */
		default_branch_remote_ref?: string | null;
		/** Commits the default branch has that HEAD doesn't. */
		default_branch_behind?: number;
		/** Branch `git switch -` would return to; null when there's no
		 * recorded previous branch. Drives the "switch back" chip on the
		 * default branch. */
		previous_branch?: string | null;
	};
	/** Same wire-tolerance as `branch`: a partial payload from a
	 * mismatched IDE build must hide the changes card, not crash
	 * the view. */
	changes?: { added: number; modified: number; deleted: number; total: number };
	files?: { path: string; status: string }[];
};

/** Result of `workspace_scm_commit` (mirrors `GitCommitResult`). */
type ScmCommitResult = {
	short_sha: string;
	summary: string;
};

/** Mirror of `CoderModelSettings` — the read/write payload of
 * `coder_get_model_settings` / `coder_set_model_settings`. The index
 * signature keeps fields the phone doesn't know about round-tripping
 * unmodified on writes. */
export type ModelSettings = {
	active_provider?: string | null;
	providers: ProviderEntry[];
	provider_lock?: ProviderLock | null;
	/** Per-slug context-window caps in tokens (mirror of
	 * `CoderModelSettings::context_window_overrides`). The runner
	 * clamps `min(catalog, cap)`, so the usage ring and auto-
	 * compaction already respect it — this map is how it's edited. */
	context_window_overrides?: Record<string, number>;
	/** Effective standard-model slug (runner's fallback chain
	 * applied) — the model the usage ring / cap editor targets.
	 * Read-only on the wire. */
	resolved_standard_model?: string;
	/** Rate-limit fallback chain: wire slugs tried in order when a
	 * request's 429 backoff is exhausted. Empty = no rotation. */
	rotation?: string[];
	/** Reasoning depth passed verbatim as `reasoning_effort`
	 * (medium / high / xhigh / max). Absent/null = send nothing —
	 * provider default — the picker's "cleared" state. */
	reasoning_effort?: string | null;
	/** Provider and optional model override for `task` sub-agents on
	 * the implicit HF route (user providers carry their own on
	 * `ProviderEntry.subagent_model`). */
	subagent_model?: SubagentModelPick | null;
	[key: string]: unknown;
};

export type SubagentModelPick = {
	provider: ProviderLock;
	model: string;
};

export type SessionSummary = {
	id: string;
	title: string;
	updated_at_ms: number;
	/** Absolute path of the git worktree this session drives
	 * (ADR 0028); absent for a main-tree session. The review view
	 * passes it as the `folder` target so an isolated agent's work
	 * is diffed in its own checkout. */
	worktree_root?: string | null;
	/** Branch of that worktree (`moon/agent-…` / `moon/<name>`). */
	worktree_branch?: string | null;
	/** Coordinator session id when this session was spawned as a worker. */
	orchestrator_session_id?: string | null;
	/** True when the session's last conversational record is a
	 * persisted turn error — badge it in the list so the user
	 * knows which sessions (esp. coordinator workers) to retry. */
	last_error?: boolean;
	/** True when the last turn never finished (killed by a restart
	 * or an abort) and the session's turn isn't currently running.
	 * Badge + relaunch affordance. */
	interrupted?: boolean;
	/** True when the user archived this session to tuck finished work
	 * out of the main list without deleting it. */
	archived?: boolean;
};

/** A rendered transcript row. The phone collapses the coder's
 * fine-grained event grammar into these visible kinds. */
export type TranscriptRow =
	| {
			kind: 'user';
			id: string;
			text: string;
			queued: boolean;
			fromCoordinator: boolean;
			/** Attached images as data URLs — rendered as thumbnails in
			 * the bubble (tap opens the lightbox). */
			images: string[];
			/** Wall-clock ms when the message landed — hover/long-press
			 * tooltip, mirroring the desktop transcript. */
			at?: number | undefined;
	  }
	| { kind: 'assistant'; id: string; text: string; thinking: string; streaming?: boolean; at?: number | undefined }
	| {
			kind: 'tool';
			id: string;
			name: string;
			args: string;
			result: string;
			/** Live stdout/stderr tail streamed while a foreground `bash`
			 *  call runs (`tool_output_delta`, ADR 0085). Capped to avoid
			 *  unbounded memory growth on chatty commands. */
			liveOutput?: string;
			/** Wall-clock duration reported on `tool_result` (ms). */
			durationMs?: number | undefined;
			/** Images the tool returned (a `read_file` on an image,
			 *  an MCP screenshot), extracted from the result
			 *  payload at the event boundary so the preview
			 *  text never carries the base64. */
			images: ToolImage[];
			status: 'running' | 'done' | 'error';
			/** Live state of a detached background process this row
			 *  spawned (`bash` with `detach: true`, ADR 0034). `null`
			 *  for every other tool call. `'running'` is set when the
			 *  spawn result lands; a `background_process_exited` event
			 *  flips it to its terminal state (ADR 0075). Absent on
			 *  replay — the event is live-only, so a reopened session
			 *  shows the plain detached preview with no live claim. */
			bgStatus: { state: 'running' } | { state: 'exited'; exitCode: number | null } | { state: 'killed' } | null;
	  }
	| {
			kind: 'ask_user';
			id: string;
			callId: string;
			questions: AskUserQuestion[];
			answered: boolean;
			/** Compact human-readable summary of the recorded answer(s). */
			answerSummary?: string | undefined;
	  }
	| { kind: 'diff'; id: string; files: string[]; diff: string }
	| {
			kind: 'tokens';
			id: string;
			total: number;
			contextWindow: number;
			promptTokens: number;
			cacheRead: number;
			sessionHits: number;
			sessionReqs: number;
			/** Wire model that served the last round-trip. */
			model: string;
	  }
	| {
			kind: 'compaction';
			id: string;
			summary: string;
			done: boolean;
			/** Live progress (CompactionProgress heartbeats): chunked-
			 * pass counters and the ≈token count of summary text
			 * streamed so far. Zero until the first heartbeat. */
			chunksDone: number;
			chunksTotal: number;
			summaryTokens: number;
	  }
	| {
			kind: 'subagent';
			id: string;
			subagentId: string;
			folder: string;
			mode?: string | undefined;
			finished: boolean;
			wasError?: boolean;
			resultPreview?: string | null;
			tokensUsedEstimate?: number;
			/** Latest activity hint while running (from `subagent_event`). */
			liveActivity?: string;
			/** ADR 0053 — a detached `task` runs in the background. */
			detached: boolean;
	  };

/** One item in the session's canonical plan (`todo_write`). */
export type TodoItem = {
	id: string;
	content: string;
	status: 'pending' | 'in_progress' | 'completed' | 'cancelled';
};

/** One row from `coder_list_provider_models` (mirror of `ProviderModelSummary`). */
export type ProviderModelSummary = {
	id: string;
	name?: string | null;
	reasoning_levels?: string[] | null;
	default_reasoning_level?: string | null;
};

/** Reply shape of `coder_session_config`. */
type SessionConfig = {
	session_provider?: ProviderLock | null;
	session_model?: string | null;
	session_reasoning_effort?: string | null;
};

/** Fixed reasoning-effort levels when a provider catalog doesn't list its own. */
const FIXED_REASONING_EFFORTS: readonly string[] = ['medium', 'high', 'xhigh', 'max'];
/** Catalogs longer than this (e.g. OpenRouter's hundreds of models) skip the inline dropdown. */
const SESSION_MODEL_MENU_MAX = 30;
/** Cap on live foreground `bash` output kept in memory per row. */
const LIVE_OUTPUT_CAP = 32_000;

/** One question in an ask_user tool call. */
export type AskUserQuestion = {
	id: string;
	question: string;
	options: Array<{ id: string; label: string }>;
	multi: boolean;
};

/** One image a tool returned, in renderable form. Mirrors the
 *  runner's `"images": [{ data_url, mime }]` convention. */
export type ToolImage = { dataUrl: string; mime: string };

/** Detect a detached `bash` spawn result — shape is
 *  `{ detached: true, id, pid, log_path, cmd, target }` (ADR 0034).
 *  Flips the row into its live process-running state (ADR 0075). */
function isDetachedBashResult(result: unknown): boolean {
	return typeof result === 'object' && result !== null && 'detached' in result && result.detached === true;
}

/** Extract the `images` key of a tool-result payload. `[]` for
 * anything else — error envelopes, text-only results, old
 * traces. */
function toolImagesOf(result: unknown): ToolImage[] {
	const o = asRecord(result);
	if (o === null || !Array.isArray(o.images)) {
		return [];
	}
	const out: ToolImage[] = [];
	for (const item of o.images) {
		const img = asRecord(item);
		if (img !== null && typeof img.data_url === 'string' && img.data_url.length > 0) {
			out.push({ dataUrl: img.data_url, mime: typeof img.mime === 'string' ? img.mime : 'image' });
		}
	}
	return out;
}

/** The payload minus its `images` key, for text preview — the
 * raw JSON would otherwise dump megabytes of base64. */
function withoutToolImages(result: unknown): unknown {
	const o = asRecord(result);
	if (o === null || !('images' in o)) {
		return result;
	}
	const { images: _images, ...rest } = o;
	return rest;
}

/** Narrow an `unknown` payload to a string-keyed record without
 * a cast the linter flags — the `typeof` check is the guard. */
function asRecord(value: unknown): Record<string, unknown> | null {
	if (typeof value !== 'object' || value === null || Array.isArray(value)) {
		return null;
	}
	return { ...value };
}

/** A pending ask_user prompt awaiting the user's response. */
export type PendingPrompt = {
	callId: string;
	questions: AskUserQuestion[];
};

/** Reply shape of the bridge's observe-open (`coder_open_session`):
 * the transcript replay rides in the response rather than the event
 * stream. `events` are raw `CoderEvent`s fed through the same
 * reducer live events use. */
type ObservedSession = {
	summary: SessionSummary;
	events?: RawEvent[];
	in_flight?: boolean;
	/** True when `events` is the windowed tail of a longer
	 * transcript; the first event is then a `history_window_start`
	 * carrying the ordinal to resume pagination from. */
	has_more?: boolean;
	/** Canonical todo list for the session so a windowed observe still
	 * shows the plan even when `todo_write` predates the window. */
	todos?: TodoItem[];
};

/** Reply shape of `coder_session_history_older` (upward
 * pagination). `events` are plain replay events to prepend. */
type HistoryWindow = {
	events?: RawEvent[];
	has_more: boolean;
	before_event_ordinal: number;
	total_events: number;
};

// The coder event is an open set on the wire (`CoderEvent`, tagged
// `kind`). We read it as a loose record and pull fields defensively
// per kind, rather than a closed union that would choke on unknown
// variants.
type RawEvent = { kind?: string; [key: string]: unknown };
/** `ide` / `workspace` are the carrier tags the bridge stamps onto
 * relayed envelopes (empty `ide` = local carrier). Absent on frames
 * from an older bridge and on locally-synthesised replay envelopes —
 * both mean "don't filter". */
type CoderEventEnvelope = { folder?: string; session_id?: string; event?: RawEvent; ide?: string; workspace?: string };

/** Errors thrown by the socket layer itself (vs. real replies from
 * the IDE). These mean "the message may never have left the phone /
 * the pipe died" — safe to tear down the socket and retry once. */
function isTransportError(e: unknown): boolean {
	const msg = e instanceof Error ? e.message : String(e);
	return (
		msg === 'not connected' ||
		msg === 'connection closed' ||
		msg === 'call timed out' ||
		msg.startsWith('could not connect')
	);
}

function str(ev: RawEvent, key: string): string {
	const v = ev[key];
	return typeof v === 'string' ? v : '';
}

function num(ev: RawEvent, key: string): number {
	const v = ev[key];
	return typeof v === 'number' ? v : 0;
}

function bool(ev: RawEvent, key: string): boolean {
	return ev[key] === true;
}

/** Parse ask_user tool args into the question shapes the UI needs. */
function parseAskUserArgs(args: unknown): AskUserQuestion[] {
	if (typeof args !== 'object' || args === null) {
		return [];
	}
	// eslint-disable-next-line typescript-eslint/no-unsafe-type-assertion
	const a = args as { questions?: unknown[] };
	if (!Array.isArray(a.questions)) {
		return [];
	}
	return a.questions
		.map((q): AskUserQuestion | null => {
			if (typeof q !== 'object' || q === null) {
				return null;
			}
			// eslint-disable-next-line typescript-eslint/no-unsafe-type-assertion
			const qo = q as {
				id?: string;
				question?: string;
				options?: Array<{ id?: string; label?: string }>;
				/** Wire field (the runner's ask_user schema); `multi`
				 * tolerated as a fallback for older payloads. */
				allow_multiple?: boolean;
				multi?: boolean;
			};
			return {
				id: qo.id ?? '',
				question: qo.question ?? '',
				options: (qo.options ?? []).map((o) => ({
					id: o.id ?? '',
					label: o.label ?? '',
				})),
				multi: qo.allow_multiple === true || qo.multi === true,
			};
		})
		.filter((q): q is AskUserQuestion => q !== null);
}

type Phase = 'connecting' | 'pairing' | 'ready' | 'error';

/** One outbound prompt not yet confirmed by the backend's echoed
 * `user_message`. Carries its own workspace/ide carrier so a resend
 * after an app restart targets the right IDE regardless of what the
 * phone is looking at. */
export type PendingSend = {
	id: string;
	sessionId: string;
	workspace: string;
	ide: string;
	text: string;
	status: 'sending' | 'unconfirmed' | 'unsent';
	/** Error message for the unconfirmed state. */
	error?: string | undefined;
};

const PENDING_SENDS_KEY = 'moon-companion-pending-sends';

/** Per-folder repo web URLs (`workspace|folder` → url), persisted so
 * `#123` autolinks render instantly from cache on reopen — even on a
 * connection too slow for the live `workspace_scm_status` round-trip.
 * Remotes essentially never move; the live fetch refreshes the entry
 * in the background when it does succeed. */
const REPO_URLS_KEY = 'moon-companion-repo-urls';

function loadRepoUrlCache(): Record<string, string> {
	try {
		const raw = localStorage.getItem(REPO_URLS_KEY);
		const parsed: unknown = raw ? JSON.parse(raw) : {};
		if (parsed && typeof parsed === 'object' && !Array.isArray(parsed)) {
			// eslint-disable-next-line typescript-eslint/no-unsafe-type-assertion
			return parsed as Record<string, string>;
		}
	} catch {
		// Corrupt cache: start over.
	}
	return {};
}

/** Restore unconfirmed/unsent sends from localStorage so killing the
 * PWA can't lose a message's text. Entries persisted mid-flight
 * (`sending`) restore as `unconfirmed` — the RPC's fate is unknown,
 * which is exactly what that state means. Parse failures restore
 * nothing (no migrations pre-release). */
function loadPendingSends(): PendingSend[] {
	try {
		const raw = localStorage.getItem(PENDING_SENDS_KEY);
		if (!raw) {
			return [];
		}
		const parsed: unknown = JSON.parse(raw);
		if (!Array.isArray(parsed)) {
			return [];
		}
		const out: PendingSend[] = [];
		for (const item of parsed) {
			const o = asRecord(item);
			if (
				o === null ||
				typeof o.id !== 'string' ||
				typeof o.sessionId !== 'string' ||
				typeof o.workspace !== 'string' ||
				typeof o.text !== 'string'
			) {
				continue;
			}
			out.push({
				id: o.id,
				sessionId: o.sessionId,
				workspace: o.workspace,
				ide: typeof o.ide === 'string' ? o.ide : '',
				text: o.text,
				status: o.status === 'unsent' ? 'unsent' : 'unconfirmed',
			});
		}
		return out;
	} catch {
		return [];
	}
}

/** Write-through persistence for the pending-send list. */
function savePendingSends(list: PendingSend[]): void {
	try {
		if (list.length === 0) {
			localStorage.removeItem(PENDING_SENDS_KEY);
		} else {
			localStorage.setItem(PENDING_SENDS_KEY, JSON.stringify(list));
		}
	} catch {
		// Quota/private-mode failure: in-memory behaviour still works.
	}
}

/** The hash present when the page loaded, captured before any
 * reactive mirror of `routeHash` can overwrite it. `#restoreRoute`
 * reads this, never the live `location.hash`. */
const initialRouteHash = typeof location === 'undefined' ? '' : location.hash;

class CompanionState {
	phase = $state<Phase>('connecting');
	error = $state<string | null>(null);

	connection = $state<Connection | null>(null);
	#socket: BridgeSocket | null = null;
	#containerPollTimer: ReturnType<typeof setInterval> | null = null;

	/** Host workspaces (the switcher). */
	workspaces = $state<WorkspaceListing[]>([]);
	loadingWorkspaces = $state(false);

	/** The workspace the user picked, or null while choosing. */
	activeWorkspace = $state<string | null>(null);
	/** Human-readable name of the active workspace (falls back to
	 * the slug when the listing had none). */
	activeWorkspaceName = $state('');
	/** The owning IDE's id for the active workspace (empty = local). */
	activeIde = $state('');

	/** Bound folders of the active workspace (the project switcher).
	 * Worktree folders are filtered out — they share their parent
	 * project's session list. */
	folders = $state<WorkspaceFolder[]>([]);
	/** The folder (project) whose sessions the phone is browsing. */
	activeFolder = $state<string | null>(null);

	coderStatus = $state<CoderStatus | null>(null);
	/** Model/provider settings for the open workspace, or null while
	 * loading / when the workspace's IDE predates the methods. */
	modelSettings = $state<ModelSettings | null>(null);
	/** Tavily web-search key state on the workspace's IDE: true =
	 * key configured, false = none, null = unknown / unsupported
	 * (older IDE — the card hides). `web_fetch` (Jina) needs no
	 * key and is always available. */
	webSearchConfigured = $state<boolean | null>(null);
	/** A Hugging Face sign-in waiting for approval in the browser. */
	signIn = $state<{ userCode: string | null; url: string } | null>(null);
	#webKeyBusy = false;
	/** MCP servers for this workspace (presets like playwright plus
	 * custom entries), or null while loading / on an older IDE. */
	mcpServers = $state<McpServerRow[] | null>(null);
	#mcpBusy = false;
	/** True while a provider switch / lock toggle is in flight. */
	savingProvider = $state(false);
	/** SCM status for the active folder, or null while loading. */
	scmStatus = $state<ScmStatus | null>(null);
	/** Shell-container snapshot for the open workspace (the
	 * desktop's container panel equivalent), or null while
	 * loading / on an IDE that predates the methods. */
	containerSnapshot = $state<ContainerSnapshot | null>(null);
	/** Per-folder compose snapshots, keyed by folder path. Only
	 * folders with a compose file at their root get an entry. */
	projectCompose = $state<Record<string, ProjectComposeStatus>>({});
	/** True while a container/compose mutation is in flight —
	 * disables the buttons (the backend enforces one at a time). */
	containerBusy = $state(false);
	/** Repo web base for the active folder (from `scmStatus`), kept
	 * separately so transcript autolinks survive SCM reloads. Seeded
	 * from the persisted cache the moment a folder is targeted;
	 * refreshed (and re-cached) whenever `loadScmStatus` succeeds. */
	repoUrl = $state<string | null>(null);
	#repoUrlCache: Record<string, string> = loadRepoUrlCache();

	#repoUrlKey(folder: string): string {
		return `${this.activeWorkspace ?? ''}|${folder}`;
	}

	/** Point `repoUrl` at the cached entry for `folder` (or null). */
	#seedRepoUrl(folder: string | null): void {
		this.repoUrl = folder ? (this.#repoUrlCache[this.#repoUrlKey(folder)] ?? null) : null;
	}
	/** True while fetching SCM status. */
	loadingScm = $state(false);
	/** True while a commit is in flight. */
	committing = $state(false);
	/** True while a push/pull/fetch is in flight. */
	scmBusy = $state(false);
	sessions = $state<SessionSummary[]>([]);
	loadingSessions = $state(false);

	/** The session the user has opened on the phone, or null at the
	 * session list. */
	activeSession = $state<string | null>(null);
	/** Message of a *trailing* turn error in the open session — the
	 * retry affordance's gate, mirroring the desktop's "last row is
	 * an error and the panel is idle" rule. Cleared by any later
	 * transcript activity (a new turn ran past it). */
	turnError = $state<string | null>(null);

	/** Edit-and-resend in flight: the user row the next send should
	 * rewind to. Deferred on purpose — trimming when the user taps
	 * "edit" destroyed the tail before they'd committed to
	 * anything, with no undo. Cleared by `cancelPendingRevert` and
	 * by the send that consumes it. */
	pendingRevertRowId = $state<string | null>(null);

	/** Live transient-error notice for the open session: the
	 * provider 429/503'd and the runner is sleeping before a retry
	 * (or rotating to a fallback). Cleared by the next live event
	 * of any other kind; never persisted, so replays can't set it. */
	retryNotice = $state<{
		model: string;
		status: number;
		attempt: number;
		maxAttempts: number;
		delayMs: number;
		rotatedTo: string | null;
		at: number;
	} | null>(null);
	/** Rendered transcript rows for the active session. */
	rows = $state<TranscriptRow[]>([]);
	/** True when the open session has older history on disk beyond
	 * what `rows` holds (the open was windowed). Drives the "load
	 * older" affordance. */
	hasMoreHistory = $state(false);
	/** Full-sequence ordinal where the currently-loaded window
	 * begins; the exclusive upper bound for the next older page. */
	#oldestEventOrdinal = 0;
	/** True while an older page is being fetched. */
	loadingOlder = $state(false);
	/** Inline error from the last older-history fetch, cleared on retry
	 * or session switch. */
	olderHistoryError = $state<string | null>(null);
	/** Rows the most recent older-page fetch prepended — the view
	 * expands its render window by this so the new rows show. */
	lastOlderPageRows = $state(0);
	/** Monotonic counter bumped whenever `loadOlderHistory` prepends
	 * rows, so the view distinguishes prepends from live appends and
	 * never clips the bottom on prepend. */
	prependSeq = $state(0);
	/** Canonical todo list for the open session (from `ObservedSession.todos`
	 * and `todo_write` tool results). */
	sessionTodos = $state<TodoItem[]>([]);
	/** `subagent_finished` payloads that landed in a newer window before
	 * their `subagent_spawned` was paged in — reconciled when older pages
	 * prepend. */
	#deferredSubagentFinishes = new Map<
		string,
		{ wasError: boolean; resultPreview: string | null; tokensUsedEstimate: number }
	>();
	/** When set, `#onCoderEvent` and its helpers push into this
	 * array instead of `this.rows` — used to reduce an older-page
	 * fetch into a throwaway buffer that gets prepended in one
	 * assignment. */
	#rowsOverride: TranscriptRow[] | null = null;
	/** True while the open session's turn is streaming (composer
	 * shows abort). */
	busy = $state(false);
	/** Latest token usage for the open session, or null. Derived
	 * from the transcript's tokens row (updated in place by the
	 * `token_usage` event handler). The SessionView renders this in
	 * a sticky bar so it stays visible during streaming. */
	get tokenUsage(): {
		total: number;
		contextWindow: number;
		pct: number;
		cacheScore: string | null;
		model: string;
	} | null {
		const row = this.rows.findLast((r) => r.kind === 'tokens');
		if (!row || row.kind !== 'tokens' || row.total === 0) {
			return null;
		}
		return {
			total: row.total,
			contextWindow: row.contextWindow,
			pct: row.contextWindow > 0 ? Math.round((row.total / row.contextWindow) * 100) : 0,
			// Session-lifetime scoreboard: provider round-trips that
			// hit the prompt cache out of all made — "is caching
			// working for this session?", not just the last request.
			cacheScore: row.sessionReqs > 0 ? `${row.sessionHits}/${row.sessionReqs}` : null,
			// Effective model for the last round-trip — the configured
			// pick, or the sticky rotation fallback that rescued this
			// turn. The phone has no picker on screen, so this is the
			// only place "who is answering me" is visible.
			model: row.model,
		};
	}

	/** Sessions in the current folder that have a running turn,
	 * tracked from the event stream (any `user_message` without a
	 * matching `turn_complete` / `aborted` / `error`). Drives the
	 * running pip in the session list — updated for *all* sessions,
	 * not just the open one, so a background session's pip stays
	 * lit while the user browses the list. */
	busySessions = $state<Set<string>>(new Set());
	/** Folders (project paths) where a live turn finished while the
	 * phone was looking elsewhere — the project chip's "finished"
	 * dot. Cleared when the user opens the folder. */
	folderAttention = $state<Set<string>>(new Set());
	/** Which folder each busy session runs in (from the event
	 * envelope), for the project chips' running pips. */
	#sessionFolder = new Map<string, string>();

	/** Folders with at least one running turn. Recomputed when
	 * `busySessions` changes (the map entry is written in the same
	 * tick as the set replacement). */
	get busyFolders(): Set<string> {
		const out = new Set<string>();
		for (const sid of this.busySessions) {
			const folder = this.#sessionFolder.get(sid);
			if (folder) {
				out.add(folder);
			}
		}
		return out;
	}
	/** True when an ask_user prompt is blocking the turn. */
	awaitingInput = $state(false);
	/** The pending ask_user prompt, if awaitingInput. */
	pendingPrompt = $state<PendingPrompt | null>(null);
	/** `(ide, workspace)` pairs the current socket already has an
	 * event subscription for. Per-workspace, not per-socket — a
	 * global boolean silently left every workspace after the first
	 * one without live events. Cleared on reconnect / unpair. */
	#subscriptions = new Set<string>();

	/** Boot: if we already have a paired connection, reconnect; else pair. */
	async boot(): Promise<void> {
		const conn = loadConnection();
		if (!conn) {
			this.phase = 'pairing';
			return;
		}
		this.connection = conn;
		try {
			this.#socket = new BridgeSocket(conn.url);
			await this.#socket.open();
			this.phase = 'ready';
		} catch (e) {
			this.error = e instanceof Error ? e.message : String(e);
			this.phase = 'error';
			return;
		}
		// A pairing QR scanned by an already-paired phone opens the
		// app with the link in the fragment: pair that IDE too.
		if (initialRouteHash.startsWith('#pair=')) {
			history.replaceState(null, '', window.location.pathname);
			await this.pairLink(initialRouteHash);
			return;
		}
		await this.#restoreRoute();
	}

	/** The hash route describing the current view. Mirrored into
	 * `location` by App.svelte so a refresh lands back here. */
	get routeHash(): string {
		if (!this.activeWorkspace) {
			return '#/';
		}
		const params = new URLSearchParams();
		params.set('ws', this.activeWorkspace);
		if (this.activeIde) {
			params.set('ide', this.activeIde);
		}
		if (this.activeWorkspaceName && this.activeWorkspaceName !== this.activeWorkspace) {
			params.set('name', this.activeWorkspaceName);
		}
		if (this.activeFolder) {
			params.set('f', this.activeFolder);
		}
		if (this.activeSession) {
			params.set('s', this.activeSession);
		}
		return `#/w?${params.toString()}`;
	}

	/** Route hash for a specific session in the current workspace/
	 * folder — powers ctrl/cmd-click "open in new tab" on session
	 * rows without navigating this tab. */
	sessionRouteHash(sessionId: string): string {
		if (!this.activeWorkspace) {
			return '#/';
		}
		const params = new URLSearchParams();
		params.set('ws', this.activeWorkspace);
		if (this.activeIde) {
			params.set('ide', this.activeIde);
		}
		if (this.activeWorkspaceName && this.activeWorkspaceName !== this.activeWorkspace) {
			params.set('name', this.activeWorkspaceName);
		}
		if (this.activeFolder) {
			params.set('f', this.activeFolder);
		}
		params.set('s', sessionId);
		return `#/w?${params.toString()}`;
	}

	/** Re-open the view named by the URL hash captured at page load.
	 * Best-effort: a workspace that fails to open falls back to the
	 * list, a session that fails to replay falls back to its
	 * workspace — a stale or garbled route must never wedge the app
	 * on an unusable screen. */
	async #restoreRoute(): Promise<void> {
		// A retry-boot after a dropped connection keeps whatever view
		// the user had navigated to in-memory; the page-load route is
		// only for cold starts.
		if (this.activeWorkspace) {
			return;
		}
		if (!initialRouteHash.startsWith('#/w?')) {
			return;
		}
		const params = new URLSearchParams(initialRouteHash.slice('#/w?'.length));
		const ws = params.get('ws');
		if (!ws) {
			return;
		}
		await this.openWorkspace(ws, params.get('ide') ?? '', params.get('name') ?? '');
		if (this.error) {
			this.closeWorkspace();
			return;
		}
		// Restore the project (bound folder) the user was on —
		// `openWorkspace` defaults to the desktop's active folder,
		// which may be a different project. Unknown folder (unbound
		// since) → keep the default rather than failing the restore.
		const folder = params.get('f');
		if (folder && folder !== this.activeFolder && this.folders.some((f) => f.path === folder)) {
			await this.openFolder(folder);
		}
		const session = params.get('s');
		if (!session) {
			return;
		}
		await this.openSession(session);
		if (this.error) {
			this.closeSession();
		}
	}

	/** First pairing from a scanned / pasted link (ADR 0087): get a
	 * relay routing token, then pair end-to-end with the IDE that
	 * minted the link. */
	async pair(link: PairLink, label: string): Promise<void> {
		this.error = null;
		try {
			const socket = new BridgeSocket(link.bridgeUrl);
			await socket.open();
			const conn = await socket.pair(link.relayCode, label);
			await socket.pairIde(conn.token, link, label);
			this.#socket = socket;
			this.connection = conn;
			this.phase = 'ready';
		} catch (e) {
			this.error = e instanceof Error ? e.message : String(e);
		}
	}

	/** Pair one more IDE from a link while already connected. A link
	 * for a different relay re-pairs this phone to that relay. */
	async pairLink(text: string): Promise<boolean> {
		const link = parsePairLink(text, window.location.origin);
		if (!link) {
			this.error = 'Not a moon-ide pairing link (it should contain #pair=…&k=…&s=…).';
			return false;
		}
		const label = `${navigator.platform || 'phone'} companion`;
		if (!this.#socket || !this.connection || this.connection.url !== link.bridgeUrl) {
			await this.pair(link, label);
			return this.error === null;
		}
		this.error = null;
		try {
			await this.#socket.pairIde(this.connection.token, link, label);
			await this.loadWorkspaces();
			return true;
		} catch (e) {
			const message = e instanceof Error ? e.message : String(e);
			// The relay no longer knows this phone (its store was reset or
			// the device revoked). The link's relay code is still unused,
			// so pair with the relay again instead of dead-ending.
			if (message.includes(UNKNOWN_DEVICE_TOKEN)) {
				clearConnection();
				await this.pair(link, label);
				return this.error === null;
			}
			this.error = message;
			return false;
		}
	}

	/** Whether this phone holds an end-to-end pin for `ide` on the
	 * current relay (unpinned IDEs are listed but locked). */
	isIdePaired(ide: string): boolean {
		return this.connection ? ideFor(this.connection.url, ide) !== null : false;
	}

	/** Forget this device's pairing and return to the pair screen. */
	unpair(): void {
		clearConnection();
		forgetAll();
		this.#socket?.close();
		this.#socket = null;
		this.connection = null;
		this.activeWorkspace = null;
		this.activeWorkspaceName = '';
		this.folders = [];
		this.activeFolder = null;
		this.coderStatus = null;
		this.modelSettings = null;
		this.scmStatus = null;
		this.repoUrl = null;
		this.sessions = [];
		this.busySessions = new Set();
		this.folderAttention = new Set();
		this.#sessionFolder.clear();
		this.#subscriptions.clear();
		this.closeSession();
		this.phase = 'pairing';
	}

	/** Clear the visible error (the banner's dismiss button). */
	dismissError(): void {
		this.error = null;
	}

	/** Launch a stopped workspace on its host. For a local-carrier
	 * workspace (empty `ide`), the bridge spawns the desktop binary
	 * directly. For a remote-carrier workspace, the bridge forwards
	 * to the owning enrolled IDE, which runs the same "focus or
	 * spawn" path as the desktop's `window_open`. */
	/** Workspaces with a launch in flight, keyed `ide\u0000id` —
	 * drives the Start button's disabled/spinner state. An entry
	 * stays until the refreshed listing reports the workspace live
	 * (or the launch errors), so the button can't be double-tapped
	 * while the new process boots. */
	launching = $state<Set<string>>(new Set());

	async launchWorkspace(workspace: string, ide = ''): Promise<void> {
		if (!this.#socket || !this.connection) {
			return;
		}
		const key = `${ide}\u0000${workspace}`;
		if (this.launching.has(key)) {
			return;
		}
		this.launching = new Set([...this.launching, key]);
		this.error = null;
		const clear = () => {
			const next = new Set(this.launching);
			next.delete(key);
			this.launching = next;
		};
		try {
			await this.#call(workspace, 'workspace_launch', { workspace_id: workspace }, ide);
			// Poll the workspace list until the new process binds its
			// socket and reports live (or give up after ~12 s and let
			// pull-to-refresh take over).
			for (let attempt = 0; attempt < 6; attempt++) {
				await new Promise((r) => setTimeout(r, 2000));
				await this.loadWorkspaces();
				if (this.workspaces.some((w) => (w.ide ?? '') === ide && w.id === workspace && w.live)) {
					break;
				}
			}
			clear();
		} catch (e) {
			clear();
			this.error = e instanceof Error ? e.message : String(e);
		}
	}

	/** Reconnect after the PWA was backgrounded (a backgrounded tab's
	 * WebSocket drops; the visibilitychange handler in `App.svelte`
	 * calls this on resume). Re-opens the socket, re-subscribes the
	 * event stream, and re-syncs the screen the user was on. */
	async ensureConnected(): Promise<void> {
		if (this.phase !== 'ready' || !this.connection) {
			return;
		}
		if (this.#socket?.isOpen()) {
			return;
		}
		// Concurrent callers (visibility handler + a user send) share
		// one reconnect instead of the latecomer no-oping and then
		// failing its call on the still-closed socket.
		this.#reconnectPromise ??= this.#reconnectInner().finally(() => {
			this.#reconnectPromise = null;
		});
		return this.#reconnectPromise;
	}
	#reconnectPromise: Promise<void> | null = null;

	async #reconnectInner(): Promise<void> {
		if (!this.connection) {
			return;
		}
		try {
			const socket = new BridgeSocket(this.connection.url);
			await socket.open();
			this.#socket?.close();
			this.#socket = socket;
			this.#subscriptions.clear();
			this.error = null;
			if (!this.activeWorkspace) {
				await this.loadWorkspaces();
				return;
			}
			this.#ensureSubscribed(this.activeWorkspace, this.activeIde);
			void this.#loadModelSettings();
			await this.#refreshSessions();
			// Re-resolve SCM (and with it `repoUrl` for the #123
			// autolinker) — a resume can land straight in a session
			// without passing through the workspace view.
			void this.loadScmStatus();
			// Flush sends that never left the phone (`unsent`) — safe
			// unconditionally: the transport rejected them before
			// writing, so no double-send is possible. Timed-out
			// (`unconfirmed`) entries stay manual.
			for (const entry of this.pendingSends.filter((p) => p.status === 'unsent')) {
				void this.resendPending(entry.id);
			}
			if (this.activeSession) {
				// Re-open to replay whatever streamed while we were
				// backgrounded. Best-effort: a fresh session that never
				// persisted has no JSONL yet, and its rows are still in
				// memory anyway.
				try {
					this.rows = [];
					this.hasMoreHistory = false;
					this.#oldestEventOrdinal = 0;
					this.olderHistoryError = null;
					this.#deferredSubagentFinishes.clear();
					await this.#openAndReplay(this.activeSession);
				} catch {
					// Keep the in-memory transcript; the next send re-syncs.
				}
				void this.loadSessionConfig();
				void this.loadSessionBashTarget();
			}
		} catch (e) {
			this.error = e instanceof Error ? e.message : String(e);
		}
	}

	async #call<T>(workspace: string, method: string, params: unknown = {}, ide = ''): Promise<T> {
		if (!this.#socket || !this.connection) {
			throw new Error('not connected');
		}
		return this.#socket.call<T>(this.connection.token, workspace, method, params, ide);
	}

	/** Load the host's workspace list for the switcher. */
	async loadWorkspaces(): Promise<void> {
		if (!this.#socket || !this.connection) {
			return;
		}
		this.loadingWorkspaces = true;
		this.error = null;
		try {
			this.workspaces = await this.#socket.workspaces<WorkspaceListing[]>(this.connection.token);
		} catch (e) {
			this.error = e instanceof Error ? e.message : String(e);
		} finally {
			this.loadingWorkspaces = false;
		}
	}

	/** Open a workspace: load its folder list (the project switcher),
	 * coder status, and the active folder's session list. */
	/** Per-workspace "last project I was on" memory. The IDE's own
	 * active folder is a desktop concern; the phone remembers its
	 * own targeting so a refresh or a workspace re-open lands on
	 * the project the user was actually working in. */
	#lastFolderFor(workspace: string): string | null {
		try {
			const raw = localStorage.getItem('moon-companion-last-folders');
			if (!raw) {
				return null;
			}
			const parsed: unknown = JSON.parse(raw);
			if (parsed === null || typeof parsed !== 'object') {
				return null;
			}
			const entry: unknown = Reflect.get(parsed, workspace);
			return typeof entry === 'string' ? entry : null;
		} catch {
			return null;
		}
	}

	#rememberFolder(workspace: string, folder: string): void {
		try {
			const raw = localStorage.getItem('moon-companion-last-folders');
			const parsed: unknown = raw ? JSON.parse(raw) : {};
			const map: object = parsed !== null && typeof parsed === 'object' ? parsed : {};
			Reflect.set(map, workspace, folder);
			localStorage.setItem('moon-companion-last-folders', JSON.stringify(map));
		} catch {
			// Quota/parse failures just lose the convenience.
		}
	}

	async openWorkspace(workspace: string, ide = '', name = ''): Promise<void> {
		this.activeWorkspace = workspace;
		this.activeWorkspaceName = name || workspace;
		this.activeIde = ide;
		this.folders = [];
		this.activeFolder = null;
		this.coderStatus = null;
		this.modelSettings = null;
		this.providerModels = {};
		this.#loadingProviderModels.clear();
		this.sessions = [];
		this.error = null;
		this.loadingSessions = true;
		try {
			const snap = await this.#call<WorkspaceSnapshot>(workspace, 'workspace_snapshot', {}, ide);
			this.folders = snap.folders.filter((f) => f.origin?.kind !== 'worktree');
			// Default to the workspace's active folder when it's a
			// switchable project; a worktree active folder falls back
			// to the first project.
			// Precedence: the project this phone last used in this
			// workspace (if still bound) > the IDE's active folder >
			// first project. The desktop's active folder reflects
			// whatever the desktop user is doing, which is rarely
			// what *this* phone was working on.
			const remembered = this.#lastFolderFor(workspace);
			const rememberedEntry = remembered ? this.folders.find((f) => f.path === remembered) : undefined;
			const active = this.folders.find((f) => f.path === snap.active_folder);
			this.activeFolder = rememberedEntry?.path ?? active?.path ?? this.folders[0]?.path ?? null;
			this.#seedRepoUrl(this.activeFolder);
			this.coderStatus = await this.#call<CoderStatus>(workspace, 'coder_status', {}, ide);
			// Subscribe to the event stream immediately so the
			// session list's running pips light up without having
			// to open a session first. Without this, busySessions
			// stays empty until the user opens a session.
			this.#ensureSubscribed(workspace, ide);
			void this.#loadModelSettings();
			void this.loadWebSearchConfigured();
			void this.loadMcpServers();
			void this.loadScmStatus();
			void this.#loadRunningSessions();
			this.sessions = await this.#loadSessions();
			void this.loadContainerStatus();
			for (const f of this.folders) {
				void this.loadProjectCompose(f.path);
			}
		} catch (e) {
			this.error = e instanceof Error ? e.message : String(e);
		} finally {
			this.loadingSessions = false;
		}
	}

	/** Switch the phone to another project (bound folder) inside the
	 * active workspace. Purely phone-side targeting — the desktop's
	 * active folder is untouched. */
	async openFolder(path: string): Promise<void> {
		if (!this.activeWorkspace || this.activeFolder === path) {
			return;
		}
		this.activeFolder = path;
		this.#rememberFolder(this.activeWorkspace, path);
		this.#seedRepoUrl(path);
		this.closeSession();
		this.sessions = [];
		this.scmStatus = null;
		// Opening the folder acknowledges its "finished" dot. The
		// busy set stays — it spans all folders in the workspace.
		if (this.folderAttention.has(path)) {
			const next = new Set(this.folderAttention);
			next.delete(path);
			this.folderAttention = next;
		}
		this.error = null;
		this.loadingSessions = true;
		try {
			this.sessions = await this.#loadSessions();
			void this.loadScmStatus();
			void this.#loadRunningSessions();
			void this.loadContainerStatus();
			for (const f of this.folders) {
				void this.loadProjectCompose(f.path);
			}
		} catch (e) {
			this.error = e instanceof Error ? e.message : String(e);
		} finally {
			this.loadingSessions = false;
		}
	}

	async #loadSessions(): Promise<SessionSummary[]> {
		if (!this.activeWorkspace) {
			return [];
		}
		return this.#call<SessionSummary[]>(
			this.activeWorkspace,
			'coder_list_sessions',
			{ folder: this.activeFolder },
			this.activeIde,
		);
	}

	/** Unbind a project folder from the workspace — mirrored on the
	 * IDE side (desktop folder bar included), which is why the UI
	 * gates it behind type-to-confirm. Files on disk are untouched.
	 * On success the workspace view reloads wholesale so folders,
	 * sessions, and SCM state all reflect the removal. */
	async removeFolder(path: string): Promise<void> {
		if (!this.activeWorkspace) {
			return;
		}
		try {
			await this.#call(this.activeWorkspace, 'workspace_remove_folder', { folder: path }, this.activeIde);
			await this.openWorkspace(this.activeWorkspace, this.activeIde, this.activeWorkspaceName);
		} catch (e) {
			this.error = e instanceof Error ? e.message : String(e);
		}
	}

	/** Back out of the active workspace to the switcher. Refreshes
	 * the workspace list so the live/stopped flags are current — a
	 * list fetched hours ago can show closed workspaces as running. */
	closeWorkspace(): void {
		void this.loadWorkspaces();
		this.activeWorkspace = null;
		this.activeWorkspaceName = '';
		this.activeIde = '';
		this.folders = [];
		this.activeFolder = null;
		this.repoUrl = null;
		this.coderStatus = null;
		this.modelSettings = null;
		this.providerModels = {};
		this.#loadingProviderModels.clear();
		this.scmStatus = null;
		this.sessions = [];
		this.busySessions = new Set();
		this.folderAttention = new Set();
		this.#sessionFolder.clear();
		this.error = null;
		this.closeSession();
	}

	/** Best-effort read of the workspace's model/provider settings.
	 * An IDE build that predates the methods just leaves the
	 * provider card hidden. */
	/** Read the Tavily key state from the IDE's keyring. Swallows
	 * errors so an older IDE just leaves the card hidden. */
	async loadWebSearchConfigured(): Promise<void> {
		if (!this.activeWorkspace) {
			return;
		}
		try {
			this.webSearchConfigured = await this.#call<boolean>(
				this.activeWorkspace,
				'coder_web_search_configured',
				{},
				this.activeIde,
			);
		} catch {
			this.webSearchConfigured = null;
		}
	}

	/** Store a Tavily key on the IDE's keyring (trims; empty is a
	 * no-op). The next agent turn will see `web_search`. */
	async setWebSearchKey(key: string): Promise<void> {
		if (!this.activeWorkspace || this.#webKeyBusy) {
			return;
		}
		const trimmed = key.trim();
		if (!trimmed) {
			return;
		}
		this.#webKeyBusy = true;
		try {
			await this.#call(this.activeWorkspace, 'coder_set_web_search_key', { key: trimmed }, this.activeIde);
			this.webSearchConfigured = true;
		} catch (e) {
			this.error = e instanceof Error ? e.message : String(e);
		} finally {
			this.#webKeyBusy = false;
		}
	}

	/** Sign the IDE in to Hugging Face. The IDE waits for the approval
	 * itself (through its bridge, or a device code when it has no
	 * public bridge); this shows the link, plus the code for the
	 * device flow, then polls `coder_status` until it reports signed
	 * in or the attempt expires. */
	async startSignIn(): Promise<void> {
		const workspace = this.activeWorkspace;
		const ide = this.activeIde;
		if (!workspace || this.signIn) {
			return;
		}
		let started: { user_code?: string; verification_uri: string; expires_in: number };
		try {
			started = await this.#call(workspace, 'coder_sign_in_start', {}, ide);
		} catch (e) {
			this.error = e instanceof Error ? e.message : String(e);
			return;
		}
		this.signIn = { userCode: started.user_code ?? null, url: started.verification_uri };
		const deadline = Date.now() + started.expires_in * 1000;
		while (Date.now() < deadline && this.activeWorkspace === workspace && this.signIn) {
			await new Promise((resolve) => setTimeout(resolve, 3000));
			try {
				const status = await this.#call<CoderStatus>(workspace, 'coder_status', {}, ide);
				if (status.signed_in) {
					this.coderStatus = status;
					break;
				}
			} catch {
				// A dropped call is retried on the next tick.
			}
		}
		this.signIn = null;
	}

	/** Drop the Tavily key. Idempotent server-side. */
	async clearWebSearchKey(): Promise<void> {
		if (!this.activeWorkspace || this.#webKeyBusy) {
			return;
		}
		this.#webKeyBusy = true;
		try {
			await this.#call(this.activeWorkspace, 'coder_clear_web_search_key', {}, this.activeIde);
			this.webSearchConfigured = false;
		} catch (e) {
			this.error = e instanceof Error ? e.message : String(e);
		} finally {
			this.#webKeyBusy = false;
		}
	}

	/** Load the workspace's MCP server list. Errors (older IDE)
	 * leave the card hidden. */
	async loadMcpServers(): Promise<void> {
		if (!this.activeWorkspace) {
			return;
		}
		try {
			this.mcpServers = await this.#call<McpServerRow[]>(this.activeWorkspace, 'coder_mcp_servers', {}, this.activeIde);
		} catch {
			this.mcpServers = null;
		}
	}

	/** Toggle one MCP server for this workspace. Optimistic —
	 * the backend rejects an unknown id, which we surface as the
	 * workspace error and reload the true list. */
	async setMcpEnabled(id: string, enabled: boolean): Promise<void> {
		if (!this.activeWorkspace || this.#mcpBusy || this.mcpServers === null) {
			return;
		}
		this.#mcpBusy = true;
		try {
			this.mcpServers = this.mcpServers.map((r) => (r.id === id ? { ...r, enabled } : r));
			await this.#call(this.activeWorkspace, 'coder_mcp_set_enabled', { id, enabled }, this.activeIde);
			void this.loadMcpServers();
		} catch (e) {
			this.error = e instanceof Error ? e.message : String(e);
			void this.loadMcpServers();
		} finally {
			this.#mcpBusy = false;
		}
	}

	async #loadModelSettings(): Promise<void> {
		const workspace = this.activeWorkspace;
		if (!workspace) {
			return;
		}
		try {
			const loaded = await this.#call<ModelSettings>(workspace, 'coder_get_model_settings', {}, this.activeIde);
			if (this.activeWorkspace !== workspace) {
				return;
			}
			this.modelSettings = loaded;
		} catch {
			if (this.activeWorkspace === workspace) {
				this.modelSettings = null;
			}
		}
		const active = this.turnProvider;
		if (active) {
			void this.loadProviderModels(active.id);
		}
		void this.loadPlanUsage();
	}

	/** The provider the open session picked for itself; `null` when it
	 * follows the workspace's. */
	sessionProvider = $state<ProviderLock | null>(null);
	/** The standard model the open session picked for itself; `null`
	 * when it follows its provider's standard model. */
	sessionModel = $state<string | null>(null);
	/** The reasoning effort the open session picked for itself; `null`
	 * when it follows the workspace's model settings default. */
	sessionReasoningEffort = $state<string | null>(null);
	/** Cached `/v1/models` catalogs per user provider id, used to
	 * populate the session model dropdown when short (≤30 entries)
	 * and to derive per-model reasoning effort levels. */
	providerModels = $state<Record<string, ProviderModelSummary[]>>({});
	#loadingProviderModels = new Set<string>();

	async loadProviderModels(providerId: string): Promise<void> {
		const workspace = this.activeWorkspace;
		if (!workspace || !providerId || providerId in this.providerModels || this.#loadingProviderModels.has(providerId)) {
			return;
		}
		this.#loadingProviderModels.add(providerId);
		try {
			const rows = await this.#call<ProviderModelSummary[]>(
				workspace,
				'coder_list_provider_models',
				{ id: providerId },
				this.activeIde,
			);
			if (this.activeWorkspace === workspace && Array.isArray(rows)) {
				this.providerModels = { ...this.providerModels, [providerId]: rows };
			}
		} catch {
			// Catalog unavailable or older IDE without the method: cache
			// empty so we don't spam retries on every render.
			if (this.activeWorkspace === workspace) {
				this.providerModels = { ...this.providerModels, [providerId]: [] };
			}
		} finally {
			this.#loadingProviderModels.delete(providerId);
		}
	}

	async loadSessionConfig(): Promise<void> {
		const workspace = this.activeWorkspace;
		const session = this.activeSession;
		this.sessionProvider = null;
		this.sessionModel = null;
		this.sessionReasoningEffort = null;
		if (!workspace || !session) {
			return;
		}
		try {
			const cfg = await this.#call<SessionConfig>(
				workspace,
				'coder_session_config',
				{ session_id: session },
				this.activeIde,
			);
			if (this.activeSession !== session || this.activeWorkspace !== workspace) {
				return;
			}
			this.sessionProvider = cfg.session_provider ?? null;
			this.sessionModel = cfg.session_model ?? null;
			this.sessionReasoningEffort = cfg.session_reasoning_effort ?? null;
			const active = this.turnProvider;
			if (active) {
				void this.loadProviderModels(active.id);
			}
			void this.loadPlanUsage();
		} catch {
			// Fallback for older IDEs that only expose `coder_session_provider`.
			try {
				const reply = await this.#call<{ provider: ProviderLock | null }>(
					workspace,
					'coder_session_provider',
					{ session_id: session },
					this.activeIde,
				);
				if (this.activeSession === session && this.activeWorkspace === workspace) {
					this.sessionProvider = reply.provider;
					void this.loadPlanUsage();
				}
			} catch {
				// Older IDE without per-session overrides.
			}
		}
	}

	/** Route the open session through its own provider (`null` = the
	 * workspace's); applies from its next turn. */
	async setSessionProvider(provider: ProviderLock | null): Promise<void> {
		const workspace = this.activeWorkspace;
		const session = this.activeSession;
		if (!workspace || !session) {
			return;
		}
		try {
			await this.#call(workspace, 'coder_set_session_provider', { session_id: session, provider }, this.activeIde);
			if (this.activeSession !== session || this.activeWorkspace !== workspace) {
				return;
			}
			this.sessionProvider = provider;
			// Switching provider resets the session's model slug on the backend.
			this.sessionModel = null;
			this.providerSwitched = true;
			// The previous provider's figures don't apply any more.
			this.planUsage = null;
			this.creditsLeft = null;
			const active = this.turnProvider;
			if (active) {
				void this.loadProviderModels(active.id);
			}
			void this.loadPlanUsage();
		} catch (e) {
			this.error = e instanceof Error ? e.message : String(e);
		}
	}

	/** Override the open session's standard model (`null` = its provider's
	 * standard model); applies from its next turn. */
	async setSessionModel(model: string | null): Promise<void> {
		const workspace = this.activeWorkspace;
		const session = this.activeSession;
		if (!workspace || !session) {
			return;
		}
		try {
			await this.#call(workspace, 'coder_set_session_model', { session_id: session, model }, this.activeIde);
			if (this.activeSession !== session || this.activeWorkspace !== workspace) {
				return;
			}
			this.sessionModel = model;
			// Picking a model when following the workspace pins the current
			// active provider on the backend — mirror that locally.
			if (model !== null && this.sessionProvider === null) {
				const activeId = this.modelSettings?.active_provider;
				this.sessionProvider = activeId ? { kind: 'user', id: activeId } : { kind: 'hf' };
			}
			this.providerSwitched = true;
		} catch (e) {
			this.error = e instanceof Error ? e.message : String(e);
		}
	}

	/** Override the open session's reasoning effort (`null` = follow
	 * workspace model settings); applies from its next turn. */
	async setSessionReasoningEffort(effort: string | null): Promise<void> {
		const workspace = this.activeWorkspace;
		const session = this.activeSession;
		if (!workspace || !session) {
			return;
		}
		try {
			await this.#call(
				workspace,
				'coder_set_session_reasoning_effort',
				{ session_id: session, effort },
				this.activeIde,
			);
			if (this.activeSession !== session || this.activeWorkspace !== workspace) {
				return;
			}
			this.sessionReasoningEffort = effort;
		} catch (e) {
			this.error = e instanceof Error ? e.message : String(e);
		}
	}

	/** Where the open session's `bash` runs (`host` / `container`), and
	 * whether the session is pinned to the host. `null` until loaded. */
	sessionBashTarget = $state<SessionBashTarget | null>(null);

	async loadSessionBashTarget(): Promise<void> {
		const workspace = this.activeWorkspace;
		const session = this.activeSession;
		this.sessionBashTarget = null;
		if (!workspace || !session) {
			return;
		}
		try {
			const reply = await this.#call<SessionBashTarget>(
				workspace,
				'coder_session_bash_target',
				{ session_id: session },
				this.activeIde,
			);
			if (this.activeSession === session) {
				this.sessionBashTarget = reply;
			}
		} catch {
			// An older IDE without the per-session switch: nothing to show.
		}
	}

	/** Pin the open session's `bash` to the host, or let it follow the
	 * dev container again; applies from its next tool call. */
	async setSessionForceHost(forceHost: boolean): Promise<void> {
		const workspace = this.activeWorkspace;
		const session = this.activeSession;
		if (!workspace || !session) {
			return;
		}
		try {
			const reply = await this.#call<SessionBashTarget>(
				workspace,
				'coder_set_session_bash_target',
				{ session_id: session, force_host: forceHost },
				this.activeIde,
			);
			if (this.activeSession === session) {
				this.sessionBashTarget = reply;
			}
		} catch (e) {
			this.error = e instanceof Error ? e.message : String(e);
		}
	}

	/** Plan usage of the active provider when it runs on a ChatGPT
	 * plan (mirror of `ChatGptUsage`); null otherwise or before
	 * any reading. */
	planUsage = $state<PlanUsage | null>(null);

	/** The open session switched provider and no turn has reported
	 * its model yet: the header shows the new provider's own model. */
	providerSwitched = $state(false);

	/** Model the open session's next turn uses: its own override, else
	 * its provider's standard model (mirrors desktop `CoderStore.turnModel`). */
	get turnModel(): string | null {
		if (this.sessionModel) {
			return this.sessionModel;
		}
		const settings = this.modelSettings;
		const pick = this.activeSession ? this.sessionProvider : null;
		if (pick === null) {
			return settings?.resolved_standard_model ?? null;
		}
		if (pick.kind === 'hf') {
			const hfStd = typeof settings?.standard_model === 'string' ? settings.standard_model : '';
			return hfStd || settings?.resolved_standard_model || null;
		}
		const provStd = this.turnProvider?.standard_model;
		return typeof provStd === 'string' && provStd ? provStd : null;
	}

	/** Catalog models offered in the session model picker (only when
	 * the session's provider has a short catalog, ≤30 entries). */
	get sessionModelChoices(): ProviderModelSummary[] {
		const provider = this.turnProvider;
		const rows = provider === null ? null : (this.providerModels[provider.id] ?? null);
		return rows !== null && rows.length > 0 && rows.length <= SESSION_MODEL_MENU_MAX ? rows : [];
	}

	/** Reasoning-effort choices for the session's active model (mirrors
	 * desktop `CoderStore.reasoningChoices`). */
	get reasoningChoices(): { levels: readonly string[]; defaultLevel: string | null; sent: boolean } {
		const active = this.turnProvider;
		const row = active === null ? null : (this.providerModels[active.id]?.find((r) => r.id === this.turnModel) ?? null);
		return {
			levels: row?.reasoning_levels ?? FIXED_REASONING_EFFORTS,
			defaultLevel: row?.default_reasoning_level ?? null,
			sent: active?.kind !== 'anthropic',
		};
	}

	/** Model to name in the session header. */
	get headerModel(): string | null {
		if (this.providerSwitched || !this.tokenUsage?.model) {
			if (this.turnModel) {
				return this.turnModel;
			}
		}
		return this.tokenUsage?.model || null;
	}

	/** OpenRouter credit left (key cap, else account), in dollars. */
	creditsLeft = $state<number | null>(null);

	/** The provider the open session's next turn goes through (its own
	 * pick, else the workspace's); null for the HF route. */
	get turnProvider(): ProviderEntry | null {
		const settings = this.modelSettings;
		const pick = this.activeSession ? this.sessionProvider : null;
		const id = pick === null ? (settings?.active_provider ?? null) : pick.kind === 'user' ? pick.id : null;
		return settings?.providers.find((p) => p.id === id) ?? null;
	}

	/** Refreshes what's left on the turn provider: plan windows for a
	 * ChatGPT plan, dollars for OpenRouter. */
	async loadPlanUsage(): Promise<void> {
		const workspace = this.activeWorkspace;
		const provider = this.turnProvider;
		const kind = provider?.kind;
		if (!workspace || !provider || kind !== 'chat_gpt') {
			this.planUsage = null;
		}
		if (!workspace || !provider || kind !== 'open_router') {
			this.creditsLeft = null;
		}
		if (!workspace || !provider) {
			return;
		}
		try {
			if (kind === 'chat_gpt') {
				this.planUsage = await this.#call<PlanUsage>(
					workspace,
					'coder_plan_usage',
					{ provider_id: provider.id },
					this.activeIde,
				);
			} else if (kind === 'open_router') {
				const credits = await this.#call<{
					total_credits: number;
					total_usage: number;
					key_limit_remaining?: number | null;
				}>(workspace, 'coder_openrouter_credits', { provider_id: provider.id }, this.activeIde);
				this.creditsLeft = credits.key_limit_remaining ?? credits.total_credits - credits.total_usage;
			}
		} catch {
			// Private endpoint or older IDE: keep whatever was shown.
		}
	}

	/** Display label for a provider id (`null` = the implicit HF
	 * route). Falls back to the raw id for a stale entry. */
	providerLabel(id: string | null | undefined): string {
		if (!id) {
			return 'Hugging Face';
		}
		return this.modelSettings?.providers.find((p) => p.id === id)?.label || id;
	}

	/** Switch the workspace's active provider (`null` = Hugging
	 * Face). When the workspace is locked, the lock is rewritten to
	 * the new pick — same semantics as the desktop picker, where a
	 * locked save interprets `active_provider` as the lock's value
	 * and leaves the global default untouched. */
	/** Probe-then-add a user provider (OpenRouter / Anthropic /
	 * custom OpenAI-compat) with its API key, then activate it.
	 * The probe surfaces the upstream failure verbatim ("401
	 * Unauthorized", DNS, …) before anything is persisted. */
	/** Replace the API key of an existing provider: checked against
	 * the provider first, so a typo doesn't silently break it.
	 * Returns whether it was saved. */
	async setProviderKey(provider: ProviderEntry, key: string): Promise<boolean> {
		const workspace = this.activeWorkspace;
		const trimmed = key.trim();
		if (!workspace || !trimmed || this.savingProvider) {
			return false;
		}
		this.savingProvider = true;
		try {
			await this.#call(
				workspace,
				'coder_probe_provider',
				{ base_url: provider.base_url ?? '', api_key: trimmed, kind: provider.kind ?? 'custom' },
				this.activeIde,
			);
			this.modelSettings = await this.#call<ModelSettings>(
				workspace,
				'coder_set_provider_api_key',
				{ id: provider.id, key: trimmed },
				this.activeIde,
			);
			return true;
		} catch (e) {
			this.error = e instanceof Error ? e.message : String(e);
			return false;
		} finally {
			this.savingProvider = false;
		}
	}

	async addProvider(fields: {
		kind: 'open_router' | 'anthropic' | 'custom';
		label: string;
		baseUrl: string;
		apiKey: string;
		standardModel: string;
		cheapModel: string;
		/** Request-payload cap in MB; images are elided from the
		 * wire past ~85 % of it. Null = uncapped. */
		payloadCapMb: number | null;
	}): Promise<boolean> {
		if (!this.activeWorkspace) {
			return false;
		}
		this.savingProvider = true;
		try {
			await this.#call(
				this.activeWorkspace,
				'coder_probe_provider',
				{ base_url: fields.baseUrl, api_key: fields.apiKey, kind: fields.kind },
				this.activeIde,
			);
			const result = await this.#call<{ id: string; settings: ModelSettings }>(
				this.activeWorkspace,
				'coder_add_provider',
				{
					label: fields.label,
					kind: fields.kind,
					base_url: fields.baseUrl,
					api_key: fields.apiKey,
					standard_model: fields.standardModel,
					cheap_model: fields.cheapModel,
					payload_cap_mb: fields.payloadCapMb,
				},
				this.activeIde,
			);
			this.modelSettings = result.settings;
			this.savingProvider = false;
			// Activate what we just added — that's why the user is here.
			await this.setProvider(result.id);
			return true;
		} catch (e) {
			this.error = e instanceof Error ? e.message : String(e);
			this.savingProvider = false;
			return false;
		}
	}

	async setProvider(id: string | null): Promise<void> {
		const settings = this.modelSettings;
		if (!this.activeWorkspace || !settings) {
			return;
		}
		this.savingProvider = true;
		try {
			const next: ModelSettings = { ...settings, active_provider: id };
			if (settings.provider_lock) {
				next.provider_lock = id ? { kind: 'user', id } : { kind: 'hf' };
			}
			await this.#call(this.activeWorkspace, 'coder_set_model_settings', { settings: next }, this.activeIde);
			this.modelSettings = next;
			// Re-read: `resolved_standard_model` is server-derived
			// from the runner's live route, and the context-cap
			// editor keys its override by it — without this refresh
			// a provider switch left the cap editing the *previous*
			// provider's model.
			await this.#loadModelSettings();
		} catch (e) {
			this.error = e instanceof Error ? e.message : String(e);
		} finally {
			this.savingProvider = false;
		}
	}

	/** Toggle the per-workspace provider lock. Locking pins the
	 * current provider; unlocking makes the workspace follow (and
	 * writes) the global default — desktop-picker semantics. */
	/** Fetch the active folder's SCM status (branch + changed
	 * files). Best-effort: an IDE build that predates the method
	 * leaves the card hidden. */
	#scmGeneration = 0;

	/** Shell-container status + action registry. Safe to call on
	 * IDEs without the methods (older binaries) — the error is
	 * swallowed and the panel stays hidden. */
	async loadContainerStatus(): Promise<void> {
		if (!this.activeWorkspace) {
			return;
		}
		try {
			this.containerSnapshot = await this.#call<ContainerSnapshot>(
				this.activeWorkspace,
				'container_status',
				{},
				this.activeIde,
			);
			const action = this.containerSnapshot?.action;
			this.containerBusy = action ? !action.finished : false;
			if (action && !action.finished) {
				this.#scheduleContainerPoll();
			}
		} catch {
			this.containerSnapshot = null;
			this.containerBusy = false;
		}
	}

	/** While a background mutation runs, poll the status so the
	 * panel tracks progress without a long-lived call. */
	#scheduleContainerPoll(): void {
		if (this.#containerPollTimer !== null) {
			return;
		}
		this.#containerPollTimer = setInterval(() => {
			const action = this.containerSnapshot?.action;
			if (!action || action.finished) {
				if (this.#containerPollTimer !== null) {
					clearInterval(this.#containerPollTimer);
					this.#containerPollTimer = null;
				}
				this.containerBusy = false;
				return;
			}
			void this.loadContainerStatus();
		}, 2000);
	}

	/** Fire a shell-container lifecycle mutation (setup / pause /
	 * resume / stop / teardown). Runs in the background on the
	 * IDE — the call returns once started. */
	async containerAction(method: string): Promise<void> {
		if (!this.activeWorkspace || this.containerBusy) {
			return;
		}
		try {
			await this.#call(this.activeWorkspace, method, {}, this.activeIde);
			this.containerBusy = true;
			void this.loadContainerStatus();
		} catch (e) {
			this.error = e instanceof Error ? e.message : String(e);
		}
	}

	/** Per-folder compose snapshot. Folders without a compose file
	 * get an entry too (compose_file: null) so the panel can say
	 * "no services" instead of nothing. */
	async loadProjectCompose(folder: string): Promise<void> {
		if (!this.activeWorkspace) {
			return;
		}
		try {
			const status = await this.#call<ProjectComposeStatus>(
				this.activeWorkspace,
				'project_compose_status',
				{ folder },
				this.activeIde,
			);
			this.projectCompose = { ...this.projectCompose, [folder]: status };
		} catch {
			// Older IDE: leave the folder out of the panel.
		}
	}

	/** Per-folder compose lifecycle mutation (up / pause / resume /
	 * rebuild / stop / down, or service start/stop/restart). */
	async projectComposeAction(method: string, folder: string, service?: string): Promise<void> {
		if (!this.activeWorkspace || this.containerBusy) {
			return;
		}
		try {
			await this.#call(this.activeWorkspace, method, service ? { folder, service } : { folder }, this.activeIde);
			this.containerBusy = true;
			// The action registry rides on container_status; poll it,
			// and refresh the folder's snapshot when it lands.
			void this.loadContainerStatus();
			void this.loadProjectCompose(folder);
		} catch (e) {
			this.error = e instanceof Error ? e.message : String(e);
		}
	}

	async loadScmStatus(): Promise<void> {
		if (!this.activeWorkspace || !this.activeFolder) {
			return;
		}
		// Pin the request's folder AND generation: rapid project
		// switches (or overlapping retries) must not let a slow
		// response for a superseded request clobber the current
		// folder's status / repoUrl (the `#123` autolinker would
		// point at the wrong repo — or lose its links entirely).
		const folder = this.activeFolder;
		const generation = ++this.#scmGeneration;
		const superseded = (): boolean => generation !== this.#scmGeneration || this.activeFolder !== folder;
		this.loadingScm = true;
		try {
			// Retry with backoff: on a slow connection the first
			// attempt right after resume routinely times out, and a
			// one-shot fetch left the links dead until the next
			// folder switch.
			for (const delayMs of [0, 1500, 5000]) {
				if (delayMs > 0) {
					await new Promise((r) => setTimeout(r, delayMs));
				}
				if (superseded()) {
					return;
				}
				try {
					const status = await this.#call<ScmStatus>(
						this.activeWorkspace,
						'workspace_scm_status',
						{ folder },
						this.activeIde,
					);
					if (superseded()) {
						return;
					}
					this.scmStatus = status;
					const url = status.remote_url ?? null;
					this.repoUrl = url;
					const key = this.#repoUrlKey(folder);
					if (url) {
						this.#repoUrlCache[key] = url;
					} else {
						delete this.#repoUrlCache[key];
					}
					try {
						localStorage.setItem(REPO_URLS_KEY, JSON.stringify(this.#repoUrlCache));
					} catch {
						// Quota / private mode: cache is best-effort.
					}
					return;
				} catch {
					// Fall through to the next attempt.
				}
			}
			// Every attempt failed: drop the live SCM card but keep
			// whatever `repoUrl` the cache seeded — a stale link base
			// beats none, and remotes essentially never move.
			if (!superseded()) {
				this.scmStatus = null;
			}
		} finally {
			if (generation === this.#scmGeneration && this.activeFolder === folder) {
				this.loadingScm = false;
			}
		}
	}

	/** Branch review (vs the default branch) for the open session's
	 * folder — `null` when closed. `base_ref === null` after a load
	 * means "nothing to review against" (on the default branch,
	 * detached HEAD, or no remote). */
	review = $state<{
		folder: string;
		base_ref: string | null;
		files: { path: string; status: string }[];
		diff: string;
	} | null>(null);
	loadingReview = $state(false);

	/** Fetch the review payload for `folder` (a worktree root or a
	 * bound folder path) and open the review view. */
	async loadReview(folder: string): Promise<void> {
		if (!this.activeWorkspace || this.loadingReview) {
			return;
		}
		this.loadingReview = true;
		try {
			const r = await this.#call<{
				base_ref: string | null;
				files?: { path: string; status: string }[];
				diff?: string;
			}>(this.activeWorkspace, 'workspace_scm_review', { folder }, this.activeIde);
			this.review = {
				folder,
				base_ref: r.base_ref,
				files: r.files ?? [],
				diff: r.diff ?? '',
			};
		} catch (e) {
			this.error = e instanceof Error ? e.message : String(e);
		} finally {
			this.loadingReview = false;
		}
	}

	/** Re-run the round-trip that failed — the retry button on the
	 * trailing-error bar. The error row stays put; the retry's
	 * output appends below it, same as desktop. */
	async retryLastTurn(): Promise<void> {
		if (!this.activeWorkspace || !this.activeSession || this.busy) {
			return;
		}
		const failed = this.turnError;
		this.turnError = null;
		this.error = null;
		this.busy = true;
		// Light the session-list pip immediately: a retry re-runs
		// the turn without emitting a fresh `user_message`, so the
		// event-driven busy tracking would otherwise leave the row
		// grey until the next list refresh.
		const retriedSession = this.activeSession;
		this.#markBusy(retriedSession, true);
		try {
			await this.#call(
				this.activeWorkspace,
				'coder_retry_last_turn',
				{ session_id: this.activeSession },
				this.activeIde,
			);
		} catch (e) {
			this.busy = false;
			this.#markBusy(retriedSession, false);
			this.turnError = failed;
			this.error = e instanceof Error ? e.message : String(e);
		}
	}

	/** Working-tree diff for the active folder (vs HEAD, untracked
	 * synthesised in, 64 kB cap) — the SCM card's "view changes"
	 * overlay. Null = closed. */
	workingDiff = $state<string | null>(null);
	loadingWorkingDiff = $state(false);

	async loadWorkingDiff(): Promise<void> {
		if (!this.activeWorkspace || !this.activeFolder || this.loadingWorkingDiff) {
			return;
		}
		this.loadingWorkingDiff = true;
		try {
			const result = await this.#call<{ diff: string }>(
				this.activeWorkspace,
				'workspace_scm_diff',
				{ folder: this.activeFolder },
				this.activeIde,
			);
			this.workingDiff = result.diff;
		} catch (e) {
			this.error = e instanceof Error ? e.message : String(e);
		} finally {
			this.loadingWorkingDiff = false;
		}
	}

	closeWorkingDiff(): void {
		this.workingDiff = null;
	}

	closeReview(): void {
		this.review = null;
	}

	/** Outbound prompts not yet confirmed by the backend's echoed
	 * `user_message` event. `sending` while the RPC is in flight;
	 * `unconfirmed` after an error — which does NOT mean lost: a
	 * bridge-side forward timeout (IDE asleep) resolves when the
	 * IDE wakes and drains its socket, at which point the echoed
	 * event reconciles the entry away. `unsent` is the provably-
	 * never-left-the-phone case (transport rejected before writing:
	 * `not connected`) — safe to auto-resend on reconnect, which
	 * `ensureConnected` does. Kept per session so the text is never
	 * lost to a scare: the row renders with copy/resend. */
	pendingSends = $state<PendingSend[]>(loadPendingSends());

	/** Drop the pending entry matching an echoed user message —
	 * called from the live `user_message` handler. Matches by
	 * session + exact text (first hit), so late deliveries clear
	 * their "unconfirmed" row whenever they land. */
	#reconcilePendingSend(sessionId: string, text: string): void {
		const idx = this.pendingSends.findIndex((p) => p.sessionId === sessionId && p.text === text);
		if (idx >= 0) {
			this.pendingSends = this.pendingSends.toSpliced(idx, 1);
			savePendingSends(this.pendingSends);
		}
	}

	/** Re-send an unconfirmed entry. The original may still arrive
	 * (double-send is possible by design — the user decides); the
	 * entry flips back to `sending` and reconciles on either echo. */
	async resendPending(id: string): Promise<void> {
		const entry = this.pendingSends.find((p) => p.id === id);
		if (!entry || !this.activeWorkspace) {
			return;
		}
		entry.status = 'sending';
		entry.error = undefined;
		savePendingSends(this.pendingSends);
		try {
			if (entry.sessionId === this.activeSession) {
				this.busy = true;
			}
			await this.#call(entry.workspace, 'coder_send', { text: entry.text, session_id: entry.sessionId }, entry.ide);
		} catch (e) {
			if (entry.sessionId === this.activeSession) {
				this.busy = false;
			}
			const msg = e instanceof Error ? e.message : String(e);
			entry.status = msg === 'not connected' ? 'unsent' : 'unconfirmed';
			entry.error = msg;
			savePendingSends(this.pendingSends);
		}
	}

	dismissPending(id: string): void {
		this.pendingSends = this.pendingSends.filter((p) => p.id !== id);
		savePendingSends(this.pendingSends);
	}

	/** Ask the fast model for a one-line commit subject from the
	 * active folder's `git diff HEAD`. Mirrors the desktop's
	 * sparkle button. Returns the suggestion; the caller decides
	 * whether to auto-fill. */
	async suggestCommitMessage(): Promise<string | null> {
		if (!this.activeWorkspace || !this.activeFolder) {
			return null;
		}
		try {
			const result = await this.#call<{ message: string }>(
				this.activeWorkspace,
				'workspace_scm_suggest_message',
				{ folder: this.activeFolder },
				this.activeIde,
			);
			return result.message;
		} catch (e) {
			this.error = e instanceof Error ? e.message : String(e);
			return null;
		}
	}

	/** Commit the active folder's staged + unstaged changes. When
	 * `message` is empty, the backend auto-suggests one from the diff
	 * (same fast-model path as the desktop's sparkle button). */
	async commit(message: string, amend = false): Promise<ScmCommitResult | null> {
		if (!this.activeWorkspace || !this.activeFolder) {
			return null;
		}
		this.committing = true;
		try {
			const result = await this.#call<ScmCommitResult>(
				this.activeWorkspace,
				'workspace_scm_commit',
				{ message, amend, folder: this.activeFolder },
				this.activeIde,
			);
			// Refresh status after commit.
			void this.loadScmStatus();
			return result;
		} catch (e) {
			this.error = e instanceof Error ? e.message : String(e);
			return null;
		} finally {
			this.committing = false;
		}
	}

	/** Sync the active folder's branch with upstream — same
	 * context-aware logic as the desktop's "Sync Changes" button:
	 * if behind, pull (rebase) first; if ahead (or after the pull),
	 * push. A diverged branch only pulls on the first click — the
	 * user reviews the rebased history before the next click pushes.
	 * The IDE auto-fetches on its own; this is the manual gesture. */
	async scmSync(): Promise<void> {
		if (!this.activeWorkspace || !this.activeFolder || !this.scmStatus) {
			return;
		}
		this.scmBusy = true;
		this.error = null;
		try {
			const branch = await this.#call<{ ahead: number; behind: number }>(
				this.activeWorkspace,
				'workspace_scm_sync',
				{ folder: this.activeFolder },
				this.activeIde,
			);
			if (this.scmStatus?.branch) {
				this.scmStatus.branch.ahead = branch.ahead;
				this.scmStatus.branch.behind = branch.behind;
			}
			void this.loadScmStatus();
		} catch (e) {
			this.error = e instanceof Error ? e.message : String(e);
		} finally {
			this.scmBusy = false;
		}
	}

	/** Switch the active folder's working tree to a local branch by
	 * name — the "back to main" chip. Errors (dirty tree, unknown
	 * branch) surface verbatim from git. */
	async scmSwitchBranch(name: string): Promise<void> {
		if (!this.activeWorkspace || !this.activeFolder || !name) {
			return;
		}
		this.scmBusy = true;
		this.error = null;
		try {
			await this.#call(
				this.activeWorkspace,
				'workspace_scm_switch_branch',
				{ name, folder: this.activeFolder },
				this.activeIde,
			);
			await this.loadScmStatus();
		} catch (e) {
			this.error = e instanceof Error ? e.message : String(e);
		} finally {
			this.scmBusy = false;
		}
	}

	async setProviderLock(locked: boolean): Promise<void> {
		const settings = this.modelSettings;
		if (!this.activeWorkspace || !settings) {
			return;
		}
		this.savingProvider = true;
		try {
			const active = settings.active_provider ?? null;
			const lock: ProviderLock | null = locked ? (active ? { kind: 'user', id: active } : { kind: 'hf' }) : null;
			const next: ModelSettings = { ...settings, provider_lock: lock };
			await this.#call(this.activeWorkspace, 'coder_set_model_settings', { settings: next }, this.activeIde);
			this.modelSettings = next;
			// Re-read: the lock changes the *effective* route (it
			// beats the global active provider), so the server-derived
			// `resolved_standard_model` — the context-cap editor's
			// key — may flip with it.
			await this.#loadModelSettings();
		} catch (e) {
			this.error = e instanceof Error ? e.message : String(e);
		} finally {
			this.savingProvider = false;
		}
	}

	/** Set the standard model for the Hugging Face route (slug, e.g.
	 * `moonshotai/Kimi-K3` or `owner/name:provider`). Round-trips the
	 * whole settings payload, so the desktop picker and the runner
	 * see it exactly like a desktop save. Empty resets to the
	 * built-in default. HF route only — user providers carry their
	 * model in their own config, which stays desktop-edited. */
	/** Commit the rate-limit fallback chain (comma list in the UI). */
	/** Set (or clear — null) the reasoning-depth pick. Persists
	 * through the same model-settings round-trip as the rest. */
	async setReasoningEffort(effort: string | null): Promise<void> {
		const settings = this.modelSettings;
		if (!this.activeWorkspace || !settings) {
			return;
		}
		this.savingProvider = true;
		try {
			const next: ModelSettings = { ...settings, reasoning_effort: effort };
			await this.#call(this.activeWorkspace, 'coder_set_model_settings', { settings: next }, this.activeIde);
			this.modelSettings = next;
			await this.#loadModelSettings();
		} catch (e) {
			this.error = e instanceof Error ? e.message : String(e);
		} finally {
			this.savingProvider = false;
		}
	}

	/** Set or clear the provider used by `task` sub-agents on the active
	 * provider (workers stay on the top model). */
	async setSubagentModel(pick: SubagentModelPick | null): Promise<void> {
		const settings = this.modelSettings;
		if (!this.activeWorkspace || !settings) {
			return;
		}
		this.savingProvider = true;
		try {
			const activeId = settings.active_provider ?? null;
			const next: ModelSettings =
				activeId === null
					? { ...settings, subagent_model: pick }
					: {
							...settings,
							providers: settings.providers.map((p) =>
								p.id === activeId ? Object.assign({}, p, { subagent_model: pick }) : p,
							),
						};
			await this.#call(this.activeWorkspace, 'coder_set_model_settings', { settings: next }, this.activeIde);
			this.modelSettings = next;
			await this.#loadModelSettings();
		} catch (e) {
			this.error = e instanceof Error ? e.message : String(e);
		} finally {
			this.savingProvider = false;
		}
	}

	async setRotation(slugs: string[]): Promise<void> {
		const settings = this.modelSettings;
		if (!this.activeWorkspace || !settings) {
			return;
		}
		this.savingProvider = true;
		try {
			const rotation = slugs.map((m) => m.trim()).filter((m) => m.length > 0);
			const next: ModelSettings = { ...settings, rotation };
			await this.#call(this.activeWorkspace, 'coder_set_model_settings', { settings: next }, this.activeIde);
			this.modelSettings = next;
			await this.#loadModelSettings();
		} catch (e) {
			this.error = e instanceof Error ? e.message : String(e);
		} finally {
			this.savingProvider = false;
		}
	}

	async setStandardModel(slug: string): Promise<void> {
		const settings = this.modelSettings;
		if (!this.activeWorkspace || !settings) {
			return;
		}
		this.savingProvider = true;
		try {
			const next: ModelSettings = { ...settings, standard_model: slug.trim() };
			await this.#call(this.activeWorkspace, 'coder_set_model_settings', { settings: next }, this.activeIde);
			this.modelSettings = next;
			// Re-read (awaited — the cap editor may open immediately
			// after) so `resolved_standard_model` reflects the
			// runner's fallback chain (e.g. an emptied slug resolving
			// to the built-in default).
			await this.#loadModelSettings();
		} catch (e) {
			this.error = e instanceof Error ? e.message : String(e);
		} finally {
			this.savingProvider = false;
		}
	}

	/** Context-window cap for the current standard model, in
	 * **thousands of tokens (k)**, or null when the catalog window is
	 * used directly. Reads `context_window_overrides[resolved_standard_model]`
	 * (the runner falls back to the suffix-stripped base too, but the
	 * phone edits the resolved slug). */
	get contextCap(): { slug: string; capK: number | null } | null {
		const s = this.modelSettings;
		const slug = (this.activeSession ? this.turnModel : null) ?? s?.resolved_standard_model;
		if (!s || !slug) {
			return null;
		}
		const tokens = s.context_window_overrides?.[slug];
		return { slug, capK: tokens && tokens > 0 ? Math.round(tokens / 1000) : null };
	}

	/** Set or clear the context-window cap for the session's active
	 * model (or workspace standard model), in **k** (`500` → a 500k
	 * cap). `capK <= 0` / null clears the override (back to the
	 * catalog window). Round-trips through `coder_set_model_settings`
	 * so the desktop picker and the runner both pick it up. */
	async setContextCap(capK: number | null): Promise<void> {
		const settings = this.modelSettings;
		const slug = (this.activeSession ? this.turnModel : null) ?? settings?.resolved_standard_model;
		if (!this.activeWorkspace || !settings || !slug) {
			return;
		}
		this.savingProvider = true;
		try {
			const overrides = { ...settings.context_window_overrides };
			if (capK && capK > 0) {
				overrides[slug] = Math.round(capK) * 1000;
			} else {
				delete overrides[slug];
			}
			const next: ModelSettings = { ...settings, context_window_overrides: overrides };
			await this.#call(this.activeWorkspace, 'coder_set_model_settings', { settings: next }, this.activeIde);
			this.modelSettings = next;
		} catch (e) {
			this.error = e instanceof Error ? e.message : String(e);
		} finally {
			this.savingProvider = false;
		}
	}

	/** Create a new coder session and show it. The blank session is
	 * only mounted in memory (nothing on disk until the first send),
	 * so we deliberately don't `coder_open_session` it — that loads
	 * the JSONL and would error with "no such file". */
	async newSession(): Promise<void> {
		if (!this.activeWorkspace) {
			return;
		}
		try {
			const summary = await this.#call<SessionSummary>(
				this.activeWorkspace,
				'coder_new_session',
				{ folder: this.activeFolder },
				this.activeIde,
			);
			this.sessions = [summary, ...this.sessions];
			this.#ensureSubscribed(this.activeWorkspace, this.activeIde);
			this.activeSession = summary.id;
			this.rows = [];
			this.busy = false;
			this.turnError = null;
			this.retryNotice = null;
			this.providerSwitched = false;
			this.sessionProvider = null;
			this.sessionModel = null;
			this.sessionReasoningEffort = null;
			this.sessionBashTarget = null;
			this.sessionTodos = [];
			this.hasMoreHistory = false;
			this.#oldestEventOrdinal = 0;
			this.loadingOlder = false;
			this.olderHistoryError = null;
			this.#deferredSubagentFinishes.clear();
			this.awaitingInput = false;
			this.pendingPrompt = null;
			this.error = null;
			void this.loadSessionConfig();
			void this.loadSessionBashTarget();
		} catch (e) {
			this.error = e instanceof Error ? e.message : String(e);
		}
	}

	/** Archive or unarchive a session without deleting it. Persists on
	 * the IDE host and broadcasts `session_list_changed` so desktop and
	 * every connected companion stay in sync. */
	async setSessionArchived(id: string, archived: boolean): Promise<void> {
		if (!this.activeWorkspace) {
			return;
		}
		const prev = this.sessions;
		this.sessions = this.sessions.map((s) => (s.id === id ? { ...s, archived } : s));
		try {
			await this.#call(
				this.activeWorkspace,
				'coder_set_session_archived',
				{ id, archived, folder: this.activeFolder },
				this.activeIde,
			);
		} catch (e) {
			this.sessions = prev;
			this.error = e instanceof Error ? e.message : String(e);
		}
	}

	/** Delete a session by id. */
	async deleteSession(id: string): Promise<void> {
		if (!this.activeWorkspace) {
			return;
		}
		try {
			await this.#call(this.activeWorkspace, 'coder_delete_session', { id, folder: this.activeFolder }, this.activeIde);
			this.sessions = this.sessions.filter((s) => s.id !== id);
			if (this.activeSession === id) {
				this.closeSession();
			}
		} catch (e) {
			this.error = e instanceof Error ? e.message : String(e);
		}
	}

	/** Open a session: subscribe to live events, then observe-open on
	 * the backend — the transcript replay rides in the RPC response
	 * (so it can't race the subscription, and the desktop's own
	 * session view is never touched). */
	async openSession(id: string): Promise<void> {
		if (!this.activeWorkspace) {
			return;
		}
		this.activeSession = id;
		this.rows = [];
		this.busy = false;
		this.turnError = null;
		this.retryNotice = null;
		this.providerSwitched = false;
		this.sessionProvider = null;
		this.sessionModel = null;
		this.sessionReasoningEffort = null;
		this.sessionBashTarget = null;
		this.sessionTodos = [];
		this.awaitingInput = false;
		this.pendingPrompt = null;
		this.hasMoreHistory = false;
		this.#oldestEventOrdinal = 0;
		this.loadingOlder = false;
		this.olderHistoryError = null;
		this.#deferredSubagentFinishes.clear();
		this.error = null;
		try {
			this.#ensureSubscribed(this.activeWorkspace, this.activeIde);
			await this.#openAndReplay(id);
			if (this.activeSession !== id) {
				return;
			}
			void this.loadSessionConfig();
			void this.loadSessionBashTarget();
			// A session that died mid-turn (restart, abort) gets the
			// same retry bar an errored one does — the transcript
			// alone makes it look like the agent just stopped. Only
			// when nothing is running: a replay of an in-flight
			// session assert `busy` and the bar hides on that.
			const meta = this.sessions.find((x) => x.id === id);
			if (meta?.interrupted && !this.busy && !this.turnError) {
				this.turnError = 'This turn never finished (interrupted by a restart or stop) — retry to relaunch it.';
			}
		} catch (e) {
			if (this.activeSession === id) {
				this.error = e instanceof Error ? e.message : String(e);
			}
		}
	}

	/** How many events the open / older-page calls ask for. Sized so
	 * the phone renders quickly (its render window starts at 50
	 * rows) while one page of scrolling feels instant. */
	static readonly HISTORY_PAGE_EVENTS = 120;

	/** Observe-open `id` and reduce the returned replay into rows.
	 * The trailing `turn_complete` terminator clears `busy`; a
	 * still-streaming background turn re-asserts it via `in_flight`
	 * (mirrors the desktop's replay handling). The replay is
	 * windowed (`max_events`) so a long / image-heavy session
	 * doesn't ship its whole history over the WS up front — the
	 * `history_window_start` boundary event seeds `hasMoreHistory`. */
	async #openAndReplay(id: string): Promise<void> {
		const workspace = this.activeWorkspace;
		const folder = this.activeFolder;
		if (!workspace) {
			return;
		}
		const observed = await this.#call<ObservedSession>(
			workspace,
			'coder_open_session',
			{ id, folder, max_events: CompanionState.HISTORY_PAGE_EVENTS },
			this.activeIde,
		);
		if (this.activeSession !== id || this.activeWorkspace !== workspace) {
			return;
		}
		if (Array.isArray(observed.todos) && observed.todos.length > 0) {
			this.sessionTodos = observed.todos;
		}
		for (const event of observed.events ?? []) {
			this.#onCoderEvent({ folder: folder ?? '', session_id: id, event }, true);
		}
		if (observed.has_more && !this.hasMoreHistory && this.#oldestEventOrdinal > 0) {
			this.hasMoreHistory = true;
		}
		if (observed.in_flight) {
			this.busy = true;
		}
		// Re-derive the parked ask_user prompt from the reduced rows:
		// the trailing turn_complete cleared `pendingPrompt` again
		// (the ask's own answer never made it to disk while parked),
		// and a session can sit idle-with-prompt without a running
		// turn (in_flight false after a restart).
		const pending = this.rows.find((r) => r.kind === 'ask_user' && !r.answered);
		if (pending && pending.kind === 'ask_user' && pending.questions.length > 0) {
			this.awaitingInput = true;
			this.pendingPrompt = { callId: pending.callId, questions: pending.questions };
		}
	}

	/** Fetch the next-older page of the open session's transcript
	 * and prepend it. Called by the view when upward scroll has
	 * exhausted the locally-windowed rows. No-op when there's
	 * nothing older or a fetch is already in flight. */
	async loadOlderHistory(): Promise<number> {
		if (!this.activeWorkspace || !this.activeSession || !this.hasMoreHistory || this.loadingOlder) {
			return 0;
		}
		const workspace = this.activeWorkspace;
		const folder = this.activeFolder;
		const sessionId = this.activeSession;
		this.loadingOlder = true;
		this.olderHistoryError = null;
		try {
			const page = await this.#call<HistoryWindow>(
				workspace,
				'coder_session_history_older',
				{
					id: sessionId,
					folder,
					before_event_ordinal: this.#oldestEventOrdinal,
					max_events: CompanionState.HISTORY_PAGE_EVENTS,
				},
				this.activeIde,
			);
			// Discard late replies if the user switched sessions/folders
			// while this older page was in flight.
			if (this.activeWorkspace !== workspace || this.activeFolder !== folder || this.activeSession !== sessionId) {
				return 0;
			}
			// Reduce the page's events into a throwaway buffer (the
			// reducer + helpers target `#rowsOverride` while set),
			// then prepend it in one assignment so the view's window
			// slice moves once and the scroll anchor holds position.
			const older: TranscriptRow[] = [];
			this.#rowsOverride = older;
			try {
				for (const event of page.events ?? []) {
					this.#onCoderEvent({ folder: folder ?? '', session_id: sessionId, event }, true);
				}
			} finally {
				this.#rowsOverride = null;
			}
			// Reconcile cross-page state & dedupe stable-id rows in case
			// an older IDE build still returns overlapping events.
			const existingKeys = new Set<string>();
			for (const r of this.rows) {
				if (r.kind === 'tool' || r.kind === 'ask_user' || r.kind === 'subagent') {
					existingKeys.add(`${r.kind}:${r.id}`);
				}
			}
			const uniqueOlder = older.filter((r) => {
				if (r.kind === 'tool' || r.kind === 'ask_user' || r.kind === 'subagent') {
					if (existingKeys.has(`${r.kind}:${r.id}`)) {
						return false;
					}
					existingKeys.add(`${r.kind}:${r.id}`);
				}
				// Apply any `subagent_finished` that arrived in a newer
				// window to a `subagent` card paged in here.
				if (r.kind === 'subagent' && !r.finished) {
					const deferred = this.#deferredSubagentFinishes.get(r.subagentId);
					if (deferred) {
						r.finished = true;
						r.wasError = deferred.wasError;
						r.resultPreview = deferred.resultPreview;
						r.tokensUsedEstimate = deferred.tokensUsedEstimate;
						this.#deferredSubagentFinishes.delete(r.subagentId);
					}
				}
				return true;
			});
			this.lastOlderPageRows = uniqueOlder.length;
			this.hasMoreHistory = page.has_more;
			this.#oldestEventOrdinal = page.before_event_ordinal;
			if (uniqueOlder.length > 0) {
				this.rows = [...uniqueOlder, ...this.rows];
				this.prependSeq += 1;
			}
			return uniqueOlder.length;
		} catch (e) {
			if (this.activeSession === sessionId && this.activeWorkspace === workspace) {
				this.olderHistoryError = e instanceof Error ? e.message : String(e);
			}
			return 0;
		} finally {
			if (this.activeSession === sessionId) {
				this.loadingOlder = false;
			}
		}
	}

	closeSession(): void {
		const hadSession = this.activeSession !== null;
		this.activeSession = null;
		this.review = null;
		this.rows = [];
		this.busy = false;
		this.turnError = null;
		this.retryNotice = null;
		this.providerSwitched = false;
		this.sessionProvider = null;
		this.sessionModel = null;
		this.sessionReasoningEffort = null;
		this.sessionBashTarget = null;
		this.sessionTodos = [];
		// Returning to the workspace view after time inside a session:
		// the list is stale by then (renames, coordinator-spawned
		// workers, updated_at ordering) — refresh it in the
		// background, along with the SCM card the session's commits
		// may have changed. Guarded so the teardown callers
		// (closeWorkspace, unpair) with no workspace left don't fire.
		if (hadSession && this.activeWorkspace) {
			void this.#refreshSessions();
			void this.loadScmStatus();
		}
		this.awaitingInput = false;
		this.pendingPrompt = null;
		this.hasMoreHistory = false;
		this.#oldestEventOrdinal = 0;
		this.loadingOlder = false;
		this.olderHistoryError = null;
		this.#deferredSubagentFinishes.clear();
	}

	/** Rename the session the phone has open. The backend persists
	 * a `TitleUpdate` and broadcasts `session_title_updated`, which
	 * both the desktop panel and this phone's own subscription apply
	 * — so the rename propagates to the IDE without a refresh. */
	async renameSession(title: string): Promise<void> {
		if (!this.activeWorkspace || !this.activeSession || !title.trim()) {
			return;
		}
		try {
			await this.#call(
				this.activeWorkspace,
				'coder_rename_session',
				{ id: this.activeSession, title: title.trim(), folder: this.activeFolder },
				this.activeIde,
			);
		} catch (e) {
			this.error = e instanceof Error ? e.message : String(e);
		}
	}

	/** Send a prompt to the session the phone has open. Targeted by
	 * `session_id` so it can't land in whatever session the desktop
	 * happens to have visible. */
	async sendPrompt(text: string, images: { data_url: string; mime: string }[] = []): Promise<void> {
		if (!this.activeWorkspace || !this.activeSession || (!text.trim() && images.length === 0)) {
			return;
		}
		// Consume a prepared edit-and-resend: the truncation happens
		// now, at commit time. A failure leaves the transcript
		// intact and the text in the composer.
		const rewindTo = this.pendingRevertRowId;
		if (rewindTo !== null) {
			this.pendingRevertRowId = null;
			const reverted = await this.revertToMessage(rewindTo);
			if (reverted === null) {
				return;
			}
		}
		const entry: PendingSend = {
			id: `send-${Date.now()}-${Math.random().toString(36).slice(2, 8)}`,
			sessionId: this.activeSession,
			workspace: this.activeWorkspace,
			ide: this.activeIde,
			text,
			status: 'sending',
		};
		this.pendingSends = [...this.pendingSends, entry];
		savePendingSends(this.pendingSends);
		try {
			// A silently-dead socket (backgrounded PWA, network blip)
			// reconnects here instead of failing the send and making
			// the user refresh + re-tap. The entry is already parked
			// as `sending`, so the reconnect's own unsent-flush can't
			// double-send it.
			if (!this.#socket?.isOpen()) {
				await this.ensureConnected();
			}
			this.busy = true;
			// Images ride the same frame. They're deliberately NOT part
			// of the pending-send persistence — base64 payloads would
			// blow the localStorage quota; a failed send keeps the
			// text resendable and drops the attachments.
			const params = { text, session_id: this.activeSession, images };
			try {
				await this.#call(this.activeWorkspace, 'coder_send', params, this.activeIde);
			} catch (e) {
				// Transport-level failures (zombie socket, timed-out
				// call, connection dropped mid-flight) get one
				// automatic teardown-reconnect-retry instead of
				// bouncing the user to a manual refresh. Anything
				// else (a real error from the IDE) surfaces as-is.
				if (!isTransportError(e)) {
					throw e;
				}
				this.#socket?.close();
				this.#socket = null;
				await this.ensureConnected();
				await this.#call(this.activeWorkspace, 'coder_send', params, this.activeIde);
			}
		} catch (e) {
			// NOT necessarily lost: a bridge forward timeout (IDE
			// asleep / offline) often completes when the IDE wakes —
			// the echoed `user_message` then reconciles this entry
			// away. Surface the state on the row itself instead of a
			// scary global error.
			this.busy = false;
			const target = this.pendingSends.find((p) => p.id === entry.id);
			if (target) {
				const msg = e instanceof Error ? e.message : String(e);
				// `not connected` is thrown before anything hits the
				// wire — the message provably never left the phone,
				// so it's auto-resent on reconnect instead of asking.
				target.status = msg === 'not connected' ? 'unsent' : 'unconfirmed';
				target.error = msg;
				savePendingSends(this.pendingSends);
			}
		}
	}

	/** 0-based index of a user row counted from the transcript's
	 * END (last user row = 0). The phone's transcript is windowed —
	 * the head may not be loaded — so an absolute start-counted
	 * ordinal silently undercounts and once truncated a session at
	 * the wrong message. The window always includes the tail, so
	 * counting backwards is exact; the backend translates to the
	 * absolute ordinal against the on-disk record count. */
	#userFromEnd(rowId: string): number | null {
		let fromEnd = 0;
		let seen = false;
		for (let i = this.rows.length - 1; i >= 0; i -= 1) {
			const row = this.rows[i];
			if (!row || row.kind !== 'user' || row.queued) {
				continue;
			}
			if (row.id === rowId) {
				seen = true;
				break;
			}
			fromEnd += 1;
		}
		return seen ? fromEnd : null;
	}

	/** Revert the open session to just before the user message with
	 * `rowId` (dropping it and everything after from disk), repaint
	 * the transcript from the truncated JSONL, and return the
	 * dropped prompt text so the caller can seed the composer
	 * ("edit & resend") or re-send it verbatim ("replay"). Refused
	 * by the backend mid-turn; the UI hides the affordance while
	 * busy. */
	/** Prepare an edit-and-resend without touching the transcript:
	 * returns the row's text for the composer and marks the rewind
	 * point for the next send. */
	prepareEditAndResend(rowId: string): { text: string; images: string[] } | null {
		const row = this.rows.find((r) => r.kind === 'user' && r.id === rowId);
		if (!row || row.kind !== 'user') {
			return null;
		}
		this.pendingRevertRowId = rowId;
		return { text: row.text, images: row.images };
	}

	/** Back out of a prepared edit-and-resend. Nothing was written,
	 * so this is just dropping the marker. */
	cancelPendingRevert(): void {
		this.pendingRevertRowId = null;
	}

	/** Rows a prepared edit-and-resend would drop (target row and
	 * everything after) — for the warning bar's count. */
	get pendingRevertDropCount(): number {
		const id = this.pendingRevertRowId;
		if (!id) {
			return 0;
		}
		const idx = this.rows.findIndex((r) => r.kind === 'user' && r.id === id);
		return idx === -1 ? 0 : this.rows.length - idx;
	}

	async revertToMessage(rowId: string): Promise<string | null> {
		if (!this.activeWorkspace || !this.activeSession || this.busy) {
			return null;
		}
		const fromEnd = this.#userFromEnd(rowId);
		if (fromEnd === null) {
			return null;
		}
		const sessionId = this.activeSession;
		try {
			const reverted = await this.#call<{ text: string }>(
				this.activeWorkspace,
				'coder_revert_to_message',
				{ session_id: sessionId, user_from_end: fromEnd },
				this.activeIde,
			);
			// Repaint from the truncated JSONL.
			this.rows = [];
			await this.#openAndReplay(sessionId);
			return reverted.text;
		} catch (e) {
			this.error = e instanceof Error ? e.message : String(e);
			return null;
		}
	}

	/** Replay from the user message with `rowId`: revert to just
	 * before it, then immediately re-send the dropped prompt
	 * verbatim — "re-run this turn". */
	/** Id of the first tool call an assistant row issued, or null
	 * when it issued none (a plain answer, which a resume can't
	 * target). This id — persisted and unique — is the resume
	 * anchor: no index, so nothing can drift between what the
	 * phone counts in its windowed transcript and what the backend
	 * counts on disk. Scans the rows that follow the bubble up to
	 * the next assistant/user row. */
	resumeAnchorFor(rowId: string): string | null {
		const start = this.rows.findIndex((r) => r.kind === 'assistant' && r.id === rowId);
		if (start === -1) {
			return null;
		}
		for (let i = start + 1; i < this.rows.length; i += 1) {
			const row = this.rows[i];
			if (!row || row.kind === 'assistant' || row.kind === 'user') {
				return null;
			}
			if (row.kind === 'tool') {
				return row.id;
			}
		}
		return null;
	}

	/** Re-run the tool calls of a mid-turn agent message: the
	 * transcript is truncated to just after it, its tool results
	 * are dropped, and the turn continues with the calls
	 * re-dispatched against current workspace state. The phone's
	 * "restart from here" on an assistant bubble. */
	async resumeFromAssistant(rowId: string): Promise<void> {
		if (!this.activeWorkspace || !this.activeSession || this.busy) {
			return;
		}
		const anchor = this.resumeAnchorFor(rowId);
		if (anchor === null) {
			// Shouldn't happen (the chip is gated on the same check),
			// but say so rather than no-op silently.
			this.turnError = 'That message issued no tool calls, so there is nothing to re-run from it.';
			return;
		}
		const sessionId = this.activeSession;
		try {
			await this.#call(
				this.activeWorkspace,
				'coder_resume_from_assistant',
				{ session_id: sessionId, tool_call_id: anchor },
				this.activeIde,
			);
			this.busy = true;
			this.#markBusy(sessionId, true);
		} catch (e) {
			// Surface in the transcript's own error bar, not just the
			// transient toast — a failed restart that looks like
			// "nothing happened" is worse than a loud message.
			const msg = e instanceof Error ? e.message : String(e);
			this.turnError = `Restart failed: ${msg}`;
			this.error = msg;
		}
	}

	async replayFromMessage(rowId: string): Promise<void> {
		const text = await this.revertToMessage(rowId);
		if (text !== null && text.trim()) {
			await this.sendPrompt(text);
		}
	}

	/** Abort the open session's running turn. */
	async abort(): Promise<void> {
		if (!this.activeWorkspace || !this.activeSession) {
			return;
		}
		try {
			await this.#call(this.activeWorkspace, 'coder_abort', { session_id: this.activeSession }, this.activeIde);
		} catch (e) {
			this.error = e instanceof Error ? e.message : String(e);
		}
	}

	/** Un-queue a still-queued steer: pop it out of the backend's
	 * pending-steer queue and return its text so the caller can seed
	 * the composer ("edit before it lands"). The matching
	 * `steer_drained` event removes the queued row over the event
	 * channel. `null` when the steer already drained (too late) —
	 * the caller leaves the draft alone. Session-targeted by id (the
	 * session the phone has open), like send/abort. */
	async unqueueSteer(rowId: string): Promise<string | null> {
		if (!this.activeWorkspace || !this.activeSession) {
			return null;
		}
		try {
			const res = await this.#call<{ text: string | null }>(
				this.activeWorkspace,
				'coder_unqueue_steer',
				{ session_id: this.activeSession, id: rowId },
				this.activeIde,
			);
			return res.text;
		} catch (e) {
			this.error = e instanceof Error ? e.message : String(e);
			return null;
		}
	}

	/** "Go now" on a queued steer: cancel the running turn so the
	 * spawn loop drains this steer into a fresh turn immediately
	 * instead of waiting for the current turn to settle. The backend
	 * emits `steer_drained` + a fresh `user_message` over the event
	 * channel, so the transcript updates itself. A stale tap (the
	 * runner already drained it) is a silent no-op. */
	async drainSteerNow(rowId: string): Promise<void> {
		if (!this.activeWorkspace || !this.activeSession) {
			return;
		}
		try {
			await this.#call(
				this.activeWorkspace,
				'coder_drain_steer_now',
				{ session_id: this.activeSession, id: rowId },
				this.activeIde,
			);
		} catch (e) {
			this.error = e instanceof Error ? e.message : String(e);
		}
	}

	/** Respond to an ask_user prompt. */
	async respondToPrompt(
		callId: string,
		answers: Array<{ question_id: string; selected: string[]; free_text: string }>,
	): Promise<void> {
		if (!this.activeWorkspace) {
			return;
		}
		try {
			await this.#call(
				this.activeWorkspace,
				'coder_respond_to_prompt',
				{ call_id: callId, response: { answers } },
				this.activeIde,
			);
			this.awaitingInput = false;
			this.pendingPrompt = null;
			// Mark the ask_user row as answered.
			const row = this.rows.find((r) => r.kind === 'ask_user' && r.callId === callId);
			if (row && row.kind === 'ask_user') {
				row.answered = true;
			}
		} catch (e) {
			this.error = e instanceof Error ? e.message : String(e);
		}
	}

	#ensureSubscribed(workspace: string, ide = ''): void {
		if (!this.#socket || !this.connection) {
			return;
		}
		const key = `${ide}\u0000${workspace}`;
		if (this.#subscriptions.has(key)) {
			return;
		}
		if (this.#subscriptions.size === 0) {
			this.#socket.onEvent((raw) => this.#onCoderEvent(raw));
		}
		this.#socket.subscribe(this.connection.token, workspace, ide);
		this.#subscriptions.add(key);
	}

	/** Reduce a coder event envelope onto the transcript rows. */
	/** Toggle a session's busy state in the `busySessions` set.
	 * Replaces the set so Svelte reactivity fires. */
	/** Flip a session's failed-last-turn badge in the list, live —
	 * the authoritative value still comes from the backend scan on
	 * the next session-list fetch. */
	#markSessionError(sid: string, failed: boolean): void {
		const row = this.sessions.find((x) => x.id === sid);
		if (row && Boolean(row.last_error) !== failed) {
			row.last_error = failed;
		}
	}

	#markBusy(sid: string, busy: boolean): void {
		const next = new Set(this.busySessions);
		if (busy) {
			next.add(sid);
		} else {
			next.delete(sid);
		}
		if (next.size !== this.busySessions.size || [...next].some((s) => !this.busySessions.has(s))) {
			this.busySessions = next;
		}
	}

	/** Seed the session list's "running" pips from the backend's
	 * authoritative set. The pip is otherwise event-driven and
	 * misses sessions already in flight when the phone subscribes,
	 * and queued steers (which emit no live `user_message`). Called
	 * on workspace open and each folder's session-list refresh. */
	async #loadRunningSessions(): Promise<void> {
		if (!this.activeWorkspace) {
			return;
		}
		try {
			const running = await this.#call<string[]>(
				this.activeWorkspace,
				'coder_running_sessions',
				{ folder: this.activeFolder },
				this.activeIde,
			);
			this.busySessions = new Set(running);
		} catch {
			// An IDE build that predates the method leaves the pip
			// event-driven (degrades to the old behaviour).
		}
	}

	#onCoderEvent(raw: unknown, fromReplay = false): void {
		// eslint-disable-next-line typescript-eslint/no-unsafe-type-assertion
		const envelope = (raw ?? {}) as CoderEventEnvelope;
		const ev = envelope.event;
		if (!ev) {
			return;
		}
		// Cross-carrier filter: subscriptions accumulate for the
		// socket's lifetime (previously-visited workspaces keep
		// streaming), and folder paths / workspace slugs collide
		// across hosts — so events tagged for a different IDE or
		// workspace than the one the phone is looking at must not
		// touch pips, attention dots or the transcript. Untagged
		// envelopes (older bridge, local replay reduction) pass.
		if (typeof envelope.ide === 'string' && this.activeWorkspace !== null) {
			if (envelope.ide !== this.activeIde || envelope.workspace !== this.activeWorkspace) {
				return;
			}
		}

		// --- Per-session busy tracking (for the session list's
		// running pip and the project chips' folder pips).
		// Processed for *all* sessions before the active-session
		// filter below, so a background session's pip stays lit
		// while the user browses the list. The set is seeded from
		// the backend on load and then kept current by *live*
		// events; replay only asserts it via the batch's `in_flight`
		// flag. A live completion in another folder lights that
		// project chip's "finished" dot — a replayed one never does.
		const eventSid = envelope.session_id;
		const eventFolder = envelope.folder || this.activeFolder || '';
		// Title updates apply to the sessions list (and the open
		// header, which reads from it) regardless of which session
		// is active — processed before the active-session filter so
		// a rename from the desktop, or of a background session,
		// still lands.
		if (ev.kind === 'session_title_updated') {
			this.#updateSessionTitle(str(ev, 'id'), str(ev, 'title'));
			return;
		}
		if (ev.kind === 'session_worktree_changed') {
			this.#updateSessionWorktree(
				str(ev, 'id'),
				typeof ev['worktree_root'] === 'string' ? ev['worktree_root'] : null,
				typeof ev['worktree_branch'] === 'string' ? ev['worktree_branch'] : null,
			);
			return;
		}
		if (ev.kind === 'workspace_folders_changed') {
			void this.#refreshFolders();
			return;
		}
		if (ev.kind === 'model_settings_changed') {
			void this.#loadModelSettings();
			return;
		}
		if (ev.kind === 'session_config_changed') {
			if (eventSid && eventSid === this.activeSession) {
				const rawProv = asRecord(ev['session_provider']);
				const nextProv: ProviderLock | null =
					rawProv?.['kind'] === 'hf'
						? { kind: 'hf' }
						: rawProv?.['kind'] === 'user' && typeof rawProv['id'] === 'string'
							? { kind: 'user', id: rawProv['id'] }
							: null;
				const nextModel = typeof ev['session_model'] === 'string' && ev['session_model'] ? ev['session_model'] : null;
				const nextEffort =
					typeof ev['session_reasoning_effort'] === 'string' && ev['session_reasoning_effort']
						? ev['session_reasoning_effort']
						: null;
				const nextForceHost = bool(ev, 'force_host_override');
				const providerChanged = JSON.stringify(this.sessionProvider) !== JSON.stringify(nextProv);
				const modelChanged = this.sessionModel !== nextModel;
				this.sessionProvider = nextProv;
				this.sessionModel = nextModel;
				this.sessionReasoningEffort = nextEffort;
				if (providerChanged || modelChanged) {
					this.providerSwitched = true;
					const active = this.turnProvider;
					if (active) {
						void this.loadProviderModels(active.id);
					}
					if (providerChanged) {
						this.planUsage = null;
						this.creditsLeft = null;
						void this.loadPlanUsage();
					}
				}
				if (this.sessionBashTarget && this.sessionBashTarget.force_host !== nextForceHost) {
					this.sessionBashTarget = { ...this.sessionBashTarget, force_host: nextForceHost };
					void this.loadSessionBashTarget();
				}
			}
			return;
		}
		// Don't let a *replayed* user_message / turn flip the pip:
		// a windowed replay pairs its user_message with a trailing
		// turn_complete terminator, so a settled session nets out —
		// but a queued steer replays a user_message with no
		// terminator, and would leave the pip stuck on. The pip is
		// driven by live events + the backend-seeded set; replay
		// only lights it via the batch's `in_flight` flag.
		if (eventSid) {
			if (ev.kind === 'replay' && bool(ev, 'in_flight')) {
				this.#markBusy(eventSid, true);
				this.#sessionFolder.set(eventSid, eventFolder);
			} else if (!fromReplay && (ev.kind === 'user_message' || ev.kind === 'assistant_message_start')) {
				// `assistant_message_start` covers turn starts that
				// don't emit a user message (retry-last-turn, resume
				// paths) — any live assistant activity means running.
				this.#markBusy(eventSid, true);
				this.#sessionFolder.set(eventSid, eventFolder);
				// A fresh live message clears the row's stale
				// failed-turn badge without waiting for a refetch.
				this.#markSessionError(eventSid, false);
			} else if (!fromReplay && (ev.kind === 'turn_complete' || ev.kind === 'aborted' || ev.kind === 'error')) {
				if (ev.kind === 'error') {
					this.#markSessionError(eventSid, true);
				}
				// `!fromReplay`: every windowed replay ends with a
				// synthetic terminator (the busy-reset for settled
				// sessions), which would flip a genuinely-running
				// session's pip off right after the batch's
				// `in_flight` lit it — opening a running session and
				// backing out showed it grey until the next refresh.
				this.#markBusy(eventSid, false);
				// A live turn_complete in a folder the phone isn't
				// looking at lights that project chip's "finished"
				// dot (cleared when the user opens the folder).
				if (!fromReplay && ev.kind === 'turn_complete' && eventFolder && eventFolder !== this.activeFolder) {
					if (!this.folderAttention.has(eventFolder)) {
						const next = new Set(this.folderAttention);
						next.add(eventFolder);
						this.folderAttention = next;
					}
				}
			}
		}

		// Only render transcript events for the session the phone
		// has open.
		if (this.activeSession && eventSid && eventSid !== this.activeSession) {
			return;
		}
		// A `replay` batch packs a whole session's historic events
		// into one envelope. Unpack and feed each inner event back
		// through this reducer.
		if (ev.kind === 'replay') {
			const inner = ev.events;
			if (Array.isArray(inner)) {
				for (const e of inner) {
					this.#onCoderEvent({ ...envelope, event: e }, true);
				}
			}
			if (bool(ev, 'in_flight')) {
				this.busy = true;
			}
			return;
		}
		if (typeof ev.kind !== 'string') {
			return;
		}
		// The windowed-replay boundary event: records where the
		// visible window starts and flags that older history exists.
		if (ev.kind === 'history_window_start') {
			this.hasMoreHistory = true;
			this.#oldestEventOrdinal = num(ev, 'before_event_ordinal');
			return;
		}
		const rows = this.#rowsOverride ?? this.rows;
		// Hydrating an older history page into a throwaway buffer:
		// build rows, touch **no** session-level live state. Those
		// pages are historical and carry no terminator, so their
		// `assistant_message_start` / `ask_user` events would leave
		// `busy` (and the prompt parking) stuck on — which silently
		// disabled every affordance gated on "idle", including the
		// restart-from-here chip and the composer's send path.
		const hydrating = this.#rowsOverride !== null;
		// Any other live event supersedes a pending retry notice —
		// deltas mean the retry worked, terminators mean it settled.
		if (!fromReplay && ev.kind !== 'retry_backoff' && this.retryNotice !== null && !this.#rowsOverride) {
			this.retryNotice = null;
		}
		switch (ev.kind) {
			case 'retry_backoff': {
				if (!fromReplay && !this.#rowsOverride) {
					this.retryNotice = {
						model: str(ev, 'model'),
						status: num(ev, 'status'),
						attempt: num(ev, 'attempt'),
						maxAttempts: num(ev, 'max_attempts'),
						delayMs: num(ev, 'delay_ms'),
						rotatedTo: str(ev, 'rotated_to') || null,
						at: Date.now(),
					};
				}
				break;
			}
			case 'user_message': {
				if (!hydrating) {
					this.turnError = null;
					// Clear a finished plan once the next human turn starts
					// (mirrors desktop's CoderPlanStrip behaviour).
					if (
						!bool(ev, 'queued') &&
						this.sessionTodos.length > 0 &&
						this.sessionTodos.every((t) => t.status === 'completed' || t.status === 'cancelled')
					) {
						this.sessionTodos = [];
					}
				}
				const evImages = ev['images'];
				const images: string[] = Array.isArray(evImages)
					? evImages
							.map((img: unknown) => {
								if (img === null || typeof img !== 'object' || !('data_url' in img)) {
									return '';
								}
								const url: unknown = img.data_url;
								return typeof url === 'string' ? url : '';
							})
							.filter((url) => url.startsWith('data:image'))
					: [];
				// Confirmed delivery: clear any matching optimistic
				// pending-send entry (incl. late arrivals after a
				// forward timeout — the whole point of the row).
				if (eventSid) {
					this.#reconcilePendingSend(eventSid, str(ev, 'text'));
				}
				// A queued steer arrives as a provisional bubble; a
				// drained one arrives as a fresh `queued: false` message
				// (new id) appended at the bottom. Either way it's a
				// plain append — ids never collide with an existing row.
				rows.push({
					kind: 'user',
					id: str(ev, 'id'),
					text: str(ev, 'text'),
					queued: bool(ev, 'queued'),
					fromCoordinator: bool(ev, 'from_coordinator'),
					images,
					at: num(ev, 'created_at_ms') || undefined,
				});
				break;
			}
			case 'steer_drained': {
				// Remove the provisional queued placeholder. On a real
				// drain the runner follows with a fresh `user_message`
				// appended at the bottom (after the answer that was
				// already streaming); on an un-queue nothing follows.
				const idx = rows.findLastIndex((r) => r.kind === 'user' && r.id === str(ev, 'id'));
				if (idx !== -1) {
					rows.splice(idx, 1);
				}
				break;
			}
			case 'assistant_message_start':
				if (!hydrating) {
					this.turnError = null;
					this.busy = true;
				}
				rows.push({
					kind: 'assistant',
					id: str(ev, 'id'),
					text: '',
					thinking: '',
					streaming: !fromReplay,
					at: Date.now(),
				});
				break;
			case 'assistant_message_delta':
				this.#appendAssistant(str(ev, 'id'), str(ev, 'delta'), '');
				break;
			case 'assistant_thinking_delta':
				this.#appendAssistant(str(ev, 'id'), '', str(ev, 'delta'));
				break;
			case 'assistant_message_end':
				this.#setAssistant(str(ev, 'id'), str(ev, 'text'), str(ev, 'thinking'), num(ev, 'created_at_ms') || undefined);
				break;
			case 'tool_call': {
				const name = str(ev, 'name');
				const args = ev['args'];
				const argsStr = typeof args === 'object' ? JSON.stringify(args) : str(ev, 'args');
				const callId = str(ev, 'id');
				// Idempotent by id: observing a session whose turn is
				// still running replays the persisted assistant record
				// (the whole tool-call batch, written before the first
				// tool dispatches) and the live turn then emits its own
				// `tool_call` for the calls that hadn't started yet. A
				// second row for the same id would trip the keyed
				// `{#each}`'s `each_key_duplicate`.
				const known = rows.findLast((r) => (r.kind === 'tool' || r.kind === 'ask_user') && r.id === callId);
				// ask_user gets its own row kind so the UI can render
				// the interactive prompt.
				if (name === 'ask_user') {
					const questions = parseAskUserArgs(args);
					if (known?.kind !== 'ask_user') {
						rows.push({
							kind: 'ask_user',
							id: callId,
							callId,
							questions,
							answered: false,
						});
					}
					// An already-answered prompt must not re-park the
					// composer when its `tool_call` is re-observed.
					if (!hydrating && (known?.kind !== 'ask_user' || !known.answered)) {
						this.awaitingInput = true;
						this.pendingPrompt = { callId, questions };
					}
				} else if (known?.kind === 'tool') {
					known.args = argsStr;
				} else {
					rows.push({
						kind: 'tool',
						id: callId,
						name,
						args: argsStr,
						result: '',
						images: [],
						status: 'running',
						bgStatus: null,
					});
				}
				break;
			}
			case 'tool_output_delta': {
				const callId = str(ev, 'tool_call_id');
				const chunk = str(ev, 'chunk');
				if (callId && chunk) {
					const toolRow = rows.findLast((r) => r.kind === 'tool' && r.id === callId);
					if (toolRow && toolRow.kind === 'tool') {
						const combined = (toolRow.liveOutput ?? '') + chunk;
						toolRow.liveOutput = combined.length > LIVE_OUTPUT_CAP ? combined.slice(-LIVE_OUTPUT_CAP) : combined;
					}
				}
				break;
			}
			case 'tool_result': {
				const id = str(ev, 'id');
				const isError = bool(ev, 'is_error');
				const durationMs = num(ev, 'duration_ms') || undefined;
				// If this is the result of an ask_user, mark the row
				// answered (whether answered from this phone, desktop,
				// or replayed from disk) and clear the parked prompt.
				const askRow = rows.find((r) => r.kind === 'ask_user' && r.callId === id);
				if (askRow && askRow.kind === 'ask_user') {
					askRow.answered = true;
					askRow.answerSummary = summarizeAskUserResult(ev['result']);
					if (!hydrating) {
						this.awaitingInput = false;
						this.pendingPrompt = null;
					}
				} else {
					const result = ev['result'];
					const images = toolImagesOf(result);
					const stripped = withoutToolImages(result);
					const resultStr = typeof stripped === 'string' ? stripped : JSON.stringify(stripped);
					this.#setToolResult(id, resultStr, isError ? 'error' : 'done', images, durationMs);
					const toolRow = rows.find((r) => r.kind === 'tool' && r.id === id);
					if (toolRow && toolRow.kind === 'tool') {
						// Mirror desktop: successful `todo_write` updates the
						// session's canonical plan strip (live & replay, never
						// during older-page hydration).
						if (toolRow.name === 'todo_write' && !isError && !hydrating) {
							const parsed = parseTodoResult(result);
							if (parsed !== null) {
								this.sessionTodos = parsed;
							}
						}
						// A detached `bash` spawn returns immediately —
						// mark the row's process as still running until a
						// `background_process_exited` event settles it
						// (ADR 0075).
						if (isDetachedBashResult(result)) {
							toolRow.bgStatus = { state: 'running' };
						}
					}
				}
				break;
			}
			case 'background_process_exited': {
				// Live-only settlement notice for a detached `bash`
				// process (ADR 0075): natural exit, `stop`
				// kill, or the turn-end cleanup reaping a
				// still-running child.
				const callId = str(ev, 'tool_call_id');
				const toolRow = rows.find((r) => r.kind === 'tool' && r.id === callId);
				if (toolRow && toolRow.kind === 'tool' && toolRow.bgStatus?.state === 'running') {
					const exitCode = ev['exit_code'];
					toolRow.bgStatus = bool(ev, 'killed')
						? { state: 'killed' }
						: { state: 'exited', exitCode: typeof exitCode === 'number' ? exitCode : null };
				}
				break;
			}
			case 'turn_complete':
			case 'aborted':
				if (hydrating) {
					// Historical terminator from an older page: it says
					// nothing about the session's current state.
					break;
				}
				this.busy = false;
				void this.loadPlanUsage();
				// Only clear the parked prompt when it was actually
				// answered — a turn that ended with the user sending
				// a normal message (the skip path) or the process
				// restarting leaves the row unanswered but the turn
				// over; keeping the prompt lets the user still
				// answer or, if truly orphaned, reopen.
				if (
					this.pendingPrompt &&
					!this.rows.some((r) => r.kind === 'ask_user' && r.callId === this.pendingPrompt?.callId && !r.answered)
				) {
					this.awaitingInput = false;
					this.pendingPrompt = null;
				}
				// A *replayed* turn_complete is always the synthetic
				// batch terminator (real completions are never
				// persisted as records) — it must not clear a
				// trailing error's retry bar. Mid-history errors are
				// cleared by the replayed user_message that follows
				// them instead.
				if (!fromReplay) {
					this.turnError = null;
				}
				break;
			case 'error':
				if (hydrating) {
					break;
				}
				this.busy = false;
				this.turnError = str(ev, 'message') || 'coder error';
				// The inline retry bar above the composer carries the
				// message (with the retry affordance) — doubling it
				// with the toast was just noise. The toast only covers
				// the no-open-session case, where the bar can't
				// render; replayed errors never toast.
				if (!fromReplay && !this.activeSession) {
					this.error = str(ev, 'message') || 'coder error';
				}
				break;
			case 'session_loaded':
				// Update the session title in the list if it changed.
				this.#updateSessionTitle(str(ev, 'id'), str(ev, 'title'));
				break;
			case 'session_title_updated':
				this.#updateSessionTitle(str(ev, 'id'), str(ev, 'title'));
				break;
			case 'session_list_changed':
				// Refresh the session list from the backend — but only
				// when the change happened in the folder the phone is
				// browsing (the envelope's folder is the coder root).
				if (this.activeWorkspace && (!envelope.folder || envelope.folder === this.activeFolder)) {
					void this.#refreshSessions();
				}
				break;
			case 'token_usage': {
				if (!hydrating) {
					this.providerSwitched = false;
				}
				const total = num(ev, 'total_tokens');
				const ctx = num(ev, 'context_window');
				const promptTokens = num(ev, 'prompt_tokens');
				const cacheRead = num(ev, 'cache_read_tokens');
				// Estimate events (bytes/4 fallback between provider
				// reports) hardcode the cache fields to 0 — updating
				// from them makes the ⚡ indicator flicker mid-turn.
				// Keep the last provider-reported split instead. The
				// session scoreboard is monotonic and rides every
				// event, so it updates unconditionally.
				const isEstimate = str(ev, 'source') === 'estimate';
				const sessionHits = num(ev, 'session_cache_hits');
				const sessionReqs = num(ev, 'session_requests');
				const usageModel = str(ev, 'model');
				if (total > 0) {
					// Update the existing tokens row in place rather
					// than appending a new one each time — the coder
					// emits these frequently during a turn and each
					// would otherwise become its own transcript row.
					const existing = rows.findLast((r) => r.kind === 'tokens');
					if (existing && existing.kind === 'tokens') {
						existing.total = total;
						existing.contextWindow = ctx;
						existing.sessionHits = sessionHits;
						existing.sessionReqs = sessionReqs;
						if (usageModel) {
							existing.model = usageModel;
						}
						if (!isEstimate) {
							existing.promptTokens = promptTokens;
							existing.cacheRead = cacheRead;
						}
					} else {
						rows.push({
							kind: 'tokens',
							id: nextRowId('tok'),
							total,
							promptTokens,
							cacheRead,
							sessionHits,
							sessionReqs,
							model: usageModel,
							contextWindow: ctx,
						});
					}
				}
				break;
			}
			case 'turn_diff': {
				const files = ev['files'];
				const diff = str(ev, 'diff');
				const fileList = Array.isArray(files) ? files.map(String) : [];
				if (fileList.length > 0 || diff) {
					rows.push({
						kind: 'diff',
						id: nextRowId('diff'),
						files: fileList,
						diff,
					});
				}
				break;
			}
			case 'compaction_started':
				rows.push({
					kind: 'compaction',
					id: nextRowId('comp'),
					summary: '',
					done: false,
					chunksDone: 0,
					chunksTotal: 0,
					summaryTokens: 0,
				});
				break;
			case 'compaction_progress': {
				const row = rows.findLast((r) => r.kind === 'compaction' && !r.done);
				if (row && row.kind === 'compaction') {
					row.chunksDone = num(ev, 'chunks_done');
					row.chunksTotal = num(ev, 'chunks_total');
					row.summaryTokens = num(ev, 'summary_tokens');
				}
				break;
			}
			case 'compaction_complete': {
				const summary = str(ev, 'summary');
				const row = rows.findLast((r) => r.kind === 'compaction' && !r.done);
				if (row && row.kind === 'compaction') {
					row.summary = summary;
					row.done = true;
				}
				break;
			}
			case 'subagent_spawned': {
				const subId = str(ev, 'subagent_id');
				if (!rows.some((r) => r.kind === 'subagent' && r.subagentId === subId)) {
					rows.push({
						kind: 'subagent',
						id: `sub-${subId}`,
						subagentId: subId,
						folder: str(ev, 'target_folder'),
						mode: str(ev, 'mode') || undefined,
						finished: false,
						detached: bool(ev, 'detached'),
					});
				}
				break;
			}
			case 'subagent_event': {
				const subId = str(ev, 'subagent_id');
				const inner = asRecord(ev['inner']);
				const row = rows.findLast((r) => r.kind === 'subagent' && r.subagentId === subId);
				if (row && row.kind === 'subagent' && inner) {
					const innerKind = typeof inner['kind'] === 'string' ? inner['kind'] : '';
					if (innerKind === 'tool_call') {
						const tName = typeof inner['name'] === 'string' ? inner['name'] : '';
						if (tName) {
							row.liveActivity = tName;
						}
					} else if (innerKind === 'assistant_message_end') {
						const text = typeof inner['text'] === 'string' ? inner['text'].trim() : '';
						if (text) {
							row.resultPreview = text;
						}
					}
				}
				break;
			}
			case 'subagent_finished': {
				const sid = str(ev, 'subagent_id');
				const wasError = bool(ev, 'was_error');
				const preview = str(ev, 'result_preview') || null;
				const tokens = num(ev, 'tokens_used_estimate');
				const row = rows.findLast((r) => r.kind === 'subagent' && r.subagentId === sid);
				if (row && row.kind === 'subagent') {
					row.finished = true;
					row.wasError = wasError;
					if (preview) {
						row.resultPreview = preview;
					}
					if (tokens > 0) {
						row.tokensUsedEstimate = tokens;
					}
					row.liveActivity = '';
				} else if (!hydrating && sid) {
					// Spawned before the replay window: remember its finish
					// so paging older history settles its card immediately.
					this.#deferredSubagentFinishes.set(sid, {
						wasError,
						resultPreview: preview,
						tokensUsedEstimate: tokens,
					});
				}
				break;
			}
			default:
				break;
		}
	}

	/** Issue-order stamp for [`#refreshSessions`] — several refreshes
	 * can overlap (one `session_list_changed` per worker a coordinator
	 * spawns) and responses can land out of order; a stale response
	 * must not overwrite a newer list or freshly-spawned workers drop
	 * off the session list until the next manual open. */
	#refreshSessionsSeq = 0;

	async #refreshSessions(): Promise<void> {
		if (!this.activeWorkspace) {
			return;
		}
		const folder = this.activeFolder;
		const seq = ++this.#refreshSessionsSeq;
		try {
			const list = await this.#loadSessions();
			// Drop stale responses: a newer refresh was issued, or the
			// phone switched project while this one was in flight —
			// applying it would show the previous folder's list.
			if (seq !== this.#refreshSessionsSeq || this.activeFolder !== folder) {
				return;
			}
			this.sessions = list;
		} catch {
			// Silent — the list will refresh on next manual open.
		}
	}

	#updateSessionTitle(id: string, title: string): void {
		const session = this.sessions.find((s) => s.id === id);
		if (session) {
			session.title = title;
		}
	}

	#updateSessionWorktree(id: string, worktreeRoot: string | null, worktreeBranch: string | null): void {
		const session = this.sessions.find((s) => s.id === id);
		if (session) {
			session.worktree_root = worktreeRoot;
			session.worktree_branch = worktreeBranch;
		}
	}

	async #refreshFolders(): Promise<void> {
		const workspace = this.activeWorkspace;
		if (!workspace) {
			return;
		}
		try {
			const snap = await this.#call<WorkspaceSnapshot>(workspace, 'workspace_snapshot', {}, this.activeIde);
			if (this.activeWorkspace !== workspace) {
				return;
			}
			this.folders = snap.folders.filter((f) => f.origin?.kind !== 'worktree');
		} catch {
			// Best-effort live sync.
		}
	}

	#appendAssistant(id: string, delta: string, thinkingDelta: string): void {
		const rows = this.#rowsOverride ?? this.rows;
		if (!id) {
			const row = rows.findLast((r) => r.kind === 'assistant');
			if (row && row.kind === 'assistant') {
				row.thinking += thinkingDelta;
			}
			return;
		}
		const row = rows.find((r) => r.kind === 'assistant' && r.id === id);
		if (row && row.kind === 'assistant') {
			row.text += delta;
			row.thinking += thinkingDelta;
		} else {
			rows.push({ kind: 'assistant', id, text: delta, thinking: thinkingDelta, streaming: true });
		}
	}

	#setAssistant(id: string, text: string, thinking: string, at?: number): void {
		const rows = this.#rowsOverride ?? this.rows;
		const row = rows.find((r) => r.kind === 'assistant' && r.id === id);
		if (row && row.kind === 'assistant') {
			row.text = text;
			row.streaming = false;
			if (thinking) {
				row.thinking = thinking;
			}
			if (at) {
				row.at = at;
			}
		}
	}

	#setToolResult(
		id: string,
		result: string,
		status: 'done' | 'error',
		images: ToolImage[] = [],
		durationMs?: number,
	): void {
		const rows = this.#rowsOverride ?? this.rows;
		const row = rows.find((r) => r.kind === 'tool' && r.id === id);
		if (row && row.kind === 'tool') {
			row.result = result;
			row.images = images;
			row.status = status;
			if (durationMs !== undefined) {
				row.durationMs = durationMs;
			}
		}
	}
}

/** Monotonic id for synthetic transcript rows (tokens, diff,
 *  compaction) whose backing events carry no id. Timestamps are
 *  not valid keys: a `replay` batch reduces synchronously, so two
 *  same-kind events land in the same millisecond and collide in
 *  the keyed `{#each}`. */
let syntheticRowSeq = 0;
function nextRowId(prefix: string): string {
	syntheticRowSeq += 1;
	return `${prefix}-${syntheticRowSeq}`;
}

function parseTodoResult(result: unknown): TodoItem[] | null {
	const rec = asRecord(result);
	if (rec === null || !Array.isArray(rec['todos'])) {
		return null;
	}
	const out: TodoItem[] = [];
	for (const entry of rec['todos']) {
		const item = asRecord(entry);
		if (item === null) {
			continue;
		}
		const id = typeof item['id'] === 'string' ? item['id'] : '';
		const content = typeof item['content'] === 'string' ? item['content'] : '';
		const status = item['status'];
		if (
			id &&
			content &&
			(status === 'pending' || status === 'in_progress' || status === 'completed' || status === 'cancelled')
		) {
			out.push({ id, content, status });
		}
	}
	return out;
}

function summarizeAskUserResult(result: unknown): string | undefined {
	const rec = asRecord(result);
	if (rec === null) {
		return undefined;
	}
	if (rec['skipped'] === true) {
		return 'Skipped';
	}
	const answers = rec['answers'];
	if (!Array.isArray(answers) || answers.length === 0) {
		return undefined;
	}
	const parts: string[] = [];
	for (const a of answers) {
		const entry = asRecord(a);
		if (entry === null) {
			continue;
		}
		const selected = Array.isArray(entry['selected'])
			? entry['selected'].filter((v): v is string => typeof v === 'string' && v.length > 0)
			: [];
		const free = typeof entry['free_text'] === 'string' ? entry['free_text'].trim() : '';
		const combined = [...selected, ...(free ? [free] : [])].join(', ');
		if (combined) {
			parts.push(combined);
		}
	}
	return parts.length > 0 ? parts.join(' · ') : undefined;
}

export const app = new CompanionState();
