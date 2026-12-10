<script lang="ts">
	import {
		palette,
		commandTitle,
		filterCommands,
		runFileSearch,
		runContentSearch,
		runContentReplace,
		type Command,
	} from '../commands.svelte';
	import { normalizeBrowserUrl, openInIdeBrowser } from '../browserOpen';
	import { coder } from '../coder.svelte';
	import { ipc } from '../ipc';
	import { formatError, type CoderSessionSummary } from '../protocol';
	import { revealComposer } from '../sessionActions';
	import { workspace } from '../state.svelte';
	import FileIcon from './icons/FileIcon.svelte';

	let inputEl: HTMLInputElement | undefined = $state();
	let replaceInputEl: HTMLInputElement | undefined = $state();
	let selected = $state(0);
	let debounceTimer: ReturnType<typeof setTimeout> | null = null;

	// Reactive results based on the current mode + query.
	const commandList: Command[] = $derived.by(() => (palette.mode === 'commands' ? filterCommands(palette.query) : []));

	// Chat sessions of the active project, listed under the commands:
	// by title at once, by transcript once the backend has scanned.
	let transcriptMatches = $state<{ query: string; ids: Set<string> } | null>(null);
	$effect(() => {
		const query = palette.query.trim();
		if (!palette.open || palette.mode !== 'commands' || query === '') {
			return;
		}
		const timer = setTimeout(async () => {
			try {
				const ids = await ipc.coder.searchSessions(query);
				transcriptMatches = { query, ids: new Set(ids) };
			} catch {
				// Title matches still show.
			}
		}, 200);
		return () => clearTimeout(timer);
	});
	const SESSION_ROWS = 8;
	const sessionList: CoderSessionSummary[] = $derived.by(() => {
		const query = palette.query.trim().toLowerCase();
		if (palette.mode !== 'commands' || query === '') {
			return [];
		}
		const inTranscript = transcriptMatches?.query.toLowerCase() === query ? transcriptMatches.ids : null;
		return (coder.sessions ?? [])
			.filter((s) => s.title.toLowerCase().includes(query) || inTranscript?.has(s.id) === true)
			.toSorted((a, b) => b.updated_at_ms - a.updated_at_ms)
			.slice(0, SESSION_ROWS);
	});

	async function openSession(id: string): Promise<void> {
		coder.setPanelVisible(true);
		if (coder.current.visibleSessionId !== id || coder.view !== 'session') {
			await coder.openSession(id);
		}
		revealComposer();
	}

	$effect(() => {
		if (!palette.open) {
			return;
		}
		// `Replace in Files…` (Ctrl+Shift+H) flips `replaceOpen`
		// *before* `show()` runs, so by the time this effect fires
		// the input row is mounted — focus the replace box when
		// the query is already pre-filled from a selection, else
		// keep focus on the query so the user can type a needle.
		if (palette.mode === 'search' && palette.replaceOpen && palette.query.length > 0 && replaceInputEl) {
			replaceInputEl.focus();
			replaceInputEl.select();
			return;
		}
		if (inputEl) {
			inputEl.focus();
			inputEl.select();
		}
	});

	// Search modes hit the backend; debounce so we don't spam Rust.
	// Flipping any of the search-mode toggles (case, whole-word,
	// regex, include filter) refires the search against the current
	// query — same debounce window as a keystroke, so a rapid
	// "type word, then click `Aa`" sequence collapses to one round-
	// trip rather than two.
	$effect(() => {
		if (!palette.open) {
			return;
		}
		const q = palette.query;
		const mode = palette.mode;
		// Read these here so Svelte tracks them as dependencies of
		// this effect; the actual values are picked up off
		// `palette.*` inside `runContentSearch` when the timer
		// fires. The `void` discards keep oxlint happy without
		// adding a noisy intermediate.
		void palette.searchCaseSensitive;
		void palette.searchWholeWord;
		void palette.searchRegex;
		void palette.searchInclude;
		if (mode === 'commands' || mode === 'browser') {
			return;
		}

		if (debounceTimer) {
			clearTimeout(debounceTimer);
		}
		debounceTimer = setTimeout(
			() => {
				if (mode === 'files') {
					void runFileSearch(q);
				}
				if (mode === 'search') {
					void runContentSearch(q);
				}
			},
			mode === 'search' ? 200 : 50,
		);
	});

	$effect(() => {
		palette.query;
		palette.mode;
		selected = 0;
	});

	// Browser mode: the address typed, as it will be opened.
	const browserUrl = $derived(palette.mode === 'browser' ? normalizeBrowserUrl(palette.query) : null);

	const totalRows: number = $derived.by(() => {
		if (palette.mode === 'commands') {
			return commandList.length + sessionList.length;
		}
		if (palette.mode === 'browser') {
			return browserUrl === null ? 0 : 1;
		}
		if (palette.mode === 'files') {
			return palette.fileResults.length;
		}
		return palette.contentResults.length;
	});

	// Group content hits by file so the result list reads as
	// "file → its matches" (VS Code's search panel layout), making
	// the number of impacted files obvious at a glance. Hits arrive
	// from the backend in walker order — already contiguous per
	// file — so a single linear pass groups them. Each hit keeps its
	// original flat index so keyboard navigation (`selected` counts
	// only hit rows, not the file headers) and `activate` stay
	// unchanged.
	const contentGroups = $derived.by(() => {
		const groups: { path: string; hits: { hit: (typeof palette.contentResults)[number]; index: number }[] }[] = [];
		let current: (typeof groups)[number] | null = null;
		palette.contentResults.forEach((hit, index) => {
			if (!current || current.path !== hit.path) {
				current = { path: hit.path, hits: [] };
				groups.push(current);
			}
			current.hits.push({ hit, index });
		});
		return groups;
	});

	/** Split a result path into its directory prefix and basename so
	 *  the file-group header can render the filename in a stronger
	 *  voice than the (often long, low-signal) directory — that's the
	 *  part the eye scans for when telling one group from the next. */
	function splitFilePath(path: string): { dir: string; base: string } {
		const slash = Math.max(path.lastIndexOf('/'), path.lastIndexOf('\\'));
		if (slash === -1) {
			return { dir: '', base: path };
		}
		return { dir: path.slice(0, slash + 1), base: path.slice(slash + 1) };
	}

	function placeholder() {
		if (palette.mode === 'commands') {
			return 'Type a command or a chat session…';
		}
		if (palette.mode === 'files') {
			return 'Search files by name…';
		}
		if (palette.mode === 'browser') {
			return 'Address to open in a browser tab, e.g. localhost:5173';
		}
		return 'Search in files…';
	}

	function activate(index: number) {
		if (palette.mode === 'browser') {
			const url = browserUrl;
			if (url === null) {
				return;
			}
			palette.hide();
			openInIdeBrowser(url).catch((err: unknown) => workspace.flash(`Couldn't open the tab: ${formatError(err)}`));
			return;
		}
		if (palette.mode === 'commands') {
			const session = sessionList[index - commandList.length];
			if (session) {
				palette.hide();
				void openSession(session.id);
				return;
			}
			const cmd = commandList[index];
			if (!cmd) {
				return;
			}
			palette.hide();
			void cmd.run();
			return;
		}
		if (palette.mode === 'files') {
			const hit = palette.fileResults[index];
			if (!hit) {
				return;
			}
			palette.hide();
			void workspace.openFile(hit.path);
			return;
		}
		const hit = palette.contentResults[index];
		if (!hit) {
			return;
		}
		palette.hide();
		// Search hits return 1-indexed `line` / `column` (grep-searcher
		// convention); `jumpTo` consumes 0-indexed LSP positions. The
		// `character` is a UTF-8 byte offset on the line — exact for
		// ASCII content, off by a few units when non-ASCII precedes the
		// match. Acceptable until we wire a proper byte→UTF-16 mapper;
		// landing on the wrong column on the right line beats not
		// landing at all (the prior behavior).
		void (async () => {
			await workspace.jumpTo(hit.path, {
				line: Math.max(0, hit.line - 1),
				character: Math.max(0, hit.column - 1),
			});
			// `jumpTo` → `setActive` already bumped `focusTick`, but the
			// caret can still end up on the file-tree row instead of in
			// the editor for two race reasons:
			//
			//   1. `scrollPathIntoView` (FileTree.svelte) briefly parks
			//      DOM focus on the tree's shadow scroll container so
			//      Pierre's layout effect will autoscroll a virtualized
			//      row. The prior focus it restores is whatever
			//      `document.activeElement` was when the dance started
			//      — for a palette click that's `<body>` (the palette
			//      input was just unmounted), not the editor. Pierre's
			//      next layout effect then sees focus still inside the
			//      tree (the row Pierre focused during the dance) and
			//      keeps it there.
			//   2. If the file opens in diff mode (sticky `diffModeFor`
			//      for `modified` files), `DiffView` builds its
			//      `MergeView` lazily in `onMount` → `buildMerge`
			//      (multiple awaits). The first `focusTick` bump fires
			//      while `merge` is still `undefined`, so the
			//      DiffView focus effect no-ops. When `merge` resolves
			//      the effect re-runs, but the file-tree dance can
			//      already have parked focus on the row by then.
			//
			// Re-bumping `focusTick` after `jumpTo` resolves wins case 1
			// (the Editor's effect queues a microtask that fires after
			// Pierre's restore). A second deferred bump on the next
			// macrotask covers case 2 — by then `buildMerge` has
			// usually progressed past the editorconfig/language awaits
			// and `merge` is defined, so the DiffView effect can
			// actually focus its right pane.
			workspace.requestEditorFocus();
			setTimeout(() => workspace.requestEditorFocus(), 0);
		})();
	}

	function onKey(event: KeyboardEvent) {
		if (event.key === 'Escape') {
			event.preventDefault();
			palette.hide();
			return;
		}
		if (event.key === 'ArrowDown') {
			event.preventDefault();
			selected = Math.min(selected + 1, Math.max(0, totalRows - 1));
			return;
		}
		if (event.key === 'ArrowUp') {
			event.preventDefault();
			selected = Math.max(selected - 1, 0);
			return;
		}
		if (event.key === 'Enter') {
			event.preventDefault();
			activate(selected);
			return;
		}
	}

	// Enter inside the replace input triggers the replace, not the
	// result-list activation — the user is mid-refactor and almost
	// never wants to jump to the first preview hit at that point.
	// Escape still closes the palette; arrows still walk the result
	// list so the preview can be reviewed without leaving the
	// replace field.
	function onReplaceKey(event: KeyboardEvent) {
		if (event.key === 'Escape') {
			event.preventDefault();
			palette.hide();
			return;
		}
		if (event.key === 'ArrowDown') {
			event.preventDefault();
			selected = Math.min(selected + 1, Math.max(0, totalRows - 1));
			return;
		}
		if (event.key === 'ArrowUp') {
			event.preventDefault();
			selected = Math.max(selected - 1, 0);
			return;
		}
		if (event.key === 'Enter') {
			event.preventDefault();
			void runContentReplace();
			return;
		}
	}

	function onBackdrop(event: MouseEvent) {
		if (event.target === event.currentTarget) {
			palette.hide();
		}
	}
</script>

{#if palette.open}
	<!-- The backdrop is a click target only (role="presentation"). Key
		 events live on the inner <input>, which has focus while the
		 palette is open. Don't add onkeydown here too — the event would
		 bubble from the input and fire `onKey` twice (Enter would
		 activate the same command twice, ArrowDown/ArrowUp would jump
		 by 2). -->
	<div class="backdrop" role="presentation" onclick={onBackdrop} tabindex="-1">
		<div class="palette" role="dialog" aria-label="Command palette">
			<div class="row">
				<span class="prefix">
					{#if palette.mode === 'commands'}>
					{:else if palette.mode === 'files'}@
					{:else if palette.mode === 'browser'}↗
					{:else}/
					{/if}
				</span>
				<input
					bind:this={inputEl}
					type="text"
					placeholder={placeholder()}
					value={palette.query}
					oninput={(e) => palette.setQuery(e.currentTarget.value)}
					onkeydown={onKey}
				/>
				{#if palette.mode === 'search'}
					<!-- VS Code-style toggle trio sitting at the end of the
					     search input. Each button is press-and-stay
					     (aria-pressed); flipping any of them refires the
					     search through the effect above. The buttons live
					     on the same row as the input — they're small
					     enough not to crowd the query, and they read as
					     "options for *this* search" rather than as a
					     separate toolbar. The leading "replace" toggle
					     opens / closes the replacement input row. -->
					<div class="search-toggles" aria-label="Search options">
						<button
							type="button"
							class="search-toggle"
							class:active={palette.replaceOpen}
							title={palette.replaceOpen ? 'Hide replace row' : 'Show replace row (Ctrl+Shift+H)'}
							aria-label="Toggle replace row"
							aria-pressed={palette.replaceOpen}
							onclick={() => palette.toggleReplaceOpen()}>↻</button
						>
						<button
							type="button"
							class="search-toggle"
							class:active={palette.searchCaseSensitive}
							title="Match case (Aa)"
							aria-label="Match case"
							aria-pressed={palette.searchCaseSensitive}
							onclick={() => palette.toggleSearchCaseSensitive()}>Aa</button
						>
						<button
							type="button"
							class="search-toggle"
							class:active={palette.searchWholeWord}
							title="Match whole word"
							aria-label="Match whole word"
							aria-pressed={palette.searchWholeWord}
							onclick={() => palette.toggleSearchWholeWord()}>ab|</button
						>
						<button
							type="button"
							class="search-toggle"
							class:active={palette.searchRegex}
							title="Use regular expression"
							aria-label="Use regular expression"
							aria-pressed={palette.searchRegex}
							onclick={() => palette.toggleSearchRegex()}>.*</button
						>
					</div>
				{/if}
				{#if palette.loading}
					<span class="loading">…</span>
				{/if}
			</div>
			{#if palette.mode === 'search'}
				<!-- Second-row include filter: empty means "search
				     everywhere", a bare path scopes to that subtree
				     (server-side normalises `src/lib` → `src/lib/**`),
				     and globs like `**/*.svelte` pass through verbatim.
				     The placeholder mentions both shapes so users
				     don't have to discover the glob support from
				     trial and error. -->
				<div class="row">
					<span class="prefix sub-prefix" aria-hidden="true">in</span>
					<input
						type="text"
						placeholder="Path or glob (e.g. src/lib or **/*.svelte) — leave blank for entire workspace"
						value={palette.searchInclude}
						oninput={(e) => palette.setSearchInclude(e.currentTarget.value)}
						onkeydown={onKey}
					/>
				</div>
			{/if}
			{#if palette.mode === 'search' && palette.replaceOpen}
				<!-- Mass-replace row. Hidden by default so the common
				     "find references" path stays a two-row layout;
				     opens via the leading toggle in the search-options
				     trio or via `Ctrl+Shift+H`. The `Replace All`
				     button is the only commit path — Enter inside the
				     replace input is a synonym for clicking it, so
				     users with hands on the keyboard never need to
				     reach for the mouse. -->
				<div class="row">
					<span class="prefix sub-prefix" aria-hidden="true">↻</span>
					<input
						bind:this={replaceInputEl}
						type="text"
						placeholder="Replace with…"
						value={palette.replaceText}
						oninput={(e) => palette.setReplaceText(e.currentTarget.value)}
						onkeydown={onReplaceKey}
					/>
					<button
						type="button"
						class="replace-all"
						disabled={palette.replaceRunning || palette.query.trim().length === 0}
						title="Replace every match across the workspace"
						onclick={() => void runContentReplace()}
					>
						{palette.replaceRunning ? 'Replacing…' : 'Replace All'}
					</button>
				</div>
			{/if}
			<ul class="results" role="listbox">
				{#if palette.mode === 'commands'}
					{#each commandList as cmd, i (cmd.id)}
						<!-- svelte-ignore a11y_click_events_have_key_events -->
						<li
							class="result"
							class:selected={i === selected}
							role="option"
							aria-selected={i === selected}
							onmousemove={() => (selected = i)}
							onclick={() => activate(i)}
						>
							<span class="title">{commandTitle(cmd)}</span>
							{#if cmd.shortcut}<span class="shortcut">{cmd.shortcut}</span>{/if}
						</li>
					{/each}
					{#if sessionList.length > 0}
						<li class="results-summary" role="presentation">Chat sessions</li>
					{/if}
					{#each sessionList as session, j (session.id)}
						{@const i = commandList.length + j}
						<!-- svelte-ignore a11y_click_events_have_key_events -->
						<li
							class="result"
							class:selected={i === selected}
							role="option"
							aria-selected={i === selected}
							onmousemove={() => (selected = i)}
							onclick={() => activate(i)}
						>
							<span class="title">{session.title || 'Untitled session'}</span>
						</li>
					{/each}
					{#if commandList.length === 0 && sessionList.length === 0}
						<li class="empty">No commands or sessions match.</li>
					{/if}
				{:else if palette.mode === 'browser'}
					{#if browserUrl !== null}
						<!-- svelte-ignore a11y_click_events_have_key_events -->
						<li class="result selected" role="option" aria-selected="true" onclick={() => activate(0)}>
							<span class="title">Open {browserUrl}</span>
						</li>
					{:else}
						<li class="empty">Type an http(s) address. A local one opens from the dev container when it runs.</li>
					{/if}
				{:else if palette.mode === 'files'}
					{#each palette.fileResults as hit, i (hit.path + i)}
						<!-- svelte-ignore a11y_click_events_have_key_events -->
						<li
							class="result"
							class:selected={i === selected}
							role="option"
							aria-selected={i === selected}
							onmousemove={() => (selected = i)}
							onclick={() => activate(i)}
						>
							<span class="title">{hit.path}</span>
						</li>
					{/each}
					{#if !palette.loading && palette.query.trim() !== '' && palette.fileResults.length === 0}
						<li class="empty">No files match.</li>
					{/if}
				{:else}
					{#if palette.contentResults.length > 0}
						<li class="results-summary" role="presentation">
							{palette.contentResults.length}
							{palette.contentResults.length === 1 ? 'result' : 'results'} in {contentGroups.length}
							{contentGroups.length === 1 ? 'file' : 'files'}
						</li>
					{/if}
					{#each contentGroups as group (group.path)}
						{@const file = splitFilePath(group.path)}
						<li class="file-group" role="presentation">
							<span class="file-icon"><FileIcon size={13} /></span>
							<span class="file-path" title={group.path}>
								{#if file.dir}<span class="file-dir">{file.dir}</span>{/if}<span class="file-base">{file.base}</span>
							</span>
							<span class="file-count">{group.hits.length}</span>
						</li>
						{#each group.hits as entry (group.path + ':' + entry.hit.line + ':' + entry.index)}
							<!-- svelte-ignore a11y_click_events_have_key_events -->
							<li
								class="result content-row"
								class:selected={entry.index === selected}
								role="option"
								aria-selected={entry.index === selected}
								onmousemove={() => (selected = entry.index)}
								onclick={() => activate(entry.index)}
							>
								<span class="loc">{entry.hit.line}</span>
								<code class="line">{entry.hit.line_text}</code>
							</li>
						{/each}
					{/each}
					{#if palette.contentTruncated}
						<li class="empty">More results available — narrow your search.</li>
					{/if}
					{#if !palette.loading && palette.query.trim() !== '' && palette.contentResults.length === 0}
						<li class="empty">No matches.</li>
					{/if}
				{/if}
			</ul>
			<div class="hint">
				<span>↵ open · ↑↓ navigate · Esc close</span>
				<span class="modes">
					<button class:active={palette.mode === 'commands'} onclick={() => palette.show('commands', '')}>Cmds</button>
					<button class:active={palette.mode === 'files'} onclick={() => palette.show('files', '')}>Files</button>
					<button class:active={palette.mode === 'search'} onclick={() => palette.show('search', '')}>Search</button>
				</span>
			</div>
		</div>
	</div>
{/if}

<style>
	.backdrop {
		position: fixed;
		inset: 0;
		background: rgba(0, 0, 0, 0.45);
		z-index: 100;
		display: flex;
		align-items: flex-start;
		justify-content: center;
		padding-top: 80px;
	}
	.palette {
		width: min(640px, 90vw);
		max-height: 60vh;
		background: var(--m-bg-2);
		border: 1px solid var(--m-border-strong);
		border-radius: 8px;
		box-shadow: 0 24px 60px rgba(0, 0, 0, 0.6);
		display: flex;
		flex-direction: column;
		overflow: hidden;
	}
	.row {
		display: flex;
		align-items: center;
		gap: 8px;
		padding: 10px 12px;
		border-bottom: 1px solid var(--m-border);
	}
	.prefix {
		color: var(--m-fg-subtle);
		font-family: var(--m-font-mono);
		font-size: 13px;
		width: 14px;
		text-align: center;
	}
	input {
		flex: 1;
		background: transparent;
		border: none;
		color: var(--m-fg);
		font: inherit;
		outline: none;
	}
	input::placeholder {
		color: var(--m-fg-subtle);
	}
	.loading {
		color: var(--m-fg-subtle);
	}
	/* Compact toggle trio at the trailing edge of the search input.
	   Each button is a single-line glyph (`Aa`, `ab|`, `.*`) so the
	   row stays uncluttered; pressed state mirrors the SCM panel's
	   "active pill" vocabulary — accent fill with the panel bg as
	   the contrasting text — so the cluster reads consistently
	   alongside the rest of the chrome. */
	.search-toggles {
		display: flex;
		align-items: center;
		gap: 2px;
		flex-shrink: 0;
	}
	.search-toggle {
		appearance: none;
		display: inline-flex;
		align-items: center;
		justify-content: center;
		min-width: 24px;
		height: 22px;
		padding: 0 4px;
		border: 1px solid var(--m-border);
		border-radius: 4px;
		background: transparent;
		color: var(--m-fg-muted);
		font: inherit;
		font-family: var(--m-font-mono, monospace);
		font-size: 11px;
		line-height: 1;
		cursor: pointer;
	}
	.search-toggle:hover {
		background: var(--m-bg-3);
		color: var(--m-fg);
	}
	.search-toggle:focus-visible {
		outline: 1px solid var(--m-accent);
		outline-offset: -1px;
	}
	.search-toggle.active {
		background: var(--m-accent);
		border-color: var(--m-accent);
		color: var(--m-bg);
	}
	.search-toggle.active:hover {
		filter: brightness(1.1);
	}
	/* Mass-replace commit button. Lives at the trailing edge of the
	   replace row mirroring the toggle trio in the search row, so
	   the two rows scan as "field, then the actions that operate on
	   that field". Disabled state cancels the accent fill so a
	   running replace doesn't read as "ready to fire again". */
	.replace-all {
		appearance: none;
		display: inline-flex;
		align-items: center;
		justify-content: center;
		height: 22px;
		padding: 0 10px;
		border: 1px solid var(--m-accent);
		border-radius: 4px;
		background: var(--m-accent);
		color: var(--m-bg);
		font: inherit;
		font-size: 11px;
		line-height: 1;
		cursor: pointer;
		flex-shrink: 0;
	}
	.replace-all:hover:not(:disabled) {
		filter: brightness(1.1);
	}
	.replace-all:focus-visible {
		outline: 1px solid var(--m-accent);
		outline-offset: 2px;
	}
	.replace-all:disabled {
		background: transparent;
		color: var(--m-fg-subtle);
		border-color: var(--m-border);
		cursor: default;
	}
	/* Path-include row sits flush under the query row. `.row`'s own
	   `border-bottom` already provides the visual separator
	   between the two rows, so the sub-row inherits the rest of
	   the `.row` rhythm without overriding anything. `sub-prefix`
	   re-uses the prefix slot as a short "in" label so the row
	   reads as "search [query] in [path]" without needing a
	   second visible field label. */
	.sub-prefix {
		font-family: var(--m-font-mono);
		font-size: 11px;
		text-transform: lowercase;
		opacity: 0.7;
	}
	.results {
		list-style: none;
		margin: 0;
		padding: 4px 0;
		overflow-y: auto;
		flex: 1;
		min-height: 0;
	}
	/* Files/search modes render no <li> while the query is empty (no
	   results yet, and the "No matches" hint is gated on a non-empty
	   query). Without this, the 4px+4px padding leaves an 8px band of
	   dead space between the input divider and the hint divider. */
	.results:empty {
		padding: 0;
	}
	.result {
		display: flex;
		align-items: center;
		justify-content: space-between;
		gap: 12px;
		padding: 6px 14px;
		cursor: pointer;
		color: var(--m-fg-muted);
	}
	.result.selected {
		background: var(--m-accent);
		color: #0d1017;
	}
	.result .title {
		overflow: hidden;
		text-overflow: ellipsis;
		white-space: nowrap;
	}
	.shortcut {
		font-family: var(--m-font-mono);
		font-size: 11px;
		color: inherit;
		opacity: 0.7;
	}
	/* One-line tally above the grouped results so the "how many
	   files?" answer is visible without scrolling. Non-selectable. */
	.results-summary {
		padding: 4px 14px 6px;
		color: var(--m-fg-subtle);
		font-size: 11px;
	}
	/* File header that introduces each group of matches. Reads as a
	   section break — tinted background + file glyph + the filename in
	   a strong voice (directory recedes to muted) with a match-count
	   badge on the right; not a selectable row (keyboard nav walks the
	   match rows only). The background and stronger filename are what
	   separate it from the match rows beneath, which the old single
	   mono line made indistinguishable. */
	.file-group {
		display: flex;
		align-items: center;
		gap: 7px;
		margin: 6px 6px 2px;
		padding: 4px 8px;
		border-radius: 5px;
		background: var(--m-bg-3);
		color: var(--m-fg);
		font-size: 12px;
	}
	.file-group .file-icon {
		flex-shrink: 0;
		display: inline-flex;
		color: var(--m-fg-muted);
	}
	.file-group .file-path {
		flex: 1;
		min-width: 0;
		overflow: hidden;
		text-overflow: ellipsis;
		white-space: nowrap;
		/* Leading-edge ellipsis keeps the filename visible when the
		   path overflows: the tail (base name) is the signal. */
		direction: rtl;
		text-align: left;
	}
	.file-group .file-dir {
		color: var(--m-fg-subtle);
	}
	.file-group .file-base {
		color: var(--m-fg);
		font-weight: 600;
	}
	.file-group .file-count {
		flex-shrink: 0;
		min-width: 18px;
		padding: 0 6px;
		border-radius: 9px;
		background: var(--m-bg-2);
		color: var(--m-fg-muted);
		font-size: 11px;
		line-height: 16px;
		text-align: center;
	}
	/* Match rows nest under their file header: a left guide line makes
	   the group read as one block, so a file path is never mistaken for
	   a match. The guide stops before the next header. */
	.content-row {
		position: relative;
		flex-direction: column;
		align-items: flex-start;
		gap: 2px;
		margin-left: 18px;
		padding-left: 12px;
	}
	.content-row::before {
		content: '';
		position: absolute;
		left: 0;
		top: 0;
		bottom: 0;
		width: 2px;
		border-radius: 1px;
		background: var(--m-border);
		opacity: 0.6;
	}
	.content-row.selected::before {
		background: var(--m-accent);
		opacity: 1;
	}
	.loc {
		font-family: var(--m-font-mono);
		font-size: 11px;
		opacity: 0.8;
	}
	.line {
		font-family: var(--m-font-mono);
		font-size: 12px;
		overflow: hidden;
		text-overflow: ellipsis;
		white-space: nowrap;
		width: 100%;
		color: inherit;
	}
	.empty {
		padding: 8px 14px;
		color: var(--m-fg-subtle);
		font-size: 12px;
	}
	.hint {
		display: flex;
		align-items: center;
		justify-content: space-between;
		padding: 6px 12px;
		border-top: 1px solid var(--m-border);
		font-size: 11px;
		color: var(--m-fg-subtle);
	}
	.modes {
		display: flex;
		gap: 6px;
	}
	.modes button {
		padding: 2px 6px;
		border: 1px solid var(--m-border);
		border-radius: 4px;
		color: var(--m-fg-muted);
		font-size: 11px;
	}
	.modes button.active {
		background: var(--m-bg-3);
		color: var(--m-fg);
	}
</style>
