//! Reactive state for the Coder panel.
//!
//! Phase 6.1 surface: device-flow sign-in, single in-memory session,
//! send / abort, **streaming assistant messages**. The panel rebuilds
//! its message list from the `coder:event` Tauri stream — there's
//! no persistence layer behind it yet (lands in 6.3). A page reload
//! therefore loses the visible transcript; the loop's own session
//! memory survives because it lives in the Rust process.
//!
//! Streaming wire shape (mirrors `moon_coder::CoderEvent`):
//! `assistant_message_start { id }` → N × `assistant_message_delta
//! { id, delta }` → `assistant_message_end { id, text }`. The end
//! event carries the canonical full content; we replace the
//! accumulated string with it on close so any drift between the
//! deltas and the final assembly heals.
//!
//! See `specs/coder.md` and `specs/test-plans/0039-coder-skeleton.md`.

import { subscribe, type Unsubscribe } from './transport';
import { SvelteMap } from 'svelte/reactivity';
import { ipc } from './ipc';
import {
	formatError,
	type CoderEvent,
	type CoderEventEnvelope,
	type CoderHubBucket,
	type CoderModelSettings,
	type ChatGptAccount,
	type ChatGptDeviceCode,
	type CoderProviderConfig,
	type CoderProviderLock,
	type ActiveBackgroundProcess,
	type CoderSessionSummary,
	type CoderStatus,
	type DeviceCode,
	type HfIdentity,
	type HubNamespace,
	type HubUploadAllSummary,
	type ImageAttachmentPayload,
	type McpServerStatus,
	type SlackStatus,
	type SlackWriteChannel,
	type OpenRouterCredits,
	type ProviderKind,
	type SessionNote,
	type ProviderModelSummary,
	type ProviderProbeResult,
	type RouterModel,
	type SubagentMode,
} from './protocol';
import { frontendLog } from './logs.svelte';

const CODER_EVENT_CHANNEL = 'coder:event';

/** Effort levels offered when a provider catalog doesn't list them. */
export const FIXED_REASONING_EFFORTS: readonly string[] = ['medium', 'high', 'xhigh', 'max'];

/** One row rendered in the panel transcript. The `kind` matches the
 *  loop event that produced it; the `id` is stable so the runner's
 *  `tool_call` → `tool_result` pair update the same DOM node when
 *  the tool finishes.
 *
 *  Assistant rows track an optional `thinking` trace alongside
 *  `text`. `thinkingOpen` controls the disclosure state: open while
 *  the message is still streaming so the user can watch reasoning
 *  land, auto-collapsed on `assistant_message_end`.
 *
 *  Tool rows carry `startedAt` (epoch ms, from the `tool_call`
 *  event's `started_at_ms` — the backend's dispatch time, not the
 *  moment we observed the event, so a reopen doesn't restart a
 *  running row's counter) and `durationMs` (set on `tool_result`).
 *  The panel uses the first to drive a live ticking elapsed counter
 *  while the tool runs and the second to display the precise elapsed
 *  time once the call settles — useful for spotting slow tools
 *  (multi-second `bash` tail, multi-megabyte `read_file`) at a
 *  glance. */

export type CoderRow =
	| {
			kind: 'user';
			id: string;
			text: string;
			images: ImageAttachmentPayload[];
			/** `true` while the message is sitting in the runner's
			 *  pending-steers queue (sent during an ongoing turn
			 *  and not yet drained into the chat). The panel
			 *  renders these rows in a muted "queued" style and
			 *  the composer's `Ctrl+Up` un-queue gesture only
			 *  targets queued rows. On drain the matching
			 *  `steer_drained` removes this provisional row and a
			 *  fresh `user_message` re-appends the real message
			 *  (`queued: false`) at the bottom of the transcript. */
			queued: boolean;
			/** Unix-ms creation time, for the hover-revealed time
			 *  next to the "You" header. From the event's
			 *  `created_at_ms` (live `now` or persisted on replay);
			 *  falls back to receive time for pre-timestamp
			 *  sessions. */
			createdAt: number;
			/** `true` when a coordinator sent this message into one
			 *  of its workers (`spawn_worker` seed / `steer_worker`)
			 *  — the row header reads "Coordinator" instead of "You"
			 *  so the orchestrator's instructions are visibly not the
			 *  human's. */
			fromCoordinator: boolean;
	  }
	| {
			kind: 'assistant';
			id: string;
			text: string;
			thinking: string;
			thinkingOpen: boolean;
			/** Unix-ms creation time, for the hover-revealed time
			 *  next to the "Coder" header. See `user.createdAt`. */
			createdAt: number;
	  }
	| {
			kind: 'tool';
			id: string;
			name: string;
			args: unknown;
			result: unknown;
			hasResult: boolean;
			isError: boolean;
			startedAt: number;
			durationMs: number | null;
			/** Live state of a detached background process this row
			 *  spawned (`bash` with `detach: true`, ADR 0034). `null`
			 *  for every other tool call. `'running'` is set when the
			 *  spawn result lands; a `background_process_exited` event
			 *  flips it to its terminal state. Absent on replay (the
			 *  event is live-only), so a reopened session shows the
			 *  plain detached body with no live claim. */
			bgStatus: { state: 'running' } | { state: 'exited'; exitCode: number | null } | { state: 'killed' } | null;
			/** Output a running foreground `bash` has printed so far,
			 *  accumulated from live `tool_output_delta` events (ADR
			 *  0085), stdout and stderr interleaved in arrival order
			 *  like a terminal. Tail-capped. Absent on replay — the
			 *  settled result is what renders once it lands. */
			liveOutput?: string;
	  }
	| { kind: 'error'; id: string; text: string }
	| { kind: 'aborted'; id: string }
	| {
			kind: 'compaction';
			id: string;
			/** `'running'` while the fast-model summary call is in
			 *  flight; `'done'` once `compaction_complete` lands and
			 *  `summary` is populated. */
			phase: 'running' | 'done';
			messagesCompacted: number;
			/** Summary progress while running, from the streamed
			 *  `compaction_progress` heartbeat: estimated tokens of
			 *  summary text written so far, plus chunk counters for
			 *  the chunked-prefix case. All `0` until the first
			 *  heartbeat lands (and on replayed rows — the events
			 *  aren't persisted). */
			chunksDone: number;
			chunksTotal: number;
			summaryTokens: number;
			/** Empty until `phase === 'done'`. */
			summary: string;
	  }
	| {
			kind: 'turn_diff';
			id: string;
			files: string[];
			diff: string;
	  };

/** Which view of the Coder panel is mounted. `'session'` shows a
 *  session's transcript + composer; `'empty'` is the folder having
 *  sessions but none open (the list lives in the sidebar, the panel
 *  offers a new session); `'subagent'` is the pop-out for a single
 *  sub-agent's full transcript — back-arrow returns to the parent's
 *  session. */
export type CoderView = 'empty' | 'session' | 'subagent';

/** Status of one sub-agent currently visible in the parent's
 *  transcript. Drives the collapsed card under each `task`
 *  tool row: `running` while events stream in, `done` /
 *  `error` / `aborted` once `subagent_finished` lands. */
export type SubagentStatus = 'running' | 'done' | 'error';

/** Summary card displayed inline under a `task` tool
 *  call in the parent's transcript. Keyed by `toolCallId` so the
 *  card lookup matches the tool row's stable id. */
export type SubagentSummary = {
	id: string;
	toolCallId: string;
	targetFolder: string;
	mode: SubagentMode;
	status: SubagentStatus;
	resultPreview: string | null;
	tokensUsedEstimate: number;
	subSessionId: string | null;
	/** The worktree folder path for a worktree-backed worker
	 *  (ADR 0030). `null` for a `task` sub-agent and for an
	 *  in-place worker (ADR 0070) — `targetFolder` is the folder
	 *  they operate against. When set, opening the worker's
	 *  session also switches the panel to the worktree folder. */
	worktreeRoot: string | null;
	/** `true` for a coordinator-spawned worker (`spawn_worker`) —
	 *  the card's "Open" navigates to the worker's top-level
	 *  session via [`CoderPanelState.openSessionInFolder`] instead
	 *  of the sub-agent pop-out. Not derivable from
	 *  `worktreeRoot`: in-place workers have none. */
	worker: boolean;
	/** ADR 0053 — `true` for a detached `task`: the parent's tool
	 *  call returned a handle and the run settles in the background.
	 *  Drives a "detached" badge on the card so a background run
	 *  reads differently from a blocking one. */
	detached: boolean;
};

/** Full transcript for one sub-agent, populated incrementally
 *  from `subagent_event` arrivals (live) or the sub-agent JSONL
 *  replay on session reopen. The pop-out view (`view ===
 *  'subagent'`) renders these rows with the same components the
 *  parent transcript uses. Buckets are created as `$state`
 *  proxies in the `subagent_spawned` reducer — the containing
 *  Map is not deep-proxied, so reactivity rides on the bucket
 *  itself. */
export type SubagentTranscript = {
	id: string;
	toolCallId: string;
	mode: SubagentMode;
	targetFolder: string;
	rows: CoderRow[];
};

/** One editor selection the user attached to the composer via
 *  the Ctrl+L "add to chat" gesture (mirrors Cursor's
 *  `@file:line-line` chips). The text is captured at attach time
 *  so a follow-up edit to the file doesn't change what the agent
 *  sees — the user pinned a snapshot, not a reference.
 *
 *  Each attachment has a stable `token` (`@path:start-end`) that
 *  also lives inline in the composer textarea — same shape
 *  Cursor uses. Send-time formatting reads this token to decide
 *  the order of attachments in the trailing `<context>` block,
 *  and the panel's `×` button strips matching tokens out of the
 *  draft so the chip and the inline reference always agree. */
export type SelectionAttachment = {
	kind: 'selection';
	id: string;
	token: string;
	path: string;
	startLine: number;
	endLine: number;
	text: string;
};

/** One image the user pasted (or otherwise dropped) into the
 *  composer. Stored as a `data:<mime>;base64,...` URL — the same
 *  shape providers want on the wire — so the send path doesn't
 *  have to re-encode at the last second. `name` is purely
 *  cosmetic (chip label / accessibility), `sizeBytes` drives the
 *  pre-send size cap so a 10 MB screenshot doesn't quietly blow
 *  the provider's request limit. */
export type ImageComposerAttachment = {
	kind: 'image';
	id: string;
	dataUrl: string;
	mime: string;
	name: string;
	sizeBytes: number;
};

/** A snapshot of text the user selected in a terminal pane and
 *  attached via Ctrl+L. `label` is the source terminal's tab title
 *  (typically the cwd basename) for chip readability when several
 *  terminals are open. `lineCount` is captured at attach time for
 *  the chip label so the user can see how much they grabbed
 *  without expanding the chip. `token` is the inline reference we
 *  splice into the draft (e.g. `@terminal:powergrid` —
 *  disambiguated with a `#N` suffix when multiple captures share
 *  the same label) so the model has an in-prose pointer to the
 *  matching `<terminal_output>` element in the trailing
 *  `<context>` block. `terminalId` is the source terminal's live
 *  stream id, passed to the model so it can call `read_terminal`
 *  on that exact terminal when the pasted slice isn't enough
 *  (ADR 0048) — `null` for a capture whose terminal we couldn't
 *  identify. */
export type TerminalAttachment = {
	kind: 'terminal';
	id: string;
	token: string;
	text: string;
	label: string;
	lineCount: number;
	terminalId: string | null;
};

/** Anything the chip strip can hold. The three shapes share the
 *  panel's render path (one chip per attachment) but differ in
 *  what the user clicks them for: selections jump to the file at
 *  the captured range; images preview the picture; terminal
 *  attachments are read-only context blobs (the scrollback isn't
 *  navigable). Send-time splits them — selection / terminal
 *  render into the trailing `<context>` block, images ride on
 *  the IPC alongside `text`. */
export type ComposerAttachment = SelectionAttachment | ImageComposerAttachment | TerminalAttachment;

/** Mirror of the `retry_backoff` live event (see `protocol.ts`),
 *  plus `at` (receipt time) so the bar can count down. */
export type RetryNotice = {
	model: string;
	status: number;
	attempt: number;
	maxAttempts: number;
	delayMs: number;
	rotatedTo: string | null;
	at: number;
};

/**
 * One entry in the agent's session-scoped todo list. Mirrors
 * `moon_coder::TodoItem`. The pill in the panel header and the
 * `ToolBodyTodoWrite.svelte` row body both render off these.
 */
export type TodoItem = {
	id: string;
	content: string;
	status: 'pending' | 'in_progress' | 'completed' | 'cancelled';
};

/** Set keyed by `string` (not `TodoItem['status']`) so calling
 *  `.has(unknown)` after a `typeof === 'string'` guard doesn't
 *  need an unsafe narrowing cast. */
const TODO_STATUSES: ReadonlySet<string> = new Set(['pending', 'in_progress', 'completed', 'cancelled']);

function isTodoStatus(value: unknown): value is TodoItem['status'] {
	return typeof value === 'string' && TODO_STATUSES.has(value);
}

/**
 * Pull the canonical todo list out of a `todo_write` tool result
 * payload. Returns `null` when the shape doesn't match (older
 * traces, error payloads, future shape drift) so the caller can
 * leave the bucket's list untouched.
 */
function extractTodos(result: unknown): TodoItem[] | null {
	if (typeof result !== 'object' || result === null) {
		return null;
	}
	const raw = (result as { todos?: unknown }).todos;
	if (!Array.isArray(raw)) {
		return null;
	}
	// `Array.isArray` widens `raw` to `any[]` in TS's flow
	// analysis; re-assert to `unknown[]` so the per-item cast
	// below narrows from `unknown` (oxlint allows that) rather
	// than from `any` (oxlint flags as unsafe).
	const items: unknown[] = raw;
	const out: TodoItem[] = [];
	for (const item of items) {
		if (typeof item !== 'object' || item === null) {
			return null;
		}
		const o = item as { id?: unknown; content?: unknown; status?: unknown };
		if (typeof o.id !== 'string' || typeof o.content !== 'string') {
			return null;
		}
		if (!isTodoStatus(o.status)) {
			return null;
		}
		out.push({ id: o.id, content: o.content, status: o.status });
	}
	return out;
}

/** Per-(folder, session_id) UI state. One bucket per runtime
 *  session the panel has ever seen an event for in a given
 *  folder. Lazily created via
 *  [`CoderPanelState.sessionStateFor`] — an inbound event for a
 *  background session id we haven't materialised yet mints a
 *  fresh bucket on first arrival.
 *
 *  Per-session per ADR 0016: several sessions can run
 *  concurrently in the same folder, each with its own
 *  transcript, busy pip, context ring, todo list, and composer
 *  draft. Switching the visible session inside a folder swaps
 *  which bucket the panel reads from; the other sessions keep
 *  streaming into their own buckets in the background. */
class SessionViewState {
	rows = $state<CoderRow[]>([]);
	busy = $state(false);
	/** Live transient-error notice: the provider 429/503'd and the
	 *  runner is sleeping before a retry (or rotating to a fallback
	 *  model). Rendered as a countdown bar; cleared by the next
	 *  session event of any other kind. Never persisted/replayed. */
	retryNotice = $state<RetryNotice | null>(null);
	/** "This session's turn is parked on an `ask_user` prompt and
	 *  is waiting for the human to answer (or skip)." Distinct from
	 *  `busy`: the turn is still technically in flight (`busy`
	 *  stays `true`), but it isn't *working* — it's blocked on
	 *  input. Drives a dedicated "needs input" cue on the session
	 *  row and the folder bar so a user juggling background agents
	 *  can tell "this one is grinding" apart from "this one is
	 *  waiting on me". Set when an `ask_user` `tool_call` lands
	 *  without a result yet; cleared on its `tool_result`, on any
	 *  turn terminator (`turn_complete` / `aborted` / `error`), and
	 *  on `session_loaded` (the replayed transcript re-derives it
	 *  if the live turn is still parked). */
	awaitingInput = $state(false);
	/** "This session's turn finished while the user was looking
	 *  at a different session (or had the panel on the list /
	 *  another folder)." Drives the orange `finished` marker on
	 *  the session's row in the sessions list, so a user juggling
	 *  several concurrent sessions notices "that one's done" the
	 *  moment they come back to the list — without each row's
	 *  result being on screen. Set on `turn_complete` / `aborted`
	 *  / `error` whenever the session is not the one the user is
	 *  currently following; cleared when the user opens / picks
	 *  the session. The folder-bar sparkle rolls these per-session
	 *  flags up (see [`CoderPanelState.attentionPendingForFolder`]);
	 *  this is the per-row granularity inside the list. */
	attentionPending = $state(false);
	activeSession = $state<CoderSessionSummary | null>(null);
	viewSubagentId = $state<string | null>(null);
	/** Pop-out navigation trail: sub-agent ids underneath the one in
	 *  `viewSubagentId`. Non-empty only when the user drilled from an
	 *  outer sub-agent's pop-out into a nested research sub-agent's
	 *  card (ADR 0081) — "← Back" then unwinds one level at a time
	 *  instead of jumping straight to the parent session. Plain
	 *  array (not `$state`): only read inside navigation calls. */
	subagentViewStack: string[] = [];
	subagentSummaries = $state<Map<string, SubagentSummary>>(new Map());
	subagentTranscripts = $state<Map<string, SubagentTranscript>>(new Map());
	draft = $state('');
	attachments = $state<ComposerAttachment[]>([]);
	/** Edit-and-resend in flight: the user row the next send should
	 *  rewind to. The truncation is deliberately deferred to the
	 *  send — trimming on the *click* destroyed the tail before the
	 *  user had committed to anything, with no way back. Cleared by
	 *  `cancelPendingRevert` (and by the send that consumes it). */
	pendingRevertRowId = $state<string | null>(null);
	/** Latest token usage report from the parent loop for this
	 *  session. `null` before the first turn; populated from
	 *  `token_usage` events and used by [`ContextRing`] in the
	 *  panel header. */
	tokenUsage = $state<TokenUsageState | null>(null);
	/** Auto-compaction status for this session. `null` when
	 *  nothing is in flight; `{ phase: 'running', ... }` while the
	 *  fast-model summary call is out; `{ phase: 'done', ... }`
	 *  after `compaction_complete` lands so the UI can render the
	 *  disclosure with the summary body until the next
	 *  compaction overwrites it. */
	compaction = $state<CompactionState | null>(null);
	/** Canonical post-merge todo list maintained by the agent's
	 *  `todo_write` tool for this session. Mirrored from
	 *  `tool_result.todos` so the pill / popover in the panel
	 *  header stay in lock-step with the model's view. Empty
	 *  until the agent calls the tool; also re-seeded on session
	 *  replay because `tool_result` events are re-emitted as part
	 *  of the replay stream. */
	todos = $state<TodoItem[]>([]);
	/** True while the runner is replaying a reopened session
	 *  (`session_loaded` → ... → `turn_complete`). Used to gate
	 *  the sessions-list re-sort on `user_message`: a live `send`
	 *  bumps the row to the top, but replayed historical
	 *  `UserMessage` events shouldn't. Cleared on the first
	 *  `turn_complete` after the load. */
	replaying = $state(false);
	/** Wall-clock (ms) when the current replay window opened
	 *  (`session_loaded`). Plain field, not `$state` — pure
	 *  profiling: the terminating `turn_complete` logs the
	 *  receive→reduce wall time for the whole replay (the
	 *  `coder.profile` line in the in-app Logs tab). `null` outside
	 *  a replay. */
	replayStartedAtMs: number | null = null;
	/** A `session_loaded` for the session already shown deferred its
	 *  reset to the replay batch (see that handler). */
	resetPendingReplay = false;
	/** How long the `coder_open_session` IPC call took to return
	 *  (ms) — backend disk-load + history rebuild + serializing the
	 *  one batched `Replay` payload, plus IPC framing. Captured by
	 *  `openSession`, reported alongside the reduce time on the
	 *  terminating `turn_complete` so the whole open cost lands in
	 *  the in-app Logs tab without needing backend stderr. `null`
	 *  when the session was reopened by a path other than an
	 *  explicit `openSession` (e.g. HMR rehydrate). */
	openIpcMs: number | null = null;

	/** Ids of this session's running `notify: true` background
	 *  processes (ADR 0102), seen live: added by the detached `bash`
	 *  result, removed by `background_process_exited`. Not rebuilt on
	 *  replay (the exit event is live-only). */
	pendingNotify = $state<string[]>([]);

	/** "Is this session doing work?" — a turn in flight, or
	 *  background work that will wake it: a `task` sub-agent still
	 *  running after the parent's turn ended (ADR 0091) or a
	 *  `notify` process (ADR 0102). The running pips (folder bar,
	 *  session list) read this rather than `busy` so they keep
	 *  pulsing until that work reports back. Coordinator workers
	 *  are excluded: they're sessions of their own and light their
	 *  own rows. */
	get working(): boolean {
		if (this.busy || this.pendingNotify.length > 0) {
			return true;
		}
		for (const summary of this.subagentSummaries.values()) {
			if (summary.status === 'running' && !summary.worker) {
				return true;
			}
		}
		return false;
	}
}

/** Per-bound-folder UI state. One instance per folder we've ever
 *  routed an event for; lazily created via
 *  [`CoderPanelState.bucketFor`]. Held in `byFolder` map keyed by
 *  the folder's absolute path (matches `WorkspaceFolder.path`).
 *
 *  Holds folder-scoped fields plus a map of per-session buckets.
 *  Per ADR 0016, several sessions can run concurrently in one
 *  folder; folder-bar status rollups derive from the per-session
 *  buckets (`sessionsById`), so session-scoped fields live on
 *  [`SessionViewState`]. */
class FolderState {
	/** On-disk sessions list (lazy-fetched). */
	sessions = $state<CoderSessionSummary[] | null>(null);
	/** Panel-level view selector for this folder. */
	view = $state<CoderView>('session');
	/** Session id the panel is currently mounted on for this
	 *  folder; `null` when there is no visible session (cold
	 *  start before hydration, or after deleting the visible
	 *  session — the panel falls back to its empty view).
	 *  Mutated by `openSession` / `newSession` / `session_loaded`
	 *  / `deleteSession` / hydration. */
	visibleSessionId = $state<string | null>(null);
	/** Per-session buckets keyed by runtime session id.
	 *  `SvelteMap` so consumers iterating it (the sessions list
	 *  re-checks every row's per-session `busy` for its running
	 *  pip; `anyBusy` walks every folder's sessions) re-run when
	 *  a new session bucket is minted on first event. */
	sessionsById = new SvelteMap<string, SessionViewState>();

	/** Empty fallback returned by [`visibleSession`] when no real
	 *  session is mounted yet (`visibleSessionId === null` or the
	 *  bucket simply hasn't been materialised). Held as a stable
	 *  instance per folder so reading session-scoped fields
	 *  through the panel getters is side-effect free — mutating
	 *  `sessionsById` from inside `visibleSession` would trip
	 *  `state_unsafe_mutation` on every `$derived` / template
	 *  read that walked through it. */
	#emptySession = new SessionViewState();

	/** Return the bucket for `visibleSessionId`, or a stable
	 *  empty placeholder when no session is mounted / the id
	 *  hasn't been materialised yet. Pure read — never mutates
	 *  `sessionsById`. The event dispatcher populates real
	 *  buckets through [`CoderPanelState.sessionStateFor`] when
	 *  the first envelope for a session id arrives. */
	visibleSession(): SessionViewState {
		const id = this.visibleSessionId;
		if (id === null) {
			return this.#emptySession;
		}
		return this.sessionsById.get(id) ?? this.#emptySession;
	}

	/** "Is the session with `sessionId` currently running a
	 *  turn?" Reads through the bucket's per-session `busy` so
	 *  the sessions-list per-row pip flips for background turns,
	 *  not just the visible one. Returns `false` when the
	 *  session has no bucket yet (no events ever arrived for
	 *  it). */
	isSessionRunning(sessionId: string): boolean {
		return this.sessionsById.get(sessionId)?.working ?? false;
	}

	/** "Is the session with `sessionId` parked on an `ask_user`
	 *  prompt, waiting for the human?" Reads the bucket's
	 *  per-session `awaitingInput` so the sessions-list row can
	 *  swap its plain `running…` cue for a "needs input" one.
	 *  `false` when the session has no bucket yet. */
	isSessionAwaitingInput(sessionId: string): boolean {
		return this.sessionsById.get(sessionId)?.awaitingInput ?? false;
	}

	/** "Did this session's turn finish while the user was looking
	 *  elsewhere, and they haven't opened it since?" Reads through
	 *  the bucket's per-session `attentionPending` so the
	 *  sessions-list paints the orange `finished` marker on every
	 *  such row. Returns `false` when the session has no bucket
	 *  yet. */
	isSessionAttention(sessionId: string): boolean {
		return this.sessionsById.get(sessionId)?.attentionPending ?? false;
	}

	/** Drop the `finished` marker without opening the session: the
	 *  user dismissed the row, so the folder bar's rollup of the same
	 *  flag should let go too. */
	clearSessionAttention(sessionId: string): void {
		const session = this.sessionsById.get(sessionId);
		if (session !== undefined) {
			session.attentionPending = false;
		}
	}
}

/**
 * One row of the rolling token-usage report.
 *
 * `prompt` is the load-bearing field — it tells the user (and the
 * compaction trigger) how much of the model's context window the
 * **next** round-trip is going to take to fit history into. The
 * other numbers are informational; the ring uses
 * `prompt / contextWindow` for the fill arc.
 */
export type TokenUsageState = {
	prompt: number;
	completion: number;
	total: number;
	contextWindow: number;
	/** `'provider'` when the figures came from the OpenAI-compatible
	 *  streaming `usage` chunk; `'estimate'` when we fell back to a
	 *  bytes/4 approximation. The ring tints identically; the
	 *  tooltip prefixes a `≈` for `'estimate'`. */
	source: 'provider' | 'estimate';
	/** Anthropic prompt-caching breakdown of `prompt`, surfaced by
	 *  OpenRouter when the request carried `cache_control: ephemeral`
	 *  markers (currently set automatically when the active provider
	 *  is OpenRouter and the model id is `anthropic/...`; see
	 *  `cache_breakpoint_indexes` in `crates/moon-coder/src/inference.rs`).
	 *
	 *  - `cacheReadTokens`: how many of `prompt` were served from
	 *    the 5-min ephemeral cache at the 90 % discount. The bigger
	 *    this number, the more the call saved off the base input
	 *    price.
	 *  - `cacheCreationTokens`: how many of `prompt` were written
	 *    to cache on this call at the 25 % surcharge. Pays back on
	 *    the very next call within 5 min, as long as the prefix
	 *    stays stable.
	 *
	 *  Both are `0` for non-Anthropic providers / requests with no
	 *  cache markers. They are a subset of `prompt`, not a delta:
	 *  `prompt` is the full input count regardless of how it was
	 *  billed. */
	cacheReadTokens: number;
	cacheCreationTokens: number;
	/** Session-lifetime scoreboard: provider round-trips that hit
	 *  the cache out of all provider round-trips. Drives the ⚡
	 *  glyph next to the ring — "is caching working here at all?"
	 *  across the whole session, not just the last request. */
	sessionCacheHits: number;
	sessionRequests: number;
	/** Wire model that served the last round-trip — the configured
	 *  pick, or the sticky rotation fallback when one rescued this
	 *  turn. Shown next to the ring so "which model is answering"
	 *  is never a guess. */
	model: string;
};

/**
 * Compaction event for the panel.
 *
 * `'running'` shows a "compacting…" pip in the panel header while
 * the fast-model summary call is in flight; `'done'` flips the pip
 * to a disclosure that, when expanded, reveals the synthetic
 * summary the agent now sees in place of the older middle of the
 * history.
 */
export type CompactionState =
	| {
			phase: 'running';
			messagesCompacted: number;
			chunksDone: number;
			chunksTotal: number;
			summaryTokens: number;
	  }
	| { phase: 'done'; messagesCompacted: number; summary: string; promptTokensAfter: number };

/** Human-readable progress fragment for a running compaction,
 *  shared by the transcript row and the context ring's tooltip.
 *  The tokens-written count is the part that visibly moves (the
 *  summary call streams); chunk counters only appear when the
 *  prefix was split across several calls. `null` when there's
 *  nothing beyond the generic "compacting…" to say — no
 *  `compaction_progress` heartbeat received yet. */
export function compactionProgressLabel(state: {
	chunksDone: number;
	chunksTotal: number;
	summaryTokens: number;
}): string | null {
	const parts: string[] = [];
	if (state.chunksTotal > 1) {
		parts.push(
			state.chunksDone >= state.chunksTotal
				? 'merging part summaries'
				: `part ${state.chunksDone + 1} of ${state.chunksTotal}`,
		);
	}
	if (state.summaryTokens > 0) {
		parts.push(`≈${formatTokenCount(state.summaryTokens)} tokens written`);
	}
	if (parts.length === 0) {
		return null;
	}
	return parts.join(' · ');
}

function formatTokenCount(tokens: number): string {
	if (tokens >= 1000) {
		return `${(tokens / 1000).toFixed(1)}k`;
	}
	return String(tokens);
}

/** Per-session sync state for the row decoration in the session
 *  list. Held in `CoderPanelState.hubSyncState`, keyed by
 *  session id. Driven by the streamed `HubSyncStarted` /
 *  `HubSyncFinished` events — the row icon flips based on this
 *  state, not the IPC return value (which only signals "request
 *  accepted"). */
export type HubSyncRowState =
	| { phase: 'syncing' }
	| { phase: 'synced'; atMs: number }
	| { phase: 'failed'; error: string };

/** Sentinel folder key used when no workspace folder is active.
 *  Pre-binding the agent panel still lets the user start typing
 *  into the composer; the draft stays under this key until a
 *  folder gets bound (at which point fresh state spins up for
 *  that folder). Empty string is convenient because it can never
 *  collide with a real absolute path. */
const NO_FOLDER_KEY = '';

export class CoderPanelState {
	/** Whether the coder panel is on screen. Not persisted: every
	 *  launch starts with it open. */
	panelVisible = $state(true);

	setPanelVisible(visible: boolean): void {
		this.panelVisible = visible;
	}

	/** Latest `coder_status`. `null` before the first call. Global
	 *  (auth + bash_target are workspace-wide concepts). */
	status = $state<CoderStatus | null>(null);

	/** Active device-flow code, while the connect modal is open.
	 *  Global — the device flow lives at the auth layer, not per
	 *  project. */
	deviceCode = $state<DeviceCode | null>(null);

	/** UI flag while `coder_start_device_flow` is in flight. */
	startingFlow = $state(false);

	/** UI flag while we're polling the token endpoint. */
	awaitingApproval = $state(false);

	/** Latest sign-in error (device-flow expired, denied, network). */
	signInError = $state<string | null>(null);

	/** Snapshot of the user's current model picks, mirrored from
	 *  `coder_get_model_settings`. `null` until the popover (or any
	 *  other consumer) calls `loadModelSettings()` for the first
	 *  time. Writes go through `saveModelSettings()` which both
	 *  persists and re-reads, so we never have to optimistically
	 *  update this from the UI. */
	modelSettings = $state<CoderModelSettings | null>(null);

	/** Router `/v1/models` catalog. Populated by
	 *  `loadModels()` on popover-open. `null` until the first fetch;
	 *  callers can use the loading flag to decide whether to show a
	 *  spinner. Lives at the panel level (not popover-local) so a
	 *  reopen inside the same session reuses the cached list
	 *  without re-hitting the network. */
	routerModels = $state<RouterModel[] | null>(null);

	/** UI flag while `coder_list_models` is in flight. */
	modelsLoading = $state(false);

	/** Last error from `coder_list_models` / `coder_set_model_settings`,
	 *  surfaced inline in the popover so the user can see what the
	 *  router said. Cleared on the next successful call. */
	modelsError = $state<string | null>(null);

	/** HF Hub bucket bound to the current workspace, if any.
	 *  Populated by [`loadHubBinding`] on panel mount and after a
	 *  successful create/disconnect. `null` means "no binding";
	 *  the picker renders the "Connect" affordance in that case. */
	hubBucket = $state<CoderHubBucket | null>(null);

	/** Per-session sync state, keyed by session id. Lives on the
	 *  panel state so the row decoration can flip between
	 *  "syncing…" / "synced" / "failed" without dragging the full
	 *  binding through props. Populated by `HubSyncStarted` /
	 *  `HubSyncFinished` envelopes. */
	hubSyncState = $state<Record<string, HubSyncRowState>>({});

	/** Fetch the current settings into [`modelSettings`]. Safe to
	 *  call repeatedly; idempotent at the steady state. Errors land
	 *  in [`modelsError`] and the previous snapshot stays in place
	 *  so a stale popover still has something to render. */
	async loadModelSettings(): Promise<void> {
		try {
			this.modelSettings = await ipc.coder.getModelSettings();
		} catch (err) {
			this.modelsError = formatError(err);
		}
	}

	/** Persist + apply the new settings and refresh the snapshot.
	 *  Throws so the popover can keep the form open on failure;
	 *  caller decides what to render in that state. */
	async saveModelSettings(next: CoderModelSettings): Promise<void> {
		try {
			await ipc.coder.setModelSettings(next);
			// Re-read instead of trusting `next`: the runner fills
			// read-only fields (`resolved_standard_model`) that the
			// echoed payload would carry stale.
			this.modelSettings = await ipc.coder.getModelSettings();
			this.modelsError = null;
		} catch (err) {
			this.modelsError = formatError(err);
			throw err;
		}
	}

	/** Reasoning-effort choices for the model the next turn uses:
	 *  the provider catalog's levels when it lists them, else the
	 *  fixed list. `sent: false` on the Anthropic route, which
	 *  ignores the setting. */
	get reasoningChoices(): { levels: readonly string[]; defaultLevel: string | null; sent: boolean } {
		const active = this.turnProvider;
		const row = active === null ? null : (this.providerModels[active.id]?.find((r) => r.id === this.turnModel) ?? null);
		return {
			levels: row?.reasoning_levels ?? FIXED_REASONING_EFFORTS,
			defaultLevel: row?.default_reasoning_level ?? null,
			sent: active?.kind !== 'anthropic',
		};
	}

	/** Model the visible session's next turn uses: its own override,
	 *  else its provider's standard model. */
	get turnModel(): string | null {
		if (this.sessionModel !== null) {
			return this.sessionModel;
		}
		const pick = this.sessionProvider;
		if (pick === null) {
			return this.modelSettings?.resolved_standard_model ?? null;
		}
		return pick.kind === 'hf'
			? (this.modelSettings?.standard_model ?? null)
			: this.turnProvider?.standard_model || null;
	}

	/** The provider the visible session picked for itself; `null`
	 *  when it follows the workspace's. */
	get sessionProvider(): CoderProviderLock | null {
		return this.status?.session_provider ?? null;
	}

	/** The user provider the visible session's next turn goes through;
	 *  `null` for the HF route. */
	get turnProvider(): CoderProviderConfig | null {
		const settings = this.modelSettings;
		const pick = this.sessionProvider;
		const id = pick === null ? (settings?.active_provider ?? null) : pick.kind === 'user' ? pick.id : null;
		return settings?.providers.find((p) => p.id === id) ?? null;
	}

	/** Route the visible session through its own provider (`null` =
	 *  follow the workspace's), with that provider's standard model. */
	async setSessionProvider(provider: CoderProviderLock | null): Promise<void> {
		await ipc.coder.setSessionProvider(provider);
		await this.refreshStatus();
	}

	/** The visible session's model override; `null` when it follows
	 *  the model settings. */
	get sessionModel(): string | null {
		return this.status?.session_model ?? null;
	}

	/** Set the visible session's model only; other sessions keep the
	 *  settings' standard model. */
	async setSessionModel(model: string | null): Promise<void> {
		await ipc.coder.setSessionModel(model);
		await this.refreshStatus();
	}

	/** The visible session's reasoning-effort override; `null` when
	 *  it follows the model settings' default. */
	get sessionReasoningEffort(): string | null {
		return this.status?.session_reasoning_effort ?? null;
	}

	/** Set the visible session's reasoning effort only; other
	 *  sessions keep the model settings' default. */
	/** Messages the user parked in the visible session, to send later.
	 *  Never part of what the model sees until one is sent. */
	get notes(): SessionNote[] {
		return this.status?.session_notes ?? [];
	}

	async setNotes(notes: SessionNote[]): Promise<void> {
		if (this.status !== null) {
			this.status = { ...this.status, session_notes: notes };
		}
		try {
			await ipc.coder.setSessionNotes(notes);
		} finally {
			await this.refreshStatus();
		}
	}

	/** Park the composer's text as a note and empty the composer. */
	async parkDraft(): Promise<void> {
		const text = this.draft.trim();
		if (text === '') {
			return;
		}
		this.draft = '';
		await this.setNotes([...this.notes, { id: crypto.randomUUID(), text }]);
	}

	async setSessionReasoningEffort(effort: string | null): Promise<void> {
		await ipc.coder.setSessionReasoningEffort(effort);
		await this.refreshStatus();
	}

	/** Short display name of the model the next turn will use —
	 *  the resolved standard slug with the org prefix and any
	 *  `:provider` suffix stripped (`Qwen/Qwen3.5-397B-A17B:scaleway`
	 *  → `Qwen3.5-397B-A17B`). `null` until the first
	 *  [`loadModelSettings`] lands. */
	get currentModelName(): string | null {
		const slug = this.turnModel ?? '';
		const bare = slug.split(':')[0] ?? '';
		const name = bare.split('/').at(-1) ?? '';
		return name === '' ? null : name;
	}

	/** Fetch the current workspace's HF Hub binding into
	 *  [`hubBucket`]. Safe to call repeatedly; idempotent. Errors
	 *  drop silently — the picker just keeps the "Connect"
	 *  affordance visible until the next reload. The picker
	 *  surfaces real-time failures via the modal / row tooltips
	 *  rather than a panel-level toast, so we don't push the
	 *  read failure anywhere globally either. */
	async loadHubBinding(): Promise<void> {
		try {
			this.hubBucket = await ipc.coder.hubGetBinding();
		} catch {
			// Ignored — see fn docstring.
		}
	}

	/** List the HF namespaces the user can create a bucket under
	 *  (their login + every org they belong to). Used by the
	 *  connect modal's dropdown. Throws so the modal can surface
	 *  network / not-signed-in failures inline. */
	async listHubNamespaces(): Promise<HubNamespace[]> {
		return await ipc.coder.hubListNamespaces();
	}

	/** Provision a bucket on the Hub and bind it to the active
	 *  workspace. Updates [`hubBucket`] on success. The modal
	 *  reads the return value to render the post-create banner;
	 *  it's also stored on [`hubBucket`] so re-opening the
	 *  picker sees the connected state. */
	async createHubBucket(namespace: string, name: string, isPrivate: boolean): Promise<CoderHubBucket> {
		const bucket = await ipc.coder.hubCreateBucket(namespace, name, isPrivate);
		this.hubBucket = bucket;
		return bucket;
	}

	/** Flip autosync on or off. Optimistic update; reloads the
	 *  binding on failure to recover from a stale flag. */
	async setHubAutosync(enabled: boolean): Promise<void> {
		const previous = this.hubBucket;
		if (this.hubBucket) {
			this.hubBucket = { ...this.hubBucket, autosync: enabled };
		}
		try {
			await ipc.coder.hubSetAutosync(enabled);
		} catch (err) {
			this.hubBucket = previous;
			throw err;
		}
	}

	/** Drop the workspace's binding. Does not touch the bucket on
	 *  the Hub itself — that's a web-UI action. */
	async disconnectHubBucket(): Promise<void> {
		await ipc.coder.hubDisconnect();
		this.hubBucket = null;
		this.hubSyncState = {};
	}

	/** MCP server rows (presets + this workspace's custom entries,
	 *  each with its enabled flag). `null` until the first
	 *  [`loadMcpServers`] resolves. */
	mcpServers = $state<McpServerStatus[] | null>(null);

	/** Fetch the MCP server list for the settings section. Errors
	 *  drop silently — the section renders its last snapshot (or
	 *  stays hidden) until the next open. */
	async loadMcpServers(): Promise<void> {
		try {
			this.mcpServers = await ipc.coder.mcpServers();
		} catch {
			// Ignored — see fn docstring.
		}
	}

	/** Flip one server's per-workspace enabled flag. Optimistic
	 *  update; reverts and rethrows on failure so the modal can
	 *  surface the error inline. */
	async setMcpEnabled(id: string, enabled: boolean): Promise<void> {
		const previous = this.mcpServers;
		if (this.mcpServers) {
			this.mcpServers = this.mcpServers.map((row) => (row.id === id ? { ...row, enabled } : row));
		}
		try {
			await ipc.coder.mcpSetEnabled(id, enabled);
		} catch (err) {
			this.mcpServers = previous;
			throw err;
		}
	}

	/** Add a custom MCP server to the workspace (enabled
	 *  immediately). Throws so the add form can stay open with the
	 *  error rendered inline. */
	async addMcpServer(server: {
		label: string;
		command: string;
		args: string[];
		env: Record<string, string>;
		description: string;
	}): Promise<void> {
		this.mcpServers = await ipc.coder.mcpAddCustom(server);
	}

	/** Remove a custom MCP server (presets can only be disabled). */
	async removeMcpServer(id: string): Promise<void> {
		this.mcpServers = await ipc.coder.mcpRemoveCustom(id);
	}

	/** Push one session JSONL to the Hub right now. Used by the
	 *  per-row upload icon and the header "Sync all" button.
	 *  Returns the same promise the IPC resolves so callers can
	 *  await for chained UI updates (the row state itself flips
	 *  via the streamed `HubSyncStarted` / `HubSyncFinished`
	 *  events, not from this resolution). */
	async uploadSessionToHub(sessionId: string): Promise<void> {
		await ipc.coder.hubUploadSession(sessionId);
	}

	/** Push every local session JSONL across every folder bound
	 *  to the workspace into the Hub bucket in one batched run.
	 *  Backend folds the round-trips: one `xet-write-token`
	 *  fetch, parallel CAS uploads, one `/batch` POST that binds
	 *  every newly-uploaded hash. Skipped sessions are those
	 *  whose local JSONL bytes still match the last successful
	 *  push; `failed` carries per-session errors with best-effort
	 *  partial success (the rest of the batch still lands).
	 *
	 *  Per-row decoration animates via the same
	 *  `HubSyncStarted` / `HubSyncFinished` events the
	 *  single-session upload uses, so the panel doesn't need a
	 *  separate progress channel. */
	async uploadAllSessionsToHub(): Promise<HubUploadAllSummary> {
		return ipc.coder.hubUploadAllSessions();
	}

	/** Build the `https://huggingface.co/buckets/...` URL for
	 *  the given session id under the **active** folder. Used by
	 *  the per-row "Open trace on Hub" affordance to launch the
	 *  pi-mono trace viewer in the host's default browser (plain
	 *  click) or copy the URL to the clipboard (Alt-click). The
	 *  caller should only surface the affordance when the
	 *  session has an `uploaded[id]` marker; this method
	 *  surfaces a typed error otherwise (no bucket, no active
	 *  folder, etc.). */
	async hubSessionUrl(sessionId: string): Promise<string> {
		return ipc.coder.hubSessionUrl(sessionId);
	}

	/** Fetch the router catalog. One round trip per call. The result
	 *  is cached in [`routerModels`]; consumers should check that
	 *  first and only call this when it's `null` (or when forcing a
	 *  refresh on an explicit user gesture). HF-only — call
	 *  [`loadProviderModels`] when a user provider is active. */
	async loadModels(): Promise<void> {
		if (this.modelsLoading) {
			return;
		}
		this.modelsLoading = true;
		try {
			this.routerModels = await ipc.coder.listModels();
			this.modelsError = null;
		} catch (err) {
			this.modelsError = formatError(err);
		} finally {
			this.modelsLoading = false;
		}
	}

	/** Flat `/v1/models` catalog for a user-added provider.
	 *  Cached per-id in [`providerModels`] so flipping back to
	 *  the same provider doesn't re-hit the network. The
	 *  picker calls this every time the active provider
	 *  changes; an explicit `Refresh` action flushes the cache. */
	providerModels = $state<Record<string, ProviderModelSummary[] | null>>({});

	async loadProviderModels(id: string): Promise<void> {
		if (this.modelsLoading) {
			return;
		}
		this.modelsLoading = true;
		try {
			const rows = await ipc.coder.listProviderModels(id);
			this.providerModels = { ...this.providerModels, [id]: rows };
			this.modelsError = null;
		} catch (err) {
			// Cache `[]` so the picker stops spinning + renders the
			// "type a model id directly" hint. The error itself
			// stays in `modelsError` for the inline message.
			this.providerModels = { ...this.providerModels, [id]: [] };
			this.modelsError = formatError(err);
		} finally {
			this.modelsLoading = false;
		}
	}

	/** OpenRouter credit status per provider id. `undefined` =
	 *  never fetched, `null` = last fetch failed (the picker
	 *  renders "unavailable"). Cached per-id like
	 *  [`providerModels`]; the picker's Refresh gesture
	 *  re-fetches in place. */
	providerCredits = $state<Record<string, OpenRouterCredits | null>>({});
	creditsLoading = $state(false);

	async loadProviderCredits(id: string): Promise<void> {
		if (this.creditsLoading) {
			return;
		}
		this.creditsLoading = true;
		try {
			const credits = await ipc.coder.openrouterCredits(id);
			this.providerCredits = { ...this.providerCredits, [id]: credits };
		} catch {
			// Cache the failure so the picker stops spinning; the
			// next explicit Refresh retries. Not surfaced through
			// `modelsError` — a balance hiccup shouldn't block the
			// catalog UI.
			this.providerCredits = { ...this.providerCredits, [id]: null };
		} finally {
			this.creditsLoading = false;
		}
	}

	/** Forget the cached `/v1/models` rows for `id`. Used by the
	 *  Edit-provider flow after a `base_url` change so the
	 *  picker re-fetches against the new URL. */
	forgetProviderModels(id: string): void {
		const next = { ...this.providerModels };
		delete next[id];
		this.providerModels = next;
	}

	/** Probe a `(base_url, api_key)` pair from the Add/Edit
	 *  provider modal. Throws the formatted error so the modal
	 *  keeps the form open on failure. */
	async probeProvider(baseUrl: string, apiKey: string, kind: ProviderKind = 'custom'): Promise<ProviderProbeResult> {
		try {
			return await ipc.coder.probeProvider(baseUrl, apiKey, kind);
		} catch (err) {
			throw new Error(formatError(err), { cause: err });
		}
	}

	/** Add or update a provider entry. The picker calls
	 *  `setProviderApiKey` separately for the API key (it's
	 *  keyring-bound and never round-trips through this shape).
	 *  Refreshes [`modelSettings`] from the runner so the new
	 *  shape lands without a manual round-trip. */
	async saveProvider(config: CoderProviderConfig): Promise<void> {
		try {
			await ipc.coder.saveProvider(config);
			await this.loadModelSettings();
			this.modelsError = null;
		} catch (err) {
			this.modelsError = formatError(err);
			throw err;
		}
	}

	/** Delete a provider entry + its keyring slot. */
	async deleteProvider(id: string): Promise<void> {
		try {
			await ipc.coder.deleteProvider(id);
			this.forgetProviderModels(id);
			await this.loadModelSettings();
			this.modelsError = null;
		} catch (err) {
			this.modelsError = formatError(err);
			throw err;
		}
	}

	/** Persist a per-provider API key. Empty values rejected by
	 *  the runner. Refreshes [`modelSettings`] so `has_api_key`
	 *  flips on the picker without manual coordination. */
	async setProviderApiKey(id: string, key: string): Promise<void> {
		try {
			await ipc.coder.setProviderApiKey(id, key);
			await this.loadModelSettings();
			this.modelsError = null;
		} catch (err) {
			this.modelsError = formatError(err);
			throw err;
		}
	}

	/** Drop a per-provider key. Idempotent. */
	async clearProviderApiKey(id: string): Promise<void> {
		try {
			await ipc.coder.clearProviderApiKey(id);
			await this.loadModelSettings();
			this.modelsError = null;
		} catch (err) {
			this.modelsError = formatError(err);
			throw err;
		}
	}

	/** Start a ChatGPT device-code sign-in (ADR 0101). The caller
	 *  shows the code, then awaits [`chatgptFinishLogin`]. */
	async chatgptStartLogin(): Promise<ChatGptDeviceCode> {
		return await ipc.coder.chatgptStartLogin();
	}

	/** Wait for the user to approve `code`, then refresh
	 *  [`modelSettings`] so the provider reads as signed in. */
	async chatgptFinishLogin(id: string, code: ChatGptDeviceCode): Promise<ChatGptAccount> {
		const account = await ipc.coder.chatgptFinishLogin(id, code);
		await this.loadModelSettings();
		return account;
	}

	/** Who a `chat_gpt` provider is signed in as; `null` when signed out. */
	async chatgptAccount(id: string): Promise<ChatGptAccount | null> {
		return await ipc.coder.chatgptAccount(id);
	}

	/** Allocate a fresh opaque provider id from the runner. The
	 *  Add-provider modal uses this so the keyring slot for the
	 *  API key is addressable before the provider config lands
	 *  in `AppState`. */
	async newProviderId(): Promise<string> {
		return await ipc.coder.newProviderId();
	}

	/** True iff a Tavily API key is stored in the keyring. Tracked
	 *  so the model-settings popover can render the right state
	 *  (set / configured / clearing) without a keyring round-trip
	 *  every keystroke. `null` until the popover (or another
	 *  consumer) calls [`loadWebSearchConfigured`] for the first
	 *  time — distinguishes "we don't know yet" from "we know:
	 *  not configured". */
	webSearchConfigured = $state<boolean | null>(null);

	/** Refresh [`webSearchConfigured`] from the runner. Safe to
	 *  call repeatedly. */
	async loadWebSearchConfigured(): Promise<void> {
		try {
			this.webSearchConfigured = await ipc.coder.webSearchConfigured();
		} catch (err) {
			this.modelsError = formatError(err);
		}
	}

	/** Persist a new Tavily API key. Throws on validation failure
	 *  (empty key) so the popover can keep the form open + show the
	 *  message inline. */
	async saveWebSearchKey(key: string): Promise<void> {
		try {
			await ipc.coder.setWebSearchKey(key);
			this.webSearchConfigured = true;
			this.modelsError = null;
		} catch (err) {
			this.modelsError = formatError(err);
			throw err;
		}
	}

	/** Drop the Tavily key. Idempotent. */
	async clearWebSearchKey(): Promise<void> {
		try {
			await ipc.coder.clearWebSearchKey();
			this.webSearchConfigured = false;
			this.modelsError = null;
		} catch (err) {
			this.modelsError = formatError(err);
			throw err;
		}
	}

	/** The user's own instructions for the agent in this workspace,
	 *  for the settings modal. `null` until first loaded. */
	workspaceInstructions = $state<string | null>(null);

	async loadWorkspaceInstructions(): Promise<void> {
		this.workspaceInstructions = await ipc.coder.getWorkspaceInstructions();
	}

	/** Sessions carry the new text from their next turn on. */
	async saveWorkspaceInstructions(text: string): Promise<void> {
		const trimmed = text.trim();
		await ipc.coder.setWorkspaceInstructions(trimmed);
		this.workspaceInstructions = trimmed;
	}

	/** This workspace's read-only Slack connection (ADR 0122), for the
	 *  settings modal. `null` until first loaded. */
	slack = $state<SlackStatus | null>(null);
	/** Why the last status read failed: usually a token Slack no
	 *  longer accepts. */
	slackError = $state<string | null>(null);

	async loadSlack(): Promise<void> {
		try {
			this.slack = await ipc.coder.slackStatus();
			this.slackError = null;
		} catch (err) {
			this.slackError = formatError(err);
		}
	}

	/** Check `token` with Slack and keep it for this workspace.
	 *  Throws with Slack's reason so the modal can show it inline. */
	async connectSlack(token: string): Promise<void> {
		const connection = await ipc.coder.slackConnect(token);
		this.slack = {
			connection,
			scopes: this.slack?.scopes ?? [],
			write_scopes: this.slack?.write_scopes ?? [],
			write_channels: this.slack?.write_channels ?? [],
		};
		this.slackError = null;
	}

	async disconnectSlack(): Promise<void> {
		await ipc.coder.slackDisconnect();
		this.slackError = null;
		await this.loadSlack();
	}

	async saveSlackWriteChannels(channels: SlackWriteChannel[]): Promise<void> {
		this.slack = await ipc.coder.slackSetWriteChannels(channels);
		this.slackError = null;
	}

	/** Cached "Bound folders" descriptions populated by
	 *  `folder_summary_ready` events. Folder absolute path →
	 *  description text. Used by the project-bar tooltip
	 *  (follow-up plan) and the sub-agent target picker preview.
	 *  Shared across folder buckets — descriptions are inherently
	 *  per-folder data, but every folder's UI may want to read any
	 *  folder's description. */
	folderDescriptions = $state<Map<string, string>>(new Map());

	/** Per-folder UI state buckets. Keyed by absolute path.
	 *  Lazily populated via [`bucketFor`]; never explicitly
	 *  removed (cheap, and a folder rebound after removal gets
	 *  the same bucket back, which is what the user expects).
	 *  The map itself is **not** `$state` — only the inner
	 *  `FolderState`'s `$state` fields (and its
	 *  `SvelteMap<string, SessionViewState>`) drive component
	 *  re-renders, so we don't need to re-allocate the map on
	 *  every bucket access. */
	byFolder = new Map<string, FolderState>();

	/** Absolute path of the currently active workspace folder, or
	 *  `null` when none is bound. Updated externally via
	 *  [`setActiveFolder`] from `state.svelte.ts` whenever the
	 *  workspace switches active folder; `coder.svelte.ts` deliberately
	 *  does not import `state.svelte.ts` to avoid the cycle. The
	 *  `current` getter reads this so all per-folder accessors
	 *  re-run via Svelte's reactivity when the user switches
	 *  projects. */
	activeFolderPath = $state<string | null>(null);

	/** The **actual** active workspace folder path — which may be a
	 *  git worktree rather than the coder root. Used to auto-switch
	 *  the visible session when the user selects a worktree folder:
	 *  sessions whose `worktree_root` matches this path are
	 *  preferred; when it equals `activeFolderPath` (or is `null`)
	 *  the user is on the parent and non-worktree sessions are
	 *  preferred. `null` when no folder is active. */
	#activeFolderActual = $state<string | null>(null);

	/** Convenience: forwards to `bucketFor(activeFolderPath)`.
	 *  Reading any per-folder field through this getter sets up
	 *  a reactivity dependency on `activeFolderPath`, so a folder
	 *  switch re-renders the panel against the new bucket. */
	get current(): FolderState {
		return this.bucketFor(this.activeFolderPath ?? NO_FOLDER_KEY);
	}

	/** Convenience: the visible session bucket inside `current`.
	 *  Lazy-creates a placeholder when `visibleSessionId === null`
	 *  so consumers can always read session-scoped fields without
	 *  null-guards. Re-resolves when the active folder switches
	 *  *or* the visible session id flips. */
	get currentSession(): SessionViewState {
		return this.current.visibleSession();
	}

	/** Look up (and lazily create) the bucket for a specific folder.
	 *  Used by the event dispatcher to route incoming envelopes to
	 *  the right folder's UI state, even for folders the user has
	 *  never visited yet (a sub-agent spawn from another folder, a
	 *  background turn finishing while the user is elsewhere, etc.). */
	bucketFor(folder: string): FolderState {
		let entry = this.byFolder.get(folder);
		if (!entry) {
			entry = new FolderState();
			this.byFolder.set(folder, entry);
		}
		return entry;
	}

	/** Look up (and lazily create) the session bucket for a
	 *  specific `(folder, session_id)`. Used by the event
	 *  dispatcher to route session-scoped envelopes; the first
	 *  event for a session id (e.g. a background turn from a
	 *  previous IDE process emitting its first delta after
	 *  rewire) mints a fresh bucket here. */
	sessionStateFor(folder: string, sessionId: string): SessionViewState {
		const f = this.bucketFor(folder);
		let entry = f.sessionsById.get(sessionId);
		if (!entry) {
			entry = new SessionViewState();
			f.sessionsById.set(sessionId, entry);
		}
		return entry;
	}

	/** Surface an "is anything running anywhere" flag for the
	 *  status-bar pip / global indicators. Walks every session in
	 *  every folder; cheap because we have at most a handful of
	 *  folders × a handful of sessions each. */
	get anyBusy(): boolean {
		for (const folder of this.byFolder.values()) {
			for (const session of folder.sessionsById.values()) {
				if (session.working) {
					return true;
				}
			}
		}
		return false;
	}

	/** "Is any session rooted at this folder itself currently
	 *  running a turn?" Used by the project-bar to surface a
	 *  pulsing pip when a background turn is mid-flight in a
	 *  folder the user isn't currently viewing. Goes through
	 *  `bucketFor` so the read sets up reactivity on the folder's
	 *  `sessionsById` `SvelteMap`; the lazy-create of an empty
	 *  folder bucket per bound folder is cheap. */
	busyForFolder(folder: string, boundWorktrees?: ReadonlySet<string>): boolean {
		return this.#rollupForFolder(folder, (session) => session.working, boundWorktrees);
	}

	/** "Is any session rooted at this folder itself parked on an
	 *  `ask_user` prompt, waiting for the human?" The folder bar
	 *  reads this so a background folder whose agent is blocked on
	 *  a question shows a distinct "needs input" glyph instead of
	 *  the plain "running" pulse — telling the user *which*
	 *  background agent is waiting on them. Same per-folder shape
	 *  + reactivity as [`busyForFolder`]. */
	awaitingInputForFolder(folder: string, boundWorktrees?: ReadonlySet<string>): boolean {
		return this.#rollupForFolder(folder, (session) => session.awaitingInput, boundWorktrees);
	}

	/** Shared rollup behind the `*ForFolder` reads. Only sessions
	 *  rooted at the folder itself count: a worktree session shares
	 *  its parent's coder bucket (ADR 0028), so an unfiltered scan
	 *  would paint the parent row's glyph for a worktree agent's
	 *  state — the worktree row surfaces those via its own
	 *  `*ForWorktree` reads. A session whose worktree has no row any
	 *  more (merged and removed) counts for the parent, when the caller
	 *  passes the worktrees that do have one: otherwise its state would
	 *  show nowhere. */
	#rollupForFolder(
		folder: string,
		flag: (session: SessionViewState) => boolean,
		boundWorktrees?: ReadonlySet<string>,
	): boolean {
		const f = this.bucketFor(folder);
		for (const [id, session] of f.sessionsById) {
			if (flag(session) && this.#rowWorktreeOf(f, id, boundWorktrees) === null) {
				return true;
			}
		}
		return false;
	}

	/** Worktree-scoped variants of the three folder-level status
	 *  reads above. Because a worktree folder shares its parent's
	 *  coder bucket (ADR 0028), the generic `busyForFolder` /
	 *  `awaitingInputForFolder` / `attentionPendingForFolder`
	 *  reflect sessions rooted at the parent itself — not the one
	 *  whose `worktree_root` matches the worktree row the user is
	 *  looking at. These filter by `worktreeRoot` so the folder
	 *  bar's agent-state glyph on a worktree row reflects only the
	 *  session(s) running in that specific worktree. */
	busyForWorktree(coderRoot: string, worktreeRoot: string): boolean {
		const f = this.bucketFor(coderRoot);
		for (const [id, session] of f.sessionsById) {
			if (session.working && this.#sessionWorktreeRoot(f, id) === worktreeRoot) {
				return true;
			}
		}
		return false;
	}

	awaitingInputForWorktree(coderRoot: string, worktreeRoot: string): boolean {
		const f = this.bucketFor(coderRoot);
		for (const [id, session] of f.sessionsById) {
			if (session.awaitingInput && this.#sessionWorktreeRoot(f, id) === worktreeRoot) {
				return true;
			}
		}
		return false;
	}

	attentionPendingForWorktree(coderRoot: string, worktreeRoot: string): boolean {
		const f = this.bucketFor(coderRoot);
		for (const [id, session] of f.sessionsById) {
			if (session.attentionPending && this.#sessionWorktreeRoot(f, id) === worktreeRoot) {
				return true;
			}
		}
		return false;
	}

	/** When every session behind a folder bar's running (`working`)
	 *  or finished (`attentionPending`) glyph is a coordinator's
	 *  worker, the title of (one of) those coordinators, so the bar
	 *  can say where that activity is driven from instead of looking
	 *  like a session of the user's own. `null` when the user's own
	 *  session is among them, or nothing is flagged. */
	coordinatorBehind(
		coderRoot: string,
		worktreeRoot: string | null,
		flag: 'working' | 'attentionPending',
		boundWorktrees?: ReadonlySet<string>,
	): string | null {
		const f = this.bucketFor(coderRoot);
		let orchestrator: string | null = null;
		for (const [id, session] of f.sessionsById) {
			if (!session[flag] || this.#rowWorktreeOf(f, id, boundWorktrees) !== worktreeRoot) {
				continue;
			}
			const owner = this.#orchestratorOf(f, id);
			if (owner === null) {
				return null;
			}
			orchestrator ??= owner;
		}
		if (orchestrator === null) {
			return null;
		}
		for (const folder of this.byFolder.values()) {
			const title =
				folder.sessions?.find((s) => s.id === orchestrator)?.title ??
				folder.sessionsById.get(orchestrator)?.activeSession?.title;
			if (title !== undefined) {
				return title;
			}
		}
		return 'a coordinator';
	}

	/** The coordinator that spawned session `id`: from the folder's
	 *  sessions list, else from a live coordinator's `spawn_worker`
	 *  cards (the list isn't loaded for folders not visited yet). */
	#orchestratorOf(folder: FolderState, id: string): string | null {
		const listed = folder.sessions?.find((s) => s.id === id)?.orchestrator_session_id;
		if (listed) {
			return listed;
		}
		for (const bucket of this.byFolder.values()) {
			for (const [coordinatorId, session] of bucket.sessionsById) {
				for (const card of session.subagentSummaries.values()) {
					if (card.worker && card.id === id) {
						return coordinatorId;
					}
				}
			}
		}
		return null;
	}

	/** Resolve the `worktree_root` for a session id within a folder
	 *  bucket. Checks the session bucket's `activeSession` summary
	 *  first (set by `session_loaded` / `openSession`), then falls
	 *  back to the folder's `sessions` list. Returns `null` for an
	 *  ordinary (non-worktree) session. */
	/** The worktree row a session's state shows on: its worktree when
	 *  that still has a row (or when the caller doesn't say which do),
	 *  else `null`, the parent's row. */
	#rowWorktreeOf(folder: FolderState, sessionId: string, boundWorktrees?: ReadonlySet<string>): string | null {
		const root = this.#sessionWorktreeRoot(folder, sessionId);
		if (root === null || boundWorktrees === undefined) {
			return root;
		}
		return boundWorktrees.has(root) ? root : null;
	}

	#sessionWorktreeRoot(folder: FolderState, sessionId: string): string | null {
		const bucket = folder.sessionsById.get(sessionId);
		if (bucket?.activeSession) {
			return bucket.activeSession.worktree_root ?? null;
		}
		const list = folder.sessions;
		if (list) {
			return list.find((s) => s.id === sessionId)?.worktree_root ?? null;
		}
		return null;
	}

	/** "Has an agent rooted at this folder itself finished a turn
	 *  the user hasn't seen yet?" Rolls up the per-session
	 *  [`SessionViewState.attentionPending`] flags (same per-folder
	 *  shape + worktree exclusion as [`busyForFolder`]) so the
	 *  folder bar re-renders when a switch back to the folder
	 *  clears them in [`setActiveFolder`]. */
	attentionPendingForFolder(folder: string, boundWorktrees?: ReadonlySet<string>): boolean {
		return this.#rollupForFolder(folder, (session) => session.attentionPending, boundWorktrees);
	}

	// Two-layer field forwards. Components keep reading
	// `coder.rows`, `coder.busy`, etc. unchanged — folder-scoped
	// reads route through `current` (the active folder's
	// `FolderState`), session-scoped reads route through
	// `currentSession` (the visible session inside that folder).
	// Switching folders re-binds `current`; switching sessions
	// within a folder re-binds `currentSession`.
	get sessions(): CoderSessionSummary[] | null {
		return this.current.sessions;
	}
	set sessions(value: CoderSessionSummary[] | null) {
		this.current.sessions = value;
	}

	get view(): CoderView {
		return this.current.view;
	}
	set view(value: CoderView) {
		this.current.view = value;
	}

	get activeSession(): CoderSessionSummary | null {
		return this.currentSession.activeSession;
	}
	set activeSession(value: CoderSessionSummary | null) {
		this.currentSession.activeSession = value;
	}

	get busy(): boolean {
		return this.currentSession.busy;
	}
	get retryNotice(): RetryNotice | null {
		return this.currentSession.retryNotice;
	}
	set busy(value: boolean) {
		this.currentSession.busy = value;
	}

	/** True while the visible session's turn is parked on an
	 *  `ask_user` prompt. The composer reads this to swap its
	 *  "steer the running turn" placeholder for an "answer above,
	 *  or type to skip" hint — the parked card is the primary
	 *  affordance, but a user who jumps straight to the composer
	 *  should know typing here skips the questions. Read-only
	 *  forward; the flag is driven by the event reducer. */
	get awaitingInput(): boolean {
		return this.currentSession.awaitingInput;
	}

	get rows(): CoderRow[] {
		return this.currentSession.rows;
	}
	set rows(value: CoderRow[]) {
		this.currentSession.rows = value;
	}

	get subagentSummaries(): Map<string, SubagentSummary> {
		return this.currentSession.subagentSummaries;
	}
	set subagentSummaries(value: Map<string, SubagentSummary>) {
		this.currentSession.subagentSummaries = value;
	}

	get subagentTranscripts(): Map<string, SubagentTranscript> {
		return this.currentSession.subagentTranscripts;
	}
	set subagentTranscripts(value: Map<string, SubagentTranscript>) {
		this.currentSession.subagentTranscripts = value;
	}

	get viewSubagentId(): string | null {
		return this.currentSession.viewSubagentId;
	}
	set viewSubagentId(value: string | null) {
		this.currentSession.viewSubagentId = value;
	}

	get draft(): string {
		return this.currentSession.draft;
	}
	set draft(value: string) {
		this.currentSession.draft = value;
	}
	/** Per-session, like `draft`: switching sessions must not carry
	 *  a rewind marker across. */
	get pendingRevertRowId(): string | null {
		return this.currentSession.pendingRevertRowId;
	}
	set pendingRevertRowId(value: string | null) {
		this.currentSession.pendingRevertRowId = value;
	}

	get attachments(): ComposerAttachment[] {
		return this.currentSession.attachments;
	}
	set attachments(value: ComposerAttachment[]) {
		this.currentSession.attachments = value;
	}

	get tokenUsage(): TokenUsageState | null {
		return this.currentSession.tokenUsage;
	}

	get compaction(): CompactionState | null {
		return this.currentSession.compaction;
	}

	/** Per-session todo list, read by the plan strip above the
	 *  composer. Empty array when the agent hasn't called
	 *  `todo_write` in the current session. */
	get todos(): TodoItem[] {
		return this.currentSession.todos;
	}

	/** Counter the panel `$effect`s on to refocus the composer
	 *  after we mutate it programmatically (e.g. attaching a
	 *  selection from the editor via Ctrl+L). Increment to
	 *  request focus; the panel's effect compares the count
	 *  against its last-seen value and calls `.focus()` on
	 *  change. Bumping a counter (rather than firing an event)
	 *  keeps the side-effect inside Svelte's reactive graph. */
	composerFocusTick = $state(0);

	/** The composer's textarea node, bound by `CoderPanel.svelte`
	 *  on mount. Exposed here so methods that mutate the draft
	 *  (Ctrl+L attaches a token at the caret position; chip ×
	 *  scrubs a token out of the draft) can reach into the
	 *  textarea without prop-drilling a callback through the
	 *  panel's render tree. Cleared on unmount so a HMR'd panel
	 *  doesn't leave a dangling reference behind. */
	composerEl = $state<HTMLTextAreaElement | null>(null);

	/** Tauri-listener cleanup; one entry per `wireRuntime` call. */
	#unlisten: Unsubscribe[] = [];
	#listenersWired = false;
	/** Flipped to `true` by `markWorkspaceReady()` once the
	 *  `restoreAppState` folder-restore loop has finished mutating
	 *  the **backend's** active folder. Per-folder hydration
	 *  (`refreshStatus` + `#hydrateSession`) is gated on this so it
	 *  doesn't fire while the loop is racing the backend's
	 *  active-folder pointer through every persisted folder — that
	 *  race is what previously made the panel show another folder's
	 *  sessions on cold start (the panel's `coder.activeFolderPath`
	 *  was correct, but `coder_list_sessions` reads from the
	 *  backend's mutable active-folder pointer). */
	#workspaceReady = false;
	/** Folders we've already kicked off hydration for. Per-folder
	 *  so a switch between unvisited folders fetches fresh state;
	 *  switches back to a folder we already hydrated reuse the
	 *  bucket as it stands (per the multi-session "agents keep
	 *  running per project" contract). */
	#hydratedFolders = new Set<string>();

	/** Callback registered by `state.svelte.ts` so the coder panel
	 *  can request a folder switch when the user opens a session
	 *  that runs in a worktree (ADR 0028). `coder.svelte.ts`
	 *  deliberately does not import `state.svelte.ts` to avoid a
	 *  cycle, so this indirection lets the panel say "switch to
	 *  this worktree folder" without a direct reference. `null`
	 *  until registered; a no-op when unregistered (e.g. during
	 *  isolated tests). */
	#onWorktreeSessionOpen: ((worktreeRoot: string) => Promise<void>) | null = null;

	/** Same indirection for `workspace_folders_changed` (ADR 0044):
	 *  a coordinator bound / unbound a folder, so the workspace
	 *  snapshot needs re-adopting. `null` until registered. */
	#onWorkspaceFoldersChanged: (() => Promise<void>) | null = null;

	/** Guard against the recursive loop: opening a worktree session
	 *  fires `#onWorktreeSessionOpen` → `state.setActiveFolder` →
	 *  `coder.setActiveFolder` → `#selectSessionForActiveFolder` →
	 *  potentially `openSession` again. The cycle is naturally
	 *  broken by the "already viewing the right session" check in
	 *  `#selectSessionForActiveFolder`, but this flag is a belt-
	 *  and-braces guard so an unexpected mismatch can't spiral. */
	#suppressWorktreeSwitch = false;

	get signedIn(): boolean {
		return this.status?.signed_in ?? false;
	}

	get identity(): HfIdentity | null {
		return this.status?.identity ?? null;
	}

	/** Where the agent's `bash` tool will run for the active folder.
	 *  Surfaced in the panel header so the user knows whether
	 *  commands hit the host or the workspace container. `null`
	 *  before the first status probe lands or when the workspace has
	 *  no active folder. */
	get bashTarget(): 'host' | 'container' | null {
		return this.status?.bash_target ?? null;
	}

	/** True when the active folder's visible session is pinned to
	 *  host mode via the per-session override. Distinct from
	 *  `bashTarget === 'host'`: a session resolves to host whenever
	 *  the container is down (auto), which is not an override. Drives
	 *  the "off-default" badge on the target pip. */
	get forceHostOverride(): boolean {
		return this.status?.force_host_override ?? false;
	}

	/** Toggle the per-session force-host override for the active
	 *  folder's visible session, then refresh status so the pip /
	 *  badge / system-prompt path advertising all reconcile. */
	async setBashTargetOverride(forceHost: boolean): Promise<void> {
		await ipc.coder.setBashTargetOverride(forceHost);
		await this.refreshStatus();
	}

	togglePanel(): void {
		this.setPanelVisible(!this.panelVisible);
	}

	/** Open the panel + attach a file/range snapshot to the
	 *  composer. Bound to Ctrl+L from the editor. Idempotent on
	 *  duplicate attachments — pressing Ctrl+L twice on the same
	 *  selection adds the inline `@`-token *every* press (matches
	 *  Cursor — a second reference is a legitimate way to anchor
	 *  the model on the same code at a second spot in the prose),
	 *  but the chip strip dedupes by `path:start-end` so the
	 *  attachment list stays clean. Always lands focus in the
	 *  composer afterwards (via `composerFocusTick`). */
	addAttachmentFromSelection(snapshot: { path: string; startLine: number; endLine: number; text: string }): void {
		this.setPanelVisible(true);
		this.view = 'session';
		const token = formatAttachmentToken(snapshot.path, snapshot.startLine, snapshot.endLine);
		const dup = this.attachments.find(
			(a) =>
				a.kind === 'selection' &&
				a.path === snapshot.path &&
				a.startLine === snapshot.startLine &&
				a.endLine === snapshot.endLine,
		);
		if (!dup) {
			this.attachments = [
				...this.attachments,
				{
					kind: 'selection',
					id: `att-${Date.now()}-${Math.random().toString(36).slice(2, 8)}`,
					token,
					path: snapshot.path,
					startLine: snapshot.startLine,
					endLine: snapshot.endLine,
					text: snapshot.text,
				},
			];
		}
		this.#insertTokenAtCaret(token);
		this.composerFocusTick = this.composerFocusTick + 1;
	}

	/** Open the panel + attach a terminal scrollback selection to
	 *  the composer. Bound to Ctrl+L when a terminal pane has the
	 *  active text selection. Dedupes on identical (text, label)
	 *  pairs so a stray double-tap doesn't pile two chips for the
	 *  exact same blob, and splices an `@terminal:<label>` token at
	 *  the caret so the model can refer back to the corresponding
	 *  `<terminal_output>` element in `<context>` from inside the
	 *  user's prose (mirrors the inline-token behaviour code
	 *  selections get). When several captures share the same label
	 *  we suffix `#2`, `#3`, … so the tokens stay distinct;
	 *  reattaching the *exact* same scrollback reuses the original
	 *  token so the draft already has the right pointer.
	 *
	 *  `streamId` rides along so the `<terminal_output>` block can
	 *  name the terminal it came from: a pasted slice is a snapshot,
	 *  and the follow-up question ("did it recover?", "show me more
	 *  of that") is answered by `read_terminal` on the same
	 *  terminal rather than by guessing between same-named tabs. */
	addAttachmentFromTerminal(snapshot: { text: string; label: string; streamId: string | null }): void {
		const text = snapshot.text;
		if (text.length === 0) {
			return;
		}
		this.setPanelVisible(true);
		this.view = 'session';
		const dup = this.attachments.find(
			(a): a is TerminalAttachment =>
				a.kind === 'terminal' && a.text === text && a.label === snapshot.label && a.terminalId === snapshot.streamId,
		);
		const token = dup ? dup.token : this.#nextTerminalToken(snapshot.label);
		if (!dup) {
			const lineCount = countLines(text);
			this.attachments = [
				...this.attachments,
				{
					kind: 'terminal',
					id: `att-${Date.now()}-${Math.random().toString(36).slice(2, 8)}`,
					token,
					text,
					label: snapshot.label,
					lineCount,
					terminalId: snapshot.streamId,
				},
			];
		}
		this.#insertTokenAtCaret(token);
		this.composerFocusTick = this.composerFocusTick + 1;
	}

	/** Mint the next `@terminal:<label>` token that doesn't collide
	 *  with an existing terminal chip. `label` gets the same
	 *  whitespace-collapse + non-word-strip the chip already does,
	 *  so the token stays single-word (a stray space in the prose
	 *  would break the token-as-word convention shared with
	 *  selection tokens). */
	#nextTerminalToken(label: string): string {
		const base = `@terminal:${sanitiseTokenLabel(label)}`;
		const existing = new Set(
			this.attachments.filter((a): a is TerminalAttachment => a.kind === 'terminal').map((a) => a.token),
		);
		if (!existing.has(base)) {
			return base;
		}
		for (let n = 2; n < 1000; n++) {
			const candidate = `${base}#${n}`;
			if (!existing.has(candidate)) {
				return candidate;
			}
		}
		// 1000 simultaneous terminal chips means the user is doing
		// something very different from "drop a few logs in the
		// prompt", and any token we pick will work — pick a random
		// one and move on.
		return `${base}#${Date.now().toString(36)}`;
	}

	/** "Fix in coder" entry-point from the editor's lint tooltip.
	 *  Opens the panel, attaches a snapshot of the diagnostic's
	 *  range (so the model sees the same code the squiggle covers),
	 *  and seeds the composer draft with a one-line ask that
	 *  mentions the rule + first line of the linter's message.
	 *
	 *  The prompt is intentionally short — long pre-canned text
	 *  trains the user to delete it before sending, which is worse
	 *  than a tight starter line they can edit. The diagnostic's
	 *  full message and surrounding source are already attached as
	 *  the selection snippet, so the model isn't reading the
	 *  squiggle blind. */
	fixDiagnosticInCoder(args: {
		path: string;
		startLine: number;
		endLine: number;
		text: string;
		code: string | null;
		source: string | null;
		message: string;
	}): void {
		this.setPanelVisible(true);
		this.view = 'session';
		const token = formatAttachmentToken(args.path, args.startLine, args.endLine);
		const dup = this.attachments.find(
			(a) =>
				a.kind === 'selection' && a.path === args.path && a.startLine === args.startLine && a.endLine === args.endLine,
		);
		if (!dup) {
			this.attachments = [
				...this.attachments,
				{
					kind: 'selection',
					id: `att-${Date.now()}-${Math.random().toString(36).slice(2, 8)}`,
					token,
					path: args.path,
					startLine: args.startLine,
					endLine: args.endLine,
					text: args.text,
				},
			];
		}
		// Tag is whichever of source / code we know — `oxlint`
		// emits both (`source: "oxc"`, `code: "no-base-to-string"`),
		// `tsgo` emits just `code` (the TS error number). The
		// space between them is conditional so we never show a
		// stray leading separator when only one is set.
		const tagParts = [args.source, args.code].filter((s): s is string => typeof s === 'string' && s.length > 0);
		const tag = tagParts.length > 0 ? ` [${tagParts.join(' ')}]` : '';
		const firstLine = args.message.split('\n')[0]?.trim() ?? '';
		const ask = firstLine.length > 0 ? `Fix${tag}: ${firstLine}` : `Fix this${tag}`;
		const newDraft = `${ask} ${token}`;
		this.draft = this.draft.length === 0 ? newDraft : `${newDraft}\n\n${this.draft}`;
		this.composerFocusTick = this.composerFocusTick + 1;
	}

	/** Resolve an `@`-mention pick into a textarea splice. Pointer-
	 *  only by design: we don't read the file or build a chip, we
	 *  just splice an `@path` token at the spot the user was
	 *  typing. The model sees the pointer and calls `read_file` if
	 *  it actually needs the contents — that keeps the prompt
	 *  bounded on big picks and avoids the surprise of "I typed
	 *  `@huge.json` and the next turn went over context".
	 *
	 *  The token has no `:start-end` suffix, so chip-removal
	 *  regexes (which only touch `@path:N[-M]` shapes) leave it
	 *  alone and the user can edit / delete it as plain text. */
	addAttachmentFromMention(args: { path: string; rangeStart: number; rangeEnd: number }): void {
		this.#replaceRangeWithToken(args.rangeStart, args.rangeEnd, `@${args.path}`);
		this.composerFocusTick = this.composerFocusTick + 1;
	}

	/** Replace `[start, end)` in the textarea with `token` plus a
	 *  trailing space (so the user can keep typing). Uses
	 *  `execCommand('insertText')` so the textarea's native undo
	 *  stack records the substitution as one step. Falls back to a
	 *  direct draft write if the command is unavailable. */
	#replaceRangeWithToken(start: number, end: number, token: string): void {
		const ta = this.composerEl;
		if (!ta) {
			const before = this.draft.slice(0, start);
			const after = this.draft.slice(end);
			const trailing = after.length === 0 || !/^\s/.test(after) ? ' ' : '';
			this.draft = `${before}${token}${trailing}${after}`;
			return;
		}
		const after = this.draft.slice(end);
		const trailing = after.length === 0 || !/^\s/.test(after) ? ' ' : '';
		ta.focus();
		ta.selectionStart = start;
		ta.selectionEnd = end;
		const ok = document.execCommand('insertText', false, `${token}${trailing}`);
		if (!ok) {
			const before = this.draft.slice(0, start);
			this.draft = `${before}${token}${trailing}${after}`;
			const caret = start + token.length + trailing.length;
			queueMicrotask(() => {
				ta.selectionStart = caret;
				ta.selectionEnd = caret;
			});
		}
	}

	/** Cap on a single pasted image. 4 MB is conservative across
	 *  providers — OpenAI tolerates 20 MB base64, Anthropic 5 MB,
	 *  HF Inference is squishier. We measure the decoded blob size
	 *  (not the base64 string), so the on-wire payload after
	 *  encoding lands a bit higher (~5.3 MB max) but still inside
	 *  every host's hard limit. Bigger images get a friendly
	 *  refusal instead of a silent provider 4xx. */
	static readonly IMAGE_MAX_BYTES = 4 * 1000 * 1000;
	/** Cap on simultaneous image attachments per send. Plenty for
	 *  any realistic "look at these screenshots" turn while still
	 *  bounding context-window blowups from accidental ten-paste
	 *  flurries. */
	static readonly MAX_IMAGE_ATTACHMENTS = 10;

	/** Add an image (typically from a clipboard paste) to the
	 *  composer's chip strip. Rejects oversized blobs and silently
	 *  ignores additions past [`MAX_IMAGE_ATTACHMENTS`] so the
	 *  user gets a stable cap rather than an unbounded queue. The
	 *  caller already has the bytes (paste handlers, drop
	 *  handlers); this method does the data-URL conversion in
	 *  one place. */
	async addImageAttachment(blob: Blob, name?: string): Promise<{ ok: true } | { ok: false; reason: string }> {
		if (blob.size === 0) {
			return { ok: false, reason: 'empty image' };
		}
		// Only refuse on a *known* non-vision model; unknown (catalog
		// not primed) stays permissive — the runner strips at the
		// wire as the real guard.
		if (this.modelSettings?.resolved_standard_supports_images === false) {
			const model = this.currentModelName || 'the active model';
			return { ok: false, reason: `${model} does not accept image input` };
		}
		if (blob.size > CoderPanelState.IMAGE_MAX_BYTES) {
			const limitMb = Math.round(CoderPanelState.IMAGE_MAX_BYTES / 1_000_000);
			return { ok: false, reason: `image is ${formatBytes(blob.size)}; cap is ${limitMb} MB` };
		}
		const imageCount = this.attachments.filter((a) => a.kind === 'image').length;
		if (imageCount >= CoderPanelState.MAX_IMAGE_ATTACHMENTS) {
			return { ok: false, reason: `at most ${CoderPanelState.MAX_IMAGE_ATTACHMENTS} images per message` };
		}
		const mime = blob.type !== '' ? blob.type : 'image/png';
		const dataUrl = await blobToDataUrl(blob);
		this.setPanelVisible(true);
		this.view = 'session';
		this.attachments = [
			...this.attachments,
			{
				kind: 'image',
				id: `img-${Date.now()}-${Math.random().toString(36).slice(2, 8)}`,
				dataUrl,
				mime,
				name: name ?? `Image ${imageCount + 1}`,
				sizeBytes: blob.size,
			},
		];
		this.composerFocusTick = this.composerFocusTick + 1;
		return { ok: true };
	}

	removeAttachment(id: string): void {
		const att = this.attachments.find((a) => a.id === id);
		if (!att) {
			return;
		}
		this.attachments = this.attachments.filter((a) => a.id !== id);
		if (att.kind === 'image') {
			return;
		}
		// Strip every occurrence of the inline token (with at most
		// one trailing whitespace char) out of the draft. The user's
		// own typing might have nudged spacing around the token —
		// matching the token plus an optional `\s` keeps the most
		// common case clean without trying to be clever about
		// arbitrary punctuation. Applies equally to selection and
		// terminal attachments — both now carry an inline token, so
		// removing the chip removes its in-prose pointer.
		const pattern = new RegExp(`${escapeRegExp(att.token)}\\s?`, 'g');
		this.draft = this.draft.replace(pattern, '');
	}

	clearAttachments(): void {
		this.attachments = [];
	}

	/** Drop any token-bearing chip whose inline `@`-token is no
	 *  longer present *intact* in the draft. Called from the
	 *  composer's `input` handler so editing the prose mirrors
	 *  back onto the chip strip: a selection / terminal chip
	 *  behaves like a chip — break the token by even one
	 *  character (delete part of `@foo.ts:1-5`, or wipe it
	 *  outright) and the matching chip vanishes. Image chips have
	 *  no token, so plain typing never touches them; they're only
	 *  removed via their own `×`. No-op when nothing changed so we
	 *  don't churn `attachments` (and re-run dependent effects) on
	 *  every keystroke. */
	syncAttachmentsToDraft(draft: string): void {
		const surviving = this.attachments.filter((a) => a.kind === 'image' || draft.includes(a.token));
		if (surviving.length !== this.attachments.length) {
			this.attachments = surviving;
		}
	}

	/** Insert `token` at the textarea's caret position, with a
	 *  trailing space so the user can keep typing, and a leading
	 *  space when the previous character isn't already
	 *  whitespace. No-op when the textarea isn't mounted yet
	 *  (calling Ctrl+L before the panel ever rendered). */
	#insertTokenAtCaret(token: string): void {
		const ta = this.composerEl;
		if (!ta) {
			// Fallback: append at end of draft — better than dropping
			// the token on the floor. This only fires before the
			// panel mounts; in practice the focus tick mounts the
			// composer before we reach here anyway. No DOM means no
			// undo to participate in either, so the direct draft
			// write is fine.
			const sep = this.draft.length > 0 && !/\s$/.test(this.draft) ? ' ' : '';
			this.draft = `${this.draft}${sep}${token} `;
			return;
		}
		const start = ta.selectionStart;
		const end = ta.selectionEnd;
		const before = this.draft.slice(0, start);
		const after = this.draft.slice(end);
		const needsLeading = before.length > 0 && !/\s$/.test(before);
		const needsTrailing = after.length === 0 || !/^\s/.test(after);
		const insertion = `${needsLeading ? ' ' : ''}${token}${needsTrailing ? ' ' : ''}`;
		// `execCommand('insertText')` is technically deprecated
		// but every webview we ship into (Chromium, WebKitGTK
		// via Tauri, WebView2) still implements it for textarea
		// inserts, and unlike a direct `value =` write it
		// *participates in the textarea's native undo stack* —
		// Ctrl+Z then pulls the token back out the same way it
		// reverses regular typing. The fallback below covers the
		// theoretical "execCommand returned false" path with a
		// direct draft write; native undo is lost there but the
		// token still lands.
		ta.focus();
		const ok = document.execCommand('insertText', false, insertion);
		if (!ok) {
			this.draft = `${before}${insertion}${after}`;
			const caret = before.length + insertion.length;
			queueMicrotask(() => {
				ta.selectionStart = caret;
				ta.selectionEnd = caret;
			});
		}
	}

	/** Issue-order stamp for [`refreshSessions`]. Several refreshes
	 *  can be in flight at once — the backend emits one
	 *  `session_list_changed` per worker a coordinator spawns, and
	 *  each triggers a fetch — and their IPC responses can land out
	 *  of order. Without the stamp a stale response overwrites a
	 *  newer list, and freshly-spawned workers silently vanish from
	 *  the sessions list until something else refreshes it. */
	#refreshSessionsSeq = 0;

	/** Refresh the persisted sessions list. Best-effort: a
	 *  failure leaves the previous snapshot visible.
	 *
	 *  The backend lists for *its* active folder, so both the
	 *  target bucket and the folder key are captured before the
	 *  await: if the user switches folders while the IPC is in
	 *  flight, the (old folder's) response is dropped instead of
	 *  landing in whichever bucket happens to be current by then —
	 *  a stale list in the new bucket makes the folder-switch
	 *  auto-select open the *old* folder's session. */
	async refreshSessions(): Promise<void> {
		const path = this.activeFolderPath;
		const folder = this.current;
		const seq = ++this.#refreshSessionsSeq;
		try {
			const list = await ipc.coder.listSessions();
			if (this.activeFolderPath !== path) {
				// The response belongs to the previous folder. Mark
				// that bucket stale rather than leaving its
				// pre-refresh cache in place: the change that
				// triggered this refresh is already consumed, so a
				// kept cache would render an outdated list on the
				// next visit (`#selectSessionForActiveFolder` only
				// refetches when `sessions === null`).
				folder.sessions = null;
				return;
			}
			if (seq !== this.#refreshSessionsSeq) {
				// A newer refresh owns this bucket — its response
				// includes at least everything this one saw.
				return;
			}
			folder.sessions = list;
		} catch (err) {
			// eslint-disable-next-line no-console
			console.warn('coder: failed to list sessions', err);
		}
		// Reconcile the per-session "running" pips with the backend's
		// authoritative set. The pips are otherwise purely
		// event-driven (`user_message` lights them, `turn_complete`
		// clears them), which misses turns already in flight before
		// this webview started listening — a coordinator's workers
		// spawned while the user was in another folder, an HMR
		// reload, a lagged event pump. Positive-only: clearing is
		// left to the live terminal events so a stale fetch racing
		// an optimistic `send` can't blank a genuinely running pip.
		try {
			const running = await ipc.coder.runningSessions();
			if (this.activeFolderPath !== path) {
				return;
			}
			for (const id of running) {
				this.sessionStateFor(path ?? NO_FOLDER_KEY, id).busy = true;
			}
		} catch {
			// Best-effort seed; the event stream still drives the pips.
		}
	}

	#background = new Set<string>();

	/** Session `id` is driven from elsewhere (a pull request tab):
	 *  its first events must not make it the panel's session. Opening
	 *  it from the sessions list still does. */
	keepInBackground(id: string): void {
		this.#background.add(id);
	}

	/** Open a persisted session by id. The backend emits
	 *  `session_loaded` + per-record replay events on the
	 *  `coder:event` channel; we just rebind the visible-session
	 *  pointer here and let the dispatcher repopulate the bucket
	 *  as those events land. Reopening a background session
	 *  preserves any rows / token-usage / todos already
	 *  accumulated under its id — `session_loaded` will clear
	 *  them right before replay, which is fine. */
	async openSession(id: string): Promise<void> {
		// Capture the folder key alongside the bucket: the awaits
		// below can straddle a folder switch, and the post-await
		// writes must land in the bucket that initiated the open,
		// not whichever folder is current by then.
		const folderKey = this.activeFolderPath ?? NO_FOLDER_KEY;
		const folder = this.current;
		folder.visibleSessionId = id;
		folder.view = 'session';
		// The user is now following this session — clear the
		// per-row `finished` marker if a background turn lit it.
		const opened = folder.sessionsById.get(id);
		if (opened !== undefined) {
			opened.attentionPending = false;
		}
		try {
			// Profiling: time the IPC round-trip so the open cost
			// (backend load + rebuild + channel-push + IPC framing)
			// is reported in the in-app Logs tab. Stash it on the
			// session bucket; the terminating replay `turn_complete`
			// reads it back. Set before the await so a reopen of a
			// session whose bucket doesn't exist yet still records.
			const ipcStart = performance.now();
			const summary = await ipc.coder.openSession(id);
			this.sessionStateFor(folderKey, id).openIpcMs = performance.now() - ipcStart;
			// The bash-target pip reflects the *visible* session's
			// force-host override; re-probe now that the backend's
			// visible-session pointer moved, or the header keeps the
			// previous session's target.
			void this.refreshStatus();
			// If the opened session runs in a worktree, switch the
			// folder bar to that worktree so the file tree / SCM
			// view matches what the agent is working on. Guarded
			// against the recursive loop: the resulting folder
			// switch calls `setActiveFolder` →
			// `#selectSessionForActiveFolder`, which sees the
			// visible session already matches and is a no-op.
			// Also skipped when the worktree folder is already
			// active (`#activeFolderActual` matches), which covers
			// the folder-bar-click → session-open path.
			const wt = summary.worktree_root;
			if (wt && !this.#suppressWorktreeSwitch && this.#onWorktreeSessionOpen && this.#activeFolderActual !== wt) {
				this.#suppressWorktreeSwitch = true;
				try {
					await this.#onWorktreeSessionOpen(wt);
				} finally {
					this.#suppressWorktreeSwitch = false;
				}
			}
		} catch (err) {
			// Surface the error in the (now-visible) session
			// bucket. Pre-populating it before the IPC call
			// would race the dispatcher's `session_loaded` clear
			// of the same bucket, so we only write on failure.
			this.sessionStateFor(folderKey, id).rows = [
				{
					kind: 'error',
					id: `local-${Date.now()}`,
					text: formatError(err),
				},
			];
		}
	}

	/** Start a fresh runtime session in the active folder and
	 *  make it visible. Per ADR 0016 this does **not** disturb
	 *  any other in-flight session — those keep streaming
	 *  events into their own buckets. */
	async newSession(): Promise<void> {
		try {
			const summary = await ipc.coder.newSession();
			this.installCreatedSession(summary);
		} catch (err) {
			this.rows = [{ kind: 'error', id: `local-${Date.now()}`, text: formatError(err) }];
		}
	}

	/** Install a session that was just minted backend-side into the
	 *  active folder's panel state: make it visible, flip to the
	 *  transcript view, and zero its bucket. Shared by [`newSession`]
	 *  and the worktree-session flow ([`adoptCreatedSession`]). */
	private installCreatedSession(summary: CoderSessionSummary): void {
		const folder = this.current;
		folder.visibleSessionId = summary.id;
		folder.view = 'session';
		const session = this.sessionStateFor(this.activeFolderPath ?? NO_FOLDER_KEY, summary.id);
		// Zero out the fresh bucket. (`sessionStateFor` just
		// created it blank, but a previously-deleted-and-
		// reissued id is conceivable — be explicit.)
		session.rows = [];
		session.subagentSummaries = new Map();
		session.subagentTranscripts = new Map();
		session.viewSubagentId = null;
		session.subagentViewStack = [];
		session.busy = false;
		session.awaitingInput = false;
		session.tokenUsage = null;
		session.compaction = null;
		session.todos = [];
		// Keep the created summary as the bucket's active summary. The
		// on-disk session list won't include this session until its
		// first turn persists it (ADR 0028), so this is the only
		// source for the empty-state hint and the worktree chip
		// until the user sends a prompt.
		session.activeSession = summary;
		// Fresh sessions always start in Auto bash-target mode
		// (ADR 0022) — re-probe so the header pip drops a stale
		// force-host reading from the previously visible session.
		void this.refreshStatus();
	}

	/** Adopt an isolated worktree session created by the backend
	 *  (ADR 0028). The caller adopts the updated workspace snapshot
	 *  first (so the nested worktree folder is bound); this surfaces
	 *  the session — filed under the still-active parent folder — in
	 *  the panel and refreshes the sessions list so its row appears.
	 */
	/** Reflect a session that was moved into a worktree (ADR 0028).
	 *  Unlike `adoptCreatedSession`, the conversation is **not** reset
	 *  — the session keeps its rows/history; we only refresh its
	 *  summary so the worktree chip + header badge appear, and update
	 *  its list row. */
	adoptMovedSession(summary: CoderSessionSummary): void {
		if (this.current.visibleSessionId === summary.id) {
			this.activeSession = summary;
		}
		const list = this.sessions;
		if (list) {
			this.sessions = list.map((s) => (s.id === summary.id ? summary : s));
		}
		void this.refreshSessions();
	}

	adoptCreatedSession(summary: CoderSessionSummary): void {
		this.installCreatedSession(summary);
		void this.refreshSessions();
	}

	/** Unhook a coordinator-spawned worker from its orchestrator
	 *  (ADR 0052). The session keeps transcript / branch / worktree;
	 *  the coordinator gets one final notice and its control tools
	 *  start refusing the worker. A second click on an already-
	 *  disconnected worker cancels its in-flight turn ("stop it
	 *  now"). Returns a user-facing line for the caller to flash,
	 *  or `null` when the session wasn't a worker at all. */
	async disconnectWorker(sessionId: string): Promise<string | null> {
		const outcome = await ipc.coder.disconnectWorker(sessionId);
		if (outcome === 'disconnected') {
			return 'Worker disconnected from its coordinator.';
		}
		if (outcome === 'aborted') {
			return 'Worker turn stopped.';
		}
		if (outcome === 'already_disconnected') {
			return 'Worker is already disconnected.';
		}
		return null;
	}

	/** Attach an existing session to another as its worker (the
	 *  `/attach` composer command, ADR 0084). Returns a user-facing
	 *  line for the caller to flash. */
	async attachWorker(coordinatorId: string, sessionId: string): Promise<string> {
		const result = await ipc.coder.attachWorker(coordinatorId, sessionId);
		switch (result.outcome) {
			case 'attached':
				return 'Session attached as a worker.';
			case 'already_attached':
				return 'Session is already a worker of this one.';
			case 'attached_elsewhere':
				return `Session is still a worker of ${result.coordinator} — disconnect it there first.`;
			case 'would_nest':
				return "Workers can't have workers: one of the two sessions is already in a fleet.";
		}
		// The switch is exhaustive over today's wire union; a newer IDE
		// core could still send an outcome this build doesn't know.
		return 'Unexpected attach outcome.';
	}

	/** Render an error inline in the active session's transcript —
	 *  used by flows orchestrated outside this store (e.g. the
	 *  worktree-session creation in `WorkspaceState`). */
	surfaceError(err: unknown): void {
		this.rows = [{ kind: 'error', id: `local-${Date.now()}`, text: formatError(err) }];
	}

	/** Tie the active folder's visible session to the branch its work
	 *  was just committed onto (ADR 0028) and reflect the resulting
	 *  branch on the open session + its list row so the "switch back
	 *  to this branch" chip appears without a reload. Best-effort:
	 *  called from `WorkspaceState` after a commit; a no-op when no
	 *  persisted session is open. */
	async associateActiveSessionBranch(): Promise<void> {
		try {
			const updated = await ipc.coder.associateBranch();
			if (!updated) {
				return;
			}
			if (this.activeSession?.id === updated.id) {
				this.activeSession = updated;
			}
			const list = this.sessions;
			if (list) {
				this.sessions = list.map((s) => (s.id === updated.id ? updated : s));
			}
		} catch (err) {
			// eslint-disable-next-line no-console
			console.warn('coder: failed to associate session branch', err);
		}
	}

	/** Delete a persisted session (with no extra UI confirmation
	 *  here — callers wrap in a `confirm()` dialog). Idempotent
	 *  on the backend, so a double-click is safe. */
	async deleteSession(id: string): Promise<void> {
		try {
			await ipc.coder.deleteSession(id);
			await this.refreshSessions();
			const folder = this.current;
			// Drop the local bucket too — its in-flight subscription
			// (if any) was cancelled backend-side, and leaving the
			// stale rows around would be confusing if the same id
			// gets reissued later.
			folder.sessionsById.delete(id);
			if (folder.visibleSessionId === id) {
				// With nothing left to pick, land on a blank
				// session so the composer is immediately usable.
				folder.visibleSessionId = null;
				folder.view = (folder.sessions?.length ?? 0) > 0 ? 'empty' : 'session';
			}
		} catch (err) {
			// eslint-disable-next-line no-console
			console.warn('coder: failed to delete session', err);
		}
	}

	/** Rename a session. The list and header pick the new title up
	 *  from the backend's `session_title_updated` broadcast. */
	async renameSession(id: string, title: string): Promise<void> {
		await ipc.coder.renameSession(id, title);
	}

	/** Archive or unarchive a session without deleting it. The backend
	 *  persists the flag and emits `session_list_changed`, refreshing
	 *  every attached desktop and companion view. */
	async setSessionArchived(id: string, archived: boolean): Promise<void> {
		const row = this.current.sessions?.find((s) => s.id === id);
		if (row !== undefined) {
			row.archived = archived;
		}
		try {
			await ipc.coder.setSessionArchived(id, archived);
		} catch (err) {
			// eslint-disable-next-line no-console
			console.warn('coder: failed to update archived state', err);
			await this.refreshSessions();
		}
	}

	/** Switch to the transcript view of the current session. If
	 *  there's no in-memory session at all, this still flips the
	 *  view (the panel renders the "send your first message"
	 *  state). */
	showSessionView(): void {
		this.view = 'session';
	}

	closeModal(): void {
		this.deviceCode = null;
		this.awaitingApproval = false;
		this.startingFlow = false;
	}

	async refreshStatus(): Promise<void> {
		try {
			const next = await ipc.coder.status();
			this.status = next;
			// `next.busy` reflects the **active folder's** turn — the
			// backend filters by active folder so other folders'
			// background turns don't leak into this pip. The bucket
			// keeps a per-folder `busy` that flips on the live
			// event stream; this status probe just reconciles the
			// active bucket on mount / container-state transitions.
			this.busy = next.busy;
		} catch {
			// Status probe failures are silent: the panel still
			// renders the empty state and the next user action
			// (sign-in attempt, send) will surface the real error.
		}
	}

	/** Update the cached active-folder pointer. Called from
	 *  `state.svelte.ts` whenever the workspace's active folder
	 *  changes (initial bind, switch, removal). All per-folder
	 *  field accessors (`coder.rows`, `coder.busy`, …) re-resolve
	 *  through `current` after this update, so swapping projects
	 *  is "render the new bucket's `$state` against the panel" —
	 *  the previous folder's running turn keeps streaming events
	 *  into its own bucket in the background.
	 *
	 *  `activeFolderActual` is the real workspace path the user
	 *  selected — which may be a git worktree that resolves to
	 *  `path` (the parent / coder root) for bucket purposes. When
	 *  it differs from `path`, the panel auto-switches the visible
	 *  session to the latest one whose `worktree_root` matches;
	 *  when it equals `path`, non-worktree sessions are preferred
	 *  instead. See ADR 0028 for the per-project scoping rationale. */
	setActiveFolder(path: string | null, activeFolderActual?: string | null): void {
		const actual = activeFolderActual ?? path;
		// No-op when neither pointer moved. `adoptWorkspaceSnapshot`
		// funnels every snapshot through here — including adopts that
		// only changed the folder *list* (binding a worktree folder for
		// a fresh isolated session, removing an inactive folder). Those
		// must not re-run the select pass below: a just-minted session
		// isn't on disk until its first turn persists it (ADR 0028), so
		// re-selecting would evict it back to the empty view.
		if (path === this.activeFolderPath && actual === this.#activeFolderActual) {
			return;
		}
		this.activeFolderPath = path;
		this.#activeFolderActual = actual;
		if (path !== null) {
			const bucket = this.byFolder.get(path);
			// If the session we're switching back into view is the
			// one that finished while we were away, the user is now
			// looking at it — drop its per-row `finished` marker too.
			// (Other rows' markers stay intact; only the visible
			// session counts as "seen".)
			// A worktree shares its parent's bucket (ADR 0028), so the
			// pointer may still name a session from another worktree
			// context — the select pass below swaps it out without the
			// user ever seeing it, so it must keep its marker.
			if (bucket !== undefined && bucket.view === 'session' && bucket.visibleSessionId !== null) {
				const visible = bucket.sessionsById.get(bucket.visibleSessionId);
				const target = actual !== path ? actual : null;
				if (visible !== undefined && this.#sessionWorktreeRoot(bucket, bucket.visibleSessionId) === target) {
					visible.attentionPending = false;
				}
			}
			// Kick off first-time hydration for this folder. Gated
			// on `#workspaceReady` so the cold-start call from
			// `adoptWorkspaceSnapshot` doesn't race the folder-
			// restore loop (which is mid-flight at that point);
			// `markWorkspaceReady` flushes the active folder once
			// the loop is done.
			//
			// Once hydration settles (an immediate no-op for an
			// already-hydrated folder), switch the visible session
			// to match the selected folder. Sequenced behind the
			// hydrate — not fired concurrently — so a first visit
			// doesn't race two session-open paths against each
			// other; `#selectSessionForActiveFolder` is a no-op
			// when `#hydrateSession` already picked the right one.
			void this.#hydrateFolder(path).then(async () => {
				if (this.#workspaceReady && this.activeFolderPath === path) {
					await this.#selectSessionForActiveFolder();
					// Status (bash-target pip, busy) is scoped to the
					// active folder's visible session, but `#hydrateFolder`
					// only probes on first hydration — switching back to a
					// known folder would keep the previous folder's
					// reading. Refresh after the session pointer settled.
					void this.refreshStatus();
				}
			});
		}
	}

	/** Bind the Tauri push-event listeners that drive the panel.
	 *  Idempotent — runs once per process; subsequent calls
	 *  early-return so HMR-driven re-mounts don't double-bind.
	 *
	 *  Deliberately separate from per-folder hydration
	 *  ([`hydrateActiveFolder`]). Listeners need to be live before
	 *  the first `coder:event` arrives (otherwise an in-flight turn
	 *  resumed across an HMR reload silently drops events) so this
	 *  fires early in `restoreAppState`. Hydration, in contrast,
	 *  reads through the backend's active-folder pointer and must
	 *  wait until the workspace folder-restore loop has stopped
	 *  mutating that pointer. */
	async wireRuntime(): Promise<void> {
		if (this.#listenersWired) {
			return;
		}
		this.#listenersWired = true;
		try {
			const unlisten = await subscribe(CODER_EVENT_CHANNEL, (payload: CoderEventEnvelope) => {
				this.#dispatchEnvelope(payload);
			});
			this.#unlisten.push(unlisten);
		} catch {
			// Tauri event-bus bind failed. The panel is still
			// usable for sign-in; turns will appear stuck because
			// no events arrive. There's no actionable surface to
			// show the user, so we log to console only.
			// eslint-disable-next-line no-console
			console.warn('coder: failed to bind event channel');
		}
		// Re-probe status whenever the workspace shell container
		// changes state — the bash-target pip needs to flip the
		// moment the user clicks "Set up" / "Pause" / "Resume" or
		// the daemon transitions on its own. Same `container:state`
		// channel `container.svelte.ts` listens to.
		try {
			const unlisten = await subscribe('container:state', () => {
				void this.refreshStatus();
			});
			this.#unlisten.push(unlisten);
		} catch {
			// Same swallow as above — container events failing means
			// the pip just won't auto-update; the next status probe
			// (folder switch, manual reload) reconciles.
		}
	}

	/** Tell the panel that the backend's active folder is now
	 *  stable and per-folder hydration is safe to fire. Called by
	 *  `state.svelte.ts` after the `restoreAppState` folder-restore
	 *  loop has finished switching the backend's active-folder
	 *  pointer through every persisted folder. Idempotent.
	 *
	 *  Triggers an immediate hydrate for whichever folder is
	 *  currently active, and flushes any folder-switch hydrations
	 *  the user kicked off before the workspace was ready (those
	 *  are no-ops in `setActiveFolder` until the flag flips). */
	markWorkspaceReady(): void {
		if (this.#workspaceReady) {
			return;
		}
		this.#workspaceReady = true;
		// Hydrate the active folder — or the no-folder bucket (keyed
		// `''`): the backend anchors an empty workspace's sessions
		// under the home-rooted scratch slug, so the panel lists and
		// restores them exactly like a bound folder's.
		void this.#hydrateFolder(this.activeFolderPath ?? NO_FOLDER_KEY);
	}

	/** Register a callback the panel fires when the user opens a
	 *  session whose `worktree_root` is set, so `state.svelte.ts`
	 *  can switch the folder bar to that worktree. Called once
	 *  during startup; the callback is stored, not invoked here. */
	registerWorktreeSessionCallback(cb: (worktreeRoot: string) => Promise<void>): void {
		this.#onWorktreeSessionOpen = cb;
	}

	/** Register the callback fired on `workspace_folders_changed`
	 *  (ADR 0044) so `state.svelte.ts` can re-adopt the workspace
	 *  snapshot after a coordinator bound or unbound a folder. */
	registerWorkspaceFoldersChangedCallback(cb: () => Promise<void>): void {
		this.#onWorkspaceFoldersChanged = cb;
	}

	/** Pick the session to show for the active folder's worktree
	 *  context and switch the visible session to it.
	 *
	 *  Selection order: **last opened** (the id the user last had
	 *  visible in this worktree context, from
	 *  `AppState.coder.last_session_by_folder` keyed by the actual
	 *  folder path) when it still exists on disk, otherwise the
	 *  **most recently active** matching session. This restores
	 *  the pre-worktree-commit semantics the commit deleted: "last
	 *  opened, else most recent" rather than purely mtime, which
	 *  picked a just-finished background turn or a recently-errored
	 *  session over the one the user actually had open.
	 *
	 *  "Matching" means the session's `worktree_root` lines up with
	 *  the actual active folder — the latest session in a worktree
	 *  the user switched away from never wins on the parent, and
	 *  vice versa.
	 *
	 *  Fetches the sessions list first when it's missing — the list
	 *  is legitimately `null` for an already-hydrated folder (a
	 *  `session_list_changed` for a non-active folder stale-marks
	 *  it), and bailing here used to leave the panel stuck on
	 *  whatever the bucket last showed. No-op when the current
	 *  visible session already matches. When no matching session
	 *  exists, the panel falls back to its empty view so the user
	 *  can pick one from the sidebar or start a new one. */
	async #selectSessionForActiveFolder(): Promise<void> {
		const folder = this.current;
		// Snapshot the visible pointer: this pass runs detached from
		// the folder switch, racing any *explicit* open issued right
		// after it (`openSessionInFolder` — the coordinator's worker
		// card switches folder, then opens the worker by id). If the
		// pointer moves while we're awaiting below, the explicit open
		// won; clobbering it to the empty view was the "worker session
		// flashes then bounces away" bug.
		const visibleAtStart = folder.visibleSessionId;
		const explicitOpenLanded = () => this.current !== folder || folder.visibleSessionId !== visibleAtStart;
		if (folder.sessions === null) {
			await this.refreshSessions();
			if (explicitOpenLanded()) {
				// Folder switched (the switch's own select pass owns
				// the new folder) or an explicit open landed.
				return;
			}
		}
		const sessions = folder.sessions;
		if (sessions === null || sessions.length === 0) {
			return;
		}
		// A freshly-minted session (blank "+" session, or one just
		// created/moved into a worktree) isn't in the on-disk list
		// until its first turn persists it (ADR 0028), so the list
		// can't vouch for it. If the visible session's own summary
		// already matches this worktree context, keep it.
		if (folder.view === 'session') {
			const visible = folder.visibleSession().activeSession;
			if (visible !== null && visible.id === folder.visibleSessionId && this.#sessionMatchesActiveFolder(visible)) {
				return;
			}
		}
		// Prefer the last-opened session id for this worktree
		// context when it's still on disk. Best-effort: a load
		// failure or a stale id falls through to the mtime pick
		// below — never an error row here.
		let lastOpenedId: string | null = null;
		try {
			lastOpenedId = await ipc.coder.lastOpenedSession();
		} catch {
			// AppState read failed — fall back to mtime ranking.
		}
		if (explicitOpenLanded()) {
			// Folder switched while the pointer was loading (the IPC
			// read the *new* folder's pointer — acting on it here
			// would open the wrong folder's session), or an explicit
			// open moved the visible pointer. Either way this pass
			// no longer owns the view.
			return;
		}
		let match: CoderSessionSummary | null = null;
		if (lastOpenedId !== null) {
			match = sessions.find((s) => s.id === lastOpenedId) ?? null;
			if (match !== null && !this.#sessionMatchesActiveFolder(match)) {
				// Pointer is for a different worktree context than
				// the one we're entering (shouldn't happen given the
				// key is the actual folder path, but defensive) —
				// don't trust it.
				match = null;
			}
		}
		if (match === null) {
			match = this.#latestSessionForActiveFolder(sessions);
		}
		if (match === null) {
			// The cached list can predate a just-created session (a
			// coordinator's cross-project worker spawned moments
			// ago). Never evict the view to the list off a stale
			// cache — refetch once and re-rank first.
			await this.refreshSessions();
			if (explicitOpenLanded()) {
				return;
			}
			if (folder.sessions !== null) {
				match = this.#latestSessionForActiveFolder(folder.sessions);
			}
		}
		if (match !== null) {
			// Already viewing the right session — nothing to do.
			if (folder.visibleSessionId === match.id) {
				return;
			}
			await this.openSession(match.id);
		} else {
			// No matching session for this worktree context — the
			// user picks one from the sidebar or starts one.
			folder.visibleSessionId = null;
			folder.view = 'empty';
		}
	}

	/** True when a session's `worktree_root` lines up with the
	 *  actual active folder — the worktree path when on a worktree,
	 *  `null` when on the parent. */
	#sessionMatchesActiveFolder(s: CoderSessionSummary): boolean {
		const isWorktree = this.#activeFolderActual !== null && this.#activeFolderActual !== this.activeFolderPath;
		const target = isWorktree ? this.#activeFolderActual : null;
		return (s.worktree_root ?? null) === target;
	}

	/** Find the most recently updated session whose `worktree_root`
	 *  matches the actual active folder. When the active folder is
	 *  the parent (not a worktree), matches sessions with no
	 *  `worktree_root` instead. Returns `null` when none match. */
	#latestSessionForActiveFolder(sessions: CoderSessionSummary[]): CoderSessionSummary | null {
		let best: CoderSessionSummary | null = null;
		for (const s of sessions) {
			if (this.#sessionMatchesActiveFolder(s)) {
				if (best === null || s.updated_at_ms > best.updated_at_ms) {
					best = s;
				}
			}
		}
		return best;
	}

	/** Idempotent per-folder hydration. Once the workspace folder
	 *  loop has settled, calling this for the active folder runs
	 *  the initial `refreshStatus` + `#hydrateSession` pair that
	 *  used to live at the tail of [`wireRuntime`]. Safe to invoke
	 *  from both startup and folder-switch paths — repeat calls
	 *  for an already-hydrated folder return immediately, so
	 *  switching back to a folder doesn't re-fetch its sessions
	 *  list (per the multi-session "switching folders doesn't
	 *  re-hydrate" contract). */
	async #hydrateFolder(path: string): Promise<void> {
		if (!this.#workspaceReady) {
			return;
		}
		if (this.#hydratedFolders.has(path)) {
			return;
		}
		this.#hydratedFolders.add(path);
		await this.refreshStatus();
		await this.#hydrateSession();
		// The sidebar lists the folder's sessions whichever way the
		// session was restored; adopting the backend's live one never
		// fetched the list.
		if ((this.activeFolderPath ?? NO_FOLDER_KEY) === path && this.current.sessions === null) {
			await this.refreshSessions();
		}
	}

	/** First-mount session hydration for the **active folder**.
	 *  Tries to restore the active folder's in-memory session
	 *  the backend already has (e.g. survived an HMR reload),
	 *  but only if it matches the worktree context — when the
	 *  active folder is a worktree, the session's
	 *  `worktree_root` must match that worktree's path, and
	 *  when it's the parent, the session must be a non-worktree
	 *  session. If the backend's session doesn't match (or
	 *  there's none), loads the sessions list and picks the
	 *  latest matching one. Falls back to the empty view when
	 *  no matching session exists. Best-effort throughout.
	 *
	 *  Per-folder per the multi-session design: each folder
	 *  hydrates independently. Switching folders doesn't
	 *  re-hydrate; folders the user has already visited keep
	 *  their bucket as it stands. */
	async #hydrateSession(): Promise<void> {
		const folderKey = this.activeFolderPath ?? NO_FOLDER_KEY;
		const folder = this.current;
		// Same explicit-open race guard as
		// `#selectSessionForActiveFolder`: if an open lands while we
		// await (a worker card click racing first-visit hydration),
		// that open owns the view — never clobber it to the empty view.
		const visibleAtStart = folder.visibleSessionId;
		const explicitOpenLanded = () => this.current !== folder || folder.visibleSessionId !== visibleAtStart;
		// Determine the worktree context: when the actual active
		// folder is a worktree, only sessions whose
		// `worktree_root` matches are candidates; when it's the
		// parent, only non-worktree sessions are.
		const isWorktree = this.#activeFolderActual !== null && this.#activeFolderActual !== this.activeFolderPath;
		const targetRoot = isWorktree ? this.#activeFolderActual : null;
		try {
			const active = await ipc.coder.activeSession();
			if (active) {
				const activeRoot = active.worktree_root ?? null;
				if (activeRoot === targetRoot) {
					// Backend's visible session matches the
					// worktree context. If this webview already
					// holds its transcript (bucket has rows),
					// adopt it directly. Otherwise — fresh
					// webview / first visit — go through a real
					// `openSession` so the backend replays the
					// records; a bare adopt here left the panel
					// sitting on an *empty* session view with no
					// path that would ever populate it.
					const bucket = this.sessionStateFor(folderKey, active.id);
					if (bucket.rows.length === 0) {
						await this.openSession(active.id);
						return;
					}
					folder.visibleSessionId = active.id;
					folder.view = 'session';
					// Seed the bucket's `activeSession` metadata
					// so the header reads sensibly.
					bucket.activeSession = active;
					return;
				}
				// Backend's visible session is for a different
				// worktree context — fall through to the
				// sessions-list-based selection below rather
				// than showing the wrong session.
			}
		} catch {
			// fall through to sessions-list selection
		}
		// Load the sessions list so we can pick by worktree_root.
		await this.refreshSessions();
		if (explicitOpenLanded()) {
			return;
		}
		const sessions = folder.sessions;
		if (sessions !== null && sessions.length > 0) {
			// Same "last opened, else most recent" ranking the
			// folder-switch path uses — the `last_session_by_folder`
			// pointer (keyed by the actual folder path) first, then
			// mtime. Restores the pre-worktree-commit fallback the
			// commit deleted.
			let match: CoderSessionSummary | null = null;
			try {
				const lastOpenedId = await ipc.coder.lastOpenedSession();
				if (lastOpenedId !== null) {
					const found = sessions.find((s) => s.id === lastOpenedId) ?? null;
					if (found !== null && this.#sessionMatchesActiveFolder(found)) {
						match = found;
					}
				}
			} catch {
				// AppState read failed — fall back to mtime ranking.
			}
			if (match === null) {
				match = this.#latestSessionForActiveFolder(sessions);
			}
			if (match !== null) {
				try {
					const ipcStart = performance.now();
					const summary = await ipc.coder.openSession(match.id);
					folder.visibleSessionId = summary.id;
					folder.view = 'session';
					const bucket = this.sessionStateFor(folderKey, summary.id);
					bucket.activeSession = summary;
					bucket.openIpcMs = performance.now() - ipcStart;
					return;
				} catch {
					// Session vanished between list and open —
					// fall through to the empty view.
				}
			}
		}
		if (explicitOpenLanded()) {
			return;
		}
		// With no folder bound there is no sessions list to pick
		// from (the list IPC errors); land on a blank session view
		// so the composer is immediately usable.
		if (this.activeFolderPath === null) {
			folder.view = 'session';
			return;
		}
		folder.view = (sessions?.length ?? 0) > 0 ? 'empty' : 'session';
	}

	async startDeviceFlow(): Promise<void> {
		this.signInError = null;
		this.startingFlow = true;
		try {
			this.deviceCode = await ipc.coder.startDeviceFlow();
		} catch (err) {
			this.signInError = formatError(err);
			this.deviceCode = null;
			return;
		} finally {
			this.startingFlow = false;
		}
		const code = this.deviceCode;
		if (code === null) {
			return;
		}
		this.awaitingApproval = true;
		try {
			await ipc.coder.pollDeviceCode(code);
			await this.refreshStatus();
			this.deviceCode = null;
		} catch (err) {
			this.signInError = formatError(err);
		} finally {
			this.awaitingApproval = false;
		}
	}

	async signOut(): Promise<void> {
		try {
			await ipc.coder.signOut();
		} catch (err) {
			this.signInError = formatError(err);
			return;
		}
		// Backend cancelled every runtime in every folder.
		// Wipe every session bucket so the panel doesn't render
		// stale transcripts on a re-sign-in, and clear each
		// folder's visible-session pointer.
		for (const folder of this.byFolder.values()) {
			folder.sessionsById.clear();
			folder.visibleSessionId = null;
		}
		await this.refreshStatus();
	}

	/** Back out of a prepared edit-and-resend: the transcript was
	 *  never touched, so this only drops the rewind marker. The
	 *  draft is left alone — the user may still want the text. */
	cancelPendingRevert(): void {
		this.pendingRevertRowId = null;
	}

	/** Rows an in-flight edit-and-resend will drop once sent: the
	 *  target user row and everything after it. Drives the "will
	 *  drop N messages" warning + the struck-through rendering. */
	get pendingRevertDropCount(): number {
		const id = this.pendingRevertRowId;
		if (!id) {
			return 0;
		}
		const idx = this.rows.findIndex((r) => r.kind === 'user' && r.id === id);
		return idx === -1 ? 0 : this.rows.length - idx;
	}

	async send(): Promise<void> {
		const text = this.draft.trim();
		const attachments = this.attachments;
		// Allow sending when *any* of text, selections, or images
		// is present — "explain this" with an attachment but no
		// question is a perfectly reasonable starter.
		// Sending while busy is a *steer*: the backend queues it
		// and drains into the running turn at its next iteration
		// boundary so the model can incorporate the new context
		// without the user having to abort and restart.
		if (text.length === 0 && attachments.length === 0) {
			return;
		}
		// Consume a prepared edit-and-resend: the destructive
		// truncation happens here, at the moment the user commits,
		// not when they clicked "edit". A failure leaves the
		// transcript intact and the draft in the composer.
		const rewindTo = this.pendingRevertRowId;
		if (rewindTo !== null) {
			const ordinal = this.#userOrdinalForRow(rewindTo);
			this.pendingRevertRowId = null;
			if (ordinal !== null) {
				try {
					await ipc.coder.revertToMessage(ordinal);
					await this.refreshSessions();
				} catch (err) {
					this.rows = [
						...this.rows,
						{
							kind: 'error',
							id: `local-${Date.now()}`,
							text: formatError(err),
						},
					];
					return;
				}
			}
		}
		const selectionAttachments: SelectionAttachment[] = [];
		const imageAttachments: ImageComposerAttachment[] = [];
		const terminalAttachments: TerminalAttachment[] = [];
		for (const att of attachments) {
			if (att.kind === 'selection') {
				selectionAttachments.push(att);
			} else if (att.kind === 'image') {
				imageAttachments.push(att);
			} else {
				terminalAttachments.push(att);
			}
		}
		const payload = renderPromptWithAttachments(text, selectionAttachments, terminalAttachments);
		const images: ImageAttachmentPayload[] = imageAttachments.map((img) => ({
			data_url: img.dataUrl,
			mime: img.mime,
		}));
		// Target the session this composer is bound to *right now*
		// (ADR 0066). Routing by id backend-side means the message
		// can't land in whichever session the backend's visible
		// pointer still names — e.g. while an `openSession` replay
		// is in flight, or after one failed. `null` (no visible
		// session yet) falls back to the backend's visible-session
		// resolution, which mints a blank session on first use.
		const folderKey = this.activeFolderPath ?? NO_FOLDER_KEY;
		const sessionId = this.current.visibleSessionId;
		this.draft = '';
		this.clearAttachments();
		// Optimistic flip — the `user_message` event lands within
		// milliseconds and reconciles. For an initial send this is
		// what stops a double-fire while the IPC is in flight; for
		// a steer (already busy) it's a no-op.
		this.busy = true;
		try {
			await ipc.coder.send(payload, images, sessionId);
		} catch (err) {
			// Land the error in the bucket the send targeted, not
			// whichever session is visible once the IPC settles.
			const bucket = sessionId === null ? this.currentSession : this.sessionStateFor(folderKey, sessionId);
			bucket.busy = false;
			bucket.rows = [
				...bucket.rows,
				{
					kind: 'error',
					id: `local-${Date.now()}`,
					text: formatError(err),
				},
			];
		}
	}

	/** Map a user row's stable id to its 0-based ordinal among
	 *  the transcript's user messages — the anchor the backend's
	 *  `coder_revert_to_message` expects. Counts only non-queued
	 *  user rows: a queued steer isn't persisted yet, so the
	 *  backend's `User`-record count doesn't include it. Returns
	 *  `null` when the id isn't a (non-queued) user row. */
	#userOrdinalForRow(rowId: string): number | null {
		let ordinal = 0;
		for (const row of this.rows) {
			if (row.kind !== 'user' || row.queued) {
				continue;
			}
			if (row.id === rowId) {
				return ordinal;
			}
			ordinal += 1;
		}
		return null;
	}

	/** Id of the first tool call an assistant row issued, or null
	 *  when it issued none (a plain answer, which a resume can't
	 *  target). This id — persisted and unique — is the resume
	 *  anchor: no index, so nothing can drift between what the
	 *  panel counts as visible rows and what the backend counts
	 *  as records. Scans the rows that follow the bubble up to the
	 *  next assistant/user row. Mirrors the companion's
	 *  `resumeAnchorFor`. */
	#resumeAnchorForRow(rowId: string): string | null {
		const start = this.rows.findIndex((r) => r.kind === 'assistant' && r.id === rowId);
		if (start === -1) {
			return null;
		}
		for (let i = start + 1; i < this.rows.length; i++) {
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

	/** Revert the visible session to just before the user message
	 *  with `rowId`, dropping it and everything after it from both
	 *  disk and the in-memory history. When `resend` is true the
	 *  dropped prompt is dropped back into the composer (focus
	 *  handled by the caller) so the user can edit and re-send;
	 *  otherwise it's discarded. Refused by the backend mid-turn —
	 *  the panel also hides the affordance while busy. The trimmed
	 *  transcript repaints from the `open_session` replay the
	 *  backend fires, so we don't touch `rows` here. */
	async revertToMessage(rowId: string, options: { resend: boolean }): Promise<void> {
		const ordinal = this.#userOrdinalForRow(rowId);
		if (ordinal === null) {
			return;
		}
		if (options.resend) {
			// Deferred: seed the composer from the row we already
			// have and remember the rewind point. Nothing is written
			// (or destroyed) until `send` consumes it, so backing out
			// is just clearing the draft.
			const row = this.rows.find((r) => r.kind === 'user' && r.id === rowId);
			if (!row || row.kind !== 'user') {
				return;
			}
			this.draft = stripBackendContext(row.text);
			this.attachments = [
				...this.attachments,
				...row.images.map(
					(img, i): ImageComposerAttachment => ({
						kind: 'image',
						id: `reverted-${Date.now()}-${i}`,
						dataUrl: img.data_url,
						mime: img.mime,
						name: `image ${i + 1}`,
						sizeBytes: img.data_url.length,
					}),
				),
			];
			this.pendingRevertRowId = rowId;
			return;
		}
		try {
			await ipc.coder.revertToMessage(ordinal);
			await this.refreshSessions();
		} catch (err) {
			this.rows = [
				...this.rows,
				{
					kind: 'error',
					id: `local-${Date.now()}`,
					text: formatError(err),
				},
			];
		}
	}

	/** Replay the visible session from the user message with `rowId`:
	 *  truncate to just before it (same rewrite as
	 *  `revertToMessage`) and immediately re-send the original
	 *  prompt verbatim — "re-run this turn" without the composer
	 *  round-trip. The backend auth-gates before the destructive
	 *  truncation and refuses mid-turn, so we (like revert) hide
	 *  the affordance while busy. The trimmed transcript repaints
	 *  from the revert's `open_session` replay, then the new
	 *  turn's events stream as a normal send — no `rows` mutation
	 *  here. */
	async replayFromMessage(rowId: string): Promise<void> {
		const ordinal = this.#userOrdinalForRow(rowId);
		if (ordinal === null) {
			return;
		}
		try {
			await ipc.coder.replayFromMessage(ordinal);
			await this.refreshSessions();
		} catch (err) {
			this.rows = [
				...this.rows,
				{
					kind: 'error',
					id: `local-${Date.now()}`,
					text: formatError(err),
				},
			];
		}
	}

	/** Resume the visible session from a mid-turn agent response
	 *  with `rowId`: truncate the session to keep everything up to
	 *  and including that assistant message, drop its tool results
	 *  and everything after, then re-dispatch the kept assistant's
	 *  tool calls against the current workspace and continue the
	 *  turn loop. The model isn't re-prompted for that round-trip
	 *  — its existing tool calls execute fresh and the loop
	 *  continues with the new results in context. Anchored on the
	 *  first tool-call id the assistant row issued — persisted and
	 *  unique, so nothing drifts between what the panel counts as
	 *  visible rows and what the backend counts as records. The
	 *  old ordinal path drifted on tool-only assistant records (a
	 *  bare call with no prose renders tool rows but no assistant
	 *  row) and swallowed ~40 messages of a coordinator session
	 *  on one "replay from a few messages up". The backend
	 *  auth-gates before the destructive truncation and refuses
	 *  mid-turn, so we hide the affordance while busy. The trimmed
	 *  transcript repaints from the `open_session` replay, then
	 *  the re-dispatched tool calls stream as normal `tool_call` /
	 *  `tool_result` events — no `rows` mutation here. */
	async resumeFromAssistant(rowId: string): Promise<void> {
		const anchor = this.#resumeAnchorForRow(rowId);
		if (anchor === null) {
			return;
		}
		try {
			await ipc.coder.resumeFromToolCall(anchor);
			await this.refreshSessions();
		} catch (err) {
			this.rows = [
				...this.rows,
				{
					kind: 'error',
					id: `local-${Date.now()}`,
					text: formatError(err),
				},
			];
		}
	}

	/** Re-run the round-trip that failed — the retry button on a
	 *  trailing error row. Nothing is truncated: the error row stays
	 *  put and the retry's output appends below it, which is also
	 *  what retires the affordance (the panel only offers it on the
	 *  last row). `busy` is set optimistically so the composer locks
	 *  and the stop button appears without waiting for the first
	 *  streamed event. */
	async retryLastTurn(): Promise<void> {
		if (this.busy) {
			return;
		}
		this.busy = true;
		try {
			await ipc.coder.retryLastTurn();
			await this.refreshSessions();
		} catch (err) {
			this.busy = false;
			this.rows = [
				...this.rows,
				{
					kind: 'error',
					id: `local-${Date.now()}`,
					text: formatError(err),
				},
			];
		}
	}

	async abort(): Promise<void> {
		try {
			await ipc.coder.abort();
		} catch {
			// Aborting a non-running turn is fine (idempotent on the
			// Rust side); we don't surface this.
		}
	}

	/** Running `notify` processes of the visible session (ADR 0102),
	 *  refreshed by [`refreshActiveProcesses`]. Sub-agents come from
	 *  [`backgroundSubagents`]. */
	activeProcesses = $state<ActiveBackgroundProcess[]>([]);
	/** Bumped whenever a detached process may have started or
	 *  settled, so the panel knows to refresh `activeProcesses`. */
	backgroundVersion = $state(0);

	async refreshActiveProcesses(): Promise<void> {
		const id = this.activeSession?.id ?? null;
		if (id === null) {
			this.activeProcesses = [];
			return;
		}
		try {
			const list = await ipc.coder.activeBackgroundProcesses(id);
			if (this.activeSession?.id === id) {
				this.activeProcesses = list;
			}
		} catch {
			this.activeProcesses = [];
		}
	}

	/** The visible session's running background sub-agents. */
	get backgroundSubagents(): SubagentSummary[] {
		return [...this.subagentSummaries.values()].filter((s) => s.status === 'running' && !s.worker);
	}

	/** A coordinator's spawned workers whose own session is running a
	 *  turn (or parked on `ask_user`), for the strip above the
	 *  composer. Workers are separate sessions: they don't wake the
	 *  coordinator, so they stay out of `hasBackgroundWork`. */
	get runningWorkers(): SubagentSummary[] {
		return [...this.subagentSummaries.values()].filter((s) => s.worker && this.isSessionRunningAnywhere(s.id));
	}

	/** Like `FolderState.isSessionRunning`, across every folder: a
	 *  coordinator's workers live in other folders and worktrees. */
	isSessionRunningAnywhere(sessionId: string): boolean {
		return this.#sessionAnywhere(sessionId)?.working ?? false;
	}

	isSessionAwaitingInputAnywhere(sessionId: string): boolean {
		return this.#sessionAnywhere(sessionId)?.awaitingInput ?? false;
	}

	#sessionAnywhere(sessionId: string): SessionViewState | undefined {
		for (const folder of this.byFolder.values()) {
			const session = folder.sessionsById.get(sessionId);
			if (session !== undefined) {
				return session;
			}
		}
		return undefined;
	}

	/** Whether anything would still wake the visible session. */
	get hasBackgroundWork(): boolean {
		return this.activeProcesses.length > 0 || this.backgroundSubagents.length > 0;
	}

	/** Stop everything that would wake the visible session — the
	 *  second Esc and the strip's "stop all" (ADR 0102). */
	async stopBackground(): Promise<void> {
		try {
			await ipc.coder.stopBackground(this.activeSession?.id ?? null);
		} finally {
			await this.refreshActiveProcesses();
		}
	}

	/** Stop one `notify` process from the strip. */
	async stopActiveProcess(processId: string): Promise<void> {
		const sessionId = this.activeSession?.id ?? null;
		if (sessionId === null) {
			return;
		}
		try {
			await ipc.coder.stopBackgroundProcess(sessionId, processId);
		} finally {
			await this.refreshActiveProcesses();
		}
	}

	/** "Go now" on a queued steer — the button on the muted
	 *  "queued" row. The message is already in the backend's
	 *  `pending_steers` (queued by a `send` issued while a turn
	 *  was running); this cancels the running turn so the spawn
	 *  loop drains the steer into a fresh turn immediately. No
	 *  composer drain, no payload round-trip — the bytes are
	 *  already queued. A `false` return (the steer already
	 *  drained) is a silent no-op. `busy` is left untouched — the
	 *  turn is already running (that's why the steer queued), and
	 *  the spawn loop suppresses the `Aborted` event when a
	 *  pending steer exists, so `busy` stays `true` through the
	 *  abort-and-loop-back without any preemptive set here. */
	async drainSteerNow(id: string): Promise<void> {
		try {
			await ipc.coder.drainSteerNow(id);
		} catch (err) {
			this.rows = [
				...this.rows,
				{
					kind: 'error',
					id: `local-${Date.now()}`,
					text: formatError(err),
				},
			];
		}
	}

	/** Send a message to a sub-agent from the pop-out composer.
	 *  Running → mid-flight steer (the queued row arrives via the
	 *  wrapped `user_message` event, nothing to append locally);
	 *  finished → resumes the sub-agent with the text as a
	 *  follow-up, without involving the parent agent. Returns
	 *  `false` when there's nothing to continue — the caller keeps
	 *  the draft so the text isn't lost. */
	async continueSubagent(subagentId: string, text: string): Promise<boolean> {
		try {
			return await ipc.coder.continueSubagent(subagentId, text);
		} catch (err) {
			this.rows = [
				...this.rows,
				{
					kind: 'error',
					id: `local-${Date.now()}`,
					text: formatError(err),
				},
			];
			return false;
		}
	}

	/** Stop one running sub-agent (the pop-out's stop button).
	 *  Scoped: the parent turn and sibling sub-agents keep
	 *  running. A `false` return (already finished) is a silent
	 *  no-op. */
	async abortSubagent(subagentId: string): Promise<void> {
		try {
			await ipc.coder.abortSubagent(subagentId);
		} catch (err) {
			this.rows = [
				...this.rows,
				{
					kind: 'error',
					id: `local-${Date.now()}`,
					text: formatError(err),
				},
			];
		}
	}

	/** Pop the most recently queued steer from the active folder's
	 *  transcript back into the composer.
	 *
	 *  Bound to `ArrowUp` on an empty composer in the panel — the
	 *  user just typed a steer mid-turn, realised they want to
	 *  edit it before it lands in the chat, and presses Up to
	 *  pull it back. The empty-composer guard keeps the regular
	 *  textarea Up-arrow behaviour intact for everything else.
	 *  We:
	 *
	 *  1. Find the latest `queued: true` user row in the active
	 *     bucket (queued rows are always tail-end of the
	 *     transcript, since the runner emits `UserMessage` as
	 *     soon as the steer is queued).
	 *  2. Call `coder_unqueue_steer(id)`. The runner removes the
	 *     matching `PendingSteer` and emits `steer_drained`, which
	 *     removes the provisional queued row in lockstep with the
	 *     transcript edit below — handy for sibling windows.
	 *  3. Restore the original text to the draft, push the
	 *     original images back as composer chips, drop the row
	 *     from the transcript, and focus the composer.
	 *
	 *  Returns `true` when something was actually unqueued.
	 *  `false` when there's no queued steer to pop, the IPC
	 *  reported the steer had already been drained (race against
	 *  the runner's iteration-top drain), or the call failed —
	 *  the caller (the `Ctrl+Up` handler) treats `false` as
	 *  "let the default arrow-key behaviour happen". */
	async unqueueLatestSteer(): Promise<boolean> {
		const latestQueued = this.rows
			.toReversed()
			.find((row): row is Extract<CoderRow, { kind: 'user' }> => row.kind === 'user' && row.queued);
		if (!latestQueued) {
			return false;
		}
		let popped: { text: string; images?: ImageAttachmentPayload[] } | null;
		try {
			popped = await ipc.coder.unqueueSteer(latestQueued.id);
		} catch (err) {
			// Surface inside the transcript rather than as a host
			// flash — the user is mid-conversation and the rest of
			// the panel's errors already land here.
			this.rows = [
				...this.rows,
				{
					kind: 'error',
					id: `local-${Date.now()}`,
					text: `Failed to un-queue message: ${formatError(err)}`,
				},
			];
			return false;
		}
		if (popped === null) {
			// Backend says the steer was already drained — flip
			// the local row's flag to match (the `steer_drained`
			// event would have done this too, but it may not have
			// arrived yet) and leave the draft alone.
			this.rows = this.rows.map((row) =>
				row.kind === 'user' && row.id === latestQueued.id ? { ...row, queued: false } : row,
			);
			return false;
		}
		this.rows = this.rows.filter((row) => !(row.kind === 'user' && row.id === latestQueued.id));
		// Splice the original text into wherever the caret was —
		// usually at offset 0 since the user pressed Up on an
		// empty composer, but be tolerant of "they started typing
		// while we were awaiting the IPC". A trailing space keeps
		// the keep-typing flow natural when the draft already had
		// suffix text.
		const restoredText = popped.text;
		const beforeDraft = this.draft;
		this.draft = beforeDraft.length === 0 ? restoredText : `${restoredText} ${beforeDraft}`;
		// Push the images back onto the chip strip. We lost the
		// original `name` / `sizeBytes` (they weren't shipped to
		// the backend) — reconstruct a reasonable display name and
		// approximate the size from the base64 payload so the chip
		// reads sensibly.
		const images = popped.images ?? [];
		const restoredImages: ImageComposerAttachment[] = images.map((img, idx) => ({
			kind: 'image',
			id: `img-${Date.now()}-${Math.random().toString(36).slice(2, 8)}-${idx}`,
			dataUrl: img.data_url,
			mime: img.mime,
			name: `Image ${idx + 1}`,
			sizeBytes: approximateBase64Size(img.data_url),
		}));
		if (restoredImages.length > 0) {
			this.attachments = [...this.attachments, ...restoredImages];
		}
		this.composerFocusTick = this.composerFocusTick + 1;
		return true;
	}

	/** `true` when the active bucket has at least one queued steer
	 *  the user can un-queue with `ArrowUp` on an empty composer.
	 *  Hot path — the panel reads this every key press, so we
	 *  keep it a cheap scan. */
	get hasQueuedSteer(): boolean {
		for (const row of this.rows) {
			if (row.kind === 'user' && row.queued) {
				return true;
			}
		}
		return false;
	}

	/** Top-level dispatch for an envelope arriving on
	 *  `coder:event`. Splits handling between:
	 *
	 *  - **Global events** — `folder_summary_ready` updates the
	 *    cross-folder description cache and is processed once,
	 *    regardless of which bucket the envelope arrived in.
	 *  - **Per-folder events** — everything else routes into the
	 *    bucket named by `envelope.folder`. Sub-agent events
	 *    naturally inherit their parent's folder (per the
	 *    backend's tagging contract), so a sub-agent's
	 *    transcript builds up in the same bucket as the parent
	 *    that spawned it. */
	/** Flip a *session's* `attentionPending` flag iff its turn
	 *  ended while the user wasn't following it. "Following" means
	 *  all three hold: the session's folder is the active one, the
	 *  panel is on the session view, and
	 *  the folder's `visibleSessionId` points at this session.
	 *  Anything else — a different folder, the empty view, or a
	 *  different session mounted — is a background completion that
	 *  earns the orange `finished` marker on this row. The folder
	 *  bar's "agent finished" sparkle is a rollup of these
	 *  per-session flags (see [`attentionPendingForFolder`] /
	 *  [`attentionPendingForWorktree`]). */
	#flagSessionAttentionIfBackground(
		session: SessionViewState,
		folder: FolderState,
		folderPath: string,
		sessionId: string,
	): void {
		const active = this.activeFolderPath ?? NO_FOLDER_KEY;
		const following = folderPath === active && folder.view === 'session' && folder.visibleSessionId === sessionId;
		if (following) {
			return;
		}
		// Not done while its background work, or a coordinator's
		// workers, still run: their reports start another turn, and
		// that one earns the marker (same rule as the desktop
		// notification).
		if (session.working) {
			return;
		}
		for (const summary of session.subagentSummaries.values()) {
			if (summary.worker && this.isSessionRunningAnywhere(summary.id)) {
				return;
			}
		}
		session.attentionPending = true;
	}

	/** Clear a session bucket for a full replay of its transcript. */
	#resetForReplay(session: SessionViewState): void {
		session.rows = [];
		session.subagentSummaries = new Map();
		session.subagentTranscripts = new Map();
		session.viewSubagentId = null;
		session.subagentViewStack = [];
		session.busy = false;
		// Reset before replay. A live-parked `ask_user`
		// re-emits its `tool_call` (with no `tool_result`)
		// during replay, which flips this back to `true`;
		// a settled session leaves it `false`.
		session.awaitingInput = false;
		// Gate the sessions-list re-sort: replayed
		// `UserMessage` events shouldn't pretend the user
		// just typed them. Cleared on the terminator
		// `turn_complete` the backend appends after the
		// replay stream.
		session.replaying = true;
		session.replayStartedAtMs = performance.now();
		// Wipe the todo list and compaction trace before
		// replay; the session's last `tool_result` for
		// `todo_write` (if any) repopulates `todos` in the
		// per-record replay stream.
		session.todos = [];
		session.compaction = null;
	}

	/** Route one inbound `coder:event` envelope to the right
	 *  bucket. A `replay` envelope is unpacked into its inner events
	 *  here (see the session-scoped branch); everything else
	 *  dispatches as a single event. */
	#dispatchEnvelope(envelope: CoderEventEnvelope): void {
		// `folder_summary_ready` is its own global cache,
		// untagged from any folder bucket.
		if (envelope.event.kind === 'folder_summary_ready') {
			const next = new Map(this.folderDescriptions);
			next.set(envelope.event.folder, envelope.event.description);
			this.folderDescriptions = next;
			return;
		}
		// A coordinator bound or unbound a folder (ADR 0044). Global,
		// not folder-scoped: the workspace snapshot is what changed.
		if (envelope.event.kind === 'workspace_folders_changed') {
			void this.#onWorkspaceFoldersChanged?.();
			return;
		}
		// Workspace/global model settings or providers changed (from
		// companion or another surface): refresh cached settings.
		if (envelope.event.kind === 'model_settings_changed') {
			void this.loadModelSettings();
			return;
		}
		// A session's own overrides (provider, model, reasoning effort,
		// force-host shell) changed — if this is the visible session,
		// refresh status so the composer footer stays in sync with the
		// companion.
		if (envelope.event.kind === 'session_config_changed') {
			if (envelope.session_id !== '' && this.current.visibleSessionId === envelope.session_id) {
				if (this.status !== null) {
					this.status = {
						...this.status,
						session_provider: envelope.event.session_provider ?? null,
						session_model: envelope.event.session_model ?? null,
						session_reasoning_effort: envelope.event.session_reasoning_effort ?? null,
						force_host_override: envelope.event.force_host_override,
					};
				}
				void this.refreshStatus();
			}
			return;
		}
		const folderBucket = this.bucketFor(envelope.folder);
		// Folder-scoped events (`hub_sync_*`, `session_list_changed`)
		// arrive with empty `session_id` per ADR 0016 — route
		// them to the folder layer rather than minting a
		// placeholder session bucket.
		if (envelope.session_id === '') {
			this.#applyFolderEvent(folderBucket, envelope.folder, envelope.event);
			return;
		}
		const sessionBucket = this.sessionStateFor(envelope.folder, envelope.session_id);
		// A `replay` batch is the backend shipping a whole session's
		// historic events as one payload (see `CoderEvent::Replay`).
		// Unpack it and feed each inner event through the same
		// per-event reducer a live turn uses — all synchronously, so
		// the 1000+ mutations land in one Svelte flush instead of
		// one-per-event. Ordering and semantics are identical to the
		// old one-emit-per-record path.
		if (envelope.event.kind === 'replay') {
			if (sessionBucket.resetPendingReplay) {
				sessionBucket.resetPendingReplay = false;
				this.#resetForReplay(sessionBucket);
			}
			for (const inner of envelope.event.events) {
				this.#applySessionEvent(sessionBucket, folderBucket, envelope.folder, envelope.session_id, inner);
			}
			// The batch's trailing `turn_complete` terminator always
			// clears `busy` (it exists so a *settled* reopened session
			// doesn't render a phantom Stop button). A session whose
			// turn is still streaming in the background is genuinely
			// running, so re-assert its pip — otherwise clicking into a
			// running session and backing out drops the sessions-list
			// "running" badge. A live-parked `ask_user` shows as "needs
			// input" instead; re-derive that from the replayed rows (an
			// unanswered `ask_user` tool row), since the terminator
			// cleared `awaitingInput` too.
			if (envelope.event.in_flight) {
				sessionBucket.busy = true;
				sessionBucket.awaitingInput = sessionBucket.rows.some(
					(row) => row.kind === 'tool' && row.name === 'ask_user' && !row.hasResult,
				);
			}
			return;
		}
		this.#applySessionEvent(sessionBucket, folderBucket, envelope.folder, envelope.session_id, envelope.event);
	}

	/** Handle one folder-scoped inner event (empty `session_id`
	 *  on the envelope). Currently `session_list_changed`,
	 *  `hub_sync_started`, `hub_sync_finished`. */
	#applyFolderEvent(folder: FolderState, folderPath: string, event: CoderEvent): void {
		switch (event.kind) {
			case 'session_list_changed':
				// Re-fetch the folder's session list. We can only
				// re-fetch the **active** folder's list via the
				// existing `coder_list_sessions` API (it uses the
				// active folder server-side). For non-active
				// folders, the folder's `sessions` cache will go
				// stale until the user switches back; cheap to
				// live with — the next visit refreshes via
				// `refreshSessions`.
				if (folderPath === (this.activeFolderPath ?? NO_FOLDER_KEY)) {
					void this.refreshSessions();
				} else {
					// Mark stale so the next visit force-refetches.
					folder.sessions = null;
				}
				return;
			case 'hub_sync_started':
				this.hubSyncState = {
					...this.hubSyncState,
					[event.session_id]: { phase: 'syncing' },
				};
				return;
			case 'hub_sync_finished':
				this.hubSyncState = {
					...this.hubSyncState,
					[event.session_id]: event.ok
						? { phase: 'synced', atMs: Date.now() }
						: { phase: 'failed', error: event.error ?? 'Upload failed' },
				};
				if (event.ok) {
					this.loadHubBinding().catch(() => {});
				}
				return;
			default:
				// Other event kinds carry a non-empty `session_id`
				// and shouldn't reach this arm. Ignore defensively
				// rather than throw — a stray future folder-scoped
				// event should be a no-op, not a crash.
				return;
		}
	}

	/** Handle one session-scoped inner event. `session` is the
	 *  per-session bucket (lazy-created by `sessionStateFor`);
	 *  `folder` is its containing folder bucket, needed for
	 *  folder-level rollups (`sessions` list on title updates,
	 *  background-completion following checks). `sessionId` mirrors
	 *  the envelope so we can patch the folder-level sessions list
	 *  (e.g. bump `updated_at_ms` for re-sort) without re-fetching
	 *  from disk. */
	#applySessionEvent(
		session: SessionViewState,
		folder: FolderState,
		folderPath: string,
		sessionId: string,
		event: CoderEvent,
	): void {
		// Any other session event supersedes a pending retry notice —
		// deltas mean the retry worked, terminators mean the turn
		// settled. (`retry_backoff` is live-only, so replays simply
		// never set one.)
		if (event.kind !== 'retry_backoff' && session.retryNotice !== null) {
			session.retryNotice = null;
		}
		switch (event.kind) {
			case 'retry_backoff':
				session.retryNotice = {
					model: event.model,
					status: event.status,
					attempt: event.attempt,
					maxAttempts: event.max_attempts,
					delayMs: event.delay_ms,
					rotatedTo: event.rotated_to ?? null,
					at: Date.now(),
				};
				return;
			case 'user_message':
				// In-place `push` rather than `rows = [...rows, x]`:
				// `$state` arrays are deep proxies, so `push` is
				// tracked and re-runs the windowing / auto-scroll
				// derived. The spread-append was O(n) per event, so a
				// replay rebuilt the array N times (O(n^2)); in-place
				// keeps it O(n).
				session.rows.push({
					kind: 'user',
					id: event.id,
					text: event.text,
					images: event.images ?? [],
					queued: event.queued ?? false,
					createdAt: event.created_at_ms ?? Date.now(),
					fromCoordinator: event.from_coordinator ?? false,
				});
				session.busy = true;
				// Mirror the backend's `updated_at_ms` bump (every
				// `send` / queued steer bumps the header) into the
				// in-memory sessions list and re-sort so the row
				// floats to the top of the picker live, without a
				// disk re-fetch. `SessionListChanged` only fires on
				// first-persistence / rename / delete, so without
				// this the list keeps its original creation-time
				// order until the panel reloads. New sessions
				// (first send before `session_loaded` lands) aren't
				// in `folder.sessions` yet — `SessionListChanged`
				// will refresh that branch.
				if (!session.replaying && folder.sessions !== null) {
					const now = Date.now();
					let touched = false;
					const next = folder.sessions.map((s) => {
						if (s.id !== sessionId) {
							return s;
						}
						touched = true;
						return { ...s, updated_at_ms: now };
					});
					if (touched) {
						next.sort((a, b) => b.updated_at_ms - a.updated_at_ms);
						folder.sessions = next;
					}
				}
				return;
			case 'steer_drained': {
				// The queued steer left the provisional queue — remove
				// its placeholder row. On a real drain the runner
				// immediately follows with a fresh `user_message`
				// (`queued: false`, new id) appended at the bottom of
				// the transcript, so the message lands after the answer
				// that was already streaming (matching history + disk).
				// On an un-queue nothing follows — the message went back
				// into the composer. Removal by id is positional-safety
				// neutral: queued rows are excluded from the revert
				// ordinal either way.
				const idx = session.rows.findIndex((r) => r.kind === 'user' && r.id === event.id);
				if (idx !== -1) {
					session.rows.splice(idx, 1);
				}
				return;
			}
			case 'assistant_message_start':
				// Insert the empty bubble so the user sees the row
				// land instantly, even before the model emits its
				// first token. Idempotent: the runner only fires
				// `start` once per id, but we'd no-op a duplicate
				// rather than insert a phantom row.
				if (findRowById(session.rows, event.id)?.kind === 'assistant') {
					return;
				}
				session.rows.push({
					kind: 'assistant',
					id: event.id,
					text: '',
					thinking: '',
					thinkingOpen: true,
					createdAt: Date.now(),
				});
				return;
			case 'assistant_message_delta':
				appendDelta(session.rows, event.id, event.delta, 'text');
				return;
			case 'assistant_thinking_delta':
				appendDelta(session.rows, event.id, event.delta, 'thinking');
				return;
			case 'assistant_message_end':
				// Canonical replacement at close — see the file
				// header for the rationale (drift between
				// concatenated deltas and the final assembly heals
				// on close, plus markdown rendering re-runs once on
				// the complete text). Auto-collapse the thinking
				// block: the user already saw it stream, the answer
				// is the takeaway.
				{
					const row = findRowById(session.rows, event.id);
					if (row?.kind === 'assistant') {
						row.text = event.text;
						row.thinking = event.thinking ?? row.thinking;
						row.thinkingOpen = false;
						// Replay carries the persisted time on `end`
						// (there's no separate `start` timing on disk);
						// pin it so a reopened session shows the real
						// time instead of the reopen-time `start` stamp.
						if (event.created_at_ms) {
							row.createdAt = event.created_at_ms;
						}
					}
				}
				return;
			case 'tool_call': {
				const pending = upsertToolCallRow(session.rows, event);
				// `ask_user` parks the turn waiting for the human —
				// flip the "needs input" cue on so the row / folder
				// bar stop reading as plain "running". Cleared on the
				// matching `tool_result` (answered / skipped) or any
				// turn terminator.
				if (pending && event.name === 'ask_user') {
					session.awaitingInput = true;
				}
				return;
			}
			case 'tool_result': {
				const toolRow = findRowById(session.rows, event.id);
				if (toolRow?.kind === 'tool') {
					toolRow.result = event.result;
					toolRow.hasResult = true;
					toolRow.isError = event.is_error;
					// Prefer the backend-measured duration — the local
					// diff collapses to ~0ms on replay, where the
					// `tool_call` / `tool_result` events land
					// back-to-back regardless of the original run time.
					toolRow.durationMs = event.duration_ms ?? Date.now() - toolRow.startedAt;
					// A detached `bash` spawn returns immediately —
					// mark the row's process as still running until a
					// `background_process_exited` event settles it.
					if (toolRow.name === 'bash' && isDetachedBashResult(event.result)) {
						toolRow.bgStatus = { state: 'running' };
						this.backgroundVersion += 1;
						const notifyId = notifyProcessId(event.result);
						if (notifyId !== null && !session.replaying) {
							session.pendingNotify = [...session.pendingNotify, notifyId];
						}
					}
					if (toolRow.name === 'slack_post' && !event.is_error) {
						const watchId = slackWatchId(event.result);
						if (watchId !== null) {
							toolRow.bgStatus = { state: 'running' };
							this.backgroundVersion += 1;
							if (!session.replaying) {
								session.pendingNotify = [...session.pendingNotify, watchId];
							}
						}
					}
					// The parked `ask_user` prompt just resolved
					// (answered or skipped) — drop the "needs input"
					// cue; the turn either continues working or ends.
					if (toolRow.name === 'ask_user') {
						session.awaitingInput = false;
					}
				}
				// Mirror the canonical post-merge list from a
				// successful `todo_write` into the session so the
				// plan strip stays in lock-step with the
				// model. Errored calls are skipped — the list
				// hasn't actually changed in that case (the runner
				// short-circuits before mutating
				// `Session.todos`). The match keys off the parent
				// row's tool name; we don't have the name on the
				// `tool_result` event itself. Replay re-emits the
				// same `tool_call` + `tool_result` pair so this
				// path also seeds the session on reopen.
				if (!event.is_error && toolRow?.kind === 'tool' && toolRow.name === 'todo_write') {
					const next = extractTodos(event.result);
					if (next !== null) {
						session.todos = next;
					}
				}
				return;
			}
			case 'background_process_exited': {
				// Live-only settlement notice for a detached `bash`
				// process (ADR 0034): natural exit, `stop`
				// kill, or the turn-end cleanup reaping a
				// still-running child.
				const toolRow = findRowById(session.rows, event.tool_call_id);
				if (toolRow?.kind === 'tool' && toolRow.bgStatus?.state === 'running') {
					toolRow.bgStatus = event.killed
						? { state: 'killed' }
						: { state: 'exited', exitCode: event.exit_code ?? null };
				}
				if (session.pendingNotify.includes(event.id)) {
					session.pendingNotify = session.pendingNotify.filter((id) => id !== event.id);
				}
				this.backgroundVersion += 1;
				return;
			}
			case 'tool_output_delta':
				appendLiveOutput(session.rows, event.tool_call_id, event.chunk);
				return;
			case 'turn_diff': {
				// Per-turn diff row (ADR 0030). Pushed alongside
				// `turn_complete` when the agent's tools changed files.
				// Rendered as a collapsible diff in the transcript.
				session.rows.push({
					kind: 'turn_diff',
					id: nextRowId('diff'),
					files: event.files,
					diff: event.diff,
				});
				return;
			}
			case 'turn_complete': {
				session.busy = false;
				session.awaitingInput = false;
				// Capture before the reset below: a replay
				// terminator must not paint the per-row `finished`
				// marker (reopening a session is the user actively
				// following it, not a background completion).
				const wasReplay = session.replaying;
				// End of replay window: a `session_loaded` set
				// `replaying = true` and the backend appends a
				// terminator `TurnComplete` after replaying all
				// records (runner.rs). Live turns clear an
				// already-false flag — no-op.
				if (session.replaying && session.replayStartedAtMs !== null) {
					// Profiling, all in the in-app Logs tab (source
					// `coder.profile`) so it's readable without backend
					// stderr:
					//   ipc    — `coder_open_session` round-trip: backend
					//            disk-load + history rebuild + pushing the
					//            replay events onto the channel + IPC
					//            framing. `?` when the session was
					//            reopened by a non-`openSession` path.
					//   reduce — receive → finish applying the replay
					//            event stream (IPC fan-out delivery + the
					//            JS reduce into rows).
					// `ipc + reduce` ≈ the full click→painted-transcript
					// cost. A large `ipc` points at the backend
					// (per-record emit / full-JSONL parse); a large
					// `reduce` points at the frontend.
					const reduceMs = Math.round(performance.now() - session.replayStartedAtMs);
					const ipcMs = session.openIpcMs === null ? '?' : Math.round(session.openIpcMs);
					frontendLog(
						'coder.profile',
						'info',
						`open id=${sessionId} rows=${session.rows.length} ipc=${ipcMs}ms reduce=${reduceMs}ms`,
					);
				}
				session.openIpcMs = null;
				session.replayStartedAtMs = null;
				session.replaying = false;
				// The attention marker is gated on `!wasReplay`: a
				// replay terminator is a reopen (the user — or the
				// phone companion — actively looking), not a
				// background completion, so it must not light the
				// folder-bar sparkle either.
				if (!wasReplay) {
					this.#flagSessionAttentionIfBackground(session, folder, folderPath, sessionId);
				}
				return;
			}
			case 'aborted': {
				session.busy = false;
				session.awaitingInput = false;
				// Finalize any tool rows that were mid-execution when
				// the user stopped the turn. The runner short-circuits
				// out of `finish_tool_call` on `CoderError::Aborted`
				// without emitting a `ToolResult`, which would leave
				// the row's elapsed counter ticking against `nowTick`
				// indefinitely (and keep the panel's per-second
				// interval awake). Mark them errored, freeze the
				// duration, and let the trailing `aborted` notice
				// explain why.
				const abortedAt = Date.now();
				for (const row of session.rows) {
					if (row.kind === 'tool' && !row.hasResult) {
						row.result = { aborted: true };
						row.hasResult = true;
						row.isError = true;
						row.durationMs = Math.max(0, abortedAt - row.startedAt);
					}
				}
				session.rows.push({ kind: 'aborted', id: nextRowId('aborted') });
				this.#flagSessionAttentionIfBackground(session, folder, folderPath, sessionId);
				return;
			}
			case 'error':
				session.busy = false;
				session.awaitingInput = false;
				session.rows.push({
					kind: 'error',
					id: nextRowId('error'),
					text: event.message,
				});
				this.#flagSessionAttentionIfBackground(session, folder, folderPath, sessionId);
				return;
			case 'session_loaded': {
				// A `SessionLoaded` from a coordinator-spawned
				// worker's first `send_to` must NOT hijack the
				// visible session — the user is looking at the
				// coordinator, and the `SubagentSpawned` event
				// already registered the worker. Detect this by
				// scanning **every** folder's session buckets for a
				// `subagentSummaries` entry whose id matches: the
				// coordinator's bucket holds the worker card, and
				// for a cross-project worker (ADR 0037) that bucket
				// belongs to a *different* folder than the one this
				// event is tagged with (the worker's own project).
				let isWorker = false;
				outer: for (const fb of this.byFolder.values()) {
					for (const sb of fb.sessionsById.values()) {
						if ([...sb.subagentSummaries.values()].some((s) => s.id === event.id)) {
							isWorker = true;
							break outer;
						}
					}
				}
				// Rebind the folder's visible-session pointer to
				// the loaded session — unless this is a worker,
				// in which case the coordinator stays visible.
				// Replay events arrive immediately after this one
				// (fired by the backend on the same `coder:event`
				// channel) and land in the same session bucket via
				// `sessionStateFor`. For a worker, they land in the
				// worker's own bucket without disturbing the
				// coordinator's view.
				// A session worked from somewhere else (a pull
				// request's agent) doesn't take the panel either.
				const elsewhere = isWorker || this.#background.has(event.id);
				if (!elsewhere) {
					folder.visibleSessionId = event.id;
				}
				// Reopening a session that's already on screen (a
				// notification click, re-selecting it): keep its rows
				// until the replay batch lands — on a long session the
				// backend takes seconds to build it, and clearing now
				// blanked the transcript and composer meanwhile.
				if (session.rows.length > 0 && session.activeSession?.id === event.id) {
					session.resetPendingReplay = true;
				} else {
					this.#resetForReplay(session);
				}
				session.activeSession = {
					id: event.id,
					title: event.title,
					created_at_ms: event.created_at_ms,
					updated_at_ms: event.updated_at_ms,
					// Carry the ADR 0028 optional fields so the
					// worktree chip + empty-state hint survive a
					// reload instead of
					// blanking until the next list refresh. The wire
					// shape elides them for an ordinary session; the
					// summary type is `string | null` (no
					// `undefined`), so normalise absent → null to
					// satisfy `exactOptionalPropertyTypes`.
					worktree_root: event.worktree_root ?? null,
					worktree_branch: event.worktree_branch ?? null,
					committed_branch: event.committed_branch ?? null,
				};
				if (!elsewhere) {
					folder.view = 'session';
				}
				return;
			}
			case 'session_title_updated':
				if (session.activeSession?.id === event.id) {
					session.activeSession = { ...session.activeSession, title: event.title };
				}
				if (folder.sessions !== null) {
					folder.sessions = folder.sessions.map((s) => (s.id === event.id ? { ...s, title: event.title } : s));
				}
				return;
			case 'session_worktree_changed': {
				// Patch the session's worktree fields without a full
				// reload: cleared after a merge + remove (the session
				// now drives its parent's main tree), or set when the
				// agent moved itself into a worktree (`enter_worktree`).
				const worktree = { worktree_root: event.worktree_root, worktree_branch: event.worktree_branch };
				if (session.activeSession?.id === event.id) {
					session.activeSession = { ...session.activeSession, ...worktree };
				}
				if (folder.sessions !== null) {
					folder.sessions = folder.sessions.map((s) => (s.id === event.id ? { ...s, ...worktree } : s));
				}
				return;
			}
			case 'subagent_spawned': {
				// Re-emitted on a user-driven resume (pop-out
				// follow-up) with the same ids — merge instead of
				// reset so the existing transcript rows and the
				// card's accumulated preview / token figures
				// survive the status flip back to `running`.
				const summaries = new Map(session.subagentSummaries);
				const prev = summaries.get(event.tool_call_id) ?? null;
				const summary: SubagentSummary = {
					id: event.subagent_id,
					toolCallId: event.tool_call_id,
					targetFolder: event.target_folder,
					mode: event.mode,
					status: 'running',
					resultPreview: prev?.resultPreview ?? null,
					tokensUsedEstimate: prev?.tokensUsedEstimate ?? 0,
					subSessionId: prev?.subSessionId ?? null,
					worktreeRoot: event.worktree_root ?? null,
					worker: event.worker ?? prev?.worker ?? false,
					// A re-emitted spawn (user-driven resume) keeps the
					// original spawn's detach flag rather than
					// resetting it.
					detached: event.detached ?? prev?.detached ?? false,
				};
				summaries.set(event.tool_call_id, summary);
				session.subagentSummaries = summaries;

				const transcripts = new Map(session.subagentTranscripts);
				const existing = transcripts.get(event.subagent_id);
				if (!existing) {
					// `$state` here is load-bearing: the containing Map is
					// not deep-proxied by Svelte (only plain objects and
					// arrays are), so without proxying the bucket itself,
					// in-place row mutations — `tool_result` flipping
					// `hasResult`, streaming deltas appending text — would
					// never repaint the pop-out. The keyed `{#each}` skips
					// same-reference items, so the Map churn alone doesn't
					// cover mutations to existing rows.
					const fresh = $state<SubagentTranscript>({
						id: event.subagent_id,
						toolCallId: event.tool_call_id,
						mode: event.mode,
						targetFolder: event.target_folder,
						rows: [],
					});
					transcripts.set(event.subagent_id, fresh);
				}
				session.subagentTranscripts = transcripts;
				return;
			}
			case 'subagent_event': {
				const existing = session.subagentTranscripts.get(event.subagent_id);
				if (!existing) {
					return;
				}
				// The bucket is a `$state` proxy (see `subagent_spawned`),
				// so in-place row pushes and mutations notify the pop-out
				// directly — no Map churn needed here. Cloning the entry
				// per event (the previous approach) also silently dropped
				// updates: the keyed `{#each}` skips same-reference rows,
				// so a `tool_result` mutating an already-painted row never
				// repainted it.
				applyInnerEventToRows(existing.rows, event.inner);
				// Live-update the collapsed card's token footer so the
				// user sees the sub-agent's cost climb as it runs,
				// instead of jumping from `~0 tok` to the final
				// figure when `subagent_finished` lands. The sub-agent
				// emits a wrapped `token_usage` after every LLM
				// round-trip — same shape the parent uses — so we
				// take its `total_tokens` as the running estimate.
				if (event.inner.kind === 'token_usage') {
					const summaries = new Map(session.subagentSummaries);
					const summary = findSummaryById(summaries, event.subagent_id);
					if (summary) {
						summaries.set(summary.toolCallId, {
							...summary,
							tokensUsedEstimate: event.inner.total_tokens,
						});
						session.subagentSummaries = summaries;
					}
				}
				return;
			}
			case 'subagent_finished': {
				const summaries = new Map(session.subagentSummaries);
				const summary = findSummaryById(summaries, event.subagent_id);
				if (!summary) {
					return;
				}
				const transcript = session.subagentTranscripts.get(event.subagent_id);
				const lastAssistant = transcript?.rows
					.toReversed()
					.find((row): row is Extract<CoderRow, { kind: 'assistant' }> => row.kind === 'assistant');
				const preview = lastAssistant?.text.trim() || event.result_preview?.trim() || null;
				summaries.set(summary.toolCallId, {
					...summary,
					status: event.was_error ? 'error' : 'done',
					resultPreview: preview && preview.length > 0 ? preview : summary.resultPreview,
					tokensUsedEstimate: event.tokens_used_estimate,
					subSessionId: summary.subSessionId,
				});
				session.subagentSummaries = summaries;
				// Finalize any in-flight tool rows inside the
				// sub-agent's transcript for the same reason we do it
				// on the parent's `aborted` case — a tool cancelled
				// mid-execution never gets a `ToolResult`, so the
				// pop-out's elapsed counter would tick forever.
				if (transcript) {
					const finishedAt = Date.now();
					// Also drop still-queued steers: the runner's steer
					// channel closed with them undelivered, so keeping
					// the muted rows would suggest they reached the
					// model. Mirrors the parent dropping its queue on
					// abort.
					const cleanedRows: CoderRow[] = [];
					for (const row of transcript.rows) {
						if (row.kind === 'user' && row.queued) {
							continue;
						}
						if (row.kind === 'tool' && !row.hasResult) {
							cleanedRows.push({
								...row,
								result: { aborted: true },
								hasResult: true,
								isError: true,
								durationMs: Math.max(0, finishedAt - row.startedAt),
							});
							continue;
						}
						cleanedRows.push(row);
					}
					// Assign through the bucket's `$state` proxy (don't
					// replace the Map entry with a plain spread) so the
					// transcript stays deeply reactive for a later
					// user-driven resume.
					transcript.rows = cleanedRows;
				}
				return;
			}
			case 'token_usage':
				session.tokenUsage = {
					prompt: event.prompt_tokens,
					completion: event.completion_tokens,
					total: event.total_tokens,
					contextWindow: event.context_window,
					source: event.source,
					cacheReadTokens: event.cache_read_tokens,
					cacheCreationTokens: event.cache_creation_tokens,
					sessionCacheHits: event.session_cache_hits,
					sessionRequests: event.session_requests,
					model: event.model,
				};
				return;
			case 'compaction_started':
				// Ring pulse signal (header) + an interleaved
				// transcript row at the point compaction happened.
				// The row scrolls away under subsequent turns
				// instead of staying pinned to the bottom, and a
				// second compaction in the same session appends a
				// second row rather than overwriting the first.
				session.compaction = {
					phase: 'running',
					messagesCompacted: event.messages_compacted,
					chunksDone: 0,
					chunksTotal: 0,
					summaryTokens: 0,
				};
				session.rows.push({
					kind: 'compaction',
					id: nextRowId('compaction'),
					phase: 'running',
					messagesCompacted: event.messages_compacted,
					chunksDone: 0,
					chunksTotal: 0,
					summaryTokens: 0,
					summary: '',
				});
				return;
			case 'compaction_progress': {
				// Patch the running row + header state in place; the
				// heartbeat carries no identity because at most one
				// compaction is in flight per session.
				if (session.compaction?.phase === 'running') {
					session.compaction = {
						...session.compaction,
						chunksDone: event.chunks_done,
						chunksTotal: event.chunks_total,
						summaryTokens: event.summary_tokens,
					};
				}
				const row = session.rows.find((r) => r.kind === 'compaction' && r.phase === 'running');
				if (row && row.kind === 'compaction') {
					row.chunksDone = event.chunks_done;
					row.chunksTotal = event.chunks_total;
					row.summaryTokens = event.summary_tokens;
				}
				return;
			}
			case 'compaction_complete': {
				const previous = session.compaction;
				const messagesCompacted = previous?.phase === 'running' ? previous.messagesCompacted : 0;
				// An empty summary means compaction was skipped
				// (fast-model call failed or returned nothing) — the
				// in-flight pip must clear and nothing was folded, so
				// drop the running row entirely. Otherwise flip it to
				// the collapsed `done` disclosure in place.
				{
					const idx = session.rows.findIndex((row) => row.kind === 'compaction' && row.phase === 'running');
					if (idx !== -1) {
						if (event.summary.trim().length === 0) {
							// Skipped (fast-model call failed / empty) —
							// drop the running row entirely.
							session.rows.splice(idx, 1);
						} else {
							const row = session.rows[idx]!;
							if (row.kind === 'compaction') {
								row.phase = 'done';
								row.summary = event.summary;
								row.messagesCompacted = messagesCompacted;
							}
						}
					}
				}
				session.compaction = {
					phase: 'done',
					messagesCompacted,
					summary: event.summary,
					promptTokensAfter: event.prompt_tokens_after,
				};
				// Mirror the backend's "reset trigger after compaction
				// runs" so the ring shows the new (lower) prompt size
				// immediately rather than waiting for the next
				// `token_usage` event to land. A `0` is the replay
				// sentinel (the post-fold count isn't recoverable on
				// reopen) — skip it so we don't zero out the ring the
				// replayed `Usage` records just populated.
				if (session.tokenUsage && event.prompt_tokens_after > 0) {
					session.tokenUsage = {
						...session.tokenUsage,
						prompt: event.prompt_tokens_after,
					};
				}
				return;
			}
			case 'folder_summary_ready':
			case 'session_list_changed':
			case 'workspace_folders_changed':
			case 'model_settings_changed':
			case 'session_config_changed':
			case 'hub_sync_started':
			case 'hub_sync_finished':
				// Folder-scoped — handled in `#applyFolderEvent`
				// (or, for `folder_summary_ready`, at the
				// envelope level). Keep the cases for
				// exhaustiveness; a stray session-id-tagged
				// envelope for one of these is a backend bug, not
				// something the panel needs to react to.
				return;
		}
	}

	/** Switch the panel into the sub-agent pop-out view. The
	 *  back-arrow in `'subagent'` mode returns to the parent's
	 *  session via [`closeSubagentView`]. */
	openSubagent(subagentId: string): void {
		const transcript = this.subagentTranscripts.get(subagentId);
		if (transcript === undefined) {
			return;
		}
		// A replayed session leaves a finished sub-agent's transcript
		// out; its rows come in on open.
		const summary = findSummaryById(this.subagentSummaries, subagentId);
		if (transcript.rows.length === 0 && summary !== null && summary.status !== 'running') {
			void this.#loadSubagentTranscript(subagentId);
		}
		// Drilling into a nested card from an already-open pop-out
		// pushes the outer id so "← Back" unwinds level by level.
		if (this.viewSubagentId !== null && this.viewSubagentId !== subagentId) {
			this.currentSession.subagentViewStack.push(this.viewSubagentId);
		}
		this.viewSubagentId = subagentId;
		this.view = 'subagent';
	}

	async #loadSubagentTranscript(subagentId: string): Promise<void> {
		const folderKey = this.activeFolderPath ?? NO_FOLDER_KEY;
		const sessionId = this.current.visibleSessionId;
		if (sessionId === null) {
			return;
		}
		let events: CoderEvent[];
		try {
			events = await ipc.coder.subagentTranscript(sessionId, subagentId);
		} catch (err) {
			frontendLog('coder', 'warn', `could not load sub-agent transcript ${subagentId}: ${formatError(err)}`);
			return;
		}
		const session = this.sessionStateFor(folderKey, sessionId);
		const transcript = session.subagentTranscripts.get(subagentId);
		if (transcript === undefined || transcript.rows.length > 0) {
			return;
		}
		const folder = this.bucketFor(folderKey);
		for (const event of events) {
			this.#applySessionEvent(session, folder, folderKey, sessionId, event);
		}
	}

	/** Switch the folder bar to `folderPath` (if it isn't already
	 *  active) and open the session by id, the same flow as clicking
	 *  a row in the sessions list. Used for coordinator-spawned
	 *  workers — real top-level sessions in worktrees (ADR 0030), not
	 *  sub-agent pop-outs — and for clicked turn notifications
	 *  (ADR 0089). `null` keeps the current folder. */
	async openSessionInFolder(folderPath: string | null, sessionId: string): Promise<void> {
		if (folderPath !== null && this.#activeFolderActual !== folderPath && this.#onWorktreeSessionOpen !== null) {
			this.#suppressWorktreeSwitch = true;
			try {
				await this.#onWorktreeSessionOpen(folderPath);
			} finally {
				this.#suppressWorktreeSwitch = false;
			}
		}
		await this.openSession(sessionId);
	}

	/** Where a coordinator's worker session lives, for the
	 *  worker-addressing tool rows (`steer_worker`, `observe_worker`,
	 *  …) to jump into it. The worker id is its session id. Prefers
	 *  the `spawn_worker` card summary from this session, falling
	 *  back to the folder's sessions list for workers attached rather
	 *  than spawned here. `null` when the worker isn't known. */
	workerSessionTarget(workerId: string): { folder: string | null } | null {
		for (const summary of this.subagentSummaries.values()) {
			if (summary.worker && summary.id === workerId) {
				return { folder: summary.worktreeRoot };
			}
		}
		const listed = this.sessions?.find((s) => s.id === workerId);
		if (listed === undefined) {
			return null;
		}
		return { folder: listed.worktree_root ?? null };
	}

	/** Return from a sub-agent pop-out one navigation level: to the
	 *  outer sub-agent's pop-out when the user drilled into a nested
	 *  card, else to the parent's session transcript. Keeps the
	 *  sub-agent's state in `subagentTranscripts` so re-opening the
	 *  same card lands at the same place. */
	closeSubagentView(): void {
		const outer = this.currentSession.subagentViewStack.pop();
		if (outer !== undefined && this.subagentTranscripts.has(outer)) {
			this.viewSubagentId = outer;
			return;
		}
		this.viewSubagentId = null;
		this.view = 'session';
	}
}

/** Tail cap for a tool row's live output buffer — enough to show
 *  what a build is doing right now without growing unbounded. */
const LIVE_OUTPUT_MAX_CHARS = 64_000;

/** Append a live `tool_output_delta` chunk to its row (ADR 0085).
 *  Ignored once the row has a result — the settled output wins. */
function appendLiveOutput(rows: CoderRow[], toolCallId: string, chunk: string): void {
	const row = findRowById(rows, toolCallId);
	if (row?.kind !== 'tool' || row.hasResult) {
		return;
	}
	const next = (row.liveOutput ?? '') + chunk;
	row.liveOutput = next.length > LIVE_OUTPUT_MAX_CHARS ? next.slice(next.length - LIVE_OUTPUT_MAX_CHARS) : next;
}

/** Find a `SubagentSummary` in `summaries` whose `id` matches.
 *  Used by `subagent_finished` (which carries `subagent_id`, not
 *  the parent's `tool_call_id` we keyed by). */
function findSummaryById(summaries: Map<string, SubagentSummary>, subagentId: string): SubagentSummary | null {
	for (const summary of summaries.values()) {
		if (summary.id === subagentId) {
			return summary;
		}
	}
	return null;
}

/** Reduce one inner sub-agent event onto a row list. Mirrors the
 *  parent's `#applyEvent` row mutations for the assistant + tool
 *  cases — the only event kinds a sub-agent ever wraps. Other
 *  kinds (turn_complete, session_*, error, aborted) belong to the
 *  parent's lifecycle and are handled at the outer level. */
/** Reduce one inner sub-agent event onto a row list **in place**,
 *  mirroring the parent's `#applySessionEvent`. Mutates `rows`
 *  directly (returns void) so a sub-agent with many records replays
 *  in O(n) rather than the O(n^2) the per-event `[...rows]` /
 *  `.map` rebuild used to cost. The caller still reassigns the
 *  enclosing `$state` Map so the transcript field stays reactive. */
function applyInnerEventToRows(rows: CoderRow[], event: CoderEvent): void {
	switch (event.kind) {
		case 'user_message':
			// The sub-agent's task at spawn time, the iteration-cap
			// wrap-up sentinel, and mid-flight steers from the
			// pop-out composer. Steers arrive `queued: true` as a
			// provisional bubble; the matching `steer_drained` removes
			// it and a fresh `queued: false` `user_message` re-appends
			// the real message at the bottom (same contract as the
			// parent loop).
			rows.push({
				kind: 'user',
				id: event.id,
				text: event.text,
				images: event.images ?? [],
				queued: event.queued ?? false,
				createdAt: event.created_at_ms ?? Date.now(),
				fromCoordinator: event.from_coordinator ?? false,
			});
			return;
		case 'steer_drained': {
			// Remove the provisional queued bubble (see the parent
			// reducer); the fresh `user_message` that a real drain
			// emits right after re-appends it at the bottom.
			const idx = rows.findIndex((r) => r.kind === 'user' && r.id === event.id);
			if (idx !== -1) {
				rows.splice(idx, 1);
			}
			return;
		}
		case 'error':
			// Only user-driven resumes emit this (a tool-dispatch
			// run's error rides back on the parent's tool result
			// instead).
			rows.push({
				kind: 'error',
				id: nextRowId('error'),
				text: event.message,
			});
			return;
		case 'assistant_message_start':
			if (findRowById(rows, event.id)?.kind !== 'assistant') {
				rows.push({
					kind: 'assistant',
					id: event.id,
					text: '',
					thinking: '',
					thinkingOpen: true,
					createdAt: Date.now(),
				});
			}
			return;
		case 'assistant_message_delta':
			appendDelta(rows, event.id, event.delta, 'text');
			return;
		case 'assistant_thinking_delta':
			appendDelta(rows, event.id, event.delta, 'thinking');
			return;
		case 'assistant_message_end': {
			const row = findRowById(rows, event.id);
			if (row?.kind === 'assistant') {
				row.text = event.text;
				row.thinking = event.thinking ?? row.thinking;
				row.thinkingOpen = false;
				if (event.created_at_ms) {
					row.createdAt = event.created_at_ms;
				}
			}
			return;
		}
		case 'tool_call':
			upsertToolCallRow(rows, event);
			return;
		case 'tool_result': {
			const row = findRowById(rows, event.id);
			if (row?.kind === 'tool') {
				row.result = event.result;
				row.hasResult = true;
				row.isError = event.is_error;
				// Backend-measured when available — see the parent
				// reducer's `tool_result` case.
				row.durationMs = event.duration_ms ?? Date.now() - row.startedAt;
				if (row.name === 'bash' && isDetachedBashResult(event.result)) {
					row.bgStatus = { state: 'running' };
				}
			}
			return;
		}
		case 'background_process_exited': {
			const row = findRowById(rows, event.tool_call_id);
			if (row?.kind === 'tool' && row.bgStatus?.state === 'running') {
				row.bgStatus = event.killed ? { state: 'killed' } : { state: 'exited', exitCode: event.exit_code ?? null };
			}
			return;
		}
		case 'tool_output_delta':
			appendLiveOutput(rows, event.tool_call_id, event.chunk);
			return;
		case 'compaction_started':
			rows.push({
				kind: 'compaction',
				id: nextRowId('compaction'),
				phase: 'running',
				messagesCompacted: event.messages_compacted,
				chunksDone: 0,
				chunksTotal: 0,
				summaryTokens: 0,
				summary: '',
			});
			return;
		case 'compaction_progress': {
			const row = rows.find((r) => r.kind === 'compaction' && r.phase === 'running');
			if (row && row.kind === 'compaction') {
				row.chunksDone = event.chunks_done;
				row.chunksTotal = event.chunks_total;
				row.summaryTokens = event.summary_tokens;
			}
			return;
		}
		case 'compaction_complete': {
			// Patch the running row to `done`, or drop it on an
			// empty (skipped) summary — same contract as the parent
			// transcript in `#applySessionEvent`.
			const idx = rows.findIndex((row) => row.kind === 'compaction' && row.phase === 'running');
			if (idx !== -1) {
				if (event.summary.trim().length === 0) {
					rows.splice(idx, 1);
				} else {
					const row = rows[idx]!;
					if (row.kind === 'compaction') {
						row.phase = 'done';
						row.summary = event.summary;
					}
				}
			}
			return;
		}
		default:
			return;
	}
}

/** Build the user-message string we ship to the model. Mirrors
 *  Cursor's wire shape: the user's prose stays intact (with the
 *  `@path:start-end` tokens inline at the spots the user picked
 *  via Ctrl+L), and the resolved snippet contents land in a
 *  trailing `<context>` block of `<code_selection>` elements.
 *  Splitting the two means a multi-attachment prompt reads
 *  naturally ("compare `@a.rs:10-20` and `@b.rs:5-15`") instead
 *  of inflating the prose with a wall of code headers.
 *
 *  Empty draft + non-empty attachments is a valid send — we ship
 *  just the context block so "explain this" with one selection
 *  works. */
export function renderPromptWithAttachments(
	text: string,
	attachments: SelectionAttachment[],
	terminalAttachments: TerminalAttachment[],
): string {
	const blocks: string[] = [];
	for (const att of attachments) {
		const range = att.startLine === att.endLine ? `${att.startLine}` : `${att.startLine}-${att.endLine}`;
		// Wrap the captured text verbatim. We don't fence the body
		// since the surrounding `<code_selection>` element is
		// already an unambiguous delimiter — no risk of
		// triple-backticks in the snippet "closing" our wrapper.
		blocks.push(`<code_selection path="${escapeXmlAttr(att.path)}" lines="${range}">\n${att.text}\n</code_selection>`);
	}
	for (const att of terminalAttachments) {
		// Same envelope strategy: the `<terminal_output>` tag is
		// the delimiter, no fenced body. `label` is the human
		// terminal title (cwd basename in practice); `token`
		// echoes the inline `@terminal:<label>` reference spliced
		// into the draft so the model can correlate the in-prose
		// pointer with the matching context element when the user
		// attached output from several terminals (or several
		// disjoint snippets from one). `terminal_id` is the handle
		// for `read_terminal`, so the model can go back to the
		// live terminal instead of treating the paste as all there
		// is; omitted when unknown rather than emitted empty.
		const idAttr = att.terminalId === null ? '' : ` terminal_id="${escapeXmlAttr(att.terminalId)}"`;
		blocks.push(
			`<terminal_output token="${escapeXmlAttr(att.token)}" label="${escapeXmlAttr(att.label)}"${idAttr}>\n${att.text}\n</terminal_output>`,
		);
	}
	if (blocks.length === 0) {
		return text;
	}
	const context = `<context>\n${blocks.join('\n')}\n</context>`;
	return text.length > 0 ? `${text}\n\n${context}` : context;
}

/** Drop the `<open_terminals>` and `<time>` elements the backend adds
 *  to a prompt's `<context>` block (and the block itself when nothing
 *  else is in it). They describe the moment that prompt was sent, so
 *  a prompt going back into the composer must not carry them: the
 *  backend adds current ones on send when needed. */
export function stripBackendContext(text: string): string {
	return text
		.replace(/\n?<open_terminals>\n[\s\S]*?\n<\/open_terminals>/g, '')
		.replace(/\n?<time>[^\n]*<\/time>/g, '')
		.replace(/(?:\n\n)?<context>\n<\/context>\s*$/, '');
}

const REGEX_META_PATTERN = /[\\^$.*+?()[\]{}|]/g;

function escapeRegExp(s: string): string {
	return s.replace(REGEX_META_PATTERN, '\\$&');
}

/** Read a blob as a `data:<mime>;base64,...` URL. Used for paste
 *  / drop image attachments — `FileReader.readAsDataURL` is the
 *  one-shot path that handles every browser-supported image MIME
 *  without us having to base64-encode bytes ourselves. */
function blobToDataUrl(blob: Blob): Promise<string> {
	return new Promise((resolve, reject) => {
		const reader = new FileReader();
		reader.addEventListener(
			'load',
			() => {
				const result = reader.result;
				if (typeof result !== 'string') {
					reject(new Error('FileReader returned non-string result for a blob'));
					return;
				}
				resolve(result);
			},
			{ once: true },
		);
		reader.addEventListener('error', () => reject(reader.error ?? new Error('FileReader failed')), { once: true });
		reader.readAsDataURL(blob);
	});
}

/** Estimate the raw byte size of a `data:<mime>;base64,...` URL
 *  without decoding it. Base64 expands 3 source bytes to 4
 *  characters and pads the tail with `=`, so the inverse is
 *  `floor(base64_len * 3 / 4) - padding`. Used on the un-queue
 *  path where the original `sizeBytes` was never sent to the
 *  backend; close enough for the chip's "Image (97 kB)" hint. */
function approximateBase64Size(dataUrl: string): number {
	const commaIdx = dataUrl.indexOf(',');
	if (commaIdx === -1) {
		return 0;
	}
	const body = dataUrl.slice(commaIdx + 1);
	const padding = body.endsWith('==') ? 2 : body.endsWith('=') ? 1 : 0;
	return Math.max(0, Math.floor((body.length * 3) / 4) - padding);
}

/** Pretty-print a byte count for the "image too large" error
 *  message. We use 1000-multiples per house style. */
function formatBytes(n: number): string {
	if (n < 1000) {
		return `${n} B`;
	}
	if (n < 1_000_000) {
		return `${(n / 1000).toFixed(1)} kB`;
	}
	return `${(n / 1_000_000).toFixed(1)} MB`;
}

function escapeXmlAttr(s: string): string {
	return s.replace(/&/g, '&amp;').replace(/"/g, '&quot;').replace(/</g, '&lt;');
}

/** Stable shape for the inline `@`-token. The model sees the
 *  same form Cursor emits, which means no prompt-engineering
 *  retraining for the surface it's already learned. */
function formatAttachmentToken(path: string, startLine: number, endLine: number): string {
	if (startLine === endLine) {
		return `@${path}:${startLine}`;
	}
	return `@${path}:${startLine}-${endLine}`;
}

/** Squeeze a terminal tab title into something safe to use as the
 *  body of an `@terminal:<label>` token. Whitespace becomes `-`,
 *  any non-word/dot/dash byte is dropped, and a blank result falls
 *  back to `terminal` so the token always has a body the model
 *  can read as a single word. */
function sanitiseTokenLabel(label: string): string {
	const collapsed = label.trim().replace(/\s+/g, '-');
	const stripped = collapsed.replace(/[^\w.-]/g, '');
	return stripped.length > 0 ? stripped : 'terminal';
}

/** Count newline-separated lines in a text blob, treating an
 *  empty trailing newline as part of the last line (so "a\nb\n"
 *  is 2 lines, not 3). Used for terminal-attachment chip labels
 *  — the user wants "5 lines", not "6 lines because the shell
 *  echoes a final \n". */
function countLines(text: string): number {
	if (text.length === 0) {
		return 0;
	}
	const trimmed = text.endsWith('\n') ? text.slice(0, -1) : text;
	let count = 1;
	for (const ch of trimmed) {
		if (ch === '\n') {
			count += 1;
		}
	}
	return count;
}

/** Append `delta` to the assistant row identified by `id`. The
 *  `field` selector picks which sub-string accumulates: `'text'`
 *  for the visible answer, `'thinking'` for the reasoning trace.
 *  If no row with that id exists yet (a delta arrived before the
 *  matching `assistant_message_start` — defensive against future
 *  provider quirks), insert a fresh row carrying just the delta. */
/** Find a row by id, scanning from the **end**. Row mutations
 *  during a turn (deltas, tool results, message-end) almost always
 *  target the most recently appended row — both live (the row that
 *  just streamed in) and on replay (the record we just pushed) — so
 *  a tail-first scan is O(1) in the common case instead of O(n). */
function findRowById(rows: CoderRow[], id: string): CoderRow | undefined {
	for (let i = rows.length - 1; i >= 0; i--) {
		if (rows[i]!.id === id) {
			return rows[i];
		}
	}
	return undefined;
}

/** Append a streaming delta to an assistant row's `text` / `thinking`
 *  in place (seeding the row if the `start` event hasn't created it
 *  yet). Mutates the `$state` array directly — Svelte tracks the
 *  field write — so a long stream / replay is O(1) per delta rather
 *  than the O(n) whole-array rebuild the previous `map` version paid
 *  on every token. */
function appendDelta(rows: CoderRow[], id: string, delta: string, field: 'text' | 'thinking'): void {
	const row = findRowById(rows, id);
	if (row?.kind === 'assistant') {
		row[field] += delta;
		return;
	}
	rows.push({
		kind: 'assistant',
		id,
		text: field === 'text' ? delta : '',
		thinking: field === 'thinking' ? delta : '',
		thinkingOpen: true,
		createdAt: Date.now(),
	});
}

/** Tool row with `id` among the last few rows, or `null`. The scan
 *  is tail-bounded because the only way the same tool-call id
 *  arrives twice is from the *same* assistant batch (see
 *  [`upsertToolCallRow`]), whose rows sit at the tail — and an
 *  unbounded scan would be a whole-array walk per `tool_call`,
 *  turning a long replay back into O(n^2). */
const TOOL_ROW_DEDUP_TAIL = 64;
function findToolRowInTail(rows: CoderRow[], id: string): Extract<CoderRow, { kind: 'tool' }> | null {
	const stop = Math.max(0, rows.length - TOOL_ROW_DEDUP_TAIL);
	for (let i = rows.length - 1; i >= stop; i--) {
		const row = rows[i]!;
		if (row.kind === 'tool' && row.id === id) {
			return row;
		}
	}
	return null;
}

/** Insert the tool row for a `tool_call` event, or refresh the
 *  existing row when one with that id is already in the list.
 *
 *  The upsert (rather than a bare `push`) is the transcript's
 *  idempotency contract: reopening a session whose turn is still
 *  running replays the persisted assistant record — which carries
 *  the *whole* tool-call batch, written before the first tool
 *  dispatches — and the live turn then emits its own `tool_call`
 *  for every call that hadn't started yet. Pushing a second row
 *  for the same id blows up the transcript's keyed `{#each}` with
 *  `each_key_duplicate`, which kills the panel until a reload.
 *  Same shape for a re-dispatched call (resume-from-assistant,
 *  resumed `ask_user`), which deliberately reuses the model's
 *  original tool-call id.
 *
 *  Returns `true` when the row is still awaiting its result, so
 *  callers can drive the `ask_user` parked-turn cue off it. */
function upsertToolCallRow(rows: CoderRow[], event: Extract<CoderEvent, { kind: 'tool_call' }>): boolean {
	const existing = findToolRowInTail(rows, event.id);
	if (existing !== null) {
		if (existing.hasResult) {
			return false;
		}
		// The call is (re-)starting now: re-baseline the elapsed
		// counter so a row replayed at reopen-time doesn't book the
		// reopen→start gap as execution time.
		existing.name = event.name;
		existing.args = event.args;
		existing.startedAt = event.started_at_ms ?? Date.now();
		return true;
	}
	rows.push({
		kind: 'tool',
		id: event.id,
		name: event.name,
		args: event.args,
		result: undefined,
		hasResult: false,
		isError: false,
		startedAt: event.started_at_ms ?? Date.now(),
		durationMs: null,
		bgStatus: null,
	});
	return true;
}

/** Detect a detached `bash` spawn result — shape is
 *  `{ detached: true, id, pid, log_path, cmd, target }` (ADR 0034).
 *  Shared by both `tool_result` reducers (parent transcript and
 *  sub-agent pop-out) to flip the row into its live
 *  process-running state. */
/** The process id of a detached `bash` spawned with `notify: true`. */
function notifyProcessId(result: unknown): string | null {
	if (typeof result !== 'object' || result === null || !('notify' in result) || result.notify !== true) {
		return null;
	}
	return 'id' in result && typeof result.id === 'string' ? result.id : null;
}

/** The watch id of a `slack_post` spawned with `wait_for_reply: true`. */
function slackWatchId(result: unknown): string | null {
	if (typeof result !== 'object' || result === null || !('watch_id' in result)) {
		return null;
	}
	return typeof result.watch_id === 'string' && result.watch_id.length > 0 ? result.watch_id : null;
}

function isDetachedBashResult(result: unknown): boolean {
	if (typeof result !== 'object' || result === null) {
		return false;
	}
	return 'detached' in result && result.detached === true;
}

/** Monotonic id for synthetic transcript rows (compaction, per-turn
 *  diff, aborted, error) whose backing events carry no id of their
 *  own. A timestamp is *not* a valid key here: an `open_session`
 *  replay reduces the whole batch in one synchronous loop, so two
 *  same-kind events (e.g. two `turn_diff`s in a multi-turn session)
 *  land in the same `Date.now()` millisecond and blow up the
 *  transcript's keyed `{#each}` with `each_key_duplicate`.
 *  Module-level so ids stay unique across sessions and replays. */
let syntheticRowSeq = 0;
function nextRowId(prefix: string): string {
	syntheticRowSeq += 1;
	return `${prefix}-${syntheticRowSeq}`;
}

export const coder = new CoderPanelState();
