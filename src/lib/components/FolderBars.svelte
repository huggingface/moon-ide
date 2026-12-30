<script lang="ts">
	import { SvelteSet } from 'svelte/reactivity';
	import { coder } from '../coder.svelte';
	import type { WorkspaceFolder } from '../protocol';
	import { projectCompose, projectComposeStateLabel } from '../projectCompose.svelte';
	import { workspace } from '../state.svelte';
	import BranchIcon from './icons/BranchIcon.svelte';
	import ChevronDownIcon from './icons/ChevronDownIcon.svelte';
	import ChevronRightIcon from './icons/ChevronRightIcon.svelte';
	import CloseIcon from './icons/CloseIcon.svelte';
	import SpinnerIcon from './icons/SpinnerIcon.svelte';
	import ContainerIcon from './icons/ContainerIcon.svelte';
	import MergeIcon from './icons/MergeIcon.svelte';
	import QuestionBubbleIcon from './icons/QuestionBubbleIcon.svelte';
	import CoordinatorIcon from './icons/CoordinatorIcon.svelte';
	import SparklesIcon from './icons/SparklesIcon.svelte';
	import ProjectComposePopover from './ProjectComposePopover.svelte';
	import ContextMenu from './ContextMenu.svelte';
	import type { ContextMenuItem } from './contextMenu';

	// Stacked folder bars — one row per folder bound into the workspace
	// — plus an `+ Add folder` row at the bottom. Click a bar to make
	// it active, hover for the `×` (remove) button, click the `+` to
	// pick another folder.
	//
	// Each row exposes three passive readouts about the folder:
	//
	// - **Agent-state glyph** — an AI sparkle (or question bubble)
	//   rendered right after the folder name. Three states, in
	//   precedence order:
	//     - **Needs input**: a question-bubble glyph while a turn
	//       in the folder is parked on an `ask_user` prompt,
	//       waiting for the human to answer. Takes precedence over
	//       the running pulse — the turn is technically still in
	//       flight, but it isn't *working*, it's blocked on the
	//       user, and "answer me" is the more actionable signal.
	//       A gentle pulse on the accent hue earns the attention
	//       without the urgency of an error.
	//     - **Running**: pulsing accent-coloured sparkle while a
	//       turn is in flight (and not parked) for the folder
	//       (drives attention through motion).
	//     - **Finished, not seen**: static amber sparkle after
	//       a turn ends while the user wasn't following that
	//       session, persisting until the user opens it. Lets a
	//       user juggling background agents see "this one's done,
	//       look at it" without missing the completion. Cleared
	//       when the finished session becomes visible (folder
	//       switch / session pick via `coder.setActiveFolder` /
	//       `coder.openSession`).
	//   Sits in the same per-row column as the git badges so it
	//   doesn't push the name around. Reads through
	//   `coder.awaitingInputForFolder`, `coder.busyForFolder` and
	//   `coder.attentionPendingForFolder` (or their
	//   `*ForWorktree` counterparts on a worktree row — ADR 0028)
	//   so the glyph tracks the bucket's reactive `$state`. A
	//   worktree session's state shows on the worktree row only,
	//   never on the parent row.
	// - **Git change badges** (`+N ~N -N`) — added / modified /
	//   deleted counts pulled from the per-folder
	//   `gitChangeSummaries` map. Refreshed on workspace hydrate,
	//   on every active-folder `refreshGitStatus` pass, and on
	//   coder `tool_result` events so an agent in folder A
	//   modifying folder B is visible from B's bar without B
	//   becoming active.
	// - **Container indicator** — when the folder ships a
	//   `docker-compose.yml`, a small container glyph reflects the
	//   project's compose state (running / failed / paused / …).
	//   Click opens a per-folder popover with start/stop/rebuild.
	//   Folders without compose get a placeholder so the row
	//   layout doesn't shift across folders.
	//
	// The active row's chevron points down (`▾`) and the file tree
	// renders directly underneath the bar in `Sidebar.svelte`. Inactive
	// rows show `▸` and are header-only.

	// Shortcut hint shown in the `+ Add folder` button's tooltip.
	// Same `⌘` vs `Ctrl` heuristic as the Welcome screen.
	const isMac =
		typeof navigator !== 'undefined' && /Mac|iPhone|iPad|iPod/.test(navigator.platform || navigator.userAgent);
	const addFolderTitle = isMac ? 'Add folder (⌘+Shift+A)' : 'Add folder (Ctrl+Shift+A)';

	type Props = {
		onPickFolder: () => void | Promise<void>;
	};
	let { onPickFolder }: Props = $props();

	const folders = $derived(workspace.workspace?.folders ?? []);
	const activePath = $derived(workspace.activeFolderPath);

	// Projects whose worktree rows are collapsed in the sidebar.
	// Local UI state: clicking a project's chevron (or its collapsed
	// worktree badge, or its context menu) toggles membership.
	const collapsedProjects = new SvelteSet<string>();

	function toggleWorktrees(parentPath: string) {
		if (collapsedProjects.has(parentPath)) {
			collapsedProjects.delete(parentPath);
		} else {
			collapsedProjects.add(parentPath);
		}
	}

	// Auto-expand a collapsed project when navigation activates one of
	// its worktrees (e.g. from a session's branch chip or opening a PR).
	// Tracks `lastActivePath` so manually collapsing while a worktree is
	// already active stays collapsed.
	let lastActivePath: string | null = null;
	$effect(() => {
		const next = activePath;
		if (next === lastActivePath) {
			return;
		}
		lastActivePath = next;
		if (next === null) {
			return;
		}
		const active = folders.find((f) => f.path === next);
		if (active?.origin.kind === 'worktree' && collapsedProjects.has(active.origin.parentPath)) {
			collapsedProjects.delete(active.origin.parentPath);
		}
	});

	// One rendered row. Worktree-backed coder sessions (ADR 0028)
	// bind their checkout as a folder; we render those nested
	// (`depth: 1`) directly under the parent they branched from, with
	// the branch as the row label instead of the directory basename.
	type FolderRow = {
		folder: WorkspaceFolder;
		branch: string | null;
		depth: number;
		worktreeCount: number;
		hasActiveHiddenWorktree: boolean;
	};

	const childrenByParent = $derived.by((): Map<string, WorkspaceFolder[]> => {
		const map = new Map<string, WorkspaceFolder[]>();
		for (const f of folders) {
			if (f.origin.kind === 'worktree') {
				const list = map.get(f.origin.parentPath) ?? [];
				list.push(f);
				map.set(f.origin.parentPath, list);
			}
		}
		return map;
	});

	const orderedFolders = $derived.by((): FolderRow[] => {
		const all = folders;
		const rows: FolderRow[] = [];
		for (const f of all) {
			if (f.origin.kind === 'worktree') {
				continue; // emitted under its parent below
			}
			const children = childrenByParent.get(f.path) ?? [];
			const isCollapsed = children.length > 0 && collapsedProjects.has(f.path);
			rows.push({
				folder: f,
				branch: null,
				depth: 0,
				worktreeCount: children.length,
				hasActiveHiddenWorktree: isCollapsed && children.some((child) => child.path === activePath),
			});
			if (!isCollapsed) {
				for (const child of children) {
					rows.push({
						folder: child,
						branch: child.origin.kind === 'worktree' ? child.origin.branch : null,
						depth: 1,
						worktreeCount: 0,
						hasActiveHiddenWorktree: false,
					});
				}
			}
		}
		// Orphan worktrees (parent not bound — shouldn't happen, but a
		// stale snapshot could) surface at top level so they're never
		// lost off-screen.
		for (const f of all) {
			const origin = f.origin;
			if (origin.kind === 'worktree' && !all.some((p) => p.path === origin.parentPath)) {
				rows.push({
					folder: f,
					branch: origin.branch,
					depth: 0,
					worktreeCount: 0,
					hasActiveHiddenWorktree: false,
				});
			}
		}
		return rows;
	});

	// Worktrees that currently have a visible row: sessions in removed
	// or collapsed worktrees roll their agent-state glyph up onto the
	// parent project's row so hidden work stays visible.
	const visibleWorktrees = $derived(
		new Set(orderedFolders.filter((row) => row.depth > 0).map((row) => row.folder.path)),
	);

	// Reordering projects: drag a project's bar onto another (it goes
	// before that one, or after when dropped on its lower half), or
	// right-click it for Move up / down. Worktree rows aren't moved on
	// their own; they always sit under their project.
	const projects = $derived(orderedFolders.filter((row) => row.depth === 0).map((row) => row.folder.path));
	let dragging = $state<string | null>(null);
	let dropTarget = $state<{ path: string; after: boolean } | null>(null);
	let menu = $state<{
		items: ContextMenuItem[];
		anchor: { left: number; top: number; width: number; height: number };
	} | null>(null);

	/** Where a project dropped relative to `path` lands: before the
	 *  project after `path` (or the end) when `after`. */
	function beforeFor(path: string, after: boolean): string | null {
		if (!after) {
			return path;
		}
		const index = projects.indexOf(path);
		return projects[index + 1] ?? null;
	}

	function onDragStart(event: DragEvent, path: string) {
		dragging = path;
		event.dataTransfer?.setData('text/x-moon-project', path);
		if (event.dataTransfer) {
			event.dataTransfer.effectAllowed = 'move';
		}
	}

	function onDragOver(event: DragEvent, path: string) {
		if (dragging === null || dragging === path) {
			dropTarget = null;
			return;
		}
		event.preventDefault();
		const target = event.currentTarget;
		if (!(target instanceof HTMLElement)) {
			return;
		}
		const rect = target.getBoundingClientRect();
		dropTarget = { path, after: event.clientY > rect.top + rect.height / 2 };
	}

	function onDrop(event: DragEvent) {
		event.preventDefault();
		const moving = dragging;
		const target = dropTarget;
		dragging = null;
		dropTarget = null;
		if (moving === null || target === null) {
			return;
		}
		void workspace.moveFolder(moving, beforeFor(target.path, target.after));
	}

	function onDragEnd() {
		dragging = null;
		dropTarget = null;
	}

	function openProjectMenu(event: MouseEvent, path: string) {
		event.preventDefault();
		const index = projects.indexOf(path);
		const worktreeCount = worktreesOf(path);
		menu = {
			anchor: { left: event.clientX, top: event.clientY, width: 0, height: 0 },
			items: [
				{
					id: 'up',
					label: 'Move up',
					disabled: index <= 0,
					onSelect: () => void workspace.moveFolder(path, projects[index - 1] ?? null),
				},
				{
					id: 'down',
					label: 'Move down',
					disabled: index < 0 || index >= projects.length - 1,
					onSelect: () => void workspace.moveFolder(path, projects[index + 2] ?? null),
				},
				...(worktreeCount > 0
					? [
							{
								id: 'toggle-worktrees',
								label: collapsedProjects.has(path)
									? `Expand worktrees (${worktreeCount})`
									: `Collapse worktrees (${worktreeCount})`,
								onSelect: () => toggleWorktrees(path),
							},
						]
					: []),
				{
					id: 'close-worktrees',
					label: worktreeCount > 0 ? `Close all worktrees (${worktreeCount})` : 'Close all worktrees',
					kind: 'danger',
					disabled: worktreeCount === 0,
					onSelect: () => void workspace.discardAllWorktrees(path),
				},
			],
		};
	}

	function worktreesOf(parentPath: string): number {
		return folders.filter((f) => f.origin.kind === 'worktree' && f.origin.parentPath === parentPath).length;
	}

	/** A worktree row's menu: itself, or every worktree of its project. */
	function openWorktreeMenu(event: MouseEvent, path: string, parentPath: string) {
		event.preventDefault();
		menu = {
			anchor: { left: event.clientX, top: event.clientY, width: 0, height: 0 },
			items: [
				{
					id: 'close-worktree',
					label: 'Close worktree',
					kind: 'danger',
					onSelect: () => void workspace.discardWorktree(path),
				},
				{
					id: 'close-worktrees',
					label: `Close all worktrees (${worktreesOf(parentPath)})`,
					kind: 'danger',
					onSelect: () => void workspace.discardAllWorktrees(parentPath),
				},
			],
		};
	}

	function summaryTitle(added: number, modified: number, deleted: number): string {
		const parts: string[] = [];
		if (added > 0) {
			parts.push(`${added} added/untracked`);
		}
		if (modified > 0) {
			parts.push(`${modified} modified`);
		}
		if (deleted > 0) {
			parts.push(`${deleted} deleted`);
		}
		return parts.join(', ');
	}
</script>

<ul class="bars" role="list">
	{#each orderedFolders as row (row.folder.path)}
		{@const folder = row.folder}
		{@const isWorktree = row.depth > 0}
		{@const removing = workspace.removingFolders[folder.path] === true}
		{@const isActive = folder.path === activePath}
		{@const snap = projectCompose.snapshotFor(folder.path)}
		{@const hasCompose = snap?.compose_file != null}
		{@const composeState = snap?.status.state ?? null}
		{@const composeBusy = projectCompose.inFlightFor(folder.path) !== undefined}
		{@const popoverOpen = projectCompose.isPanelOpen(folder.path)}
		{@const summary = workspace.gitChangeSummaryFor(folder.path)}
		{@const added = summary?.added ?? 0}
		{@const modified = summary?.modified ?? 0}
		{@const deleted = summary?.deleted ?? 0}
		{@const hasChanges = added + modified + deleted > 0}
		{@const coderRoot = isWorktree && folder.origin.kind === 'worktree' ? folder.origin.parentPath : folder.path}
		{@const hasWorktrees = !isWorktree && row.worktreeCount > 0}
		{@const isCollapsed = hasWorktrees && collapsedProjects.has(folder.path)}
		{@const agentAwaitingInput = isWorktree
			? coder.awaitingInputForWorktree(coderRoot, folder.path)
			: coder.awaitingInputForFolder(folder.path, visibleWorktrees)}
		{@const agentRunning =
			!agentAwaitingInput &&
			(isWorktree ? coder.busyForWorktree(coderRoot, folder.path) : coder.busyForFolder(folder.path, visibleWorktrees))}
		{@const agentDone =
			!agentAwaitingInput &&
			!agentRunning &&
			(isWorktree
				? coder.attentionPendingForWorktree(coderRoot, folder.path)
				: coder.attentionPendingForFolder(folder.path, visibleWorktrees))}
		{@const drivenBy = agentRunning
			? coder.coordinatorBehind(coderRoot, isWorktree ? folder.path : null, 'working', visibleWorktrees)
			: agentDone
				? coder.coordinatorBehind(coderRoot, isWorktree ? folder.path : null, 'attentionPending', visibleWorktrees)
				: null}
		{@const barTitle = agentAwaitingInput
			? `${folder.path}\n(agent needs your input)`
			: agentRunning
				? `${folder.path}\n(agent running)`
				: agentDone
					? `${folder.path}\n(agent finished — click to view)`
					: folder.path}
		{@const defaultRef = workspace.gitBranch.defaultBranchRemoteRef}
		{@const defaultBranchShort =
			defaultRef === null
				? null
				: defaultRef.indexOf('/') < 0
					? defaultRef
					: defaultRef.slice(defaultRef.indexOf('/') + 1)}
		<li
			class="bar"
			class:active={isActive}
			class:worktree={isWorktree}
			class:dragging={dragging === folder.path}
			class:drop-before={dropTarget?.path === folder.path && !dropTarget.after}
			class:drop-after={dropTarget?.path === folder.path && dropTarget.after}
			draggable={isWorktree ? undefined : 'true'}
			ondragstart={isWorktree ? undefined : (event) => onDragStart(event, folder.path)}
			ondragover={isWorktree ? undefined : (event) => onDragOver(event, folder.path)}
			ondrop={isWorktree ? undefined : onDrop}
			ondragend={onDragEnd}
			oncontextmenu={(event) =>
				folder.origin.kind === 'worktree'
					? openWorktreeMenu(event, folder.path, folder.origin.parentPath)
					: openProjectMenu(event, folder.path)}
		>
			{#if hasWorktrees}
				<button
					type="button"
					class="chev-toggle"
					aria-expanded={!isCollapsed}
					aria-label={isCollapsed
						? `Expand ${row.worktreeCount} worktrees of ${folder.name}`
						: `Collapse ${row.worktreeCount} worktrees of ${folder.name}`}
					title={isCollapsed ? `Expand worktrees (${row.worktreeCount})` : `Collapse worktrees (${row.worktreeCount})`}
					onclick={(event) => {
						event.stopPropagation();
						toggleWorktrees(folder.path);
					}}
				>
					{#if isCollapsed}
						<ChevronRightIcon size={12} />
					{:else}
						<ChevronDownIcon size={12} />
					{/if}
				</button>
			{/if}
			<button
				type="button"
				class="bar-button"
				class:has-toggle={hasWorktrees}
				title={isWorktree
					? `${folder.path}\n(isolated worktree on ${row.branch})${agentAwaitingInput ? '\n(agent needs your input)' : agentRunning ? '\n(agent running)' : agentDone ? '\n(agent finished — click to view)' : ''}`
					: barTitle}
				aria-current={isActive ? 'true' : undefined}
				onclick={() => void workspace.setActiveFolder(folder.path)}
			>
				{#if isWorktree}
					<span class="chev branch-glyph" aria-hidden="true"><BranchIcon size={12} /></span>
					<span class="name">{row.branch}</span>
				{:else}
					{#if !hasWorktrees}
						<span class="chev" aria-hidden="true">
							{#if isActive}
								<ChevronDownIcon size={12} />
							{:else}
								<ChevronRightIcon size={12} />
							{/if}
						</span>
					{/if}
					<span class="name">{folder.name}</span>
				{/if}
				{#if agentAwaitingInput}
					<span
						class="agent-glyph awaiting"
						aria-label="Agent needs your input"
						title="Agent needs your input — click to answer"
					>
						<QuestionBubbleIcon size={12} />
					</span>
				{:else if agentRunning && drivenBy !== null}
					<!-- Only a coordinator's workers run here: a distinct
						 glyph, so the bar doesn't read as a session of
						 the user's own to go and look at. -->
					<span
						class="agent-glyph running"
						aria-label={`Worker of coordinator "${drivenBy}" running`}
						title={`Worker of coordinator "${drivenBy}" running — follow it from the coordinator's session`}
					>
						<CoordinatorIcon size={12} />
					</span>
				{:else if agentRunning}
					<span class="agent-glyph running" aria-label="Agent running" title="Agent running">
						<SparklesIcon size={12} />
					</span>
				{:else if agentDone && drivenBy !== null}
					<span
						class="agent-glyph done"
						aria-label={`Worker of coordinator "${drivenBy}" finished`}
						title={`Worker of coordinator "${drivenBy}" finished — click to view`}
					>
						<CoordinatorIcon size={12} />
					</span>
				{:else if agentDone}
					<span
						class="agent-glyph done"
						aria-label="Agent finished — switch to this folder to view"
						title="Agent finished — click to view"
					>
						<SparklesIcon size={12} />
					</span>
				{/if}
			</button>
			{#if isCollapsed}
				<button
					type="button"
					class="wt-count"
					class:has-active={row.hasActiveHiddenWorktree}
					title={`Expand ${row.worktreeCount} collapsed ${row.worktreeCount === 1 ? 'worktree' : 'worktrees'}${row.hasActiveHiddenWorktree ? ' (contains active worktree)' : ''}`}
					aria-label={`Expand ${row.worktreeCount} worktrees of ${folder.name}`}
					onclick={(event) => {
						event.stopPropagation();
						toggleWorktrees(folder.path);
					}}
				>
					<BranchIcon size={10} />
					<span>{row.worktreeCount}</span>
				</button>
			{/if}
			{#if hasChanges}
				<span
					class="git-summary"
					title="Working tree: {summaryTitle(added, modified, deleted)}"
					aria-label="Git changes: {summaryTitle(added, modified, deleted)}"
				>
					{#if added > 0}
						<span class="badge added">+{added}</span>
					{/if}
					{#if modified > 0}
						<span class="badge modified">~{modified}</span>
					{/if}
					{#if deleted > 0}
						<span class="badge deleted">-{deleted}</span>
					{/if}
				</span>
			{/if}
			{#if hasCompose}
				<button
					type="button"
					class="indicator state-{composeState ?? 'absent'}"
					class:busy={composeBusy}
					class:open={popoverOpen}
					title="Services: {projectComposeStateLabel(snap)}"
					aria-label="Services for {folder.name}: {projectComposeStateLabel(snap)}"
					aria-haspopup="dialog"
					aria-expanded={popoverOpen}
					onclick={(event) => {
						event.stopPropagation();
						projectCompose.togglePanel(folder.path);
					}}
				>
					<ContainerIcon size={14} />
				</button>
			{:else}
				<!-- Layout placeholder: keeps row width identical to
					     folders that do have a compose file so the `×`
					     button doesn't shift on hover. -->
				<span class="indicator placeholder" aria-hidden="true"></span>
			{/if}
			{#if isWorktree && defaultBranchShort !== null}
				<button
					type="button"
					class="merge-worktree"
					title={`Merge ${row.branch} into ${defaultBranchShort} and remove worktree`}
					aria-label={`Merge ${row.branch} into ${defaultBranchShort} and remove worktree`}
					disabled={removing}
					onclick={(event) => {
						event.stopPropagation();
						void workspace.mergeAndRemoveWorktree(folder.path, defaultBranchShort);
					}}
				>
					<MergeIcon size={15} />
				</button>
			{/if}
			<button
				type="button"
				class="remove"
				class:busy={removing}
				title={removing ? 'Removing the worktree…' : 'Remove from workspace'}
				aria-label={removing ? `Removing ${folder.name}` : `Remove ${folder.name} from workspace`}
				disabled={removing}
				onclick={(event) => {
					event.stopPropagation();
					void workspace.removeFolder(folder.path);
				}}
			>
				{#if removing}<SpinnerIcon size={14} />{:else}<CloseIcon size={14} />{/if}
			</button>
			{#if popoverOpen && hasCompose}
				<ProjectComposePopover
					folderPath={folder.path}
					folderName={folder.name}
					onClose={() => projectCompose.closePanel(folder.path)}
				/>
			{/if}
		</li>
	{/each}
	<li class="add">
		<button
			type="button"
			class="add-button"
			data-folder-add-button
			title={addFolderTitle}
			onclick={() => void onPickFolder()}
		>
			<span class="plus" aria-hidden="true">+</span>
			<span class="add-label">Add folder</span>
		</button>
	</li>
</ul>
{#if menu !== null}
	<ContextMenu items={menu.items} anchorRect={menu.anchor} onClose={() => (menu = null)} />
{/if}

<style>
	.bars {
		list-style: none;
		margin: 0;
		padding: 0 var(--m-space-2) var(--m-space-2);
		display: flex;
		flex-direction: column;
		flex-shrink: 0;
		gap: 1px;
	}
	.bar {
		position: relative;
		display: flex;
		align-items: stretch;
		min-height: var(--m-row-h);
		border-radius: var(--m-radius-md);
	}
	/* Active folder: the selected-row tone every sidebar list uses. */
	.bar.active {
		background: var(--m-bg-3);
	}
	/* The accent cue: the workspace's identity colour (ADR 0047) on a
	   short rounded spine and on the chevron, instead of a tinted
	   fill across the whole row. */
	.bar.active::before {
		content: '';
		position: absolute;
		left: 0;
		top: 7px;
		bottom: 7px;
		width: 3px;
		border-radius: var(--m-radius-pill);
		background: var(--m-ws-accent);
	}
	.bar:not(.active):hover {
		background: var(--m-bg-2);
	}
	.bar.dragging {
		opacity: 0.5;
	}
	/* Where a dragged project lands: a line on the edge it goes to. */
	.bar.drop-before::after,
	.bar.drop-after::after {
		content: '';
		position: absolute;
		left: var(--m-space-2);
		right: var(--m-space-2);
		height: 2px;
		border-radius: 1px;
		background: var(--m-accent);
		pointer-events: none;
	}
	.bar.drop-before::after {
		top: -1px;
	}
	.bar.drop-after::after {
		bottom: -1px;
	}
	.bar.active .chev,
	.bar.active .chev-toggle {
		color: var(--m-ws-accent);
	}
	.chev-toggle {
		display: inline-flex;
		align-items: center;
		justify-content: flex-start;
		padding: 0 4px 0 var(--m-space-2);
		width: calc(var(--m-space-2) + 12px + 4px);
		flex-shrink: 0;
		background: transparent;
		border: none;
		color: var(--m-fg-subtle);
		cursor: pointer;
		border-radius: var(--m-radius-md) 0 0 var(--m-radius-md);
	}
	.chev-toggle:hover {
		color: var(--m-fg);
	}
	.bar-button.has-toggle {
		padding-left: calc(var(--m-space-2) - 4px);
	}
	.wt-count {
		display: inline-flex;
		align-items: center;
		gap: 2px;
		align-self: center;
		height: 18px;
		padding: 0 5px;
		margin-right: 2px;
		border: 1px solid var(--m-border);
		border-radius: var(--m-radius-pill);
		background: var(--m-bg-2);
		color: var(--m-fg-muted);
		font: inherit;
		font-size: 11px;
		font-variant-numeric: tabular-nums;
		line-height: 1;
		cursor: pointer;
		flex-shrink: 0;
	}
	.wt-count:hover {
		color: var(--m-fg);
		border-color: var(--m-fg-subtle);
	}
	.wt-count.has-active {
		color: var(--m-accent);
		border-color: var(--m-accent);
	}
	/* Worktree-backed session folders (ADR 0028) render nested under
	   their parent: indented, muted, with a branch glyph. */
	.bar.worktree .bar-button {
		padding-left: 26px;
		color: var(--m-fg-muted);
	}
	.bar.worktree.active .bar-button {
		color: var(--m-fg);
	}
	.bar.worktree.active .branch-glyph {
		color: var(--m-accent);
	}
	.bar.worktree .name {
		font-family: var(--m-font-mono, monospace);
		font-size: var(--m-text-sm);
	}
	.branch-glyph {
		display: inline-flex;
		align-items: center;
		justify-content: center;
		color: var(--m-fg-muted);
	}
	.bar-button {
		flex: 1;
		min-width: 0;
		display: flex;
		align-items: center;
		gap: var(--m-space-2);
		background: transparent;
		border: none;
		color: var(--m-fg-muted);
		text-align: left;
		font: inherit;
		padding: 0 var(--m-space-2);
		cursor: pointer;
		overflow: hidden;
		border-radius: var(--m-radius-md);
		font-weight: 500;
	}
	.bar-button:hover {
		background: transparent;
		color: var(--m-fg);
	}
	.bar.active .bar-button {
		font-weight: 600;
		color: var(--m-fg);
	}
	.chev {
		display: inline-flex;
		align-items: center;
		justify-content: center;
		width: 12px;
		flex-shrink: 0;
		color: var(--m-fg-subtle);
		text-align: center;
	}
	/* Agent-state glyph — an AI sparkle (or question bubble) right
	   after the folder name. The SparklesIcon matches what the SCM
	   panel uses for AI suggestions so the "magic-is-happening"
	   vocabulary stays consistent across the IDE. Three variants:

	   - `.awaiting` — a turn is parked on an `ask_user` prompt,
	     waiting for the human. A question-bubble glyph on the
	     accent hue with a *gentler* pulse than `.running`: it
	     needs the user's eye ("answer me") but isn't an error, so
	     the motion is calmer than the working pulse.
	   - `.running` — a turn is currently in flight (and not
	     parked) for this folder. Accent colour + opacity pulse
	     reads as "live" and earns the attention.
	   - `.done` — a turn finished in this folder while the user
	     was looking elsewhere, and the user hasn't visited the
	     folder since. Amber colour, *no animation*: the work is
	     done, so a pulse would over-claim attention; a static
	     hue is enough to say "this one's waiting on you" at a
	     glance. Clears as soon as the folder becomes active. */
	.agent-glyph {
		flex-shrink: 0;
		display: inline-flex;
		align-items: center;
		justify-content: center;
	}
	.agent-glyph.awaiting {
		color: var(--m-accent);
		animation: agent-glyph-pulse 2.2s ease-in-out infinite;
	}
	.agent-glyph.running {
		color: var(--m-accent);
		animation: agent-glyph-pulse 1.4s ease-in-out infinite;
	}
	.agent-glyph.done {
		color: var(--m-warning, var(--m-fg-muted));
	}
	@media (prefers-reduced-motion: reduce) {
		.agent-glyph.awaiting,
		.agent-glyph.running {
			animation: none;
		}
	}
	@keyframes agent-glyph-pulse {
		0%,
		100% {
			opacity: 1;
		}
		50% {
			opacity: 0.45;
		}
	}
	.name {
		flex: 0 1 auto;
		min-width: 0;
		overflow: hidden;
		text-overflow: ellipsis;
		white-space: nowrap;
	}
	/* Inside the bar-button, after the name + optional agent glyph,
	   a flexible spacer eats remaining space so the next sibling
	   (currently nothing — git-summary lives outside the button)
	   doesn't get pulled in. Keeping this as a separate rule on
	   the button itself rather than a stray <div> so the markup
	   stays scannable. */
	.bar-button::after {
		content: '';
		flex: 1;
	}
	.git-summary {
		flex-shrink: 0;
		display: inline-flex;
		align-items: center;
		gap: 4px;
		padding: 0 6px;
		font-size: var(--m-text-xs);
		font-variant-numeric: tabular-nums;
		line-height: 1;
		pointer-events: auto;
	}
	.badge {
		display: inline-block;
	}
	/* Mirror Pierre's tree-tinting palette so a folder bar
	   showing `+3 ~1 -2` reads in the same colour vocabulary as
	   the file rows inside it. */
	.badge.added {
		color: var(--m-success);
	}
	.badge.modified {
		color: var(--m-warning, var(--m-fg-muted));
	}
	.badge.deleted {
		color: var(--m-danger);
	}
	.indicator {
		flex-shrink: 0;
		display: inline-flex;
		align-items: center;
		justify-content: center;
		width: 24px;
		height: auto;
		background: transparent;
		border: none;
		padding: 0;
		cursor: pointer;
		color: var(--m-fg-muted);
		border-radius: var(--m-radius-md);
	}
	.indicator.placeholder {
		cursor: default;
	}
	.indicator:not(.placeholder):hover,
	.indicator.open {
		background: var(--m-bg-overlay);
	}
	/* Per-state colouring for the container icon. Mirrors the
	   state-text colours used by the workspace status pip +
	   popover so the visual vocabulary stays consistent between
	   the bottom bar and the folder bars. `absent` (compose file
	   present but never brought up) is muted — neutral, "ready
	   to start". */
	.indicator.state-absent {
		color: var(--m-fg-subtle);
	}
	.indicator.state-creating {
		color: var(--m-warning, var(--m-fg-muted));
		animation: pulse 1.6s ease-in-out infinite;
	}
	.indicator.state-running {
		color: var(--m-success);
	}
	.indicator.state-paused {
		color: var(--m-warning, var(--m-fg-muted));
	}
	.indicator.state-stopped {
		color: var(--m-fg-muted);
	}
	.indicator.state-failed {
		color: var(--m-danger);
	}
	/* `busy` = a per-folder lifecycle command (`up`, `pause`,
	   `down`, …) is in flight. Override both the colour and the
	   animation so the icon reads as "transitioning" rather than
	   layering a pulse on top of whatever the previous state was
	   — without this, a retry after a `failed` startup would
	   show a blinking _red_ glyph, which conflates "actively
	   working on it" with "broken". */
	.indicator.busy {
		color: var(--m-warning, var(--m-fg-muted));
		animation: pulse 1.2s ease-in-out infinite;
	}
	@keyframes pulse {
		0%,
		100% {
			opacity: 1;
		}
		50% {
			opacity: 0.4;
		}
	}
	/* Merge-and-remove button on worktree rows. Same hover-reveal
	   pattern as `.remove` so the two buttons appear together on
	   hover and vanish when the mouse leaves the row. */
	.merge-worktree {
		flex-shrink: 0;
		width: 24px;
		display: flex;
		align-items: center;
		justify-content: center;
		background: transparent;
		border: none;
		/* One notch brighter than the sibling `×`: the glyph is thin
		   line art, and it's the action the row exists for. */
		color: var(--m-fg-muted);
		cursor: pointer;
		opacity: 0;
		transition: opacity 80ms;
		border-radius: var(--m-radius-md);
		padding: 0;
	}
	.bar:hover .merge-worktree,
	.merge-worktree:focus-visible {
		opacity: 1;
	}
	.merge-worktree:hover {
		color: var(--m-accent);
		background: var(--m-bg-overlay);
	}
	.remove {
		flex-shrink: 0;
		width: 24px;
		padding: 0;
		display: flex;
		align-items: center;
		justify-content: center;
		background: transparent;
		border: none;
		color: var(--m-fg-subtle);
		font-size: 14px;
		font-weight: 600;
		cursor: pointer;
		opacity: 0;
		transition: opacity 80ms;
		border-radius: var(--m-radius-md);
	}
	/* Hover-reveal the `×`. Keep it permanently visible while focused
	   so keyboard users can find it without hunting. */
	.bar:hover .remove,
	.remove:focus-visible {
		opacity: 1;
	}
	.remove:hover:not(:disabled) {
		color: var(--m-danger);
		background: var(--m-bg-overlay);
	}
	/* Stays in sight while the removal runs, hovered or not. */
	.remove.busy {
		opacity: 1;
		cursor: default;
	}
	.merge-worktree:disabled {
		cursor: default;
	}
	.add {
		display: flex;
	}
	.add-button {
		flex: 1;
		display: flex;
		align-items: center;
		gap: var(--m-space-2);
		background: transparent;
		border: none;
		color: var(--m-fg-subtle);
		font: inherit;
		text-align: left;
		padding: 0 var(--m-space-2);
		cursor: pointer;
		height: var(--m-row-h);
		border-radius: var(--m-radius-md);
	}
	.add-button:hover {
		background: var(--m-bg-2);
		color: var(--m-fg);
	}
	.plus {
		width: 12px;
		flex-shrink: 0;
		text-align: center;
		font-size: 14px;
		font-weight: 500;
	}
	.add-label {
		flex: 1;
		min-width: 0;
		overflow: hidden;
		text-overflow: ellipsis;
		white-space: nowrap;
	}
</style>
