import { describe, expect, it } from 'vitest';
import type { TranscriptRow } from './app.svelte';
import { parseBackgroundResult } from './backgroundResult';
import { groupToolRows } from './toolGroups';

function toolRow(
	id: string,
	name: string,
	args: Record<string, unknown>,
	overrides: Partial<Extract<TranscriptRow, { kind: 'tool' }>> = {},
): TranscriptRow {
	return {
		kind: 'tool',
		id,
		name,
		args: JSON.stringify(args),
		result: '{}',
		images: [],
		status: 'done',
		bgStatus: null,
		...overrides,
	};
}

describe('companion groupToolRows', () => {
	it('keeps a single tool call ungrouped and folds runs of 2+ file tools across quiet assistants', () => {
		const rows: TranscriptRow[] = [
			toolRow('t1', 'read_file', { path: 'src/a.ts' }),
			{ kind: 'assistant', id: 'a1', text: 'Checking.', thinking: '' },
			toolRow('t2', 'read_file', { path: 'src/a.ts' }, { durationMs: 120 }),
			{ kind: 'assistant', id: 'a2', text: '', thinking: 'hmm' },
			toolRow(
				't3',
				'edit_file',
				{ path: 'src/a.ts', find: 'old1\nold2', replace: 'old1\nnew2\nnew3' },
				{ durationMs: 80 },
			),
		];
		const items = groupToolRows(rows);
		expect(items).toHaveLength(3);
		expect(items[0]?.kind).toBe('row');
		expect(items[1]?.kind).toBe('row');
		const grp = items[2];
		expect(grp?.kind).toBe('group');
		if (grp?.kind === 'group') {
			expect(grp.group).toBe('files');
			expect(grp.summary.calls).toBe(2);
			expect(grp.summary.added).toBe(2);
			expect(grp.summary.removed).toBe(1);
			expect(grp.summary.durationMs).toBe(200);
			expect(grp.summary.files.map((f) => f.path)).toEqual(['src/a.ts']);
		}
	});

	it('groups adjacent bash calls and counts non-zero exit codes', () => {
		const rows: TranscriptRow[] = [
			toolRow('b1', 'bash', { cmd: 'echo ok' }, { result: JSON.stringify({ exit_code: 0 }) }),
			toolRow('b2', 'bash', { cmd: 'false' }, { result: JSON.stringify({ exit_code: 1 }) }),
		];
		const items = groupToolRows(rows);
		expect(items).toHaveLength(1);
		const grp = items[0];
		expect(grp?.kind).toBe('group');
		if (grp?.kind === 'group') {
			expect(grp.group).toBe('bash');
			expect(grp.summary.calls).toBe(2);
			expect(grp.summary.failedCommands).toBe(1);
		}
	});
});

describe('companion parseBackgroundResult', () => {
	it('parses process and subagent background results and ignores plain text', () => {
		const proc = parseBackgroundResult(
			'<background_result kind="process" id="bg_1" status="done" exit_code="0">\nall green\n</background_result>',
		);
		expect(proc).toEqual({
			kind: 'process',
			id: 'bg_1',
			status: 'done',
			exitCode: '0',
			body: 'all green',
		});

		const sub = parseBackgroundResult(
			'<background_result kind="subagent" id="sub-1" status="error">\n## Summary\nfailed\n</background_result>',
		);
		expect(sub).toEqual({
			kind: 'subagent',
			id: 'sub-1',
			status: 'error',
			exitCode: null,
			body: '## Summary\nfailed',
		});

		expect(parseBackgroundResult('normal user prompt')).toBeNull();
	});
});
