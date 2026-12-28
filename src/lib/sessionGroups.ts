// Pure sessions-list logic: the one state a row shows, and the section
// that state files it under. Kept apart from the coder store so it can
// be tested without runes.

/** What the store and the summary know about one session. */
export type SessionRowSignals = {
	awaitingInput: boolean;
	running: boolean;
	/** Finished while the user was looking elsewhere. */
	attention: boolean;
	lastError: boolean;
	interrupted: boolean;
	/** The user set the session's last outcome aside. */
	dismissed: boolean;
};

export type SessionRowState = 'awaiting' | 'running' | 'failed' | 'interrupted' | 'finished' | 'idle';

/** Several signals can hold at once (a failed turn also raises
 *  attention); a live turn outranks how the previous one ended, and a
 *  bad ending outranks "finished". A dismissal covers how the last
 *  turn ended, never a live one: an agent waiting on an answer is
 *  blocked whether or not the user wants to hear about it. */
export function sessionRowState(signals: SessionRowSignals): SessionRowState {
	if (signals.awaitingInput) {
		return 'awaiting';
	}
	if (signals.running) {
		return 'running';
	}
	if (signals.dismissed) {
		return 'idle';
	}
	if (signals.lastError) {
		return 'failed';
	}
	if (signals.interrupted) {
		return 'interrupted';
	}
	if (signals.attention) {
		return 'finished';
	}
	return 'idle';
}

export type SessionGroupId = 'needs-you' | 'running' | 'earlier';

export type SessionGroup<T> = {
	id: SessionGroupId;
	title: string;
	items: T[];
};

const GROUP_TITLES: Record<SessionGroupId, string> = {
	'needs-you': 'Needs you',
	running: 'Running',
	earlier: 'Earlier',
};

/** Display order: what is blocked on the user first. */
const GROUP_ORDER: SessionGroupId[] = ['needs-you', 'running', 'earlier'];

export function sessionGroupOf(state: SessionRowState): SessionGroupId {
	if (state === 'running') {
		return 'running';
	}
	return state === 'idle' ? 'earlier' : 'needs-you';
}

/** Split `sessions` into the non-empty groups, in display order.
 *  Items keep their incoming relative order inside each group. */
export function groupSessions<T>(sessions: readonly T[], stateOf: (session: T) => SessionRowState): SessionGroup<T>[] {
	const buckets: Record<SessionGroupId, T[]> = { 'needs-you': [], running: [], earlier: [] };
	for (const session of sessions) {
		buckets[sessionGroupOf(stateOf(session))].push(session);
	}
	return GROUP_ORDER.filter((id) => buckets[id].length > 0).map((id) => ({
		id,
		title: GROUP_TITLES[id],
		items: buckets[id],
	}));
}

/** States a row can be dismissed from. */
export function isDismissable(state: SessionRowState): boolean {
	return state === 'failed' || state === 'interrupted' || state === 'finished';
}

export type SessionDismissal = { id: string; updated_at_ms: number };

/** Dismissals kept at most; the oldest fall off. Sessions outlive
 *  their dismissal harmlessly (they are idle by then or resurface). */
const MAX_DISMISSALS = 500;

/** A dismissal holds until the session is written to again. */
export function isDismissed(
	dismissals: readonly SessionDismissal[],
	session: { id: string; updated_at_ms: number },
): boolean {
	return dismissals.some((entry) => entry.id === session.id && entry.updated_at_ms >= session.updated_at_ms);
}

export function withDismissal(dismissals: readonly SessionDismissal[], session: SessionDismissal): SessionDismissal[] {
	return [
		...dismissals.filter((entry) => entry.id !== session.id),
		{ id: session.id, updated_at_ms: session.updated_at_ms },
	].slice(-MAX_DISMISSALS);
}

export type WorkerChild<T> = {
	session: T;
	state: SessionRowState;
};

export type RolledUpSession<T> = {
	session: T;
	/** State of the parent session on its own, before rolling up workers. */
	ownState: SessionRowState;
	/** Effective display state: rolls up running/awaiting child workers so
	 *  the parent stays in Running / Needs you while its fleet is active. */
	state: SessionRowState;
	/** Workers to surface as chips under this parent row: running, awaiting
	 *  input, or the worker currently open in the coder panel. */
	activeWorkers: WorkerChild<T>[];
	runningWorkerCount: number;
	awaitingWorkerCount: number;
};

/** Fold worker sessions under their parent session when the parent lives
 *  in the same list. Cross-project workers (parent absent from `rows`)
 *  stay top-level so they never become unreachable. */
export function rollupWorkers<T extends { id: string; orchestrator_session_id?: string | null }>(
	rows: readonly { session: T; state: SessionRowState }[],
	visibleSessionId: string | null,
): RolledUpSession<T>[] {
	const ids = new Set(rows.map((row) => row.session.id));
	const childrenByParent = new Map<string, WorkerChild<T>[]>();
	const topLevel: { session: T; state: SessionRowState }[] = [];

	for (const row of rows) {
		const parentId = row.session.orchestrator_session_id ?? null;
		if (parentId !== null && parentId !== row.session.id && ids.has(parentId)) {
			let list = childrenByParent.get(parentId);
			if (!list) {
				list = [];
				childrenByParent.set(parentId, list);
			}
			list.push({ session: row.session, state: row.state });
		} else {
			topLevel.push(row);
		}
	}

	return topLevel.map(({ session, state: ownState }) => {
		const children = childrenByParent.get(session.id) ?? [];
		let runningWorkerCount = 0;
		let awaitingWorkerCount = 0;
		const activeWorkers: WorkerChild<T>[] = [];
		for (const child of children) {
			if (child.state === 'running') {
				runningWorkerCount += 1;
			} else if (child.state === 'awaiting') {
				awaitingWorkerCount += 1;
			}
			if (child.state === 'running' || child.state === 'awaiting' || child.session.id === visibleSessionId) {
				activeWorkers.push(child);
			}
		}
		let state: SessionRowState = ownState;
		if (ownState === 'awaiting' || awaitingWorkerCount > 0) {
			state = 'awaiting';
		} else if (ownState === 'running' || runningWorkerCount > 0) {
			state = 'running';
		}
		return {
			session,
			ownState,
			state,
			activeWorkers,
			runningWorkerCount,
			awaitingWorkerCount,
		};
	});
}
