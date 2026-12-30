<script lang="ts">
	import { tick } from 'svelte';
	import { parseBackgroundResult } from './backgroundResult';
	import { app, type AskUserQuestion, type TranscriptRow } from './app.svelte';
	import { diffSections } from './diff';
	import Markdown from './Markdown.svelte';
	import { groupToolRows, type ToolGroupSummary } from './toolGroups';

	let draft = $state('');

	// The composer textarea; auto-grows with the draft up to a cap.
	let draftEl: HTMLTextAreaElement | null = $state(null);

	// True on touch-primary devices (phones, tablets): the on-screen
	// keyboard's Enter is a newline key and sending happens via the
	// inset button. False on desktops with a hardware keyboard: Enter
	// sends, Shift+Enter newline (matches the desktop composer).
	let coarse = $state(false);

	$effect(() => {
		const mq = window.matchMedia('(pointer: coarse)');
		coarse = mq.matches;
		const onChange = (e: MediaQueryListEvent): void => {
			coarse = e.matches;
		};
		mq.addEventListener('change', onChange);
		return () => mq.removeEventListener('change', onChange);
	});

	// Grow the bubble with the draft (Telegram-style) up to ~9 lines;
	// past that the textarea scrolls.
	$effect(() => {
		void draft;
		const el = draftEl;
		if (el) {
			el.style.height = '0px';
			el.style.height = `${el.scrollHeight}px`;
		}
	});

	// Which assistant row briefly shows the "copied" check.
	let copiedMd = $state<string | null>(null);
	async function copyMarkdown(rowId: string, text: string): Promise<void> {
		await navigator.clipboard.writeText(text);
		copiedMd = rowId;
		setTimeout(() => {
			if (copiedMd === rowId) {
				copiedMd = null;
			}
		}, 1500);
	}

	// Full-size preview target for a tool-returned image
	// (screenshot, image-file read).
	let lightboxUrl = $state<string | null>(null);

	// User-row id whose action chips (edit & resend / replay) are
	// showing. Tap a user bubble to toggle; any action clears it.
	let actionsFor = $state<string | null>(null);

	/** Assistant row awaiting a restart-from-here confirmation.
	 * Two-tap because it drops everything below the message — the
	 * user-row gestures get the same treatment. */
	let confirmResumeFor = $state<string | null>(null);
	/** Assistant row whose actions are revealed (tap to toggle) —
	 * mirrors `actionsFor` for user rows. */
	let assistantActionsFor = $state<string | null>(null);

	async function resumeFrom(rowId: string): Promise<void> {
		confirmResumeFor = null;
		await app.resumeFromAssistant(rowId);
	}

	// 1 Hz tick for the retry-backoff countdown (only while shown).
	let backoffNow = $state(Date.now());
	$effect(() => {
		if (!app.retryNotice) {
			return;
		}
		const timer = setInterval(() => {
			backoffNow = Date.now();
		}, 1000);
		return () => clearInterval(timer);
	});

	/** `owner/name:provider` → `name:provider`: the owner prefix
	 * eats phone width and the provider tail is the useful half. */
	function shortModel(slug: string): string {
		return slug.split('/').at(-1) ?? slug;
	}

	/** Tooltip timestamp for a bubble, mirroring the desktop: time
	 * only for today, date + time otherwise. Hover on desktop
	 * browsers, long-press on mobile ones that surface titles. */
	function whenTitle(at?: number): string | undefined {
		if (!at) {
			return undefined;
		}
		const d = new Date(at);
		const time = d.toLocaleTimeString([], { hour: '2-digit', minute: '2-digit' });
		if (d.toDateString() === new Date().toDateString()) {
			return time;
		}
		return `${d.toLocaleDateString([], { month: 'short', day: 'numeric' })} ${time}`;
	}

	function toggleActions(rowId: string): void {
		actionsFor = actionsFor === rowId ? null : rowId;
	}

	function editAndResend(rowId: string): void {
		actionsFor = null;
		// Non-destructive until send: seeds the composer and marks
		// the rewind point, so backing out costs nothing.
		const prepared = app.prepareEditAndResend(rowId);
		if (prepared) {
			draft = prepared.text;
		}
	}

	async function replayFrom(rowId: string): Promise<void> {
		actionsFor = null;
		await app.replayFromMessage(rowId);
	}

	// Same live-progress label as the desktop's compaction row:
	// chunk counters when the pass split the prefix, plus the ≈token
	// count of summary text streamed so far.
	function compactionProgress(row: { chunksDone: number; chunksTotal: number; summaryTokens: number }): string {
		const parts: string[] = [];
		if (row.chunksTotal > 1) {
			parts.push(
				row.chunksDone >= row.chunksTotal
					? 'merging part summaries'
					: `part ${row.chunksDone + 1} of ${row.chunksTotal}`,
			);
		}
		if (row.summaryTokens > 0) {
			const tokens = row.summaryTokens >= 1000 ? `${(row.summaryTokens / 1000).toFixed(1)}k` : `${row.summaryTokens}`;
			parts.push(`≈${tokens} tokens written`);
		}
		return parts.length > 0 ? ` (${parts.join(', ')})` : '';
	}

	// Queued-steer actions. Un-queue pops the message back into the
	// composer for editing; go-now cancels the running turn so the
	// steer drains immediately. The backend's events update the
	// transcript for both.
	async function unqueue(rowId: string): Promise<void> {
		actionsFor = null;
		const text = await app.unqueueSteer(rowId);
		if (text !== null) {
			draft = draft.trim() ? `${text} ${draft}` : text;
		}
	}

	async function goNow(rowId: string): Promise<void> {
		actionsFor = null;
		await app.drainSteerNow(rowId);
	}

	// Per-question answer state for the active ask_user prompt.
	// Map of questionId → { selected: Set<string>, freeText: string }
	let answers = $state<Record<string, { selected: Set<string>; freeText: string }>>({});

	// Image attachments for the next send. Two entry paths: paste
	// (desktop browsers) and the 📷 button (mobile: opens the photo
	// library / camera via the file input). Client-side downscale to
	// ≤1600px + webp/jpeg keeps a phone photo from shipping 8 MB of
	// base64 over the relay — the runner re-encodes again on ingest.
	let attachments = $state<{ data_url: string; mime: string }[]>([]);
	let fileInput = $state<HTMLInputElement | undefined>();

	async function addImageBlob(blob: Blob): Promise<void> {
		try {
			const bitmap = await createImageBitmap(blob);
			const maxDim = 1600;
			const scale = Math.min(1, maxDim / Math.max(bitmap.width, bitmap.height));
			const canvas = document.createElement('canvas');
			canvas.width = Math.max(1, Math.round(bitmap.width * scale));
			canvas.height = Math.max(1, Math.round(bitmap.height * scale));
			canvas.getContext('2d')?.drawImage(bitmap, 0, 0, canvas.width, canvas.height);
			bitmap.close();
			// Prefer webp; Safari may silently fall back to png from
			// toDataURL('image/webp'), so detect via the emitted mime.
			let dataUrl = canvas.toDataURL('image/webp', 0.85);
			if (!dataUrl.startsWith('data:image/webp')) {
				dataUrl = canvas.toDataURL('image/jpeg', 0.85);
			}
			const mime = dataUrl.slice(5, dataUrl.indexOf(';'));
			attachments = [...attachments, { data_url: dataUrl, mime }];
		} catch {
			// Undecodable file (not an image, corrupt): skip silently.
		}
	}

	function onPaste(e: ClipboardEvent): void {
		const items = e.clipboardData?.items;
		if (!items) {
			return;
		}
		for (const item of items) {
			if (item.kind === 'file' && item.type.startsWith('image/')) {
				const blob = item.getAsFile();
				if (blob) {
					e.preventDefault();
					void addImageBlob(blob);
				}
			}
		}
	}

	async function onFilesPicked(): Promise<void> {
		const files = fileInput?.files;
		if (!files) {
			return;
		}
		for (const file of files) {
			await addImageBlob(file);
		}
		if (fileInput) {
			fileInput.value = '';
		}
	}

	function removeAttachment(index: number): void {
		attachments = attachments.toSpliced(index, 1);
	}

	async function send(): Promise<void> {
		const text = draft.trim();
		if (!text && attachments.length === 0) {
			return;
		}
		const images = attachments;
		draft = '';
		attachments = [];
		await app.sendPrompt(text || 'See attached image(s).', images);
	}

	function onKeydown(e: KeyboardEvent): void {
		// Hardware keyboards: Enter sends, Shift+Enter newline. Touch
		// keyboards: Enter is a plain newline key — the send button is
		// the send path, like Telegram/WhatsApp on phones.
		if (!coarse && e.key === 'Enter' && !e.shiftKey) {
			e.preventDefault();
			void send();
		}
		// Hardware keyboard Escape aborts a running turn, mirroring desktop.
		if (!coarse && e.key === 'Escape' && app.busy) {
			e.preventDefault();
			void app.abort();
			return;
		}
		// ArrowUp on an empty composer (no modifiers) pulls the most
		// recent queued steer back into the draft for editing — same
		// gesture as the desktop composer. Only fires when something
		// is actually queued, so a plain empty composer keeps the
		// textarea's default no-op.
		if (e.key === 'ArrowUp' && !e.shiftKey && !e.ctrlKey && !e.altKey && !e.metaKey && draft.length === 0) {
			const queued = app.rows.findLast((r) => r.kind === 'user' && r.queued);
			if (queued !== undefined) {
				e.preventDefault();
				void unqueue(queued.id);
			}
		}
	}

	function toggleOption(qId: string, optId: string, multi: boolean): void {
		if (!answers[qId]) {
			answers[qId] = { selected: new Set(), freeText: '' };
		}
		if (multi) {
			if (answers[qId].selected.has(optId)) {
				answers[qId].selected.delete(optId);
			} else {
				answers[qId].selected.add(optId);
			}
		} else {
			// Single-select: clear and set.
			answers[qId].selected.clear();
			answers[qId].selected.add(optId);
		}
		// Trigger reactivity.
		answers = { ...answers };
	}

	async function submitPrompt(): Promise<void> {
		if (!app.pendingPrompt) {
			return;
		}
		const response = app.pendingPrompt.questions.map((q) => ({
			question_id: q.id,
			selected: [...(answers[q.id]?.selected ?? [])],
			free_text: answers[q.id]?.freeText ?? '',
		}));
		await app.respondToPrompt(app.pendingPrompt.callId, response);
		answers = {};
	}

	// Single-select auto-submits only when this is the sole question
	// in the prompt (multiple questions always wait for Submit).
	function clickOption(q: AskUserQuestion, optId: string): void {
		toggleOption(q.id, optId, q.multi);
		if (!q.multi && (app.pendingPrompt?.questions.length ?? 0) === 1) {
			void submitPrompt();
		}
	}

	const hasAskUserFreeText = $derived(Object.values(answers).some((entry) => entry.freeText.trim().length > 0));

	// Track which truncated tool results / turn diffs are expanded to full text.
	let expandedFull = $state<Set<string>>(new Set());
	function toggleFull(key: string): void {
		const next = new Set(expandedFull);
		if (next.has(key)) {
			next.delete(key);
		} else {
			next.add(key);
		}
		expandedFull = next;
	}

	// Collapsible plan/todo strip above the composer.
	let planOpen = $state(false);
	const planStats = $derived.by(() => {
		const todos = app.sessionTodos;
		if (todos.length === 0) {
			return null;
		}
		const done = todos.filter((t) => t.status === 'completed' || t.status === 'cancelled').length;
		const current = todos.find((t) => t.status === 'in_progress') ?? todos.find((t) => t.status === 'pending') ?? null;
		return { total: todos.length, done, current, allDone: done === todos.length };
	});

	function formatDuration(ms?: number): string {
		if (!ms || ms < 100) {
			return '';
		}
		if (ms < 1000) {
			return `${Math.round(ms)}ms`;
		}
		if (ms < 60_000) {
			return `${(ms / 1000).toFixed(1)}s`;
		}
		const mins = Math.floor(ms / 60_000);
		const secs = Math.round((ms % 60_000) / 1000);
		return `${mins}m${secs}s`;
	}

	function lastNonEmptyLine(text?: string): string {
		if (!text) {
			return '';
		}
		const lines = text.split('\n');
		for (let i = lines.length - 1; i >= 0; i--) {
			const line = lines[i]?.trim() ?? '';
			if (line) {
				return short(line, 60);
			}
		}
		return '';
	}

	/** Full readable text for a tool result (used when the user taps
	 * "Show full" on a truncated preview). */
	function toolResultFull(name: string, result: string): string {
		if (!result) {
			return '';
		}
		if (name === 'bash') {
			try {
				const parsed = JSON.parse(result) as Record<string, unknown>;
				if (parsed['detached'] === true) {
					return JSON.stringify(parsed, null, 2);
				}
				const stdout = typeof parsed['stdout'] === 'string' ? parsed['stdout'] : '';
				const stderr = typeof parsed['stderr'] === 'string' ? parsed['stderr'] : '';
				const code = typeof parsed['exit_code'] === 'number' ? parsed['exit_code'] : null;
				const parts: string[] = [];
				if (code !== null && code !== 0) {
					parts.push(`[exit ${code}]`);
				}
				if (stdout) {
					parts.push(stdout);
				}
				if (stderr) {
					parts.push(stdout ? `--- stderr ---\n${stderr}` : stderr);
				}
				return parts.join('\n') || result;
			} catch {
				return result;
			}
		}
		try {
			const parsed = JSON.parse(result) as unknown;
			if (typeof parsed === 'string') {
				return parsed;
			}
			return JSON.stringify(parsed, null, 2);
		} catch {
			return result;
		}
	}

	function groupHeadline(kind: 'files' | 'bash', summary: ToolGroupSummary): string {
		if (kind === 'bash') {
			return `${summary.calls} bash commands`;
		}
		const uniqueFiles = summary.files.length;
		if (uniqueFiles === 0) {
			return `${summary.calls} file ops`;
		}
		const names = summary.files
			.slice(0, 3)
			.map((f) => f.path.split('/').at(-1) ?? f.path)
			.join(', ');
		const more = uniqueFiles > 3 ? ` +${uniqueFiles - 3}` : '';
		return `${summary.calls} file ops · ${names}${more}`;
	}

	function truncate(s: string, max: number): string {
		return s.length > max ? s.slice(0, max) + '...' : s;
	}

	function short(s: string, n = 40): string {
		return s.length > n ? s.slice(0, n) + '…' : s;
	}

	/** Build a human-readable summary line for a tool call from its
	 * name + raw JSON args string. Falls back to the tool name alone
	 * when args are missing or unparseable. */
	function toolSummary(name: string, argsStr: string): string {
		if (!argsStr) {
			return name;
		}
		let args: Record<string, unknown>;
		try {
			args = JSON.parse(argsStr) as Record<string, unknown>;
		} catch {
			return name;
		}
		const p = (k: string): string => (typeof args[k] === 'string' ? (args[k] as string) : '');
		switch (name) {
			case 'read_file': {
				const path = p('path') || 'file';
				const range =
					p('start_line') || p('end_line') ? `:${p('start_line') || 1}${p('end_line') ? '-' + p('end_line') : ''}` : '';
				return `read ${path}${range}`;
			}
			case 'write_file':
				return `write ${p('path') || 'file'}`;
			case 'edit_file': {
				const find = short(p('find'), 30);
				return `edit ${p('path') || 'file'} — "${find}"`;
			}
			case 'list_dir':
				return `list ${p('path') || 'dir'}`;
			case 'grep':
				return `grep "${short(p('pattern'), 30)}"`;
			case 'bash': {
				const cmd = p('cmd');
				if (!cmd) {
					return 'bash';
				}
				const firstLine = cmd.split('\n')[0] ?? '';
				return `$ ${short(firstLine, 50)}`;
			}
			case 'web_search':
				return `search "${short(p('query'), 30)}"`;
			case 'web_fetch':
				return p('url') ? short(p('url'), 50) : 'web fetch';
			case 'todo_write':
				return 'update todo';
			case 'ask_user':
				return 'ask user';
			case 'check':
				return `check ${p('id') || ''}`.trim();
			case 'stop':
				return `stop ${p('id') || ''}`.trim();
			case 'spawn_worker':
				return p('name') ? `spawn worker ${p('name')}` : 'spawn worker';
			case 'observe_worker':
				return 'observe worker';
			case 'steer_worker':
				return 'steer worker';
			case 'abort_worker':
				return 'abort worker';
			case 'land_worker':
				return 'land worker';
			case 'close_worker':
				return 'close worker';
			case 'review_worker_changes':
				return 'review worker changes';
			case 'respond_to_worker_prompt':
				return 'answer worker prompt';
			default:
				return name;
		}
	}

	/** Coordinator tools that target a worker by `worker_id` in
	 * their args. A worker id *is* the worker's session id, so a
	 * tool row can deep-link to that session. */
	const WORKER_ARG_TOOLS = new Set([
		'observe_worker',
		'steer_worker',
		'abort_worker',
		'land_worker',
		'close_worker',
		'review_worker_changes',
		'respond_to_worker_prompt',
		'workspace_scm_status',
	]);

	/** Pull a `worker_id` field out of a raw JSON string. */
	function pullWorkerId(raw: string): string | null {
		try {
			const parsed = JSON.parse(raw) as Record<string, unknown>;
			return typeof parsed['worker_id'] === 'string' ? (parsed['worker_id'] as string) : null;
		} catch {
			return null;
		}
	}

	/** Extract the worker session id a tool row refers to, or null.
	 * `spawn_worker` carries it in the result (`worker_id`); the
	 * other worker tools carry it in the args. */
	function workerSessionId(name: string, argsStr: string, result: string): string | null {
		if (name === 'spawn_worker') {
			return result ? pullWorkerId(result) : null;
		}
		if (WORKER_ARG_TOOLS.has(name)) {
			return argsStr ? pullWorkerId(argsStr) : null;
		}
		return null;
	}

	/** Structured tool body content for tools where a simple
	 * text preview isn't enough — `edit_file` shows a diff-like
	 * find→replace view, `write_file` shows a content preview.
	 * Returns `null` when the tool doesn't have structured body
	 * (caller falls through to `toolResultPreview`). */
	type ToolBody = { kind: 'diff'; find: string; replace: string } | { kind: 'content'; text: string };

	function toolBody(name: string, argsStr: string, _result: string): ToolBody | null {
		let args: Record<string, unknown>;
		try {
			args = JSON.parse(argsStr) as Record<string, unknown>;
		} catch {
			return null;
		}
		const p = (k: string): string => (typeof args[k] === 'string' ? (args[k] as string) : '');
		if (name === 'edit_file') {
			const find = p('find');
			const replace = p('replace');
			if (!find && !replace) {
				return null;
			}
			return { kind: 'diff', find, replace };
		}
		if (name === 'write_file') {
			const content = p('content');
			if (!content) {
				return null;
			}
			return { kind: 'content', text: content };
		}
		return null;
	}

	/** The full call as issued, for the expanded tool row: the
	 * collapsed summary truncates hard, so an expanded `bash` used
	 * to show output with no way to see the command that produced
	 * it. Bash gets its command verbatim (multi-line heredocs
	 * intact); everything else gets pretty-printed arguments.
	 * Fields the body renders below (file content, edit find/
	 * replace) are elided to a size note instead of duplicated. */
	function toolInvocation(name: string, argsStr: string): string {
		let args: Record<string, unknown>;
		try {
			args = JSON.parse(argsStr) as Record<string, unknown>;
		} catch {
			// Unparseable (or streamed-partial) arguments: show the
			// raw string rather than nothing.
			return argsStr;
		}
		if (name === 'bash' && typeof args['cmd'] === 'string') {
			const extras = ['target', 'timeout_ms', 'detach']
				.filter((k) => args[k] !== undefined)
				.map((k) => `${k}: ${JSON.stringify(args[k])}`);
			return extras.length > 0 ? `${args['cmd'] as string}\n\n[${extras.join(', ')}]` : (args['cmd'] as string);
		}
		const elide = new Set(name === 'write_file' ? ['content'] : name === 'edit_file' ? ['find', 'replace'] : []);
		const shown: Record<string, unknown> = {};
		for (const [k, v] of Object.entries(args)) {
			shown[k] = elide.has(k) && typeof v === 'string' ? `<${v.length} chars, shown below>` : v;
		}
		return JSON.stringify(shown, null, 2);
	}

	/** Extract the most useful preview from a tool result string.
	 * Tool-specific parsing where the JSON shape is known, falling
	 * back to a plain-text truncation. */
	function toolResultPreview(name: string, result: string): string {
		if (!result) {
			return '';
		}
		// bash returns {cmd, target, exit_code, stdout, stderr} — or a
		// detached-spawn shape when `detach: true` (ADR 0034).
		if (name === 'bash') {
			try {
				const parsed = JSON.parse(result) as Record<string, unknown>;
				if (parsed['detached'] === true) {
					const id = typeof parsed['id'] === 'string' ? parsed['id'] : '?';
					const pid = typeof parsed['pid'] === 'number' ? ` · pid ${parsed['pid']}` : '';
					return `detached · id ${id}${pid}`;
				}
				const stdout = typeof parsed['stdout'] === 'string' ? (parsed['stdout'] as string) : '';
				const stderr = typeof parsed['stderr'] === 'string' ? (parsed['stderr'] as string) : '';
				const code = typeof parsed['exit_code'] === 'number' ? parsed['exit_code'] : null;
				const out = stdout || stderr || '';
				const prefix = code !== null && code !== 0 ? `[exit ${code}] ` : '';
				return truncate(prefix + out, 300);
			} catch {
				return truncate(result, 300);
			}
		}
		// read_file returns line-prefixed content; show a short
		// snippet without the line-number prefixes.
		if (name === 'read_file') {
			const lines = result.split('\n').slice(0, 5);
			const stripped = lines.map((l) => l.replace(/^\d+\|/, '')).join('\n');
			return truncate(stripped, 300);
		}
		// grep returns `path:line: match` lines; show the first few.
		if (name === 'grep') {
			const lines = result.split('\n').filter((l) => l.trim());
			const count = lines.length;
			if (count === 0) {
				return 'no matches';
			}
			return truncate(`${count} match${count === 1 ? '' : 'es'}\n${lines.slice(0, 3).join('\n')}`, 300);
		}
		// Generic fallback: try JSON, then plain text.
		try {
			const parsed = JSON.parse(result);
			if (typeof parsed === 'string') {
				return truncate(parsed, 200);
			}
			if (parsed && typeof parsed === 'object') {
				if (typeof parsed['error'] === 'string') {
					return truncate(parsed['error'], 200);
				}
				if (typeof parsed['content'] === 'string') {
					return truncate(parsed['content'], 200);
				}
				if (typeof parsed['output'] === 'string') {
					return truncate(parsed['output'], 200);
				}
			}
		} catch {
			// Not JSON — treat as plain text.
		}
		return truncate(result, 200);
	}

	const title = $derived(app.sessions.find((s) => s.id === app.activeSession)?.title ?? '');
	const activeSummary = $derived(app.sessions.find((s) => s.id === app.activeSession));
	const worktreeRoot = $derived(activeSummary?.worktree_root ?? null);
	const worktreeBranch = $derived(activeSummary?.worktree_branch ?? null);

	/** Split a multi-file unified diff into per-file sections keyed
	 * by the `b/<path>` of each `diff --git` header. */

	// Title rename: tap the title to edit inline. The rename
	// propagates to the IDE via the broadcast `session_title_updated`
	// (app.renameSession), so the local input just resets.
	let editingTitle = $state(false);
	let titleDraft = $state('');
	let titleInputEl = $state<HTMLInputElement | null>(null);

	function startRename(): void {
		titleDraft = title;
		editingTitle = true;
		void tick().then(() => {
			titleInputEl?.focus();
			titleInputEl?.select();
		});
	}

	async function commitRename(): Promise<void> {
		const next = titleDraft.trim();
		editingTitle = false;
		if (next && next !== title) {
			await app.renameSession(next);
		}
	}

	function onRenameKeydown(e: KeyboardEvent): void {
		if (e.key === 'Enter') {
			e.preventDefault();
			void commitRename();
		} else if (e.key === 'Escape') {
			e.preventDefault();
			editingTitle = false;
		}
	}

	// Context-cap editor: tap the token widget to expand. The draft
	// is in k (`500` = a 500k cap), seeded from the loaded settings
	// each time the editor opens.
	let capOpen = $state(false);
	let capDraft = $state('');

	function toggleCapEditor(): void {
		capOpen = !capOpen;
		if (capOpen) {
			const ctx = app.contextCap;
			capDraft = ctx?.capK ? String(ctx.capK) : '';
		}
	}

	function saveCap(): void {
		const parsed = parseInt(capDraft, 10);
		capOpen = false;
		void app.setContextCap(Number.isFinite(parsed) && parsed > 0 ? parsed : null);
	}

	function onCapKeydown(e: KeyboardEvent): void {
		if (e.key === 'Enter') {
			e.preventDefault();
			saveCap();
		} else if (e.key === 'Escape') {
			e.preventDefault();
			capOpen = false;
		}
	}

	// Pin the transcript to the bottom while rows stream in, unless
	// the user scrolled away to read — same gesture as the desktop's
	// CoderThinking body (within-24px threshold absorbs subpixel
	// scroll positions on HiDPI).
	const PIN_THRESHOLD_PX = 24;
	let transcriptEl = $state<HTMLDivElement>();
	let pinned = $state(true);

	// Trailing render window over `app.rows` — the phone-sized
	// mirror of the desktop transcript windowing (test plan 0093).
	// Opening a long session mounts only the last `INITIAL_WINDOW`
	// rows; scrolling near the top (or the "Load older" pill) pulls
	// more in with a scroll anchor so nothing lurches. The mounted
	// count is capped at `WINDOW_MAX`: past it the window *slides*,
	// clipping rows off the (off-screen) bottom and detaching from
	// the live tail — "Load newer" / "Jump to latest" reel it back.
	const INITIAL_WINDOW = 50;
	const WINDOW_GROW_STEP = 50;
	const WINDOW_MAX = 300;
	const LOAD_MORE_THRESHOLD_PX = 600;

	let visibleCount = $state(INITIAL_WINDOW);
	let bottomClip = $state(0);

	const windowEnd = $derived(Math.max(0, app.rows.length - bottomClip));
	const windowStart = $derived(Math.max(0, windowEnd - visibleCount));
	const windowedRows = $derived(app.rows.slice(windowStart, windowEnd));
	const groupedItems = $derived(groupToolRows(windowedRows));
	const hiddenAbove = $derived(windowStart);
	const hiddenBelow = $derived(app.rows.length - windowEnd);

	// Scroll anchoring for a window change: pin a concrete edge row
	// element + its viewport-relative top before the slice changes,
	// then nudge `scrollTop` by how far it moved once the DOM
	// settles. Works for prepend, clip, and cap-slide alike.
	let pendingAnchorNode: HTMLElement | null = null;
	let pendingAnchorNodeTop = 0;
	// Set while applying the anchor's programmatic scroll so the
	// synthetic scroll event doesn't re-trigger a grow and cascade
	// the whole history in.
	let applyingAnchor = false;

	function isAnchorRow(child: Element): child is HTMLElement {
		return child instanceof HTMLElement && child.hasAttribute('data-transcript-item');
	}

	function edgeRowEl(edge: 'first' | 'last'): HTMLElement | null {
		if (!transcriptEl) {
			return null;
		}
		const children = Array.from(transcriptEl.children).filter(isAnchorRow);
		if (children.length === 0) {
			return null;
		}
		return edge === 'first' ? children[0]! : children[children.length - 1]!;
	}

	function captureScrollAnchor(edge: 'first' | 'last' = 'first'): void {
		const el = edgeRowEl(edge);
		if (el && transcriptEl) {
			pendingAnchorNode = el;
			pendingAnchorNodeTop = el.getBoundingClientRect().top - transcriptEl.getBoundingClientRect().top;
		}
	}

	/** Pull older rows into the window; at the cap, slide instead
	 *  (drop the same count off the off-screen bottom). */
	function growWindowUp(): void {
		if (hiddenAbove <= 0) {
			return;
		}
		const step = Math.min(WINDOW_GROW_STEP, hiddenAbove);
		if (visibleCount + step <= WINDOW_MAX) {
			visibleCount += step;
			return;
		}
		visibleCount = WINDOW_MAX;
		bottomClip += step;
	}

	/** Mirror of `growWindowUp` for a detached bottom edge. */
	function growWindowDown(): void {
		if (hiddenBelow <= 0) {
			return;
		}
		const step = Math.min(WINDOW_GROW_STEP, hiddenBelow);
		bottomClip -= step;
		visibleCount = Math.min(visibleCount + step, WINDOW_MAX);
	}

	function loadOlderRows(): void {
		// Locally-loaded history exhausted but the session has older
		// pages on disk: fetch the next page; the prepend effect
		// expands the window top (or slides at WINDOW_MAX) while the
		// scroll anchor keeps the current row stationary.
		if (hiddenAbove <= 0 && app.hasMoreHistory) {
			captureScrollAnchor('first');
			void app.loadOlderHistory();
			return;
		}
		captureScrollAnchor('first');
		growWindowUp();
	}

	function loadNewerRows(): void {
		captureScrollAnchor('last');
		growWindowDown();
	}

	/** Snap the window back to the live tail and scroll to the
	 *  bottom — the escape hatch from a detached window. */
	function jumpToLatest(): void {
		bottomClip = 0;
		visibleCount = INITIAL_WINDOW;
		pendingAnchorNode = null;
		pinned = true;
		void tick().then(() => {
			if (transcriptEl) {
				transcriptEl.scrollTop = transcriptEl.scrollHeight;
			}
		});
	}

	function onTranscriptScroll(): void {
		const el = transcriptEl;
		if (!el) {
			return;
		}
		const distance = el.scrollHeight - el.scrollTop - el.clientHeight;
		// Only sticky when the window is anchored to the live tail;
		// a detached window's bottom edge is not the latest row.
		pinned = bottomClip === 0 && distance <= PIN_THRESHOLD_PX;
		if (applyingAnchor) {
			return;
		}
		if (el.scrollTop <= LOAD_MORE_THRESHOLD_PX && hiddenAbove > 0) {
			loadOlderRows();
		} else if (distance <= LOAD_MORE_THRESHOLD_PX && hiddenBelow > 0) {
			loadNewerRows();
		}
	}

	// Apply the captured scroll anchor after the windowed slice
	// re-renders.
	$effect(() => {
		void groupedItems;
		if (pendingAnchorNode === null) {
			return;
		}
		const node = pendingAnchorNode;
		const prevTop = pendingAnchorNodeTop;
		pendingAnchorNode = null;
		void tick().then(() => {
			if (!transcriptEl || !node.isConnected) {
				return;
			}
			const newTop = node.getBoundingClientRect().top - transcriptEl.getBoundingClientRect().top;
			const delta = newTop - prevTop;
			if (delta !== 0) {
				applyingAnchor = true;
				transcriptEl.scrollTop += delta;
				requestAnimationFrame(() => {
					applyingAnchor = false;
				});
			}
		});
	});

	let lastRowCount = 0;
	let lastPrependSeq = 0;
	$effect(() => {
		const count = app.rows.length;
		const pSeq = app.prependSeq;
		if (count < lastRowCount) {
			// The transcript was reset (session switch or reconnect
			// re-replay): snap the window back to the tail and re-arm
			// sticky-bottom.
			pinned = true;
			visibleCount = INITIAL_WINDOW;
			bottomClip = 0;
			pendingAnchorNode = null;
			lastRowCount = count;
			lastPrependSeq = pSeq;
			const el = transcriptEl;
			if (el) {
				el.scrollTop = el.scrollHeight;
			}
			return;
		}
		if (pSeq !== lastPrependSeq) {
			// Older history was prepended at index 0: expand the top of
			// the render window to reveal the newly loaded rows (sliding
			// bottomClip only if we exceed WINDOW_MAX), never treating
			// a prepend as a live bottom append.
			const prepended = Math.max(0, count - lastRowCount);
			lastRowCount = count;
			lastPrependSeq = pSeq;
			if (prepended > 0) {
				if (visibleCount + prepended <= WINDOW_MAX) {
					visibleCount += prepended;
				} else {
					const overflow = visibleCount + prepended - WINDOW_MAX;
					visibleCount = WINDOW_MAX;
					bottomClip += overflow;
				}
			}
			return;
		}
		const appended = count - lastRowCount;
		lastRowCount = count;
		const el = transcriptEl;
		if (!el) {
			return;
		}
		if (!pinned) {
			// Reading history: clip new arrivals off the bottom so
			// nothing on screen moves; "Jump to latest" appears.
			if (appended > 0) {
				bottomClip += appended;
			}
			return;
		}
		el.scrollTop = el.scrollHeight;
	});

	/** Session-level reasoning effort choices (mirrors desktop CoderPanel). */
	const reasoningChoices = $derived(app.reasoningChoices);
	const defaultEffort = $derived(app.modelSettings?.reasoning_effort ?? reasoningChoices.defaultLevel);
	const reasoningOptions = $derived(
		app.sessionReasoningEffort !== null && !reasoningChoices.levels.includes(app.sessionReasoningEffort)
			? [...reasoningChoices.levels, app.sessionReasoningEffort]
			: reasoningChoices.levels,
	);
	const defaultSessionModelLabel = $derived.by(() => {
		const settings = app.modelSettings;
		const pick = app.sessionProvider;
		if (pick === null) {
			return shortModel(settings?.resolved_standard_model ?? 'default');
		}
		const slug =
			pick.kind === 'hf'
				? (typeof settings?.standard_model === 'string' && settings.standard_model) ||
					settings?.resolved_standard_model ||
					'default'
				: (typeof app.turnProvider?.standard_model === 'string' && app.turnProvider.standard_model) || 'default';
		return shortModel(slug);
	});

	/** What's left of the provider's plan: its tighter window. */
	const planLeft = $derived.by(() => {
		const plan = app.planUsage;
		const windows = [plan?.primary, plan?.secondary].filter((w) => w !== null && w !== undefined);
		return windows.length === 0 ? null : Math.min(...windows.map((w) => 100 - w.used_percent));
	});
</script>

<div class="session">
	<div class="row session-head">
		<button class="ghost back" onclick={() => app.closeSession()}>←</button>
		{#if editingTitle}
			<input
				bind:this={titleInputEl}
				class="session-title-input"
				bind:value={titleDraft}
				onkeydown={onRenameKeydown}
				onblur={() => void commitRename()}
				enterkeyhint="done"
			/>
		{:else}
			<button class="session-title" title="Rename session" onclick={startRename}>
				<strong>{title || 'Untitled session'}</strong>
			</button>
		{/if}
		{#if app.sessionBashTarget && !editingTitle}
			{@const shell = app.sessionBashTarget}
			<select
				class="session-shell"
				class:pinned={shell.force_host}
				title="Where this session's shell commands run"
				value={shell.force_host ? 'host' : 'auto'}
				onchange={(e) => void app.setSessionForceHost(e.currentTarget.value === 'host')}
			>
				<option value="auto">{shell.force_host ? 'Auto' : `Auto: ${shell.target}`}</option>
				<option value="host">Host</option>
			</select>
		{/if}
		{#if worktreeRoot}
			<button
				class="ghost review-btn"
				title="Review this agent's work against the default branch"
				disabled={app.loadingReview}
				onclick={() => void app.loadReview(worktreeRoot)}>⇄</button
			>
		{/if}
		{#if app.busy}
			<span class="pip live" title="Running"></span>
		{:else if app.awaitingInput}
			<span class="pip" style="background: var(--accent)" title="Input needed"></span>
		{/if}
	</div>

	<!-- One line: provider · model · effort, context use, and what's left
	     on the provider (plan % or $). Tap the meter for the details. -->
	<div class="token-widget">
		<div class="strip">
			{#if app.modelSettings && app.modelSettings.providers.length > 0}
				{@const lock = app.sessionProvider}
				<select
					class="session-provider"
					title="Provider for this session"
					value={lock === null ? '' : lock.kind === 'hf' ? 'hf' : lock.id}
					onchange={(e) => {
						const v = e.currentTarget.value;
						void app.setSessionProvider(v === '' ? null : v === 'hf' ? { kind: 'hf' } : { kind: 'user', id: v });
					}}
				>
					<option value="">{app.providerLabel(app.modelSettings.active_provider)} (workspace)</option>
					<option value="hf">Hugging Face</option>
					{#each app.modelSettings.providers as p (p.id)}
						<option value={p.id}>{p.label || p.id}</option>
					{/each}
				</select>
			{/if}
			{#if app.sessionModelChoices.length > 0}
				<select
					class="session-model"
					title="Model for this session"
					value={app.sessionModel ?? ''}
					onchange={(e) => {
						const v = e.currentTarget.value;
						void app.setSessionModel(v === '' ? null : v);
					}}
				>
					<option value="">default ({defaultSessionModelLabel})</option>
					{#each app.sessionModelChoices as m (m.id)}
						<option value={m.id}>{m.name || shortModel(m.id)}</option>
					{/each}
				</select>
			{:else if app.headerModel}
				<span class="usage-model" title={app.headerModel}>{shortModel(app.headerModel)}</span>
			{/if}
			{#if app.modelSettings && reasoningChoices.sent && reasoningOptions.length > 0}
				<select
					class="session-effort"
					title="Reasoning effort for this session"
					value={app.sessionReasoningEffort ?? ''}
					onchange={(e) => {
						const v = e.currentTarget.value;
						void app.setSessionReasoningEffort(v === '' ? null : v);
					}}
				>
					<option value="">{defaultEffort ? `effort: ${defaultEffort}` : 'effort: default'}</option>
					{#each reasoningOptions as lvl (lvl)}
						<option value={lvl}>{lvl}{reasoningChoices.levels.includes(lvl) ? '' : ' (not sent)'}</option>
					{/each}
				</select>
			{/if}
			{#if app.tokenUsage}
				{@const usage = app.tokenUsage}
				<button
					class="token-bar"
					class:cap-open={capOpen}
					title="{usage.total.toLocaleString()} / {usage.contextWindow.toLocaleString()} tokens — tap for details"
					onclick={toggleCapEditor}
				>
					<div class="token-meter">
						<div class="token-fill" style="width: {Math.min(100, usage.pct)}%"></div>
					</div>
					<span class="token-pct">{usage.pct}%</span>
				</button>
			{/if}
			{#if planLeft !== null}
				<span class="left-badge" class:low={planLeft <= 15} title="Plan left (tighter window)"
					>{Math.round(planLeft)}% plan</span
				>
			{:else if app.creditsLeft !== null}
				<span class="left-badge" class:low={app.creditsLeft < 1} title="OpenRouter credit left"
					>${app.creditsLeft.toFixed(2)}</span
				>
			{/if}
		</div>
		{#if app.tokenUsage}
			{@const usage = app.tokenUsage}
			{#if capOpen}
				{@const ctx = app.contextCap}
				<div class="cap-editor">
					<div class="cap-line">
						<span class="cap-usage">
							{usage.total.toLocaleString()} of {usage.contextWindow.toLocaleString()} tokens{#if usage.cacheScore}&nbsp;·
								⚡{usage.cacheScore} cached{/if}{#if ctx}&nbsp;· <span class="cap-model">{ctx.slug}</span>{/if}
						</span>
					</div>
					<div class="cap-controls">
						<input
							class="cap-input"
							type="number"
							min="0"
							step="10"
							inputmode="numeric"
							placeholder={ctx ? 'model max' : ''}
							bind:value={capDraft}
							onkeydown={onCapKeydown}
							disabled={app.savingProvider}
						/>
						<span class="cap-unit">k</span>
						<button class="ghost" onclick={saveCap} disabled={app.savingProvider}>Save</button>
						{#if ctx?.capK}
							<button
								class="ghost"
								title="Clear the cap (use the model's full window)"
								onclick={() => {
									capOpen = false;
									void app.setContextCap(null);
								}}
								disabled={app.savingProvider}>Clear</button
							>
						{/if}
					</div>
					<p class="muted cap-hint">Cap the context in thousands of tokens. Empty = the model's full window.</p>
				</div>
			{/if}
		{/if}
	</div>

	{#snippet renderRow(row: TranscriptRow)}
		{#if row.kind === 'user'}
			{@const bg = parseBackgroundResult(row.text)}
			{#if bg}
				<details class="bg-result" class:error={bg.status === 'error'} title={whenTitle(row.at)}>
					<summary>
						<span class="bg-kind"
							>{bg.kind === 'process'
								? 'Background process'
								: bg.kind === 'slack'
									? 'Slack reply'
									: 'Sub-agent result'}</span
						>
						{#if bg.id}<span class="bg-id">{bg.id}</span>{/if}
						<span class="bg-status" class:error={bg.status === 'error'}>
							{#if bg.kind === 'process' && bg.exitCode !== null}exit {bg.exitCode}{:else}{bg.status}{/if}
						</span>
					</summary>
					<div class="bg-result-body">
						{#if bg.kind === 'process'}
							<pre class="bg-result-pre">{bg.body}</pre>
						{:else}
							<Markdown text={bg.body} repoUrl={app.repoUrl} />
						{/if}
					</div>
				</details>
			{:else}
				<div
					class="bubble user"
					class:queued={row.queued}
					class:actionable={row.queued || !app.busy}
					title={whenTitle(row.at)}
					role="button"
					tabindex="0"
					onclick={() => toggleActions(row.id)}
					onkeydown={(e) => {
						if (e.key === 'Enter' || e.key === ' ') {
							e.preventDefault();
							toggleActions(row.id);
						}
					}}
				>
					<button
						class="copy-md"
						title="Copy raw markdown"
						onclick={(e) => {
							e.stopPropagation();
							void copyMarkdown(row.id, row.text);
						}}>{copiedMd === row.id ? '✓' : '⧉'}</button
					>
					{#if row.fromCoordinator}<span class="coordinator-tag" title="Sent by the coordinator, not by you"
							>coordinator</span
						>
						<Markdown text={row.text} repoUrl={app.repoUrl} />
					{:else}
						{row.text}
					{/if}
					{#if row.images.length > 0}
						<div class="bubble-images">
							{#each row.images as url, i (i)}
								<!-- svelte-ignore a11y_click_events_have_key_events, a11y_no_noninteractive_element_interactions -->
								<img
									src={url}
									alt="attachment {i + 1}"
									onclick={(e) => {
										e.stopPropagation();
										lightboxUrl = url;
									}}
								/>
							{/each}
						</div>
					{/if}
					{#if row.queued}<span class="queued-tag">queued</span>{/if}
				</div>
				{#if actionsFor === row.id && row.queued}
					<div class="user-actions">
						<button
							class="ghost action-chip"
							onclick={() => unqueue(row.id)}
							title="Pop this queued message back into the composer to edit it">✎ Un-queue</button
						>
						<button
							class="ghost action-chip"
							onclick={() => goNow(row.id)}
							title="Stop the current turn and run this message now">▶ Go now</button
						>
					</div>
				{:else if actionsFor === row.id && !app.busy}
					<div class="user-actions">
						<button
							class="ghost action-chip"
							onclick={() => editAndResend(row.id)}
							title="Drop this message and everything after it; put the text back in the composer"
							>✎ Edit & resend</button
						>
						<button
							class="ghost action-chip"
							onclick={() => replayFrom(row.id)}
							title="Drop this message and everything after it, then re-send the same prompt">↻ Replay</button
						>
					</div>
				{/if}
			{/if}
		{:else if row.kind === 'assistant'}
			{#if row.thinking}
				<details class="thinking" open={row.streaming ?? false}>
					<summary>{row.streaming ? 'Thinking…' : 'Thought'}</summary>
					<div class="thinking-body"><Markdown text={row.thinking} repoUrl={app.repoUrl} /></div>
				</details>
			{/if}
			{#if row.text.trim()}
				<!-- svelte-ignore a11y_click_events_have_key_events, a11y_no_static_element_interactions -->
				<div
					class="bubble assistant"
					title={whenTitle(row.at)}
					onclick={(e) => {
						if ((e.target as HTMLElement).closest('a, button, details, summary')) {
							return;
						}
						assistantActionsFor = assistantActionsFor === row.id ? null : row.id;
					}}
				>
					<button class="copy-md" title="Copy raw markdown" onclick={() => void copyMarkdown(row.id, row.text)}
						>{copiedMd === row.id ? '✓' : '⧉'}</button
					>
					<Markdown text={row.text} repoUrl={app.repoUrl} allowHtmlPreview={true} />
				</div>
				{#if !app.busy && assistantActionsFor === row.id && app.resumeAnchorFor(row.id) !== null}
					<div class="assistant-actions">
						{#if confirmResumeFor === row.id}
							<button class="ghost action-chip danger" onclick={() => void resumeFrom(row.id)}
								>Confirm — drop what follows</button
							>
							<button class="ghost action-chip" onclick={() => (confirmResumeFor = null)}>Cancel</button>
						{:else}
							<button
								class="ghost action-chip"
								title="Re-run this message's tool calls and continue from here"
								onclick={() => (confirmResumeFor = row.id)}>↻ Restart from here</button
							>
						{/if}
					</div>
				{/if}
			{/if}
		{:else if row.kind === 'tool'}
			{@const body = toolBody(row.name, row.args, row.result)}
			{@const workerId = workerSessionId(row.name, row.args, row.result)}
			{@const liveTail = row.status === 'running' ? lastNonEmptyLine(row.liveOutput) : ''}
			{@const dur = formatDuration(row.durationMs)}
			{@const fullKey = `tool:${row.id}`}
			{@const isFull = expandedFull.has(fullKey)}
			<details class="tool" class:error={row.status === 'error'}>
				<summary>
					<span class="pip" class:live={row.status === 'running' || row.bgStatus?.state === 'running'}></span>
					<span class="tool-name">{toolSummary(row.name, row.args)}</span>
					{#if liveTail}<span class="tool-live-line">{liveTail}</span>{/if}
					{#if row.bgStatus?.state === 'running'}<span class="tool-bg">detached · running</span
						>{:else if row.bgStatus?.state === 'exited'}<span class="tool-bg"
							>detached · exit {row.bgStatus.exitCode ?? '?'}</span
						>{:else if row.bgStatus?.state === 'killed'}<span class="tool-bg">detached · killed</span>{/if}
					{#if dur}<span class="tool-dur">{dur}</span>{/if}
					{#if row.status === 'done'}<span class="tool-check">✓</span>{:else if row.status === 'error'}<span
							class="tool-check">✗</span
						>{/if}
				</summary>
				{#if toolInvocation(row.name, row.args)}
					<pre class="tool-invocation">{truncate(toolInvocation(row.name, row.args), 4000)}</pre>
				{/if}
				{#if row.status === 'running' && row.liveOutput}
					<pre class="tool-live-tail">{row.liveOutput}</pre>
				{:else if body?.kind === 'diff'}
					<div class="tool-diff">
						{#if body.find}
							<pre class="diff-old">{isFull ? body.find : truncate(body.find, 400)}</pre>
						{/if}
						{#if body.replace}
							<pre class="diff-new">{isFull ? body.replace : truncate(body.replace, 400)}</pre>
						{/if}
						{#if body.find.length > 400 || body.replace.length > 400}
							<button type="button" class="ghost show-full-btn" onclick={() => toggleFull(fullKey)}
								>{isFull ? 'Show less' : 'Show full diff'}</button
							>
						{/if}
					</div>
				{:else if body?.kind === 'content'}
					<pre class="tool-content">{isFull ? body.text : truncate(body.text, 400)}</pre>
					{#if body.text.length > 400}
						<button type="button" class="ghost show-full-btn" onclick={() => toggleFull(fullKey)}
							>{isFull ? 'Show less' : `Show full (${body.text.length} chars)`}</button
						>
					{/if}
				{:else if row.result}
					{@const preview = toolResultPreview(row.name, row.result)}
					{@const fullText = isFull ? toolResultFull(row.name, row.result) : ''}
					<div class="tool-result-preview">
						{isFull ? fullText : preview}{#if row.bgStatus?.state === 'running'}
							{'\n'}still running…{:else if row.bgStatus?.state === 'exited'}
							{'\n'}exit {row.bgStatus.exitCode ?? '?'}{:else if row.bgStatus?.state === 'killed'}
							{'\n'}killed{/if}
					</div>
					{#if preview.endsWith('...') || row.result.length > 320}
						<button type="button" class="ghost show-full-btn" onclick={() => toggleFull(fullKey)}
							>{isFull ? 'Show less' : 'Show full output'}</button
						>
					{/if}
				{/if}
				{#if row.images.length > 0}
					<div class="tool-images">
						{#each row.images as img, i (img.dataUrl.length + ':' + i)}
							<button type="button" class="tool-image" onclick={() => (lightboxUrl = img.dataUrl)}>
								<img src={img.dataUrl} alt="{img.mime} returned by {row.name} ({i + 1})" />
							</button>
						{/each}
					</div>
				{/if}
				{#if workerId}
					<button
						class="ghost worker-link"
						onclick={(e) => {
							if (e.ctrlKey || e.metaKey) {
								window.open(app.sessionRouteHash(workerId), '_blank');
								return;
							}
							app.openSession(workerId);
						}}
						onauxclick={(e) => {
							if (e.button === 1) {
								window.open(app.sessionRouteHash(workerId), '_blank');
							}
						}}
					>
						→ Open worker session
					</button>
				{/if}
			</details>
		{:else if row.kind === 'ask_user'}
			<div class="ask-user" class:answered={row.answered}>
				{#if !row.answered && app.pendingPrompt?.callId === row.callId}
					{#each app.pendingPrompt.questions as q (q.id)}
						<div class="question">
							<p class="question-text">{q.question}</p>
							<div class="options">
								{#each q.options as opt (opt.id)}
									<button
										type="button"
										class="option"
										class:selected={answers[q.id]?.selected.has(opt.id) ?? false}
										onclick={() => clickOption(q, opt.id)}
									>
										{opt.label}
									</button>
								{/each}
							</div>
							<input
								type="text"
								class="free-text"
								placeholder="Other…"
								value={answers[q.id]?.freeText ?? ''}
								oninput={(e) => {
									const cur = answers[q.id] ?? { selected: new Set(), freeText: '' };
									cur.freeText = (e.target as HTMLInputElement).value;
									answers[q.id] = cur;
									answers = { ...answers };
								}}
								onkeydown={(e) => {
									if (e.key === 'Enter' && app.pendingPrompt?.questions.length === 1) {
										e.preventDefault();
										void submitPrompt();
									}
								}}
							/>
						</div>
					{/each}
					{#if app.pendingPrompt.questions.some((q) => q.multi) || app.pendingPrompt.questions.length > 1 || hasAskUserFreeText}
						<button type="button" class="primary" onclick={submitPrompt}>Submit</button>
					{/if}
				{:else}
					<p class="muted">
						{#if row.answered}Answered{#if row.answerSummary}: {row.answerSummary}{/if}{:else}Waiting for response…{/if}
					</p>
				{/if}
			</div>
		{:else if row.kind === 'diff'}
			{@const diffKey = `diff:${row.id}`}
			{@const isFullDiff = expandedFull.has(diffKey)}
			<details class="diff">
				<summary>{row.files.length} file{row.files.length !== 1 ? 's' : ''} changed</summary>
				{#each row.files as f (f)}
					<div class="diff-file">{f}</div>
				{/each}
				{#if row.diff}
					<pre class="diff-body">{isFullDiff ? row.diff : truncate(row.diff, 1000)}</pre>
					{#if row.diff.length > 1000}
						<button type="button" class="ghost show-full-btn" onclick={() => toggleFull(diffKey)}
							>{isFullDiff ? 'Show less' : `Show full diff (${row.diff.length} chars)`}</button
						>
					{/if}
				{/if}
			</details>
		{:else if row.kind === 'compaction'}
			<div class="compaction">
				{#if row.done}
					<details>
						<summary>Context compacted</summary>
						<div class="compaction-body"><Markdown text={row.summary} repoUrl={app.repoUrl} /></div>
					</details>
				{:else}
					<span class="muted">Compacting context…{compactionProgress(row)}</span>
				{/if}
			</div>
		{:else if row.kind === 'subagent'}
			<div class="subagent" class:finished={row.finished} class:error={row.wasError}>
				<div class="subagent-head">
					<span class="pip" class:live={!row.finished}></span>
					<span>Sub-agent</span>
					{#if row.mode}<span class="subagent-mode">{row.mode}</span>{/if}
					{#if row.detached}<span class="detached">detached</span>{/if}
					{#if row.folder}<span class="muted">in {row.folder}</span>{/if}
					{#if !row.finished && row.liveActivity}
						<span class="subagent-activity">{row.liveActivity}…</span>
					{:else if row.finished}
						<span class="subagent-done">{row.wasError ? '✗' : '✓'}</span>
					{:else}
						<span class="muted">running…</span>
					{/if}
					{#if row.finished && row.tokensUsedEstimate}
						<span class="subagent-tok muted">~{(row.tokensUsedEstimate / 1000).toFixed(1)}k tok</span>
					{/if}
					{#if app.sessions.some((s) => s.id === row.subagentId)}
						<button
							class="ghost worker-link"
							onclick={(e) => {
								if (e.ctrlKey || e.metaKey) {
									window.open(app.sessionRouteHash(row.subagentId), '_blank');
									return;
								}
								app.openSession(row.subagentId);
							}}
							onauxclick={(e) => {
								if (e.button === 1) {
									window.open(app.sessionRouteHash(row.subagentId), '_blank');
								}
							}}>open →</button
						>
					{/if}
				</div>
				{#if row.resultPreview}
					<details class="subagent-preview">
						<summary>Result preview</summary>
						<div class="subagent-preview-body">
							<Markdown text={row.resultPreview} repoUrl={app.repoUrl} />
						</div>
					</details>
				{/if}
			</div>
		{/if}
	{/snippet}

	<div class="transcript" bind:this={transcriptEl} onscroll={onTranscriptScroll}>
		{#if app.olderHistoryError}
			<div class="load-error" role="alert">
				<span>Couldn't load older messages: {app.olderHistoryError}</span>
				<button type="button" class="ghost" onclick={loadOlderRows}>Retry</button>
			</div>
		{:else if hiddenAbove > 0}
			<button type="button" class="load-pill" onclick={loadOlderRows}>
				Load {Math.min(WINDOW_GROW_STEP, hiddenAbove)} older ({hiddenAbove} hidden)
			</button>
		{:else if app.hasMoreHistory}
			<button type="button" class="load-pill" disabled={app.loadingOlder} onclick={loadOlderRows}>
				{app.loadingOlder ? 'Loading…' : 'Load older'}
			</button>
		{/if}
		{#each groupedItems as item (item.kind === 'group' ? 'grp:' + item.id : item.row.kind + item.row.id)}
			{#if item.kind === 'group'}
				<div class="transcript-item" data-transcript-item>
					<details class="tool-group" class:error={item.summary.errors > 0 || item.summary.failedCommands > 0}>
						<summary>
							<span class="pip" class:live={item.summary.running > 0}></span>
							<span class="tool-group-title">{groupHeadline(item.group, item.summary)}</span>
							{#if item.summary.added > 0 || item.summary.removed > 0}
								<span class="tool-group-delta">
									{#if item.summary.added > 0}<span class="delta-add">+{item.summary.added}</span>{/if}
									{#if item.summary.removed > 0}<span class="delta-del">-{item.summary.removed}</span>{/if}
								</span>
							{/if}
							{#if item.summary.errors > 0 || item.summary.failedCommands > 0}
								<span class="tool-group-err">{item.summary.errors + item.summary.failedCommands} err</span>
							{/if}
							{#if item.summary.running === 0 && formatDuration(item.summary.durationMs)}
								<span class="tool-dur">{formatDuration(item.summary.durationMs)}</span>
							{/if}
						</summary>
						<div class="tool-group-body">
							{#each item.rows as member (member.kind + member.id)}
								{@render renderRow(member)}
							{/each}
						</div>
					</details>
				</div>
			{:else}
				<div class="transcript-item" data-transcript-item>
					{@render renderRow(item.row)}
				</div>
			{/if}
		{/each}
		{#if hiddenBelow > 0}
			<button type="button" class="load-pill" onclick={loadNewerRows}>
				Load {Math.min(WINDOW_GROW_STEP, hiddenBelow)} newer ({hiddenBelow} below)
			</button>
			<button type="button" class="jump-latest" onclick={jumpToLatest}>Jump to latest ↓</button>
		{:else if !pinned && app.rows.length > 0}
			<button type="button" class="jump-latest" onclick={jumpToLatest}>Jump to latest ↓</button>
		{/if}
		{#each app.pendingSends.filter((ps) => ps.sessionId === app.activeSession) as ps (ps.id)}
			<div class="pending-send" class:unconfirmed={ps.status !== 'sending'}>
				<div class="pending-text">{ps.text}</div>
				{#if ps.status === 'sending'}
					<div class="pending-status muted">Sending…</div>
				{:else if ps.status === 'unsent'}
					<div class="pending-status">
						Not sent — no connection to the relay. It will be sent <strong>automatically</strong> when the connection is back.
					</div>
					<div class="pending-actions">
						<button class="ghost" onclick={() => navigator.clipboard.writeText(ps.text)}>Copy</button>
						<button class="ghost" onclick={() => void app.resendPending(ps.id)}>Send now</button>
						<button class="ghost" onclick={() => app.dismissPending(ps.id)}>Dismiss</button>
					</div>
				{:else}
					<div class="pending-status">
						Delivery unconfirmed{#if ps.error}&nbsp;<span class="muted">({ps.error})</span>{/if} — the IDE may be asleep or
						offline. The message is <strong>not lost</strong>: it often still arrives when the IDE reconnects, and this
						row disappears once it does.
					</div>
					<div class="pending-actions">
						<button class="ghost" onclick={() => navigator.clipboard.writeText(ps.text)}>Copy</button>
						<button
							class="ghost"
							title="Send again now (if the original also arrives, the coder gets it twice)"
							onclick={() => void app.resendPending(ps.id)}>Resend</button
						>
						<button class="ghost" onclick={() => app.dismissPending(ps.id)}>Dismiss</button>
					</div>
				{/if}
			</div>
		{/each}
		{#if app.rows.length === 0}
			<p class="muted">No messages yet. Send one below.</p>
		{/if}
	</div>

	{#if !app.repoUrl}
		<!-- Precondition debug for #123 autolinks (they need the repo's
		     remote URL from workspace_scm_status): visible only when
		     unmet, with a manual retry — "why aren't my links
		     rendering" should be answerable from the phone. -->
		<div class="link-debug">
			<span>#123 links off — repo URL {app.loadingScm ? 'loading…' : 'not loaded'}</span>
			{#if !app.loadingScm}
				<button class="link-debug-retry" onclick={() => void app.loadScmStatus()}>retry</button>
			{/if}
		</div>
	{/if}

	{#if planStats}
		<div class="plan-strip" class:done={planStats.allDone}>
			<button type="button" class="plan-head" onclick={() => (planOpen = !planOpen)}>
				<span class="plan-count">{planStats.done}/{planStats.total}</span>
				<span class="plan-current">
					{#if planStats.current}
						{planStats.current.content}
					{:else}
						Plan complete
					{/if}
				</span>
				<span class="plan-caret">{planOpen ? '▾' : '▸'}</span>
			</button>
			{#if planOpen}
				<ul class="plan-list">
					{#each app.sessionTodos as item (item.id)}
						<li class="plan-item {item.status}">
							<span class="plan-mark">
								{#if item.status === 'completed'}✓{:else if item.status === 'in_progress'}◉{:else if item.status === 'cancelled'}✕{:else}○{/if}
							</span>
							<span>{item.content}</span>
						</li>
					{/each}
				</ul>
			{/if}
		</div>
	{/if}

	{#if app.pendingRevertRowId}
		<div class="pending-revert-bar" role="status">
			<span>Sending will drop {app.pendingRevertDropCount} row{app.pendingRevertDropCount === 1 ? '' : 's'}.</span>
			<button class="ghost" onclick={() => app.cancelPendingRevert()}>Keep them</button>
		</div>
	{/if}
	{#if app.retryNotice}
		{@const n = app.retryNotice}
		<div class="retry-backoff-bar" role="status">
			<!-- Name the model/provider: with a rotation chain in play,
			     "the provider" is ambiguous — and knowing *which* one
			     is throttling is the whole point of the notice. Short
			     form (owner prefix trimmed) with the full slug on
			     long-press. -->
			{#if n.rotatedTo}
				<span title={n.model}>{shortModel(n.model)}</span> hit {n.status} — trying
				<span title={n.rotatedTo}>{shortModel(n.rotatedTo)}</span>…
			{:else}
				{#if n.status === 0}
					Couldn't reach <span title={n.model}>{shortModel(n.model)}</span>
				{:else}
					<span title={n.model}>{shortModel(n.model)}</span> returned {n.status}
				{/if}
				— retrying in
				{Math.max(0, Math.ceil((n.at + n.delayMs - backoffNow) / 1000))}s (attempt {n.attempt}/{n.maxAttempts})
			{/if}
		</div>
	{/if}
	{#if app.turnError && !app.busy}
		<div class="turn-error" role="alert">
			<span class="turn-error-text">{app.turnError}</span>
			<button class="turn-error-retry" onclick={() => void app.retryLastTurn()}>Retry</button>
		</div>
	{/if}

	{#if attachments.length > 0}
		<div class="attach-row">
			{#each attachments as att, i (att.data_url)}
				<div class="attach-chip">
					<button
						type="button"
						class="attach-preview"
						title="Open image full-size"
						onclick={() => (lightboxUrl = att.data_url)}
					>
						<img src={att.data_url} alt="attachment {i + 1}" />
					</button>
					<button class="attach-x" title="Remove image" onclick={() => removeAttachment(i)}>✕</button>
				</div>
			{/each}
		</div>
	{/if}

	<div class="composer">
		<input
			bind:this={fileInput}
			type="file"
			accept="image/*"
			multiple
			class="attach-input"
			onchange={() => void onFilesPicked()}
		/>
		<button class="attach-btn" title="Attach images" aria-label="Attach images" onclick={() => fileInput?.click()}
			>📷</button
		>
		<textarea
			bind:this={draftEl}
			bind:value={draft}
			onkeydown={onKeydown}
			onpaste={onPaste}
			placeholder="Message the coder"
			rows="1"
		></textarea>
		<!-- Send stays available while a turn runs: the message queues
		     as a steer (`coder_send` → `send_to_as_user`), same as the
		     desktop. Stop is a separate, smaller button next to it. -->
		{#if app.busy}
			<button class="send-btn stop" title="Stop" aria-label="Stop" onclick={() => app.abort()}>
				<svg viewBox="0 0 24 24" width="16" height="16" aria-hidden="true"
					><rect x="6.5" y="6.5" width="11" height="11" rx="2" fill="currentColor" /></svg
				>
			</button>
		{/if}
		<button
			class="send-btn"
			title={app.busy ? 'Queue message' : 'Send'}
			aria-label={app.busy ? 'Queue message' : 'Send'}
			onclick={send}
			disabled={!draft.trim() && attachments.length === 0}
		>
			<svg viewBox="0 0 24 24" width="18" height="18" aria-hidden="true"
				><path
					fill="currentColor"
					d="M3.4 20.4l17.5-7.5c0.8-0.4 0.8-1.5 0-1.9L3.4 3.6c-0.7-0.3-1.5 0.2-1.5 1l0 5.3c0 0.5 0.4 0.9 0.9 1L17 12 2.8 13.1c-0.5 0.1-0.9 0.5-0.9 1l0 5.3c0 0.8 0.8 1.3 1.5 1z"
				/></svg
			>
		</button>
	</div>
</div>

{#if app.review !== null}
	{@const review = app.review}
	{@const sections = diffSections(review.diff)}
	<div class="review-overlay">
		<div class="row review-head">
			<button class="ghost back" onclick={() => app.closeReview()}>←</button>
			<strong class="review-title">
				{#if review.base_ref}
					Review vs {review.base_ref}{#if worktreeBranch}&nbsp;<span class="muted">({worktreeBranch})</span>{/if}
				{:else}
					Review
				{/if}
			</strong>
		</div>
		<div class="review-body">
			{#if review.base_ref === null}
				<p class="muted">
					Nothing to review against — this checkout is on the default branch (or has no remote default).
				</p>
			{:else if review.files.length === 0}
				<p class="muted">No changes vs {review.base_ref}.</p>
			{:else}
				<p class="muted review-summary">
					{review.files.length} file{review.files.length === 1 ? '' : 's'} changed (committed + uncommitted; untracked files
					not shown)
				</p>
				{#each review.files as f (f.path)}
					<details class="review-file">
						<summary>
							<span class="review-file-status {f.status}">{f.status[0]?.toUpperCase()}</span>
							<span class="review-file-path">{f.path}</span>
						</summary>
						{#if sections.has(f.path)}
							<pre class="diff-body">{sections.get(f.path)}</pre>
						{:else}
							<p class="muted review-nodiff">No text diff (binary, rename, or diff truncated at 64 kB).</p>
						{/if}
					</details>
				{/each}
			{/if}
		</div>
	</div>
{/if}

{#if lightboxUrl !== null}
	<!-- svelte-ignore a11y_click_events_have_key_events, a11y_no_static_element_interactions -->
	<div
		class="lightbox-backdrop"
		onclick={() => (lightboxUrl = null)}
		role="dialog"
		aria-modal="true"
		aria-label="Image preview"
		tabindex="-1"
	>
		<img class="lightbox-image" src={lightboxUrl} alt="Tool result at full size" />
		<button type="button" class="lightbox-close" title="Close" onclick={() => (lightboxUrl = null)}>×</button>
	</div>
{/if}

<style>
	.session {
		display: flex;
		flex-direction: column;
		/* dvh tracks the mobile browser chrome collapsing/expanding;
		   vh alone leaves the composer hidden behind the toolbar. */
		height: 100dvh;
		padding: 0.75rem;
		gap: 0.5rem;
	}
	.session-head {
		gap: 0.5rem;
	}
	.back {
		flex: none;
		padding: 0.4rem 0.6rem;
		border: none;
		font-size: 1.1rem;
	}
	.session-provider,
	.session-model,
	.session-effort {
		flex: 0 1 auto;
		min-width: 0;
		max-width: 45%;
		/* As wide as the chosen label, where supported. */
		field-sizing: content;
		font: inherit;
		font-size: 0.78rem;
		color: var(--fg-muted);
		background: var(--bg-elev);
		border: 1px solid var(--border);
		border-radius: var(--radius);
		padding: 0.22rem 0.38rem;
	}
	.session-effort {
		max-width: 34%;
	}
	.session-shell {
		flex: none;
		field-sizing: content;
		font: inherit;
		font-size: 0.75rem;
		color: var(--fg-muted);
		background: var(--bg-elev);
		border: 1px solid var(--border);
		border-radius: var(--radius);
		padding: 0.2rem 0.35rem;
	}
	/* Off the default: the session ignores the dev container. */
	.session-shell.pinned {
		color: var(--fg);
		border-color: var(--accent);
	}
	.session-title {
		flex: 1;
		min-width: 0;
		background: none;
		border: none;
		padding: 0;
		color: inherit;
		text-align: left;
		cursor: text;
	}
	.session-title strong {
		display: block;
		overflow: hidden;
		text-overflow: ellipsis;
		white-space: nowrap;
		font-size: 0.95rem;
	}
	.session-title-input {
		flex: 1;
		min-width: 0;
		font: inherit;
		font-size: 0.95rem;
		font-weight: 600;
		background: var(--bg-elev);
		color: var(--fg);
		border: 1px solid var(--accent);
		border-radius: var(--radius);
		padding: 0.2rem 0.4rem;
	}
	.transcript {
		flex: 1;
		overflow-y: auto;
		display: flex;
		flex-direction: column;
		gap: 0.5rem;
		padding: 0.25rem;
	}
	.transcript-item {
		display: flex;
		flex-direction: column;
		gap: 0.35rem;
	}
	.load-error {
		flex: none;
		display: flex;
		align-items: center;
		justify-content: space-between;
		gap: 0.5rem;
		padding: 0.35rem 0.6rem;
		border: 1px solid var(--danger);
		border-radius: var(--radius);
		background: var(--bg-elev);
		color: var(--danger);
		font-size: 0.78rem;
	}
	.load-pill {
		flex: none;
		align-self: center;
		background: var(--bg-elev);
		border: 1px solid var(--border);
		border-radius: 999px;
		color: var(--fg-muted);
		font-size: 0.8rem;
		padding: 0.4rem 0.9rem;
	}
	.jump-latest {
		position: sticky;
		bottom: 0.25rem;
		flex: none;
		align-self: center;
		background: var(--bg-elev-2);
		border: 1px solid var(--accent);
		border-radius: 999px;
		color: var(--fg);
		font-size: 0.8rem;
		padding: 0.4rem 0.9rem;
		box-shadow: 0 2px 8px rgb(0 0 0 / 40%);
	}
	.bubble {
		padding: 0.5rem 0.7rem;
		border-radius: var(--radius);
		word-break: break-word;
	}
	.bubble.user {
		background: var(--bg-elev-2);
		border: 1px solid var(--border);
		align-self: flex-end;
		max-width: 85%;
		/* User text is plain (not markdown) — keep typed newlines. */
		white-space: pre-wrap;
		/* Anchor for the absolutely-positioned copy button; padding
		   keeps short messages from sliding under it. */
		position: relative;
		padding-right: 2.2rem;
	}
	.bubble.user.queued {
		opacity: 0.6;
	}
	.bubble.user.actionable {
		cursor: pointer;
	}
	.user-actions {
		display: flex;
		gap: 0.4rem;
		justify-content: flex-end;
		margin-top: -0.2rem;
	}
	.action-chip {
		font-size: 0.75rem;
		padding: 0.25rem 0.6rem;
		border: 1px solid var(--border);
		border-radius: 999px;
	}
	.bubble-images {
		display: flex;
		flex-wrap: wrap;
		gap: 0.4rem;
		margin-top: 0.4rem;
	}
	.bubble-images img {
		max-height: 120px;
		max-width: 45%;
		border-radius: 6px;
		border: 1px solid var(--border);
		cursor: zoom-in;
	}
	.queued-tag {
		font-size: 0.7rem;
		margin-left: 0.3rem;
		color: var(--fg-muted);
	}
	/* Coordinator-sent message into a worker: a pill, so the reader
	   can tell its instructions from their own. */
	.coordinator-tag {
		display: inline-block;
		font-size: 0.65rem;
		font-weight: 600;
		letter-spacing: 0.04em;
		text-transform: uppercase;
		padding: 0 0.4rem;
		margin-right: 0.25rem;
		border-radius: 999px;
		background: color-mix(in srgb, var(--accent) 22%, transparent);
		color: var(--accent);
	}
	/* Replies read as the page, as in the IDE's transcript; only the
	   user's own messages are bubbles. */
	.bubble.assistant {
		padding: 0.2rem 2rem 0.2rem 0.1rem;
	}
	.thinking {
		font-size: 0.8rem;
		color: var(--fg-muted);
	}
	.thinking summary {
		cursor: pointer;
		font-style: italic;
	}
	.thinking-body {
		padding: 0.3rem 0 0.3rem 0.65rem;
		border-left: 2px solid var(--border);
		max-height: 16rem;
		overflow-y: auto;
	}
	.bg-result {
		font-size: 0.8rem;
		color: var(--fg-muted);
		background: var(--bg-elev);
		border: 1px solid var(--border);
		border-radius: var(--radius);
		padding: 0.35rem 0.55rem;
	}
	.bg-result.error {
		border-color: color-mix(in srgb, var(--danger) 60%, var(--border));
	}
	.bg-result summary {
		cursor: pointer;
		display: flex;
		align-items: center;
		gap: 0.4rem;
		flex-wrap: wrap;
	}
	.bg-kind {
		font-weight: 600;
		color: var(--fg);
	}
	.bg-id {
		font-family: var(--mono, monospace);
		font-size: 0.72rem;
		color: var(--fg-subtle);
	}
	.bg-status {
		margin-left: auto;
		font-size: 0.7rem;
		padding: 0.05rem 0.4rem;
		border-radius: 999px;
		border: 1px solid var(--border);
		color: var(--ok);
	}
	.bg-status.error {
		color: var(--danger);
		border-color: color-mix(in srgb, var(--danger) 50%, var(--border));
	}
	.bg-result-body {
		margin-top: 0.4rem;
		padding-top: 0.35rem;
		border-top: 1px solid var(--border);
		color: var(--fg);
	}
	.bg-result-pre {
		margin: 0;
		font-family: var(--mono, monospace);
		font-size: 0.75rem;
		white-space: pre-wrap;
		word-break: break-word;
		max-height: 20rem;
		overflow-y: auto;
	}
	.tool-group {
		font-size: 0.8rem;
		color: var(--fg-muted);
		border-left: 2px solid var(--border);
		padding-left: 0.5rem;
	}
	.tool-group.error {
		border-left-color: var(--danger);
	}
	.tool-group > summary {
		cursor: pointer;
		display: flex;
		align-items: center;
		gap: 0.4rem;
		flex-wrap: wrap;
	}
	.tool-group-title {
		font-family: var(--mono, monospace);
		font-size: 0.75rem;
		color: var(--fg);
		overflow: hidden;
		text-overflow: ellipsis;
		white-space: nowrap;
		max-width: 100%;
	}
	.tool-group-delta {
		display: inline-flex;
		gap: 0.25rem;
		font-family: var(--mono, monospace);
		font-size: 0.72rem;
	}
	.delta-add {
		color: var(--ok);
	}
	.delta-del {
		color: var(--danger);
	}
	.tool-group-err {
		font-size: 0.72rem;
		color: var(--danger);
	}
	.tool-group-body {
		display: flex;
		flex-direction: column;
		gap: 0.35rem;
		margin-top: 0.35rem;
		padding-left: 0.25rem;
	}
	.tool-live-line {
		font-family: var(--mono, monospace);
		font-size: 0.7rem;
		color: var(--fg-subtle);
		overflow: hidden;
		text-overflow: ellipsis;
		white-space: nowrap;
		min-width: 0;
		flex: 1 1 auto;
	}
	.tool-live-tail {
		margin: 0.3rem 0 0;
		padding: 0.4rem 0.5rem;
		background: var(--bg-elev);
		border: 1px solid var(--border);
		border-radius: 6px;
		font-family: var(--mono, monospace);
		font-size: 0.72rem;
		white-space: pre-wrap;
		word-break: break-word;
		max-height: 14rem;
		overflow-y: auto;
		color: var(--fg);
	}
	.tool-dur {
		margin-left: auto;
		font-size: 0.7rem;
		font-variant-numeric: tabular-nums;
		color: var(--fg-subtle);
		flex: none;
	}
	.show-full-btn {
		margin-top: 0.25rem;
		font-size: 0.72rem;
		padding: 0.15rem 0.45rem;
		min-height: 0;
	}
	.tool {
		font-size: 0.8rem;
		color: var(--fg-muted);
	}
	.tool summary {
		cursor: pointer;
		display: flex;
		align-items: center;
		gap: 0.4rem;
	}
	.tool.error {
		color: var(--danger);
	}
	.tool-name {
		font-family: var(--mono, monospace);
		font-size: 0.75rem;
		overflow: hidden;
		text-overflow: ellipsis;
		white-space: nowrap;
	}
	.tool-check {
		flex: none;
		font-size: 0.7rem;
	}
	/* Live state of a detached background process (ADR 0075),
	   shown between the tool name and the done/error check. */
	.tool-bg {
		flex: none;
		font-size: 0.65rem;
		opacity: 0.7;
		font-family: var(--mono, monospace);
	}
	.tool-invocation {
		margin: 0.35rem 0 0.25rem;
		padding: 0.4rem 0.5rem;
		background: var(--bg-inset, rgba(127, 127, 127, 0.12));
		border-radius: 6px;
		font-family: var(--font-mono, ui-monospace, monospace);
		font-size: 0.72rem;
		line-height: 1.35;
		white-space: pre-wrap;
		overflow-wrap: anywhere;
	}
	.tool-result-preview {
		font-size: 0.72rem;
		font-family: var(--mono, monospace);
		color: var(--fg);
		margin: 0.25rem 0 0.25rem 1rem;
		padding: 0.25rem 0.4rem;
		background: var(--bg-elev);
		border-radius: var(--radius);
		white-space: pre-wrap;
		word-break: break-word;
		max-height: 120px;
		overflow-y: auto;
	}
	.tool-images {
		display: flex;
		flex-wrap: wrap;
		gap: 6px;
		margin: 0.25rem 0 0.25rem 1rem;
	}
	.tool-image {
		padding: 0;
		border: 1px solid var(--border, #333);
		border-radius: var(--radius);
		background: var(--bg-elev);
		cursor: zoom-in;
		overflow: hidden;
	}
	.tool-image img {
		display: block;
		max-width: 200px;
		max-height: 140px;
		object-fit: contain;
	}
	.lightbox-backdrop {
		position: fixed;
		inset: 0;
		z-index: 90;
		display: flex;
		align-items: center;
		justify-content: center;
		background: rgba(0, 0, 0, 0.75);
	}
	.lightbox-image {
		max-width: 92vw;
		max-height: 92vh;
		object-fit: contain;
		border-radius: var(--radius);
	}
	.lightbox-close {
		position: absolute;
		top: 12px;
		right: 16px;
		border: none;
		background: transparent;
		color: #fff;
		font-size: 24px;
		cursor: pointer;
	}
	.tool-diff {
		margin: 0.25rem 0 0.25rem 1rem;
		display: flex;
		flex-direction: column;
		gap: 1px;
	}
	.diff-old,
	.diff-new {
		font-size: 0.72rem;
		font-family: var(--mono, monospace);
		margin: 0;
		padding: 0.25rem 0.4rem;
		white-space: pre-wrap;
		word-break: break-word;
		max-height: 150px;
		overflow-y: auto;
		border-radius: var(--radius);
	}
	.diff-old {
		background: rgba(248, 81, 73, 0.12);
		border-left: 3px solid #f85149;
		color: #ffa19b;
	}
	.diff-new {
		background: rgba(63, 185, 80, 0.1);
		border-left: 3px solid #3fb950;
		color: #7ee78c;
	}
	.worker-link {
		font-size: 0.75rem;
		padding: 0.2rem 0.6rem;
		margin: 0.25rem 0 0.25rem 1rem;
		border: 1px solid var(--border);
		border-radius: 999px;
		color: var(--accent);
	}
	.subagent .worker-link {
		margin: 0;
	}
	.tool-content {
		font-size: 0.72rem;
		font-family: var(--mono, monospace);
		margin: 0.25rem 0 0.25rem 1rem;
		padding: 0.25rem 0.4rem;
		background: var(--bg-elev);
		border-radius: var(--radius);
		white-space: pre-wrap;
		word-break: break-word;
		max-height: 200px;
		overflow-y: auto;
	}
	.ask-user {
		background: var(--bg-elev);
		border: 1px solid var(--accent);
		border-radius: var(--radius);
		padding: 0.6rem;
		display: flex;
		flex-direction: column;
		gap: 0.5rem;
	}
	.ask-user.answered {
		border-color: var(--border);
		opacity: 0.7;
	}
	.question {
		display: flex;
		flex-direction: column;
		gap: 0.3rem;
	}
	.question-text {
		font-weight: 600;
		margin: 0;
	}
	.options {
		display: flex;
		flex-direction: column;
		gap: 0.25rem;
	}
	.option {
		background: none;
		border: 1px solid var(--border);
		border-radius: var(--radius);
		color: var(--fg);
		cursor: pointer;
		padding: 0.4rem 0.5rem;
		font-size: 0.85rem;
		text-align: left;
	}
	.option.selected {
		border-color: var(--accent);
		background: var(--bg-elev-2);
	}
	.free-text {
		background: var(--bg-elev-2);
		border: 1px solid var(--border);
		border-radius: var(--radius);
		color: var(--fg);
		padding: 0.3rem 0.5rem;
		font-size: 0.85rem;
		font: inherit;
	}
	.diff {
		font-size: 0.8rem;
	}
	.diff summary {
		cursor: pointer;
		color: var(--fg-muted);
	}
	.diff-file {
		font-family: var(--mono, monospace);
		font-size: 0.75rem;
		padding: 0.1rem 0;
	}
	.diff-body {
		font-size: 0.7rem;
		white-space: pre-wrap;
		word-break: break-all;
		margin-top: 0.3rem;
		max-height: 250px;
		overflow-y: auto;
	}
	.pending-revert-bar {
		display: flex;
		align-items: center;
		gap: 0.5rem;
		margin: 0.3rem 0.75rem;
		padding: 0.4rem 0.65rem;
		border: 1px solid var(--warn, #d4a017);
		border-radius: 8px;
		color: var(--warn, #d4a017);
		font-size: 0.8rem;
	}
	.assistant-actions {
		display: flex;
		gap: 0.35rem;
		margin: 0 0.75rem 0.4rem;
	}
	.assistant-actions .danger {
		color: var(--danger, #e5484d);
	}
	.retry-backoff-bar {
		margin: 0.3rem 0.75rem;
		padding: 0.4rem 0.65rem;
		border: 1px solid var(--warn, #d4a017);
		border-radius: 8px;
		color: var(--warn, #d4a017);
		font-size: 0.8rem;
	}
	.strip {
		display: flex;
		align-items: center;
		flex-wrap: wrap;
		gap: 0.4rem;
		padding: 0.25rem 0.5rem;
		min-height: 2rem;
	}
	.usage-model {
		flex: 0 1 auto;
		min-width: 0;
		font-size: 0.75rem;
		color: var(--fg-muted);
		overflow: hidden;
		text-overflow: ellipsis;
		white-space: nowrap;
	}
	.left-badge {
		flex: none;
		font-size: 0.72rem;
		font-variant-numeric: tabular-nums;
		color: var(--fg-muted);
		padding: 0.05rem 0.4rem;
		border: 1px solid var(--border);
		border-radius: 999px;
	}
	.left-badge.low {
		color: var(--warn);
		border-color: var(--warn);
	}
	.token-widget {
		flex: none;
		background: var(--bg-elev);
		border-bottom: 1px solid var(--border);
	}
	.token-bar {
		flex: 1 1 4rem;
		min-width: 3rem;
		min-height: 0;
		display: flex;
		align-items: center;
		gap: 0.4rem;
		padding: 0.25rem 0;
		background: none;
		border: none;
		font: inherit;
		font-size: 0.65rem;
		color: var(--fg-muted);
		cursor: pointer;
		text-align: left;
	}
	.token-bar.cap-open {
		color: var(--fg);
	}
	.cap-editor {
		padding: 0.2rem 0.6rem 0.5rem;
		border-top: 1px solid var(--border);
	}
	.cap-line {
		font-size: 0.7rem;
		color: var(--fg-muted);
		margin-bottom: 0.4rem;
	}
	.cap-model {
		font-family: var(--mono, monospace);
		font-size: 0.65rem;
	}
	.cap-controls {
		display: flex;
		align-items: center;
		gap: 0.4rem;
	}
	.cap-input {
		width: 6rem;
		min-width: 0;
		font: inherit;
		background: var(--bg-elev-2);
		color: var(--fg);
		border: 1px solid var(--border);
		border-radius: var(--radius);
		padding: 0.35rem 0.5rem;
	}
	.cap-unit {
		color: var(--fg-muted);
		font-size: 0.8rem;
	}
	.cap-hint {
		margin: 0.4rem 0 0;
		font-size: 0.7rem;
		line-height: 1.35;
	}
	.token-pct {
		flex: none;
		font-weight: 600;
		font-size: 0.72rem;
		font-variant-numeric: tabular-nums;
	}
	.token-meter {
		flex: 1;
		height: 4px;
		background: var(--border);
		border-radius: 2px;
		overflow: hidden;
	}
	.token-fill {
		height: 100%;
		background: var(--accent);
		border-radius: 2px;
		transition: width 0.3s ease;
	}
	.compaction {
		font-size: 0.8rem;
	}
	.compaction-body {
		margin-top: 0.3rem;
		padding-left: 0.6rem;
		border-left: 2px solid var(--border);
		color: var(--fg-muted);
	}
	.subagent {
		font-size: 0.8rem;
		color: var(--fg-muted);
		display: flex;
		flex-direction: column;
		gap: 0.25rem;
	}
	.subagent.error .subagent-done {
		color: var(--danger);
	}
	.subagent-head {
		display: flex;
		align-items: center;
		flex-wrap: wrap;
		gap: 0.4rem;
	}
	.subagent-mode,
	.subagent .detached {
		font-size: 0.65rem;
		text-transform: uppercase;
		letter-spacing: 0.04em;
		border: 1px solid var(--border);
		border-radius: 999px;
		padding: 0 0.35rem;
	}
	.subagent-activity {
		font-family: var(--mono, monospace);
		font-size: 0.72rem;
		color: var(--accent);
	}
	.subagent-tok {
		font-size: 0.72rem;
		font-variant-numeric: tabular-nums;
	}
	.subagent-preview {
		margin-left: 0.9rem;
		font-size: 0.78rem;
	}
	.subagent-preview > summary {
		cursor: pointer;
		color: var(--fg-subtle);
		font-size: 0.72rem;
	}
	.subagent-preview-body {
		margin-top: 0.25rem;
		padding: 0.35rem 0.55rem;
		border-left: 2px solid var(--border);
		color: var(--fg);
		max-height: 16rem;
		overflow-y: auto;
	}
	.plan-strip {
		flex: none;
		background: var(--bg-elev);
		border: 1px solid var(--border);
		border-radius: var(--radius);
		font-size: 0.8rem;
		overflow: hidden;
	}
	.plan-strip.done {
		border-color: color-mix(in srgb, var(--ok) 45%, var(--border));
	}
	.plan-head {
		width: 100%;
		display: flex;
		align-items: center;
		gap: 0.5rem;
		padding: 0.4rem 0.65rem;
		background: none;
		border: none;
		color: var(--fg);
		font: inherit;
		text-align: left;
		cursor: pointer;
		min-height: 0;
	}
	.plan-count {
		flex: none;
		font-family: var(--mono, monospace);
		font-size: 0.72rem;
		color: var(--accent);
		font-weight: 600;
	}
	.plan-strip.done .plan-count {
		color: var(--ok);
	}
	.plan-current {
		flex: 1;
		min-width: 0;
		overflow: hidden;
		text-overflow: ellipsis;
		white-space: nowrap;
		color: var(--fg-muted);
	}
	.plan-caret {
		flex: none;
		color: var(--fg-subtle);
	}
	.plan-list {
		list-style: none;
		margin: 0;
		padding: 0.25rem 0.65rem 0.5rem;
		border-top: 1px solid var(--border);
		display: flex;
		flex-direction: column;
		gap: 0.25rem;
		max-height: 11rem;
		overflow-y: auto;
	}
	.plan-item {
		display: flex;
		align-items: flex-start;
		gap: 0.4rem;
		font-size: 0.78rem;
		line-height: 1.35;
	}
	.plan-item.completed {
		color: var(--fg-subtle);
		text-decoration: line-through;
	}
	.plan-item.cancelled {
		color: var(--fg-subtle);
		opacity: 0.7;
		text-decoration: line-through;
	}
	.plan-item.in_progress {
		color: var(--fg);
		font-weight: 600;
	}
	.plan-item.in_progress .plan-mark {
		color: var(--accent);
	}
	.plan-item.completed .plan-mark {
		color: var(--ok);
	}
	.plan-mark {
		flex: none;
		width: 1em;
		text-align: center;
	}
	.composer {
		display: flex;
		gap: 0.5rem;
		align-items: flex-end;
		background: var(--bg-elev);
		border: 1px solid var(--border);
		/* Pill: one continuous bubble holding the textarea and the
		   inset send button, Telegram-style. */
		border-radius: 24px;
		padding: 0.4rem 0.4rem 0.4rem 0.9rem;
	}
	.composer:focus-within {
		border-color: var(--accent);
	}
	/* Inset circular send / stop button. */
	.send-btn {
		flex: none;
		width: 40px;
		height: 40px;
		display: grid;
		place-items: center;
		border: none;
		border-radius: 50%;
		background: var(--accent);
		color: var(--accent-fg, #fff);
		padding: 0;
	}
	.send-btn svg {
		/* Optical centering: the paper-plane glyph sits slightly
		   left of its viewBox centre. */
		margin-left: 2px;
	}
	/* Stop sits beside send (a queued steer is the common action
	   mid-turn), so it shrinks and drops to a muted danger tone. */
	.send-btn.stop {
		width: 34px;
		height: 34px;
		background: var(--bg-elev-2);
		color: var(--danger);
		border: 1px solid var(--border);
	}
	.send-btn.stop svg {
		margin-left: 0;
	}
	.send-btn:disabled {
		opacity: 0.45;
	}
	.bubble.assistant {
		position: relative;
	}
	.copy-md {
		position: absolute;
		top: 0.25rem;
		right: 0.25rem;
		padding: 0.1rem 0.4rem;
		font-size: 0.8rem;
		line-height: 1.2;
		background: var(--bg-elev-2);
		color: var(--fg-muted);
		border: 1px solid var(--border);
		border-radius: 6px;
		opacity: 0.55;
	}
	/* With a mouse, copy appears on the message being pointed at. */
	@media (hover: hover) and (pointer: fine) {
		.copy-md {
			min-height: 0;
			opacity: 0;
		}
		.bubble:hover .copy-md,
		.copy-md:focus-visible {
			opacity: 0.8;
		}
	}
	.copy-md:active {
		opacity: 1;
	}
	.attach-row {
		display: flex;
		gap: 0.5rem;
		margin: 0 0.75rem 0.3rem;
		overflow-x: auto;
	}
	.attach-chip {
		position: relative;
		flex: none;
	}
	.attach-preview {
		display: block;
		padding: 0;
		border: 0;
		background: none;
		min-height: 0;
		cursor: pointer;
	}
	.attach-chip img {
		height: 56px;
		width: auto;
		border-radius: 6px;
		border: 1px solid var(--border);
		display: block;
	}
	.attach-x {
		position: absolute;
		top: -6px;
		right: -6px;
		width: 20px;
		height: 20px;
		min-height: 0;
		padding: 0;
		border-radius: 50%;
		background: var(--bg-elev-2);
		border: 1px solid var(--border);
		color: var(--danger);
		font-size: 0.65rem;
		line-height: 1;
	}
	.attach-input {
		display: none;
	}
	.attach-btn {
		flex: none;
		background: none;
		border: none;
		font-size: 1.1rem;
		padding: 0.4rem 0.3rem;
		min-height: 0;
		align-self: flex-end;
	}
	.link-debug {
		display: flex;
		align-items: center;
		gap: 0.6rem;
		margin: 0 0.75rem 0.3rem;
		padding: 0.25rem 0.6rem;
		font-size: 0.72rem;
		color: var(--fg-muted);
		background: var(--bg-elev-1);
		border: 1px dashed var(--border);
		border-radius: var(--radius);
	}
	.link-debug-retry {
		padding: 0.1rem 0.5rem;
		font-size: 0.72rem;
		background: none;
		border: 1px solid var(--border);
		border-radius: 6px;
		color: var(--fg-muted);
		min-height: 0;
	}
	.turn-error {
		display: flex;
		align-items: center;
		gap: 0.6rem;
		margin: 0 0.75rem 0.4rem;
		padding: 0.45rem 0.6rem;
		background: var(--bg-elev-2);
		border: 1px solid var(--danger);
		border-radius: var(--radius);
	}
	.turn-error-text {
		flex: 1;
		color: var(--danger);
		font-size: 0.8rem;
		word-break: break-word;
		display: -webkit-box;
		-webkit-line-clamp: 3;
		-webkit-box-orient: vertical;
		overflow: hidden;
	}
	.turn-error-retry {
		flex-shrink: 0;
		padding: 0.3rem 0.8rem;
		background: var(--danger);
		color: var(--bg);
		border: none;
		border-radius: 6px;
		font-size: 0.85rem;
		font-weight: 600;
	}
	.pending-send {
		align-self: flex-end;
		max-width: 88%;
		background: var(--bg-elev);
		border: 1px dashed var(--border);
		border-radius: var(--radius);
		padding: 0.5rem 0.7rem;
		display: flex;
		flex-direction: column;
		gap: 0.35rem;
	}
	.pending-send.unconfirmed {
		border-color: var(--accent);
	}
	.pending-text {
		white-space: pre-wrap;
		word-break: break-word;
	}
	.pending-status {
		font-size: 0.75rem;
		line-height: 1.35;
	}
	.pending-actions {
		display: flex;
		gap: 0.4rem;
	}
	.pending-actions .ghost {
		padding: 0.25rem 0.6rem;
		font-size: 0.8rem;
	}
	.review-btn {
		flex: none;
		padding: 0.3rem 0.55rem;
		font-size: 0.95rem;
		line-height: 1;
	}
	.review-overlay {
		position: fixed;
		inset: 0;
		z-index: 40;
		display: flex;
		flex-direction: column;
		background: var(--bg);
		padding: 0.75rem;
		padding-top: calc(0.75rem + env(safe-area-inset-top));
		gap: 0.5rem;
	}
	.review-head {
		gap: 0.5rem;
	}
	.review-title {
		flex: 1;
		min-width: 0;
		overflow: hidden;
		text-overflow: ellipsis;
		white-space: nowrap;
		font-size: 0.95rem;
	}
	.review-body {
		flex: 1;
		overflow-y: auto;
		display: flex;
		flex-direction: column;
		gap: 0.4rem;
	}
	.review-summary {
		margin: 0;
		font-size: 0.75rem;
	}
	.review-file {
		background: var(--bg-elev);
		border: 1px solid var(--border);
		border-radius: var(--radius);
		padding: 0.4rem 0.6rem;
	}
	.review-file summary {
		display: flex;
		align-items: center;
		gap: 0.5rem;
		cursor: pointer;
		font-size: 0.8rem;
		font-family: var(--mono, monospace);
	}
	.review-file-path {
		min-width: 0;
		overflow: hidden;
		text-overflow: ellipsis;
		white-space: nowrap;
		direction: rtl;
		text-align: left;
	}
	.review-file-status {
		flex: none;
		font-weight: 700;
		font-size: 0.75rem;
		width: 1.1em;
	}
	.review-file-status.added,
	.review-file-status.untracked {
		color: var(--ok);
	}
	.review-file-status.modified {
		color: var(--accent);
	}
	.review-file-status.deleted {
		color: var(--danger);
	}
	.review-nodiff {
		margin: 0.4rem 0 0;
		font-size: 0.75rem;
	}
	.composer textarea {
		flex: 1;
		min-width: 0;
		resize: none;
		font: inherit;
		background: none;
		color: var(--fg);
		border: none;
		outline: none;
		padding: 0.55rem 0.2rem;
		/* Auto-grows via JS; capped around 9 lines of text. */
		max-height: 11.5em;
	}
</style>
