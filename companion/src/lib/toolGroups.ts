// Tool-call grouping for the companion transcript, mirroring desktop's
// `src/lib/toolGroups.ts`: collapses runs of >= 2 adjacent file ops
// (`read_file`, `edit_file`, `write_file`) or `bash` calls into one
// collapsible summary row. Quiet assistant rows (empty text / thinking
// only) don't break a run.

import type { TranscriptRow } from './app.svelte';

export type ToolGroupKind = 'files' | 'bash';

const GROUP_OF: Record<string, ToolGroupKind> = {
	read_file: 'files',
	edit_file: 'files',
	write_file: 'files',
	bash: 'bash',
};

const MIN_GROUP = 2;

export type FileTouch = {
	path: string;
	added: number;
	removed: number;
	edited: boolean;
	written: boolean;
	read: boolean;
};

export type ToolGroupSummary = {
	calls: number;
	running: number;
	errors: number;
	durationMs: number;
	files: FileTouch[];
	added: number;
	removed: number;
	failedCommands: number;
};

export type TranscriptItem =
	| { kind: 'row'; row: TranscriptRow }
	| { kind: 'group'; id: string; group: ToolGroupKind; rows: TranscriptRow[]; summary: ToolGroupSummary };

function groupOf(row: TranscriptRow): ToolGroupKind | null {
	if (row.kind !== 'tool') {
		return null;
	}
	return GROUP_OF[row.name] ?? null;
}

function isQuietAssistant(row: TranscriptRow): boolean {
	return row.kind === 'assistant' && row.text.trim().length === 0;
}

export function groupToolRows(rows: TranscriptRow[]): TranscriptItem[] {
	const out: TranscriptItem[] = [];
	let i = 0;
	while (i < rows.length) {
		const row = rows[i];
		if (row === undefined) {
			break;
		}
		const kind = groupOf(row);
		if (kind === null) {
			out.push({ kind: 'row', row });
			i++;
			continue;
		}
		let calls = 0;
		let lastCall = i;
		for (let j = i; j < rows.length; j++) {
			const next = rows[j];
			if (next === undefined) {
				break;
			}
			if (groupOf(next) === kind) {
				calls++;
				lastCall = j;
				continue;
			}
			if (!isQuietAssistant(next)) {
				break;
			}
		}
		if (calls < MIN_GROUP) {
			out.push({ kind: 'row', row });
			i++;
			continue;
		}
		const members = rows.slice(i, lastCall + 1);
		out.push({ kind: 'group', id: row.id, group: kind, rows: members, summary: summarize(members) });
		i = lastCall + 1;
	}
	return out;
}

function parseJsonObject(raw: string): Record<string, unknown> | null {
	if (!raw) {
		return null;
	}
	try {
		const parsed: unknown = JSON.parse(raw);
		if (typeof parsed === 'object' && parsed !== null && !Array.isArray(parsed)) {
			return { ...parsed };
		}
	} catch {
		// Unparseable payload.
	}
	return null;
}

function stringField(obj: Record<string, unknown> | null, key: string): string | null {
	const v = obj?.[key];
	return typeof v === 'string' ? v : null;
}

function toLines(text: string): string[] {
	return text.length === 0 ? [] : text.split('\n');
}

export function lineCount(text: string): number {
	if (text.length === 0) {
		return 0;
	}
	return text.split('\n').length - (text.endsWith('\n') ? 1 : 0);
}

export function editDelta(find: string, replace: string): { added: number; removed: number } {
	const before = toLines(find);
	const after = toLines(replace);
	let start = 0;
	while (start < before.length && start < after.length && before[start] === after[start]) {
		start++;
	}
	let end = 0;
	while (
		end < before.length - start &&
		end < after.length - start &&
		before[before.length - 1 - end] === after[after.length - 1 - end]
	) {
		end++;
	}
	return { added: after.length - start - end, removed: before.length - start - end };
}

function summarize(rows: TranscriptRow[]): ToolGroupSummary {
	const summary: ToolGroupSummary = {
		calls: 0,
		running: 0,
		errors: 0,
		durationMs: 0,
		files: [],
		added: 0,
		removed: 0,
		failedCommands: 0,
	};
	const byPath = new Map<string, FileTouch>();
	for (const row of rows) {
		if (row.kind !== 'tool') {
			continue;
		}
		summary.calls++;
		if (row.status === 'running') {
			summary.running++;
		} else {
			summary.durationMs += row.durationMs ?? 0;
		}
		if (row.status === 'error') {
			summary.errors++;
		}
		if (row.name === 'bash') {
			if (row.status === 'done') {
				const resObj = parseJsonObject(row.result);
				const exitCode = resObj?.['exit_code'];
				if (typeof exitCode === 'number' && exitCode !== 0) {
					summary.failedCommands++;
				}
			}
			continue;
		}
		const args = parseJsonObject(row.args);
		const path = stringField(args, 'path');
		if (path === null) {
			continue;
		}
		let touch = byPath.get(path);
		if (touch === undefined) {
			touch = { path, added: 0, removed: 0, edited: false, written: false, read: false };
			byPath.set(path, touch);
			summary.files.push(touch);
		}
		if (row.name === 'read_file') {
			touch.read = true;
			continue;
		}
		if (row.status !== 'done') {
			continue;
		}
		const delta =
			row.name === 'edit_file'
				? editDelta(stringField(args, 'find') ?? '', stringField(args, 'replace') ?? '')
				: { added: lineCount(stringField(args, 'content') ?? ''), removed: 0 };
		touch.added += delta.added;
		touch.removed += delta.removed;
		summary.added += delta.added;
		summary.removed += delta.removed;
		if (row.name === 'edit_file') {
			touch.edited = true;
		} else {
			touch.written = true;
		}
	}
	return summary;
}
