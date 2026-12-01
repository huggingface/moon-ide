import { describe, expect, it } from 'vitest';

import {
	CoderPanelState,
	renderPromptWithAttachments,
	stripBackendContext,
	type TerminalAttachment,
} from './coder.svelte';
import type { CoderSessionSummary } from './protocol';

const PARENT = '/repo';
const WORKTREE = '/repo/.worktrees/agent-abc';

function summary(id: string, worktreeRoot: string | null): CoderSessionSummary {
	return {
		id,
		title: id,
		created_at_ms: 0,
		updated_at_ms: 0,
		worktree_root: worktreeRoot,
	};
}

describe('folder-bar agent-status rollups (ADR 0028)', () => {
	it('keeps a worktree session off the parent row and on the worktree row', () => {
		const coder = new CoderPanelState();
		const bucket = coder.bucketFor(PARENT);
		bucket.sessions = [summary('wt-session', WORKTREE)];

		const session = coder.sessionStateFor(PARENT, 'wt-session');
		session.busy = true;
		session.awaitingInput = true;
		session.attentionPending = true;

		expect(coder.busyForFolder(PARENT)).toBe(false);
		expect(coder.awaitingInputForFolder(PARENT)).toBe(false);
		expect(coder.attentionPendingForFolder(PARENT)).toBe(false);

		expect(coder.busyForWorktree(PARENT, WORKTREE)).toBe(true);
		expect(coder.awaitingInputForWorktree(PARENT, WORKTREE)).toBe(true);
		expect(coder.attentionPendingForWorktree(PARENT, WORKTREE)).toBe(true);
	});

	it('shows a session whose worktree was removed on the parent row', () => {
		const coder = new CoderPanelState();
		const bucket = coder.bucketFor(PARENT);
		bucket.sessions = [summary('wt-session', WORKTREE)];
		coder.sessionStateFor(PARENT, 'wt-session').busy = true;

		expect(coder.busyForFolder(PARENT, new Set([WORKTREE]))).toBe(false);
		expect(coder.busyForFolder(PARENT, new Set())).toBe(true);
	});

	it('shows parent-rooted sessions on the parent row only', () => {
		const coder = new CoderPanelState();
		const bucket = coder.bucketFor(PARENT);
		bucket.sessions = [summary('main-session', null)];

		const session = coder.sessionStateFor(PARENT, 'main-session');
		session.busy = true;
		session.awaitingInput = true;
		session.attentionPending = true;

		expect(coder.busyForFolder(PARENT)).toBe(true);
		expect(coder.awaitingInputForFolder(PARENT)).toBe(true);
		expect(coder.attentionPendingForFolder(PARENT)).toBe(true);

		expect(coder.busyForWorktree(PARENT, WORKTREE)).toBe(false);
		expect(coder.awaitingInputForWorktree(PARENT, WORKTREE)).toBe(false);
		expect(coder.attentionPendingForWorktree(PARENT, WORKTREE)).toBe(false);
	});

	it('shows both glyphs when both contexts have sessions in the same state', () => {
		const coder = new CoderPanelState();
		const bucket = coder.bucketFor(PARENT);
		bucket.sessions = [summary('main-session', null), summary('wt-session', WORKTREE)];

		coder.sessionStateFor(PARENT, 'main-session').busy = true;
		coder.sessionStateFor(PARENT, 'wt-session').busy = true;

		expect(coder.busyForFolder(PARENT)).toBe(true);
		expect(coder.busyForWorktree(PARENT, WORKTREE)).toBe(true);
	});

	it('falls back to activeSession when the sessions list has not loaded', () => {
		const coder = new CoderPanelState();
		const session = coder.sessionStateFor(PARENT, 'wt-session');
		session.activeSession = summary('wt-session', WORKTREE);
		session.busy = true;

		expect(coder.busyForFolder(PARENT)).toBe(false);
		expect(coder.busyForWorktree(PARENT, WORKTREE)).toBe(true);
	});

	it("switching to the parent doesn't clear a worktree session's finished marker", () => {
		const coder = new CoderPanelState();
		const bucket = coder.bucketFor(PARENT);
		bucket.sessions = [summary('main-session', null), summary('wt-session', WORKTREE)];
		bucket.visibleSessionId = 'wt-session';
		bucket.view = 'session';
		coder.sessionStateFor(PARENT, 'wt-session').attentionPending = true;

		coder.setActiveFolder(PARENT, PARENT);
		expect(coder.attentionPendingForWorktree(PARENT, WORKTREE)).toBe(true);

		coder.setActiveFolder(PARENT, WORKTREE);
		expect(coder.attentionPendingForWorktree(PARENT, WORKTREE)).toBe(false);
	});

	it('stays lit while a background sub-agent runs after the turn ended (ADR 0091)', () => {
		const coder = new CoderPanelState();
		coder.bucketFor(PARENT).sessions = [summary('main-session', null)];
		const session = coder.sessionStateFor(PARENT, 'main-session');
		const sub = {
			id: 'sub-1',
			toolCallId: 'call-1',
			targetFolder: PARENT,
			mode: 'research' as const,
			status: 'running' as const,
			resultPreview: null,
			tokensUsedEstimate: 0,
			subSessionId: null,
			worktreeRoot: null,
			worker: false,
			detached: true,
		};
		session.subagentSummaries = new Map([['call-1', sub]]);

		expect(coder.busyForFolder(PARENT)).toBe(true);
		expect(coder.bucketFor(PARENT).isSessionRunning('main-session')).toBe(true);

		session.subagentSummaries = new Map([['call-1', { ...sub, status: 'done' as const }]]);
		expect(coder.busyForFolder(PARENT)).toBe(false);

		session.subagentSummaries = new Map([['call-1', { ...sub, worker: true }]]);
		expect(coder.busyForFolder(PARENT)).toBe(false);
	});
});

function terminalAttachment(overrides: Partial<TerminalAttachment> = {}): TerminalAttachment {
	return {
		kind: 'terminal',
		id: 'att-1',
		token: '@terminal:moon-ide',
		text: 'error: address already in use',
		label: 'moon-ide',
		lineCount: 1,
		terminalId: 'stream-abc',
		...overrides,
	};
}

describe('terminal attachments carry their source terminal (ADR 0048)', () => {
	it('names the terminal so the model can re-read it with read_terminal', () => {
		const out = renderPromptWithAttachments('why?', [], [terminalAttachment()]);
		expect(out).toContain('terminal_id="stream-abc"');
		expect(out).toContain('<terminal_output token="@terminal:moon-ide" label="moon-ide"');
	});

	it('omits the attribute rather than emitting an empty one when the terminal is unknown', () => {
		const out = renderPromptWithAttachments('why?', [], [terminalAttachment({ terminalId: null })]);
		expect(out).not.toContain('terminal_id');
		expect(out).toContain('<terminal_output token="@terminal:moon-ide" label="moon-ide">');
	});
});

describe('coordinatorBehind', () => {
	it('names the coordinator when only its workers run in a folder', () => {
		const coder = new CoderPanelState();
		coder.bucketFor('/coord').sessions = [{ ...summary('coord', null), title: 'Fleet' }];
		const coordinator = coder.sessionStateFor('/coord', 'coord');
		coordinator.subagentSummaries = new Map([
			[
				'call-1',
				{
					id: 'worker-1',
					toolCallId: 'call-1',
					targetFolder: PARENT,
					mode: 'agent',
					status: 'running',
					resultPreview: null,
					tokensUsedEstimate: 0,
					subSessionId: null,
					worktreeRoot: null,
					worker: true,
					detached: false,
				},
			],
		]);
		coder.sessionStateFor(PARENT, 'worker-1').busy = true;
		expect(coder.coordinatorBehind(PARENT, null, 'working')).toBe('Fleet');

		coder.sessionStateFor(PARENT, 'mine').busy = true;
		expect(coder.coordinatorBehind(PARENT, null, 'working')).toBeNull();
	});
});

describe('stripBackendContext', () => {
	const terminals = '<open_terminals>\n- `t1` — host shell in `/proj` (running)\n</open_terminals>';

	it('removes a context block that only held the terminal list', () => {
		expect(stripBackendContext(`fix it\n\n<context>\n${terminals}\n</context>`)).toBe('fix it');
		expect(stripBackendContext(`<context>\n${terminals}\n</context>`)).toBe('');
	});

	it('keeps the attachments the user added', () => {
		const selection = '<code_selection path="a.rs" lines="1">\nfn a() {}\n</code_selection>';
		expect(stripBackendContext(`why?\n\n<context>\n${selection}\n${terminals}\n</context>`)).toBe(
			`why?\n\n<context>\n${selection}\n</context>`,
		);
	});

	it('removes the time element too', () => {
		const time = '<time>2026-05-21 09:14 +02:00 (Thu), 2 days since the previous message</time>';
		expect(stripBackendContext(`back\n\n<context>\n${time}\n${terminals}\n</context>`)).toBe('back');
	});

	it('leaves other prompts alone', () => {
		expect(stripBackendContext('plain')).toBe('plain');
	});
});
