<script lang="ts">
	// Model-picker popover for the coder panel.
	//
	// Two surfaces in one modal:
	//
	// 1. **The two slug fields** (Standard model / Cheap model) and
	//    the **Bill to** dropdown. These are the values the runner
	//    actually reads. Slugs are stored in their final
	//    `model:provider` form so the runner never has to concatenate.
	//
	// 2. **The catalog** — a scrollable list of model rows. Each row
	//    is collapsed by default and shows the model id + a short
	//    summary (max context, provider count, price range,
	//    throughput range). Click a row to expand it and reveal a
	//    per-provider table: context, in/out price, throughput, TTFT,
	//    plus a Pick button that writes
	//    `model.id:provider.provider` into the currently-edited tier.
	//    The `editingTier` toggle next to each model field decides
	//    which one a click targets.
	//
	// Provider auto-suffix / "default provider" / `:fastest`-style
	// synthetic suffixes are gone — the user picks the exact
	// `(model, provider)` pair they want, full stop. If they want a
	// synthetic suffix later, they can type it directly into the model
	// field; the picker doesn't try to be clever for them.
	//
	// Standard-model tier filtering: at the **model** level the list
	// pre-filters to `supports_tools_anywhere: true` because a model
	// with no tool-capable provider can't drive the agent loop. At the
	// **provider** level inside the expansion table, providers with
	// `supports_tools: false` are still listed (so the user can see
	// the full route surface) but their Pick button is disabled for
	// the standard tier — the loop would error out on the first
	// `tool_calls`.
	//
	// "Bill to" is unchanged: dropdown sourced from `identity.orgs`,
	// `slug ?? name` as the wire value, `name` as the display label.

	import { coder, FIXED_REASONING_EFFORTS } from '../coder.svelte';
	import { workspace } from '../state.svelte';
	import { formatError } from '../protocol';
	import { openUrl } from '@tauri-apps/plugin-opener';
	import { confirm } from '@tauri-apps/plugin-dialog';
	import type {
		ChatGptAccount,
		ChatGptDeviceCode,
		CoderModelSettings,
		CoderProviderConfig,
		CoderProviderLock,
		ProviderKind,
		RouterModel,
		RouterProvider,
		SlackWriteChannel,
		SubagentModelOption,
	} from '../protocol';
	import { onMount } from 'svelte';

	// Built-in provider presets surfaced in the `+ Add provider`
	// row. Each preset locks the base URL, threads its `kind`
	// through the probe / save commands so the backend hits the
	// right wire shape, and links to the upstream key dashboard.
	// The list lives next to the modal because it's pure UI
	// chrome — the runner-side code is keyed off
	// `CoderProviderConfig.kind`, not these labels. `key` is null
	// for ChatGPT, which signs in instead (ADR 0101).
	type BuiltinPreset = {
		kind: ProviderKind;
		label: string;
		base_url: string;
		key: { placeholder: string; dashboard_url: string; dashboard_label: string } | null;
	};
	const BUILTIN_PRESETS: readonly BuiltinPreset[] = [
		{
			kind: 'open_router',
			label: 'OpenRouter',
			base_url: 'https://openrouter.ai/api/v1',
			key: {
				placeholder: 'sk-or-...',
				dashboard_url: 'https://openrouter.ai/settings/keys',
				dashboard_label: 'openrouter.ai/settings/keys',
			},
		},
		{
			kind: 'anthropic',
			label: 'Anthropic',
			base_url: 'https://api.anthropic.com',
			key: {
				placeholder: 'sk-ant-...',
				dashboard_url: 'https://console.anthropic.com/settings/keys',
				dashboard_label: 'console.anthropic.com/settings/keys',
			},
		},
		{
			kind: 'gemini',
			label: 'Gemini',
			base_url: 'https://generativelanguage.googleapis.com/v1beta/openai',
			key: {
				placeholder: 'AIza...',
				dashboard_url: 'https://aistudio.google.com/apikey',
				dashboard_label: 'aistudio.google.com/apikey',
			},
		},
		{
			kind: 'chat_gpt',
			label: 'ChatGPT',
			base_url: 'https://chatgpt.com/backend-api/codex',
			key: null,
		},
	];

	function presetForKind(kind: ProviderKind): BuiltinPreset | null {
		return BUILTIN_PRESETS.find((p) => p.kind === kind) ?? null;
	}

	type Props = { onClose: () => void };
	let { onClose }: Props = $props();

	// Picker state. `standardModel` / `cheapModel` / `billTo` are
	// the picks for whichever provider is currently active in the
	// local edit state — when the user flips `activeProviderId`,
	// we commit the textbox values back to the previous provider's
	// record (or the HF slot) and load the new provider's picks
	// into the textboxes. Save flow rolls all of that into a
	// single `CoderModelSettings` write.
	let standardModel = $state('');
	let cheapModel = $state('');
	let billTo = $state('');
	// Rate-limit fallback chain (HF-route rotation). Edited as an
	// ordered list; saved verbatim.
	let rotation = $state<string[]>([]);
	// Reasoning depth (OpenAI-compatible `reasoning_effort`). null =
	// send nothing — provider default — the explicit "cleared" state.
	let reasoningEffort = $state<string | null>(null);
	// Additional named models offered on `task` sub-agents (omitting
	// `model` inherits the parent session's route). Global across
	// providers because each entry names its own provider + model + note.
	type SubagentModelDraft = {
		key: number;
		id: string;
		provider: string;
		model: string;
		note: string;
	};
	let nextSubagentKey = 1;
	let subagentModels = $state<SubagentModelDraft[]>([]);
	let rotationAddDraft = $state('');
	let activeProviderId = $state<string | null>(null);
	let providers = $state<CoderProviderConfig[]>([]);
	let saving = $state(false);
	let saveError = $state<string | null>(null);

	// Per-workspace provider lock. `true` pins this workspace to
	// whichever provider is currently active; the runner ignores
	// the global `active_provider` for this workspace and a
	// switch in another workspace doesn't bleed in. The
	// always-tracked target is `activeProviderId` — saving
	// translates that into the wire-shape `CoderProviderLock`
	// (`{kind: 'hf'}` or `{kind: 'user', id}`) when locked.
	//
	// We track only the boolean here; `activeProviderId` is the
	// already-existing source of truth for "which provider is
	// active in the modal right now". Locking takes a snapshot of
	// `activeProviderId` at save time.
	let providerLocked = $state(false);

	// Per-slug context-window cap, in tokens. Mirrors the
	// settings shape's `context_window_overrides` map but indexed
	// by full wire slug — the user types into the cap input next
	// to whichever tier they're editing, and we write into
	// `slugCaps[slug]` keyed off `currentTierSlug()`. Values get
	// rounded to integers on save; the per-slug input format lets
	// the user type `250000` or `250_000` (we strip non-digits) so
	// the modal doesn't have to pick a unit. Empty / cleared input
	// removes the entry.
	let slugCaps = $state<Record<string, number>>({});

	let modelSearch = $state('');
	let editingTier = $state<'standard' | 'cheap'>('standard');

	// Add / edit provider sub-form state. `null` = closed; a
	// non-null value means the inline form is open. `id` is
	// pre-allocated from `coder.newProviderId()` for new entries
	// so the keyring slot is addressable from the moment the
	// user types a key.
	type ProviderDraft = {
		id: string;
		label: string;
		kind: ProviderKind;
		base_url: string;
		api_key: string; // local-only; never read back from the keyring
		payload_cap: string; // MB, free-text; empty = uncapped
		is_new: boolean;
	};
	let providerDraft = $state<ProviderDraft | null>(null);
	// ChatGPT sign-in for the open draft: the code being shown while
	// the backend waits for approval, and who each provider is
	// signed in as (`null` = signed out, absent = not loaded).
	let chatgptCode = $state<ChatGptDeviceCode | null>(null);
	let chatgptAccounts = $state<Record<string, ChatGptAccount | null>>({});
	let probing = $state(false);
	let probeMessage = $state<string | null>(null);
	let probeError = $state<string | null>(null);

	// Web-search section state. The Tavily key itself is held
	// only in the keyring; here we just track whether one is set
	// (loaded asynchronously on mount) and a draft string the user
	// is typing in. The draft is discarded the moment the modal
	// closes — keys never round-trip back through `coder_get_*`.
	let webKeyDraft = $state('');
	let webKeySaving = $state(false);
	let webKeyError = $state<string | null>(null);
	// When a key is already configured, the section shows as a
	// compact one-liner; the input only mounts when the user
	// clicks `Replace`. Avoids the password-shaped input
	// competing with the catalog-search input visually — users
	// were clicking the wrong one when filtering models.
	let webKeyEditing = $state(false);
	// Workspace instructions: one line until opened, like Slack below.
	let instructionsDraft = $state<string | null>(null);
	let instructionsBusy = $state(false);
	let instructionsError = $state<string | null>(null);
	const instructionsLines = $derived(
		(coder.workspaceInstructions ?? '').split('\n').filter((line) => line.trim() !== '').length,
	);

	async function onSaveInstructions(): Promise<void> {
		if (instructionsDraft === null) {
			return;
		}
		instructionsBusy = true;
		instructionsError = null;
		try {
			await coder.saveWorkspaceInstructions(instructionsDraft);
			instructionsDraft = null;
		} catch (err) {
			instructionsError = formatError(err);
		} finally {
			instructionsBusy = false;
		}
	}

	function focusInstructions(el: HTMLTextAreaElement) {
		el.focus();
	}

	// Slack section state (ADR 0122). The token goes straight to the
	// keyring through `connectSlack`; only the draft lives here.
	let slackDraft = $state('');
	let slackBusy = $state(false);
	let slackFormError = $state<string | null>(null);
	let slackManifestCopied = $state(false);
	// Not connected, the section is one line until asked for: the
	// card is as tall as the window allows, and every line here is
	// taken from the model catalog.
	let slackSetupOpen = $state(false);
	let slackWriteOpen = $state(false);
	type SlackChannelDraft = { key: number; channel_id: string; name: string; note: string };
	let nextSlackChannelKey = 1;
	let slackWriteDraft = $state<SlackChannelDraft[]>([]);
	const slackExpanded = $derived(slackSetupOpen || coder.slackError !== null);
	const slackConnection = $derived(coder.slack?.connection ?? null);
	const slackWriteChannels = $derived(coder.slack?.write_channels ?? []);
	// Pasted into "Create an app → From a manifest", this sets every
	// scope in one go.
	const slackManifest = $derived(
		[
			'display_information:',
			'  name: moon-ide',
			'oauth_config:',
			'  scopes:',
			'    user:',
			...(coder.slack?.scopes ?? []).map((scope) => `      - ${scope}`),
			'      # Optional — only needed if you configure writable channels for slack_post:',
			...(coder.slack?.write_scopes ?? ['chat:write']).map((scope) => `      # - ${scope}`),
			'',
		].join('\n'),
	);

	function openSlackWriteEditor(): void {
		slackFormError = null;
		const existing = coder.slack?.write_channels ?? [];
		slackWriteDraft =
			existing.length > 0
				? existing.map((c) => ({ key: nextSlackChannelKey++, channel_id: c.channel_id, name: c.name, note: c.note }))
				: [{ key: nextSlackChannelKey++, channel_id: '', name: '', note: '' }];
		slackWriteOpen = true;
	}

	function addSlackWriteRow(): void {
		slackWriteDraft = [...slackWriteDraft, { key: nextSlackChannelKey++, channel_id: '', name: '', note: '' }];
	}

	function removeSlackWriteRow(key: number): void {
		slackWriteDraft = slackWriteDraft.filter((row) => row.key !== key);
	}

	async function onSaveSlackWriteChannels(): Promise<void> {
		slackBusy = true;
		slackFormError = null;
		try {
			const payload: SlackWriteChannel[] = slackWriteDraft
				.map((row) => ({
					channel_id: row.channel_id.trim(),
					name: row.name.trim(),
					note: row.note.trim(),
				}))
				.filter((row) => row.channel_id.length > 0);
			await coder.saveSlackWriteChannels(payload);
			slackWriteOpen = false;
		} catch (err) {
			slackFormError = formatError(err);
		} finally {
			slackBusy = false;
		}
	}

	async function onConnectSlack(): Promise<void> {
		slackBusy = true;
		slackFormError = null;
		try {
			await coder.connectSlack(slackDraft.trim());
			slackDraft = '';
			slackSetupOpen = false;
		} catch (err) {
			slackFormError = formatError(err);
		} finally {
			slackBusy = false;
		}
	}

	async function onDisconnectSlack(): Promise<void> {
		slackBusy = true;
		slackFormError = null;
		try {
			await coder.disconnectSlack();
			slackWriteOpen = false;
		} catch (err) {
			slackFormError = formatError(err);
		} finally {
			slackBusy = false;
		}
	}

	async function copySlackManifest(): Promise<void> {
		await navigator.clipboard.writeText(slackManifest);
		slackManifestCopied = true;
		window.setTimeout(() => {
			slackManifestCopied = false;
		}, 1500);
	}

	// MCP servers section state. The rows themselves live on
	// `coder.mcpServers` (loaded on mount); enable toggles write
	// through immediately (per-workspace `session.json`, not part
	// of the modal's save-once flow — same posture as the web key).
	// The add-custom form parses one command line by whitespace:
	// first token = executable, rest = args. Quoting is not
	// supported; nobody's MCP launch command needs it yet.
	type McpDraft = {
		label: string;
		commandLine: string;
		envLines: string;
		description: string;
	};
	let mcpDraft = $state<McpDraft | null>(null);
	let mcpBusy = $state(false);
	let mcpError = $state<string | null>(null);

	// One `KEY=VALUE` per line; blank lines ignored. Anything
	// without an `=` is a user error worth surfacing — silently
	// dropping it would misconfigure the server.
	function parseEnvLines(raw: string): Record<string, string> {
		const env: Record<string, string> = {};
		for (const line of raw.split('\n')) {
			const trimmed = line.trim();
			if (trimmed.length === 0) {
				continue;
			}
			const eq = trimmed.indexOf('=');
			if (eq <= 0) {
				throw new Error(`env line "${trimmed}" is not KEY=VALUE`);
			}
			env[trimmed.slice(0, eq).trim()] = trimmed.slice(eq + 1).trim();
		}
		return env;
	}

	async function onToggleMcp(id: string, enabled: boolean): Promise<void> {
		mcpError = null;
		try {
			await coder.setMcpEnabled(id, enabled);
		} catch (err) {
			mcpError = formatError(err);
		}
	}

	async function onAddMcpServer(): Promise<void> {
		if (mcpDraft === null) {
			return;
		}
		const tokens = mcpDraft.commandLine.trim().split(/\s+/).filter(Boolean);
		const command = tokens[0];
		if (mcpDraft.label.trim().length === 0 || command === undefined) {
			mcpError = 'Label and command are required.';
			return;
		}
		mcpBusy = true;
		mcpError = null;
		try {
			await coder.addMcpServer({
				label: mcpDraft.label.trim(),
				command,
				args: tokens.slice(1),
				env: parseEnvLines(mcpDraft.envLines),
				description: mcpDraft.description.trim(),
			});
			mcpDraft = null;
		} catch (err) {
			mcpError = formatError(err);
		} finally {
			mcpBusy = false;
		}
	}

	async function onRemoveMcpServer(id: string): Promise<void> {
		mcpBusy = true;
		mcpError = null;
		try {
			await coder.removeMcpServer(id);
		} catch (err) {
			mcpError = formatError(err);
		} finally {
			mcpBusy = false;
		}
	}

	// Which model row is currently expanded — `null` for "all
	// collapsed". Single-expansion is on purpose: showing two
	// open provider tables at once is busy and the picker already
	// has the slug fields + bill-to competing for visual real
	// estate.
	let expandedModelId = $state<string | null>(null);

	// Mirror of the runner-side `is_local_base_url` heuristic so
	// the picker can decide whether to show the "no key" badge
	// without bothering the user about a localhost server they
	// intentionally run keyless.
	function isLocalUrl(url: string): boolean {
		const afterScheme = url.includes('://') ? url.slice(url.indexOf('://') + 3) : url;
		const hostEnd = afterScheme.search(/[/:?#]/);
		const host = hostEnd === -1 ? afterScheme : afterScheme.slice(0, hostEnd);
		return host === 'localhost' || host === '127.0.0.1' || host === '::1' || host.endsWith('.local');
	}

	function cloneProviders(list: CoderProviderConfig[]): CoderProviderConfig[] {
		// In-place spread inside `.map` is flagged by `oxlint`'s
		// `no-map-spread` rule. `Object.assign` produces the same
		// shallow clone without the per-iteration heap allocation
		// the rule cares about.
		const out: CoderProviderConfig[] = [];
		for (const item of list) {
			out.push(Object.assign({}, item));
		}
		return out;
	}

	function ensureSubagentCatalog(provider: string): void {
		if (provider === 'hf') {
			if (coder.routerModels === null) {
				void coder.loadModels();
			}
			return;
		}
		if (provider !== '' && coder.providerModels[provider] === undefined) {
			void coder.loadProviderModels(provider);
		}
	}

	function addSubagentModelRow(): void {
		const provider = activeProviderId ?? 'hf';
		subagentModels = [...subagentModels, { key: nextSubagentKey++, id: '', provider, model: '', note: '' }];
		ensureSubagentCatalog(provider);
	}

	function removeSubagentModelRow(key: number): void {
		subagentModels = subagentModels.filter((row) => row.key !== key);
	}

	function onSubagentRowProviderChange(row: SubagentModelDraft, nextProvider: string): void {
		if (row.provider !== nextProvider) {
			row.provider = nextProvider;
			row.model = '';
		}
		ensureSubagentCatalog(nextProvider);
	}

	function defaultModelForProvider(provider: string): string {
		if (provider === 'hf') {
			return activeProviderId === null ? standardModel.trim() : (coder.modelSettings?.standard_model ?? '');
		}
		if (provider === activeProviderId) {
			return standardModel.trim();
		}
		return providers.find((p) => p.id === provider)?.standard_model ?? '';
	}

	function modelSuggestionsForProvider(provider: string): string[] {
		if (provider === 'hf') {
			return (coder.routerModels ?? []).filter((m) => m.supports_tools_anywhere).map((m) => m.id);
		}
		return (coder.providerModels[provider] ?? []).map((m) => m.id);
	}

	function loadFromSettings(settings: CoderModelSettings): void {
		providers = cloneProviders(settings.providers);
		activeProviderId = settings.active_provider;
		if (activeProviderId === null) {
			standardModel = settings.standard_model;
			cheapModel = settings.cheap_model;
			billTo = settings.bill_to;
		} else {
			const entry = providers.find((p) => p.id === activeProviderId);
			if (entry) {
				standardModel = entry.standard_model;
				cheapModel = entry.cheap_model;
			}
			billTo = settings.bill_to;
		}
		// Rebuild from a fresh object so reactivity tracks the
		// whole map; mutating in place wouldn't notify
		// `slugCapInput`.
		slugCaps = { ...settings.context_window_overrides };
		rotation = [...(settings.rotation ?? [])];
		reasoningEffort = settings.reasoning_effort ?? null;
		providerLocked = settings.provider_lock !== null && settings.provider_lock !== undefined;
		subagentModels = (settings.subagent_models ?? []).map((opt) => {
			const provider = opt.provider.kind === 'hf' ? 'hf' : opt.provider.id;
			ensureSubagentCatalog(provider);
			return {
				key: nextSubagentKey++,
				id: opt.id,
				provider,
				model: opt.model,
				note: opt.note,
			};
		});
	}

	onMount(async () => {
		await coder.loadModelSettings();
		if (coder.modelSettings) {
			loadFromSettings(coder.modelSettings);
			if (activeProviderId !== null) {
				if (coder.providerModels[activeProviderId] === undefined) {
					void coder.loadProviderModels(activeProviderId);
				}
			} else if (coder.routerModels === null) {
				void coder.loadModels();
			}
		} else if (coder.routerModels === null) {
			void coder.loadModels();
		}
		void coder.loadWebSearchConfigured();
		void coder.loadWorkspaceInstructions();
		void coder.loadSlack();
		void coder.loadMcpServers();
	});

	// Commit the textbox values back to whichever provider's slot
	// is active right now, then flip `activeProviderId` and load
	// the destination's picks. Keeps the modal's "save once at the
	// end" semantics: no IPC happens until the user clicks Save.
	function switchActiveProvider(nextId: string | null): void {
		// Always exit any open draft (add or edit) when a tab is
		// clicked, even if it's the currently-active one. Without
		// this, clicking `+ Add OpenRouter` and then clicking the
		// previously-active tab leaves the user stuck on the draft
		// form with no way out except Cancel.
		closeProviderDraft();
		if (nextId === activeProviderId) {
			return;
		}
		// Snapshot current textboxes into the outgoing slot.
		if (activeProviderId !== null) {
			providers = providers.map((p) =>
				p.id === activeProviderId
					? Object.assign({}, p, { standard_model: standardModel, cheap_model: cheapModel })
					: p,
			);
		}
		activeProviderId = nextId;
		if (nextId === null) {
			// HF: restore the HF picks the user typed earlier (or
			// from settings on initial load).
			const settings = coder.modelSettings;
			standardModel = settings?.standard_model ?? '';
			cheapModel = settings?.cheap_model ?? '';
			if (coder.routerModels === null) {
				void coder.loadModels();
			}
		} else {
			const entry = providers.find((p) => p.id === nextId);
			standardModel = entry?.standard_model ?? '';
			cheapModel = entry?.cheap_model ?? '';
			if (coder.providerModels[nextId] === undefined) {
				void coder.loadProviderModels(nextId);
			}
		}
		expandedModelId = null;
	}

	function openAddProvider(kind: ProviderKind): void {
		void (async () => {
			const id = await coder.newProviderId();
			const preset = presetForKind(kind);
			providerDraft = {
				id,
				label: preset?.label ?? '',
				kind,
				base_url: preset?.base_url ?? '',
				api_key: '',
				payload_cap: '',
				is_new: true,
			};
			probeMessage = null;
			probeError = null;
		})();
	}

	function openEditProvider(id: string): void {
		const entry = providers.find((p) => p.id === id);
		if (!entry) {
			return;
		}
		providerDraft = {
			id: entry.id,
			label: entry.label,
			kind: entry.kind,
			base_url: entry.base_url,
			api_key: '',
			payload_cap: typeof entry.payload_cap_mb === 'number' ? String(entry.payload_cap_mb) : '',
			is_new: false,
		};
		probeMessage = null;
		probeError = null;
		if (entry.kind === 'chat_gpt') {
			void coder.chatgptAccount(entry.id).then((account) => {
				chatgptAccounts = { ...chatgptAccounts, [entry.id]: account };
			});
		}
	}

	function closeProviderDraft(): void {
		providerDraft = null;
		probeMessage = null;
		probeError = null;
		probing = false;
	}

	async function onProbeDraft(): Promise<void> {
		if (providerDraft === null) {
			return;
		}
		const baseUrl = providerDraft.base_url.trim();
		if (baseUrl.length === 0) {
			probeError = 'Enter a base URL first.';
			return;
		}
		probing = true;
		probeError = null;
		probeMessage = null;
		try {
			const result = await coder.probeProvider(baseUrl, providerDraft.api_key.trim(), providerDraft.kind);
			if (result.model_count > 0) {
				const sample = result.sample_model_ids.slice(0, 3).join(', ');
				probeMessage = `OK — ${result.model_count} model${result.model_count === 1 ? '' : 's'} reachable${sample ? ` (e.g. ${sample}).` : '.'}`;
			} else {
				probeMessage =
					'OK — endpoint reachable, but it does not expose `/v1/models`. You can still type a model id directly.';
			}
		} catch (err) {
			probeError = formatError(err);
		} finally {
			probing = false;
		}
	}

	async function onSaveDraft(): Promise<void> {
		if (providerDraft === null) {
			return;
		}
		const draft = providerDraft;
		const label = draft.label.trim();
		const baseUrl = draft.base_url.trim();
		if (label.length === 0 || baseUrl.length === 0) {
			probeError = 'Label and base URL are required.';
			return;
		}
		const cleanedKey = draft.api_key.trim();
		try {
			// Persist the key first so the runner's `has_api_key`
			// flips to true at the moment the config lands.
			if (cleanedKey.length > 0) {
				await coder.setProviderApiKey(draft.id, cleanedKey);
			}
			await coder.saveProvider(draftConfig(draft, label, baseUrl));
			// Re-sync local working copy from the refreshed
			// settings so the segmented control + `has_api_key`
			// flags are right.
			if (coder.modelSettings) {
				providers = cloneProviders(coder.modelSettings.providers);
			}
			coder.forgetProviderModels(draft.id);
			// Switch the active provider to the new entry so the
			// catalog tab below loads its `/v1/models` automatically
			// — for built-in presets the user still has to pick a
			// standard model from there before the outer Save
			// button enables.
			if (draft.is_new) {
				switchActiveProvider(draft.id);
			}
			closeProviderDraft();
		} catch (err) {
			probeError = formatError(err);
		}
	}

	function draftConfig(draft: ProviderDraft, label: string, baseUrl: string): CoderProviderConfig {
		const existing = providers.find((p) => p.id === draft.id);
		const capMb = parseInt(draft.payload_cap, 10);
		return {
			id: draft.id,
			label,
			kind: draft.kind,
			base_url: baseUrl,
			standard_model: existing?.standard_model ?? '',
			cheap_model: existing?.cheap_model ?? '',
			payload_cap_mb: Number.isFinite(capMb) && capMb > 0 ? capMb : null,
			has_api_key: draft.api_key.trim().length > 0 || (existing?.has_api_key ?? false),
		};
	}

	// Saves the draft (sign-in needs the provider to exist), shows
	// the device code, opens the verification page, and waits for
	// approval. On success the new provider becomes active so its
	// model catalog loads.
	async function onChatGptSignIn(): Promise<void> {
		if (providerDraft === null || chatgptCode !== null) {
			return;
		}
		const draft = providerDraft;
		probeError = null;
		probeMessage = null;
		try {
			await coder.saveProvider(draftConfig(draft, draft.label.trim() || 'ChatGPT', draft.base_url.trim()));
			const code = await coder.chatgptStartLogin();
			chatgptCode = code;
			openUrl(code.verification_uri).catch(() => {
				// The link stays visible in the form.
			});
			const account = await coder.chatgptFinishLogin(draft.id, code);
			chatgptAccounts = { ...chatgptAccounts, [draft.id]: account };
			if (coder.modelSettings) {
				providers = cloneProviders(coder.modelSettings.providers);
			}
			coder.forgetProviderModels(draft.id);
			if (providerDraft?.id !== draft.id) {
				return;
			}
			if (draft.is_new) {
				switchActiveProvider(draft.id);
			}
			closeProviderDraft();
		} catch (err) {
			probeError = formatError(err);
		} finally {
			chatgptCode = null;
		}
	}

	async function onClearDraftKey(): Promise<void> {
		if (providerDraft === null) {
			return;
		}
		try {
			await coder.clearProviderApiKey(providerDraft.id);
			if (coder.modelSettings) {
				providers = cloneProviders(coder.modelSettings.providers);
			}
			const wasChatGpt = providerDraft.kind === 'chat_gpt';
			if (wasChatGpt) {
				chatgptAccounts = { ...chatgptAccounts, [providerDraft.id]: null };
			}
			providerDraft = { ...providerDraft, api_key: '' };
			probeMessage = wasChatGpt ? 'Signed out.' : 'API key cleared.';
		} catch (err) {
			probeError = formatError(err);
		}
	}

	async function onDeleteDraft(): Promise<void> {
		if (providerDraft === null || providerDraft.is_new) {
			return;
		}
		const id = providerDraft.id;
		try {
			await coder.deleteProvider(id);
			if (coder.modelSettings) {
				providers = cloneProviders(coder.modelSettings.providers);
			}
			subagentModels = subagentModels.filter((row) => row.provider !== id);
			if (activeProviderId === id) {
				switchActiveProvider(null);
			}
			closeProviderDraft();
		} catch (err) {
			probeError = formatError(err);
		}
	}

	const activeProvider = $derived(
		activeProviderId === null ? null : (providers.find((p) => p.id === activeProviderId) ?? null),
	);
	const isHfActive = $derived(activeProviderId === null);
	// OpenRouter credit status for the active provider tab.
	// `undefined` = not fetched yet (or not applicable), `null` =
	// fetch failed. Fetched lazily by the effect below the first
	// time the tab is shown with a key configured; the Refresh
	// gesture re-fetches on demand.
	const activeCredits = $derived(
		activeProvider !== null && activeProvider.kind === 'open_router'
			? coder.providerCredits[activeProvider.id]
			: undefined,
	);
	$effect(() => {
		const entry = activeProvider;
		if (entry === null || entry.kind !== 'open_router' || !entry.has_api_key) {
			return;
		}
		if (coder.providerCredits[entry.id] === undefined) {
			void coder.loadProviderCredits(entry.id);
		}
	});

	// Dollar figures from OpenRouter span "$0.0042 used" keys to
	// "$500 topped-up" accounts; two decimals except tiny non-zero
	// values, which get four so they don't render as $0.00.
	function fmtUsd(n: number): string {
		const abs = Math.abs(n);
		const digits = abs > 0 && abs < 1 ? 4 : 2;
		return `${n < 0 ? '-' : ''}$${abs.toFixed(digits)}`;
	}
	// Human-readable name for the currently-active provider —
	// used by the lock-row label so the user can confirm at a
	// glance which provider they're about to pin.
	const activeProviderLabel = $derived(activeProvider !== null ? activeProvider.label : 'Hugging Face');
	// While drafting a brand-new provider, no existing tab is
	// "the active one" — the modal's primary content is the
	// draft form. Editing an existing provider still highlights
	// its tab (you're configuring that same provider).
	const draftingNew = $derived(providerDraft !== null && providerDraft.is_new);
	// `/v1/models` rows for the active user provider, when any.
	// `null` = still loading; `[]` = no catalog (server doesn't
	// expose `/v1/models`, or we got an error and cached an empty
	// array so the spinner stops).
	const providerCatalog = $derived(activeProviderId === null ? null : (coder.providerModels[activeProviderId] ?? null));
	const filteredProviderCatalog = $derived.by(() => {
		const rows = providerCatalog ?? [];
		const needle = modelSearch.trim().toLowerCase();
		if (needle.length === 0) {
			return rows;
		}
		return rows.filter(
			(r) => r.id.toLowerCase().includes(needle) || (r.owned_by?.toLowerCase().includes(needle) ?? false),
		);
	});

	// Reasoning-effort chips for the standard model. A catalog that
	// lists levels (ChatGPT) or says "no reasoning" (OpenRouter) wins;
	// otherwise the fixed list. A saved effort the model doesn't take
	// stays visible, flagged, because the backend drops it on the wire.
	const standardCatalogRow = $derived(providerCatalog?.find((r) => r.id === standardModel.trim()) ?? null);
	const effortLevels = $derived<readonly string[]>(standardCatalogRow?.reasoning_levels ?? FIXED_REASONING_EFFORTS);
	const effortChips = $derived(
		reasoningEffort !== null && !effortLevels.includes(reasoningEffort)
			? [...effortLevels, reasoningEffort]
			: effortLevels,
	);
	const effortDefault = $derived(standardCatalogRow?.default_reasoning_level ?? null);
	const effortNotSent = $derived(activeProvider?.kind === 'anthropic');

	async function onSaveWebKey(): Promise<void> {
		const trimmed = webKeyDraft.trim();
		if (trimmed.length === 0) {
			webKeyError = 'Paste a Tavily API key first.';
			return;
		}
		webKeySaving = true;
		webKeyError = null;
		try {
			await coder.saveWebSearchKey(trimmed);
			webKeyDraft = '';
		} catch (err) {
			webKeyError = formatError(err);
		} finally {
			webKeySaving = false;
		}
	}

	async function onClearWebKey(): Promise<void> {
		webKeySaving = true;
		webKeyError = null;
		try {
			await coder.clearWebSearchKey();
			webKeyDraft = '';
		} catch (err) {
			webKeyError = formatError(err);
		} finally {
			webKeySaving = false;
		}
	}

	function modelMatches(model: RouterModel, needle: string, tier: 'standard' | 'cheap'): boolean {
		if (tier === 'standard' && !model.supports_tools_anywhere) {
			return false;
		}
		if (needle.length === 0) {
			return true;
		}
		if (model.id.toLowerCase().includes(needle) || model.owned_by.toLowerCase().includes(needle)) {
			return true;
		}
		return model.providers.some((p) => p.provider.toLowerCase().includes(needle));
	}

	const filteredModels = $derived.by(() => {
		const needle = modelSearch.trim().toLowerCase();
		return (coder.routerModels ?? []).filter((m) => modelMatches(m, needle, editingTier));
	});

	function currentTierSlug(): string {
		return editingTier === 'standard' ? standardModel : cheapModel;
	}

	function isPickedFor(model: RouterModel, provider: RouterProvider): boolean {
		return currentTierSlug() === `${model.id}:${provider.provider}`;
	}

	function pickProvider(model: RouterModel, provider: RouterProvider): void {
		const slug = `${model.id}:${provider.provider}`;
		if (editingTier === 'standard') {
			standardModel = slug;
		} else {
			cheapModel = slug;
		}
	}

	function toggleExpanded(modelId: string): void {
		expandedModelId = expandedModelId === modelId ? null : modelId;
	}

	function formatContext(tokens: number | null): string {
		if (tokens === null) {
			return '—';
		}
		if (tokens >= 1_000_000) {
			return `${(tokens / 1_000_000).toFixed(tokens % 1_000_000 === 0 ? 0 : 1)}M`;
		}
		if (tokens >= 1_000) {
			return `${Math.round(tokens / 1_000)}k`;
		}
		return `${tokens}`;
	}

	// Round to 3 decimals, then strip trailing zeros so `0.7` stays
	// `0.7` while `0.7499999999999999` (router's f64 artefact)
	// becomes `0.75` and `0.135` stays `0.135`. Prices are dollars
	// per million tokens so three decimals is overkill in 99% of
	// cases, but free to keep for the few three-decimal advertised
	// rates the router actually has (`0.135`, `0.269`).
	function formatPrice(n: number): string {
		return `$${parseFloat(n.toFixed(3))}`;
	}

	function formatPriceCell(pricing: { input: number; output: number } | null): string {
		if (pricing === null) {
			return '—';
		}
		return `${formatPrice(pricing.input)}/${formatPrice(pricing.output)}`;
	}

	function formatPriceRange(min: number, max: number): string {
		if (min === max) {
			return formatPrice(min);
		}
		return `${formatPrice(min)}–${formatPrice(max)}`;
	}

	function formatLatency(ms: number | null): string {
		if (ms === null) {
			return '—';
		}
		if (ms >= 1000) {
			return `${(ms / 1000).toFixed(1)}s`;
		}
		return `${Math.round(ms)}ms`;
	}

	function formatThroughput(tps: number | null): string {
		if (tps === null) {
			return '—';
		}
		if (tps >= 100) {
			return `${Math.round(tps)} tok/s`;
		}
		return `${tps.toFixed(1)} tok/s`;
	}

	// Header summary for a collapsed row. Returns the chips
	// (context, in price range, out price range, throughput) as a
	// flat object so the template doesn't re-walk the providers
	// list for each cell.
	function summaryFor(model: RouterModel): {
		context: string | null;
		priceIn: string | null;
		priceOut: string | null;
		throughput: string | null;
	} {
		const ctxs = model.providers.map((p) => p.context_length).filter((c): c is number => c !== null);
		const maxCtx = ctxs.length > 0 ? Math.max(...ctxs) : null;

		const inPrices = model.providers.map((p) => p.pricing?.input ?? null).filter((v): v is number => v !== null);
		const outPrices = model.providers.map((p) => p.pricing?.output ?? null).filter((v): v is number => v !== null);

		const tpsList = model.providers.map((p) => p.throughput).filter((t): t is number => t !== null);
		const maxTps = tpsList.length > 0 ? Math.max(...tpsList) : null;

		return {
			context: maxCtx === null ? null : `${formatContext(maxCtx)} ctx`,
			priceIn: inPrices.length === 0 ? null : `${formatPriceRange(Math.min(...inPrices), Math.max(...inPrices))}/M in`,
			priceOut:
				outPrices.length === 0 ? null : `${formatPriceRange(Math.min(...outPrices), Math.max(...outPrices))}/M out`,
			throughput: maxTps === null ? null : `up to ${formatThroughput(maxTps)}`,
		};
	}

	// Resolve a wire slug (`owner/name` or `owner/name:provider`) to a
	// catalog entry. Returns the matched `RouterModel` together with
	// the specific provider when the slug carried a `:provider`
	// suffix that actually exists on the model. Synthetic suffixes
	// (`:fastest`, `:cheapest`, `:preferred`) or typos fall through
	// with `provider: null` so the caller renders the model-wide
	// fallback; same shape as a bare slug.
	function resolveSlug(slug: string): { model: RouterModel; provider: RouterProvider | null } | null {
		const trimmed = slug.trim();
		if (trimmed.length === 0 || coder.routerModels === null) {
			return null;
		}
		const colon = trimmed.indexOf(':');
		const modelId = colon === -1 ? trimmed : trimmed.slice(0, colon);
		const providerName = colon === -1 ? null : trimmed.slice(colon + 1);
		const model = coder.routerModels.find((m) => m.id === modelId);
		if (!model) {
			return null;
		}
		if (providerName === null) {
			return { model, provider: null };
		}
		const provider = model.providers.find((p) => p.provider === providerName) ?? null;
		return { model, provider };
	}

	// One-line "what does this slug get me" string. Shown under each
	// model field next to the hint copy. `null` when the slug doesn't
	// match anything in the catalog (custom string, catalog not yet
	// fetched) — caller falls back to the plain hint in that case.
	function slugDetails(slug: string): string | null {
		const hit = resolveSlug(slug);
		if (hit === null) {
			return null;
		}
		// Pick the "representative" provider whose numbers we'll show:
		// the explicit one when the slug pinned it, else the one with
		// the best throughput (tie-broken by lowest input price), else
		// the first provider with any pricing, else give up.
		let provider: RouterProvider | null = hit.provider;
		let tag: string;
		if (provider !== null) {
			tag = `(${provider.provider})`;
		} else {
			provider = pickRepresentative(hit.model);
			if (provider === null) {
				return null;
			}
			tag = `(via ${provider.provider})`;
		}
		const parts: string[] = [];
		if (provider.context_length !== null) {
			parts.push(`${formatContext(provider.context_length)} ctx`);
		}
		if (provider.pricing !== null) {
			parts.push(`${formatPrice(provider.pricing.input)}/${formatPrice(provider.pricing.output)} per M`);
		}
		if (provider.throughput !== null) {
			parts.push(formatThroughput(provider.throughput));
		}
		if (parts.length === 0) {
			return null;
		}
		return `${parts.join(' · ')} ${tag}`;
	}

	function pickRepresentative(model: RouterModel): RouterProvider | null {
		const withTps = model.providers.filter((p) => p.throughput !== null);
		if (withTps.length > 0) {
			return withTps.reduce((best, p) => {
				if (best.throughput === null) {
					return p;
				}
				if (p.throughput === null) {
					return best;
				}
				if (p.throughput > best.throughput) {
					return p;
				}
				if (p.throughput === best.throughput) {
					const bestIn = best.pricing?.input ?? Number.POSITIVE_INFINITY;
					const pIn = p.pricing?.input ?? Number.POSITIVE_INFINITY;
					return pIn < bestIn ? p : best;
				}
				return best;
			});
		}
		const withPricing = model.providers.find((p) => p.pricing !== null);
		return withPricing ?? null;
	}

	const standardDetails = $derived(slugDetails(standardModel));
	const cheapDetails = $derived(slugDetails(cheapModel));

	// Editor binding for the cap input next to the standard /
	// cheap model fields, in **thousands of tokens** (k) — `500`
	// means a 500k cap. `''` means "no cap". The derived getter
	// reads `slugCaps[slug]` (tokens) and renders it in k; the
	// setter writes back tokens (×1000), removing the entry on
	// clear so the saved `context_window_overrides` map stays
	// minimal. Keying off the live slug means switching the model's
	// slug flips the cap input to whatever's stored against the
	// new slug — caps survive a model swap.
	function readCapFor(slug: string): string {
		const trimmed = slug.trim();
		if (trimmed.length === 0) {
			return '';
		}
		const v = slugCaps[trimmed];
		if (v === undefined || v === 0) {
			return '';
		}
		// Round to the nearest k; sub-k caps (never typed, but a
		// hand-edited state.json could hold one) still round-trip.
		return String(Math.round(v / 1000));
	}
	function writeCapFor(slug: string, raw: string): void {
		const trimmed = slug.trim();
		if (trimmed.length === 0) {
			return;
		}
		const digits = raw.replace(/\D+/g, '');
		const next = { ...slugCaps };
		if (digits.length === 0) {
			delete next[trimmed];
		} else {
			const n = Number(digits);
			if (Number.isFinite(n) && n > 0) {
				next[trimmed] = n * 1000;
			} else {
				delete next[trimmed];
			}
		}
		slugCaps = next;
	}
	const standardCapInput = $derived(readCapFor(standardModel));
	const cheapCapInput = $derived(readCapFor(cheapModel));

	// Pretty `250k` / `1M` for the cap hint. Uses the same
	// formatter the catalog rows do so a `250000` cap reads as
	// `250k` next to the model's catalog window of `1M`.
	function shortTokens(n: number): string {
		if (n >= 1_000_000) {
			return `${(n / 1_000_000).toFixed(n % 1_000_000 === 0 ? 0 : 1)}M`;
		}
		if (n >= 1_000) {
			return `${Math.round(n / 1_000)}k`;
		}
		return `${n}`;
	}

	// The model's catalog context window for the slug, shown next
	// to the cap input so the user caps against a known ceiling
	// rather than guessing. `null` when the slug isn't resolvable
	// to a catalog entry (custom provider, catalog not loaded).
	function catalogCtxFor(slug: string): number | null {
		const hit = resolveSlug(slug);
		if (hit === null) {
			return null;
		}
		const provider = hit.provider ?? pickRepresentative(hit.model);
		return provider?.context_length ?? null;
	}
	const standardCatalogCtx = $derived(catalogCtxFor(standardModel));
	const cheapCatalogCtx = $derived(catalogCtxFor(cheapModel));

	// Orgs we surface in the bill-to dropdown: only the ones the user
	// explicitly authorized moon-ide for at the OAuth consent screen.
	// HF flags those by emitting a `roleInOrg` value; an org the user
	// is a member of but didn't tick stays in the userinfo response
	// with a `null` role and is filtered here — we have no signal
	// about it. The "Personal account" option (rendered separately
	// below) is always available regardless of org consent.
	const orgs = $derived((coder.status?.identity?.orgs ?? []).filter((o) => o.role_in_org !== null));
	const hfIdentity = $derived(coder.status?.identity ?? null);

	async function onHfSignOut(): Promise<void> {
		const ok = await confirm('Sign out of Hugging Face?', { title: 'Sign out', kind: 'warning' });
		if (!ok) {
			return;
		}
		await coder.signOut();
		onClose();
	}

	// Built-in providers (OpenRouter, Anthropic, ChatGPT, Gemini) require an
	// explicit standard-model pick from the catalog before Save
	// can fire — there's no sensible hardcoded default per
	// preset, and an empty slug would 404 on the first turn. The
	// HF route and free-form Custom providers stay loose: HF has
	// a backend-side default; Custom is intentionally hand-edit
	// territory.
	const requiresStandardPick = $derived(activeProvider !== null && activeProvider.kind !== 'custom');
	const standardModelSelected = $derived(standardModel.trim().length > 0);
	const saveBlockedBecauseNoStandard = $derived(requiresStandardPick && !standardModelSelected);

	async function onSave(): Promise<void> {
		saving = true;
		saveError = null;
		// Commit the textbox values back to whichever slot is
		// currently active before snapshotting the picker state.
		const standard = standardModel.trim();
		const cheap = cheapModel.trim();
		let hfStandard = coder.modelSettings?.standard_model ?? '';
		let hfCheap = coder.modelSettings?.cheap_model ?? '';
		let providersToSave = cloneProviders(providers);
		if (activeProviderId === null) {
			hfStandard = standard;
			hfCheap = cheap;
		} else {
			providersToSave = providersToSave.map((p) =>
				p.id === activeProviderId ? Object.assign({}, p, { standard_model: standard, cheap_model: cheap }) : p,
			);
		}
		// Resolve the lock state into the wire-shape tagged enum.
		// `null` (no lock) means: writes flow to the global
		// default. `{kind:'hf'}` / `{kind:'user',id}` pin this
		// workspace to whichever provider the modal currently
		// shows active.
		const providerLock: CoderProviderLock | null = providerLocked
			? activeProviderId === null
				? { kind: 'hf' }
				: { kind: 'user', id: activeProviderId }
			: null;
		const subagentModelsToSave: SubagentModelOption[] = [];
		const seenSubagentIds = new Set<string>();
		for (const row of subagentModels) {
			const id = row.id.trim();
			if (id.length === 0 || seenSubagentIds.has(id)) {
				continue;
			}
			seenSubagentIds.add(id);
			subagentModelsToSave.push({
				id,
				provider: row.provider === 'hf' ? { kind: 'hf' } : { kind: 'user', id: row.provider },
				model: row.model.trim(),
				note: row.note.trim(),
			});
		}
		const next: CoderModelSettings = {
			standard_model: hfStandard,
			cheap_model: hfCheap,
			bill_to: billTo.trim(),
			active_provider: activeProviderId,
			providers: providersToSave,
			// Drop empty/zero caps before sending — keeps the
			// persisted map minimal and matches the runner-side
			// "treat 0 as no cap" defensive behaviour.
			context_window_overrides: Object.fromEntries(
				Object.entries(slugCaps).filter(([, v]) => Number.isFinite(v) && v > 0),
			),
			rotation: rotation.map((m) => m.trim()).filter((m) => m.length > 0),
			reasoning_effort: reasoningEffort,
			provider_lock: providerLock,
			subagent_models: subagentModelsToSave,
			// Read-only field; the runner ignores it on write and
			// recomputes it on the post-save re-read.
			resolved_standard_model: '',
		};
		try {
			// An instructions edit left open is saved too: clicking the
			// dialog's Save after typing it means "keep this".
			if (instructionsDraft !== null && instructionsDraft.trim() !== (coder.workspaceInstructions ?? '')) {
				await coder.saveWorkspaceInstructions(instructionsDraft);
				instructionsDraft = null;
			}
			await coder.saveModelSettings(next);
			onClose();
		} catch (err) {
			saveError = formatError(err);
		} finally {
			saving = false;
		}
	}

	function moveFallback(i: number, delta: number): void {
		// `↑` from the top of the chain promotes the fallback to be
		// the main model, demoting the current pick into its slot —
		// the chain is conceptually `[main, ...fallbacks]`, so the
		// arrows work across that boundary too.
		if (i === 0 && delta === -1) {
			const promoted = rotation[0];
			if (!promoted) {
				return;
			}
			const demoted = standardModel.trim() || (coder.modelSettings?.resolved_standard_model ?? '');
			standardModel = promoted;
			rotation = demoted ? [demoted, ...rotation.slice(1)] : rotation.slice(1);
			return;
		}
		const j = i + delta;
		if (j < 0 || j >= rotation.length) {
			return;
		}
		const next = [...rotation];
		[next[i], next[j]] = [next[j] as string, next[i] as string];
		rotation = next;
	}

	function addFallback(): void {
		const slug = rotationAddDraft.trim();
		if (!slug) {
			return;
		}
		rotationAddDraft = '';
		rotation = [...rotation, slug];
	}

	function onCancel(): void {
		onClose();
	}

	function onBackdropClick(e: MouseEvent): void {
		if (e.target === e.currentTarget) {
			onClose();
		}
	}

	function onKeydown(e: KeyboardEvent): void {
		if (e.key === 'Escape') {
			e.stopPropagation();
			onClose();
		}
	}
</script>

<div
	class="overlay"
	role="dialog"
	aria-modal="true"
	aria-label="Coder model settings"
	tabindex="-1"
	onclick={onBackdropClick}
	onkeydown={onKeydown}
>
	<div class="card">
		<header>
			<h2>Coder model settings</h2>
			<button type="button" class="close" aria-label="Close" onclick={onCancel}>×</button>
		</header>

		<!-- Provider switcher. HF is always implicit + first;
			 user-added providers sit alongside, and the `+ Add`
			 button opens the inline editor below. Switching here
			 commits the textbox picks to the outgoing slot and
			 loads the destination's picks — no IPC until Save. -->
		<section class="provider-switcher" aria-label="Active provider">
			<button
				type="button"
				class="provider-tab"
				class:active={activeProviderId === null && !draftingNew}
				onclick={() => switchActiveProvider(null)}
			>
				Hugging Face
			</button>
			{#each providers as p (p.id)}
				<button
					type="button"
					class="provider-tab"
					class:active={activeProviderId === p.id && !draftingNew}
					onclick={() => switchActiveProvider(p.id)}
					title={p.base_url}
				>
					{p.label}
					{#if p.kind === 'chat_gpt' && !p.has_api_key}
						<span class="provider-tab-flag" title="Not signed in to ChatGPT">signed out</span>
					{:else if !p.has_api_key && !isLocalUrl(p.base_url)}
						<span class="provider-tab-flag" title="No API key configured">no key</span>
					{/if}
				</button>
			{/each}
			<span class="provider-add-row">
				<span class="provider-add-label">+ Add</span>
				{#each BUILTIN_PRESETS as preset (preset.kind)}
					<button
						type="button"
						class="provider-tab add"
						onclick={() => openAddProvider(preset.kind)}
						title={preset.base_url}
					>
						{preset.label}
					</button>
				{/each}
				<button type="button" class="provider-tab add" onclick={() => openAddProvider('custom')}>Custom…</button>
			</span>
			{#if activeProvider !== null}
				<button type="button" class="provider-edit" onclick={() => openEditProvider(activeProvider.id)}>Edit</button>
			{/if}
		</section>

		<!-- Per-workspace provider lock. When ON, the workspace
			 sticks with whatever's currently active in the modal,
			 even if another workspace's modal flips the global
			 default. The toggle is per-workspace state — it lives
			 in `session.json`, not the global `state.json`. -->
		<section class="provider-lock-row" aria-label="Provider lock">
			<label class="provider-lock-toggle">
				<input type="checkbox" bind:checked={providerLocked} disabled={workspace.workspaceName === null} />
				<span class="provider-lock-label">
					Lock provider to this workspace
					{#if workspace.workspaceName !== null}
						<span class="provider-lock-workspace">({workspace.workspaceName})</span>
					{/if}
				</span>
			</label>
			<span class="provider-lock-hint">
				{#if providerLocked}
					Locked to <strong>{activeProviderLabel}</strong>. Other workspaces can switch freely; this one stays put.
				{:else}
					Off — this workspace follows the global active provider.
				{/if}
			</span>
		</section>

		{#if providerDraft !== null}
			{@const preset = presetForKind(providerDraft.kind)}
			<section class="provider-draft" aria-label="Provider details">
				<div class="draft-grid">
					<label class="field">
						<span class="label-row"><span class="label-name">Label</span></span>
						<input
							type="text"
							bind:value={providerDraft.label}
							placeholder={preset?.label ?? 'My provider'}
							spellcheck="false"
							autocomplete="off"
						/>
					</label>
					<label class="field">
						<span class="label-row">
							<span class="label-name">Base URL</span>
							{#if preset !== null}
								<span class="key-status configured">{preset.label} preset</span>
							{/if}
						</span>
						<input
							type="text"
							bind:value={providerDraft.base_url}
							placeholder={preset?.base_url ?? 'https://example.com/v1'}
							spellcheck="false"
							autocomplete="off"
							readonly={preset !== null}
						/>
						{#if preset !== null}
							<span class="hint">
								Built-in preset — URL is locked to the upstream API root. Pick <em>Custom…</em> instead if you need a different
								endpoint.
							</span>
						{/if}
					</label>
					{#if providerDraft.kind === 'chat_gpt'}
						{@const account = chatgptAccounts[providerDraft.id]}
						{@const signedIn = providers.find((p) => p.id === providerDraft?.id)?.has_api_key ?? false}
						<div class="field draft-key">
							<span class="label-row">
								<span class="label-name">ChatGPT account</span>
								{#if signedIn}
									<span class="key-status configured">signed in</span>
								{:else}
									<span class="key-status missing">signed out</span>
								{/if}
							</span>
							{#if chatgptCode !== null}
								<span class="hint">
									Enter <strong class="chatgpt-code">{chatgptCode.user_code}</strong> at
									<a href={chatgptCode.verification_uri} target="_blank" rel="noreferrer noopener"
										>{chatgptCode.verification_uri}</a
									>. Waiting for approval…
								</span>
							{:else if signedIn && account}
								<span class="hint">
									{account.email ?? 'Signed in'}{account.plan_type ? ` · ${account.plan_type} plan` : ''}
								</span>
							{/if}
							<span class="hint">
								Uses your ChatGPT Plus/Pro plan's Codex allowance instead of API billing. Sign-in runs on the machine
								hosting this workspace and is stored in its OS keyring. If ChatGPT refuses, enable device code login for
								Codex in ChatGPT's security settings.
							</span>
						</div>
					{:else}
						<label class="field draft-key">
							<span class="label-row">
								<span class="label-name">API key</span>
								{#if !providerDraft.is_new}
									{@const existing = providers.find((p) => p.id === providerDraft?.id)}
									{#if existing?.has_api_key}
										<span class="key-status configured">key configured</span>
									{:else}
										<span class="key-status missing">no key</span>
									{/if}
								{/if}
							</span>
							<input
								type="password"
								bind:value={providerDraft.api_key}
								placeholder={providerDraft.is_new
									? (preset?.key?.placeholder ?? 'sk-...')
									: 'Paste a new key to replace'}
								spellcheck="false"
								autocomplete="off"
							/>
							<span class="hint">
								{#if preset?.key}
									Get a key at <a href={preset.key.dashboard_url} target="_blank" rel="noreferrer noopener">
										{preset.key.dashboard_label}
									</a>.
								{/if}
								Stored in your OS keyring, never read back into this dialog. Leave blank for keyless local servers (<code
									>localhost</code
								>, <code>*.local</code>).
							</span>
						</label>
						<label class="field">
							<span class="label-row"><span class="label-name">Payload cap (MB)</span></span>
							<input
								type="text"
								inputmode="numeric"
								bind:value={providerDraft.payload_cap}
								placeholder="uncapped"
								spellcheck="false"
								autocomplete="off"
							/>
							<span class="hint">
								Max request-body size the endpoint accepts. Past ~85 % of it, the oldest screenshots are elided from
								outgoing requests (never from the session). Leave empty for uncapped.
							</span>
						</label>
					{/if}
				</div>
				<div class="draft-actions">
					{#if providerDraft.kind === 'chat_gpt'}
						<button type="button" class="secondary" onclick={onChatGptSignIn} disabled={chatgptCode !== null}>
							{chatgptCode !== null ? 'Waiting…' : 'Sign in with ChatGPT'}
						</button>
					{:else}
						<button type="button" class="secondary" onclick={onProbeDraft} disabled={probing}>
							{probing ? 'Probing…' : 'Verify'}
						</button>
					{/if}
					{#if !providerDraft.is_new}
						<button type="button" class="secondary" onclick={onClearDraftKey}>
							{providerDraft.kind === 'chat_gpt' ? 'Sign out' : 'Clear key'}
						</button>
						<button type="button" class="danger" onclick={onDeleteDraft}>Delete provider</button>
					{/if}
					<span class="flex-spacer"></span>
					<button type="button" class="secondary" onclick={closeProviderDraft}>Close</button>
					<button type="button" class="primary" onclick={onSaveDraft}>
						{providerDraft.is_new ? 'Save provider' : 'Save changes'}
					</button>
				</div>
				{#if probeError !== null}
					<p class="error">{probeError}</p>
				{:else if probeMessage !== null}
					<p class="probe-ok">{probeMessage}</p>
				{/if}
			</section>
		{/if}

		{#if providerDraft === null}
			<section class="fields">
				<label class="field" class:tier-active={editingTier === 'standard'}>
					<span class="label-row">
						<span class="label-name">Standard model</span>
						{#if editingTier === 'standard'}
							<span class="tier-flag" title="Catalog clicks below will populate this field">catalog target</span>
						{/if}
					</span>
					<input
						type="text"
						bind:value={standardModel}
						placeholder="Qwen/Qwen3.5-397B-A17B:scaleway"
						spellcheck="false"
						autocomplete="off"
						onfocusin={() => (editingTier = 'standard')}
					/>
					<span class="hint">
						Drives the main agent loop and every sub-agent. Empty = built-in default.
						{#if standardDetails !== null}
							<span class="stats">· {standardDetails}</span>
						{/if}
					</span>
					<span class="cap-row">
						<span class="cap-label">Cap context to</span>
						<input
							type="text"
							class="cap-input"
							inputmode="numeric"
							value={standardCapInput}
							placeholder={standardCatalogCtx !== null ? shortTokens(standardCatalogCtx) : 'model max'}
							spellcheck="false"
							autocomplete="off"
							disabled={standardModel.trim().length === 0}
							oninput={(e) => writeCapFor(standardModel, (e.target as HTMLInputElement).value)}
							onfocusin={() => (editingTier = 'standard')}
						/>
						<span class="cap-unit">k</span>
						{#if standardCatalogCtx !== null}
							<span class="cap-hint" title="The model's catalog context window"
								>/ {shortTokens(standardCatalogCtx)}</span
							>
						{/if}
					</span>
				</label>

				<label class="field" class:tier-active={editingTier === 'cheap'}>
					<span class="label-row">
						<span class="label-name">Cheap model</span>
						{#if editingTier === 'cheap'}
							<span class="tier-flag" title="Catalog clicks below will populate this field">catalog target</span>
						{/if}
					</span>
					<input
						type="text"
						bind:value={cheapModel}
						placeholder="Qwen/Qwen3-Coder-30B-A3B-Instruct:scaleway"
						spellcheck="false"
						autocomplete="off"
						onfocusin={() => (editingTier = 'cheap')}
					/>
					<span class="hint">
						Used for commit messages, branch names, compaction summaries, folder summaries.
						{#if cheapDetails !== null}
							<span class="stats">· {cheapDetails}</span>
						{/if}
					</span>
					<span class="cap-row">
						<span class="cap-label">Cap context to</span>
						<input
							type="text"
							class="cap-input"
							inputmode="numeric"
							value={cheapCapInput}
							placeholder={cheapCatalogCtx !== null ? shortTokens(cheapCatalogCtx) : 'model max'}
							spellcheck="false"
							autocomplete="off"
							disabled={cheapModel.trim().length === 0}
							oninput={(e) => writeCapFor(cheapModel, (e.target as HTMLInputElement).value)}
							onfocusin={() => (editingTier = 'cheap')}
						/>
						<span class="cap-unit">k</span>
						{#if cheapCatalogCtx !== null}
							<span class="cap-hint" title="The model's catalog context window">/ {shortTokens(cheapCatalogCtx)}</span>
						{/if}
					</span>
				</label>

				{#if activeProvider !== null && activeProvider.kind === 'open_router'}
					{@const orId = activeProvider.id}
					<div class="field">
						<span class="label-row">
							<span class="label-name">Credits</span>
							{#if activeProvider.has_api_key}
								<button
									type="button"
									class="catalog-refresh"
									title="Re-fetch the credit balance from OpenRouter"
									onclick={() => coder.loadProviderCredits(orId)}
								>
									Refresh
								</button>
							{/if}
						</span>
						{#if !activeProvider.has_api_key}
							<span class="hint">Add an API key to see the remaining credit balance.</span>
						{:else if activeCredits === undefined}
							<span class="hint">Loading credit balance…</span>
						{:else if activeCredits === null}
							<span class="hint">Balance unavailable — check the API key, or hit Refresh to retry.</span>
						{:else}
							<span class="credits-line">
								<strong>{fmtUsd(activeCredits.total_credits - activeCredits.total_usage)}</strong> remaining
								<span class="credits-detail">
									· {fmtUsd(activeCredits.total_usage)} of {fmtUsd(activeCredits.total_credits)} used
									{#if activeCredits.is_free_tier}
										· free tier
									{/if}
								</span>
							</span>
							<span class="hint">
								{#if activeCredits.key_limit !== null && activeCredits.key_limit !== undefined}
									This key: {fmtUsd(activeCredits.key_usage)} used, {fmtUsd(activeCredits.key_limit_remaining ?? 0)} left
									of its {fmtUsd(activeCredits.key_limit)} cap.
								{:else}
									This key: {fmtUsd(activeCredits.key_usage)} used · no per-key spend cap.
								{/if}
							</span>
						{/if}
					</div>
				{/if}

				{#if isHfActive}
					<label class="field">
						<span class="label-row">
							<span class="label-name">Bill to</span>
						</span>
						<select class="bill-to" bind:value={billTo}>
							<option value="">Personal account</option>
							{#each orgs as org (org.slug ?? org.name)}
								<option value={org.slug ?? org.name} disabled={!org.can_pay}>
									{org.name}
									{#if org.slug !== null && org.slug !== org.name}
										({org.slug})
									{/if}
									{#if org.is_enterprise}— enterprise{/if}
									{#if !org.can_pay}— can't pay{/if}
								</option>
							{/each}
						</select>
						<span class="hint">
							Sent as <code>X-HF-Bill-To</code>. Personal = your own HF account. Orgs you've authorized moon-ide for
							show up here; ones that can't pay are disabled. If an org you expect is missing, sign out and back in and
							tick it at the OAuth consent screen.
						</span>
					</label>

					<div class="field">
						<span class="label-row">
							<span class="label-name">Fallbacks</span>
						</span>
						{#each rotation as slug, i (slug + i)}
							<div class="rotation-row">
								<span class="rotation-slug" title={slug}>{slug}</span>
								<button
									type="button"
									class="rot-btn"
									title={i === 0 ? 'Make this the main model (current pick becomes the first fallback)' : 'Try earlier'}
									onclick={() => moveFallback(i, -1)}>↑</button
								>
								<button
									type="button"
									class="rot-btn"
									title="Try later"
									disabled={i === rotation.length - 1}
									onclick={() => moveFallback(i, 1)}>↓</button
								>
								<button
									type="button"
									class="rot-btn danger"
									title="Remove from the chain"
									onclick={() => (rotation = rotation.toSpliced(i, 1))}>✕</button
								>
							</div>
						{/each}
						<div class="rotation-row">
							<input
								class="rotation-add"
								bind:value={rotationAddDraft}
								onkeydown={(e) => {
									if (e.key === 'Enter') {
										e.preventDefault();
										addFallback();
									}
								}}
								placeholder="owner/name[:provider] to append"
								spellcheck="false"
							/>
							<button type="button" class="rot-btn" onclick={addFallback} disabled={!rotationAddDraft.trim()}
								>Add</button
							>
						</div>
						<span class="hint">
							Tried in order when the active model stays rate-limited (or 502/503/504) through the whole backoff. A
							rescue sticks for the rest of the turn; the next turn starts from your pick again. Applied on save.
						</span>
					</div>
				{/if}

				{#if hfIdentity}
					<div class="field">
						<span class="label-row">
							<span class="label-name">Hugging Face account</span>
						</span>
						<div class="hf-account">
							<span>Signed in as <strong>{hfIdentity.username}</strong></span>
							<button type="button" class="secondary" onclick={onHfSignOut}>Sign out</button>
						</div>
						<span class="hint">Used for HF inference and trace sync.</span>
					</div>
				{/if}

				<div class="field">
					<span class="label-row">
						<span class="label-name">Reasoning depth</span>
					</span>
					<span class="effort-chips">
						<button
							type="button"
							class="effort-chip"
							class:selected={reasoningEffort === null}
							title="Provider default — no effort is sent"
							onclick={() => (reasoningEffort = null)}
							>default{effortDefault !== null ? ` (${effortDefault})` : ''}</button
						>
						{#each effortChips as lvl (lvl)}
							{@const unsupported = !effortLevels.includes(lvl)}
							<button
								type="button"
								class="effort-chip"
								class:selected={reasoningEffort === lvl}
								class:unsupported
								title={unsupported ? `${standardModel.trim()} doesn't accept this; nothing is sent` : undefined}
								onclick={() => (reasoningEffort = lvl)}>{lvl}</button
							>
						{/each}
					</span>
					<span class="hint">
						{#if effortNotSent}
							Not sent on the Anthropic route: thinking is configured per model there. The setting still applies to
							other providers.
						{:else if standardCatalogRow?.reasoning_levels?.length === 0}
							This model takes no reasoning effort, so nothing is sent. The setting still applies to other models.
						{:else}
							Sent as <code>reasoning_effort</code> (<code>reasoning.effort</code> on ChatGPT).
							{standardCatalogRow?.reasoning_levels ? 'Levels from the provider catalog.' : ''} Default sends nothing, so
							the provider's own default applies. Applied on save.
						{/if}
					</span>
				</div>

				<div class="field">
					<span class="label-row">
						<span class="label-name">Additional sub-agent models</span>
						<button type="button" class="subagent-add" onclick={addSubagentModelRow}>+ Add model</button>
					</span>
					{#if subagentModels.length > 0}
						<div class="subagent-list">
							{#each subagentModels as row (row.key)}
								{@const suggestions = modelSuggestionsForProvider(row.provider)}
								<div class="subagent-entry">
									<div class="subagent-row">
										<input
											type="text"
											class="subagent-id"
											aria-label="Sub-agent model name"
											bind:value={row.id}
											placeholder="name (e.g. fast)"
											spellcheck="false"
											autocomplete="off"
										/>
										<select
											aria-label="Sub-agent provider"
											value={row.provider}
											onchange={(e) => onSubagentRowProviderChange(row, e.currentTarget.value)}
										>
											<option value="hf">Hugging Face</option>
											{#each providers as p (p.id)}
												<option value={p.id}>{p.label || p.id}</option>
											{/each}
										</select>
										<input
											type="text"
											class="subagent-model"
											aria-label="Sub-agent model slug"
											list="subagent-model-suggestions-{row.key}"
											bind:value={row.model}
											placeholder={defaultModelForProvider(row.provider) || 'provider standard model'}
											spellcheck="false"
											autocomplete="off"
										/>
										<datalist id="subagent-model-suggestions-{row.key}">
											{#each suggestions as slug (slug)}
												<option value={slug}></option>
											{/each}
										</datalist>
										<button
											type="button"
											class="subagent-remove"
											title="Remove sub-agent model"
											aria-label="Remove sub-agent model"
											onclick={() => removeSubagentModelRow(row.key)}
										>
											×
										</button>
									</div>
									<input
										type="text"
										class="subagent-note"
										aria-label="When to use this sub-agent model"
										bind:value={row.note}
										placeholder="When to use — e.g. quick grep/read sweeps, or second-opinion code review"
										autocomplete="off"
									/>
								</div>
							{/each}
						</div>
					{/if}
					<span class="hint">
						By default <code>task</code> sub-agents inherit the session's model. Named options added here are offered to the
						agent (with their note) so it — or you — can route specific tasks like quick sweeps or second-opinion reviews.
						Leave model blank to use that provider's standard model.
					</span>
				</div>
			</section>

			<section class="catalog">
				<header class="catalog-header">
					<span class="catalog-title">
						Catalog ({editingTier} model)
					</span>
					<input
						type="search"
						bind:value={modelSearch}
						placeholder={isHfActive ? 'Filter by name, owner, or provider…' : 'Filter by model id or owner…'}
						spellcheck="false"
						autocomplete="off"
					/>
					{#if !isHfActive && activeProviderId !== null}
						{@const id = activeProviderId}
						<button
							type="button"
							class="catalog-refresh"
							title="Re-fetch /v1/models from this provider"
							onclick={() => {
								coder.forgetProviderModels(id);
								void coder.loadProviderModels(id);
							}}
						>
							Refresh
						</button>
					{/if}
				</header>
				{#if !isHfActive}
					<!-- User-added provider: render the flat /v1/models
					 list. The picker writes the slug verbatim into
					 the textbox above; there's no `:provider`
					 suffix because non-HF routes don't multiplex. -->
					{#if coder.modelsLoading && providerCatalog === null}
						<p class="catalog-hint">Loading models from this provider…</p>
					{:else if providerCatalog === null}
						<p class="catalog-hint">Open the provider's catalog…</p>
						<button
							type="button"
							class="secondary"
							onclick={() => activeProviderId !== null && coder.loadProviderModels(activeProviderId)}
						>
							Load catalog
						</button>
					{:else if providerCatalog.length === 0 && coder.modelsError !== null}
						<p class="error">{coder.modelsError}</p>
						<p class="catalog-hint">
							You can still type a model id directly into the {editingTier} model field above.
						</p>
					{:else if filteredProviderCatalog.length === 0}
						<p class="catalog-hint">No models match this filter.</p>
					{:else}
						<ul class="flat-catalog">
							{#each filteredProviderCatalog as row (row.id)}
								{@const picked = (editingTier === 'standard' ? standardModel : cheapModel) === row.id}
								<li>
									<button
										type="button"
										class="flat-row"
										class:picked
										onclick={() => {
											if (editingTier === 'standard') {
												standardModel = row.id;
											} else {
												cheapModel = row.id;
											}
										}}
									>
										<div class="flat-row-main">
											<span class="flat-id">{row.id}</span>
											{#if row.name && row.name !== row.id}
												<span class="flat-name">{row.name}</span>
											{/if}
											{#if picked}
												<span class="flat-picked">Picked</span>
											{/if}
										</div>
										<div class="flat-row-meta">
											{#if row.context_length}
												<span>{formatContext(row.context_length)} ctx</span>
											{/if}
											{#if row.pricing_in_per_million !== null && row.pricing_in_per_million !== undefined}
												<span>
													${parseFloat(row.pricing_in_per_million.toFixed(3))}/${parseFloat(
														(row.pricing_out_per_million ?? row.pricing_in_per_million).toFixed(3),
													)} per M
												</span>
											{/if}
											{#if row.supports_image_input === false}
												<span
													class="no-vision"
													title="No image input — screenshots and pasted images won't reach this model"
												>
													no vision
												</span>
											{/if}
											{#if row.owned_by}
												<span class="flat-owner">{row.owned_by}</span>
											{/if}
										</div>
									</button>
								</li>
							{/each}
						</ul>
					{/if}
				{:else if coder.modelsLoading && coder.routerModels === null}
					<p class="catalog-hint">Loading models from <code>router.huggingface.co</code>…</p>
				{:else if coder.routerModels === null && coder.modelsError !== null}
					<p class="error">{coder.modelsError}</p>
					<button type="button" class="secondary" onclick={() => coder.loadModels()}>Retry</button>
				{:else if filteredModels.length === 0}
					<p class="catalog-hint">No models match this filter.</p>
				{:else}
					<ul class="catalog-list">
						{#each filteredModels as model (model.id)}
							{@const expanded = expandedModelId === model.id}
							{@const summary = summaryFor(model)}
							<li class="model-li" class:expanded>
								<button
									type="button"
									class="model-row"
									aria-expanded={expanded}
									onclick={() => toggleExpanded(model.id)}
								>
									<span class="chevron" aria-hidden="true">{expanded ? '▾' : '▸'}</span>
									<span class="model-id">{model.id}</span>
									{#if !model.supports_tools_anywhere}
										<span class="no-tools" title="No provider exposes tool calls — won't work as the standard model">
											no tools
										</span>
									{/if}
									{#if model.supports_image_input === false}
										<span
											class="no-vision"
											title="No image input — screenshots and pasted images won't reach this model"
										>
											no vision
										</span>
									{/if}
									<span class="model-summary">
										{#if summary.context}<span>{summary.context}</span>{/if}
										<span>{model.providers.length} provider{model.providers.length === 1 ? '' : 's'}</span>
										{#if summary.priceIn}<span>{summary.priceIn}</span>{/if}
										{#if summary.priceOut}<span>{summary.priceOut}</span>{/if}
										{#if summary.throughput}<span class="perf">{summary.throughput}</span>{/if}
									</span>
								</button>
								{#if expanded}
									<div class="provider-table-wrap">
										<table class="provider-table">
											<thead>
												<tr>
													<th scope="col">Provider</th>
													<th scope="col">Context</th>
													<th scope="col">$ in / out per M</th>
													<th scope="col">Throughput</th>
													<th scope="col">TTFT</th>
													<th scope="col" class="pick-col"></th>
												</tr>
											</thead>
											<tbody>
												{#each model.providers as provider (provider.provider)}
													{@const picked = isPickedFor(model, provider)}
													{@const disabled = editingTier === 'standard' && !provider.supports_tools}
													<tr class="provider-row" class:picked class:disabled>
														<td class="provider-name">
															{provider.provider}
															{#if !provider.supports_tools}
																<span class="cell-flag" title="No tool calls on this route">no tools</span>
															{/if}
														</td>
														<td>{formatContext(provider.context_length)}</td>
														<td>{formatPriceCell(provider.pricing)}</td>
														<td>{formatThroughput(provider.throughput)}</td>
														<td>{formatLatency(provider.first_token_latency_ms)}</td>
														<td class="pick-col">
															<button
																type="button"
																class="pick"
																class:picked
																onclick={() => pickProvider(model, provider)}
																{disabled}
																title={disabled
																	? 'Standard tier requires tool-capable providers'
																	: picked
																		? `Currently picked for ${editingTier} tier`
																		: `Pick for ${editingTier} tier`}
															>
																{picked ? 'Picked' : 'Pick'}
															</button>
														</td>
													</tr>
												{/each}
											</tbody>
										</table>
									</div>
								{/if}
							</li>
						{/each}
					</ul>
				{/if}
			</section>

			<!-- Web-search subsection. Below the catalog because
				 it's a one-time key-paste step, not a daily knob —
				 putting it between the model fields and the catalog
				 made users click the password input by mistake when
				 reaching for the catalog filter. Compact-when-
				 configured: just a status pill + Replace / Clear
				 buttons; the input only mounts on Replace. The key
				 itself never round-trips back from the keyring;
				 the UI just knows whether one is set. -->
			<section class="web-key" aria-label="Web search">
				{#if coder.webSearchConfigured === true && !webKeyEditing}
					<div class="web-key-summary">
						<span class="label-name">Web search (Tavily)</span>
						<span class="key-status configured" title="Key stored in OS keyring">key configured</span>
						<span class="flex-spacer"></span>
						<button
							type="button"
							class="secondary"
							onclick={() => {
								webKeyEditing = true;
								webKeyError = null;
							}}
						>
							Replace
						</button>
						<button type="button" class="secondary" onclick={onClearWebKey} disabled={webKeySaving}>Clear</button>
					</div>
				{:else}
					<div class="label-row">
						<span class="label-name">Web search (Tavily)</span>
						{#if coder.webSearchConfigured === true}
							<span class="key-status configured" title="Key stored in OS keyring">key configured</span>
						{:else if coder.webSearchConfigured === false}
							<span class="key-status missing">no key</span>
						{/if}
					</div>
					<div class="web-key-row">
						<input
							type="password"
							bind:value={webKeyDraft}
							placeholder={coder.webSearchConfigured ? 'Paste a new key to replace' : 'tvly-...'}
							spellcheck="false"
							autocomplete="off"
							disabled={webKeySaving}
						/>
						<button
							type="button"
							class="primary"
							onclick={async () => {
								await onSaveWebKey();
								if (webKeyError === null) {
									webKeyEditing = false;
								}
							}}
							disabled={webKeySaving || webKeyDraft.trim().length === 0}
						>
							{coder.webSearchConfigured ? 'Replace' : 'Save'}
						</button>
						{#if coder.webSearchConfigured === true}
							<button
								type="button"
								class="secondary"
								onclick={() => {
									webKeyEditing = false;
									webKeyDraft = '';
									webKeyError = null;
								}}
								disabled={webKeySaving}
							>
								Cancel
							</button>
						{/if}
					</div>
					<span class="hint">
						Enables the <code>web_search</code> tool — Tavily for the SERP, Jina Reader for the page fetch (no second
						key needed). Get a free key at <code>tavily.com</code>; stored in your OS keyring, never read back into this
						dialog. Leave blank to disable web search entirely (the model won't see the tool).
					</span>
					{#if webKeyError !== null}
						<span class="error">{webKeyError}</span>
					{/if}
				{/if}
			</section>

			<!-- The user's own lines in the system prompt of every
				 session in this workspace. -->
			<section class="web-key" aria-label="Workspace instructions">
				{#if instructionsDraft === null}
					<div class="web-key-summary">
						<span class="label-name">Instructions</span>
						{#if coder.workspaceInstructions !== null}
							<span class="key-status" class:configured={instructionsLines > 0} class:missing={instructionsLines === 0}>
								{instructionsLines === 0 ? 'none' : instructionsLines === 1 ? '1 line' : `${instructionsLines} lines`}
							</span>
						{/if}
						<span class="flex-spacer"></span>
						<button
							type="button"
							class="secondary"
							onclick={() => (instructionsDraft = coder.workspaceInstructions ?? '')}
							disabled={coder.workspaceInstructions === null}
						>
							{instructionsLines === 0 ? 'Add' : 'Edit'}
						</button>
					</div>
				{:else}
					<div class="label-row">
						<span class="label-name">Instructions</span>
						{#if workspace.workspaceName !== null}
							<span class="mcp-workspace">for this workspace ({workspace.workspaceName})</span>
						{/if}
					</div>
					<textarea
						class="instructions-text"
						rows="5"
						bind:value={instructionsDraft}
						placeholder="Keep PR descriptions short."
						spellcheck="false"
						disabled={instructionsBusy}
						{@attach focusInstructions}
					></textarea>
					<div class="instructions-actions">
						<span class="hint">
							Added to the system prompt of every session in this workspace, after the projects' own
							<code>AGENTS.md</code>. Sessions pick it up on their next turn.
						</span>
						<button
							type="button"
							class="secondary"
							onclick={() => {
								instructionsDraft = null;
								instructionsError = null;
							}}
							disabled={instructionsBusy}
						>
							Cancel
						</button>
						<button type="button" class="primary" onclick={onSaveInstructions} disabled={instructionsBusy}>Save</button>
					</div>
					{#if instructionsError !== null}
						<span class="error">{instructionsError}</span>
					{/if}
				{/if}
			</section>

			<!-- Slack, per workspace (ADR 0122): a user token in the OS
				 keyring gives the agent `slack_search`, `slack_read`, and
				 `slack_file`. Adding writable channels opts in to
				 allowlisted `slack_post` (requires `chat:write`). -->
			<section class="web-key" aria-label="Slack">
				{#if slackConnection !== null}
					<div class="web-key-summary">
						<span class="label-name">
							{slackWriteChannels.length === 0 ? 'Slack (read-only)' : 'Slack'}
						</span>
						<span class="key-status configured" title="Token stored in OS keyring, for this workspace only">
							{slackConnection.team} as {slackConnection.user}
						</span>
						{#if slackWriteChannels.length > 0}
							<span class="key-status configured">
								{slackWriteChannels.length} writable
							</span>
						{/if}
						<span class="flex-spacer"></span>
						{#if !slackWriteOpen}
							<button type="button" class="secondary" onclick={openSlackWriteEditor} disabled={slackBusy}>
								{slackWriteChannels.length === 0 ? 'Allow posting…' : 'Writable channels'}
							</button>
						{/if}
						<button type="button" class="secondary" onclick={onDisconnectSlack} disabled={slackBusy}>
							Disconnect
						</button>
					</div>
					{#if slackWriteOpen}
						<div class="slack-write-editor">
							<div class="label-row">
								<span class="label-name">Allowed writable channels</span>
								<button type="button" class="subagent-add" onclick={addSlackWriteRow} disabled={slackBusy}>
									+ Add channel
								</button>
							</div>
							{#if slackWriteDraft.length > 0}
								<div class="subagent-list">
									{#each slackWriteDraft as row (row.key)}
										<div class="subagent-entry">
											<div class="subagent-row">
												<input
													type="text"
													class="slack-channel-id"
													aria-label="Slack channel ID or URL"
													bind:value={row.channel_id}
													placeholder="Channel ID (C0…) or Slack URL"
													spellcheck="false"
													autocomplete="off"
													disabled={slackBusy}
												/>
												<input
													type="text"
													class="subagent-model"
													aria-label="Channel label (optional)"
													bind:value={row.name}
													placeholder="Label (optional, e.g. #eliott-moonbot)"
													spellcheck="false"
													autocomplete="off"
													disabled={slackBusy}
												/>
												<button
													type="button"
													class="subagent-remove"
													title="Remove channel"
													aria-label="Remove channel"
													onclick={() => removeSlackWriteRow(row.key)}
													disabled={slackBusy}
												>
													×
												</button>
											</div>
											<input
												type="text"
												class="subagent-note"
												aria-label="Note for the agent"
												bind:value={row.note}
												placeholder="Note for agent — e.g. Mention @moonbot to ask about Hub ops"
												autocomplete="off"
												disabled={slackBusy}
											/>
										</div>
									{/each}
								</div>
							{/if}
							<div class="instructions-actions">
								<span class="hint">
									Enables <code>slack_post</code> (with background reply wait) for these channels only; all other
									channels stay read-only. Requires the <code>chat:write</code> user scope on your Slack app.
								</span>
								<button
									type="button"
									class="secondary"
									onclick={() => {
										slackWriteOpen = false;
										slackFormError = null;
									}}
									disabled={slackBusy}
								>
									Cancel
								</button>
								<button type="button" class="primary" onclick={onSaveSlackWriteChannels} disabled={slackBusy}>
									Save
								</button>
							</div>
							{#if slackFormError !== null}
								<span class="error">{slackFormError}</span>
							{/if}
						</div>
					{/if}
				{:else if !slackExpanded}
					<div class="web-key-summary">
						<span class="label-name">Slack (read-only)</span>
						{#if coder.slack !== null}
							<span class="key-status missing">not connected</span>
						{/if}
						<span class="flex-spacer"></span>
						<button type="button" class="secondary" onclick={() => (slackSetupOpen = true)}>Set up</button>
					</div>
				{:else}
					<div class="label-row">
						<span class="label-name">Slack (read-only)</span>
						{#if coder.slackError !== null}
							<span class="key-status missing">token rejected</span>
						{:else if coder.slack !== null}
							<span class="key-status missing">not connected</span>
						{/if}
					</div>
					<div class="web-key-row">
						<input
							type="password"
							bind:value={slackDraft}
							placeholder="xoxp-..."
							spellcheck="false"
							autocomplete="off"
							disabled={slackBusy}
						/>
						<button
							type="button"
							class="primary"
							onclick={onConnectSlack}
							disabled={slackBusy || slackDraft.trim().length === 0}
						>
							{slackBusy ? 'Checking…' : 'Connect'}
						</button>
						{#if coder.slackError !== null}
							<button type="button" class="secondary" onclick={onDisconnectSlack} disabled={slackBusy}>
								Forget token
							</button>
						{:else}
							<button
								type="button"
								class="secondary"
								onclick={() => {
									slackSetupOpen = false;
									slackDraft = '';
									slackFormError = null;
								}}
								disabled={slackBusy}
							>
								Cancel
							</button>
						{/if}
					</div>
					<span class="hint">
						Lets agents in this workspace search and read your Slack (<code>slack_search</code>,
						<code>slack_read</code>, <code>slack_file</code> for attachments): everything you can see, DMs included.
						They cannot post; the token has no write scope. At <code>api.slack.com/apps</code>, create an app
						<em>from a manifest</em>
						(<button type="button" class="link" onclick={copySlackManifest}
							>{slackManifestCopied ? 'copied' : 'copy the manifest'}</button
						>), install it to your workspace, and paste its <em>User OAuth Token</em> here. Stored in your OS keyring for
						this workspace only.
					</span>
					{#if slackFormError !== null}
						<span class="error">{slackFormError}</span>
					{:else if coder.slackError !== null}
						<span class="error">{coder.slackError}</span>
					{/if}
				{/if}
			</section>

			<!-- MCP servers. Per-workspace enable set — toggles write
				 through immediately (session.json), independent of the
				 modal's Save. The model sees enabled servers through
				 the `mcp_list_tools` / `mcp_call` meta-tools from the
				 next turn on. -->
			<section class="mcp" aria-label="MCP servers">
				<div class="label-row">
					<span class="label-name">MCP servers</span>
					{#if workspace.workspaceName !== null}
						<span class="mcp-workspace">enabled for this workspace ({workspace.workspaceName})</span>
					{/if}
					<span class="flex-spacer"></span>
					{#if mcpDraft === null}
						<button
							type="button"
							class="secondary"
							disabled={workspace.workspaceName === null || mcpBusy}
							onclick={() => {
								mcpDraft = { label: '', commandLine: '', envLines: '', description: '' };
								mcpError = null;
							}}
						>
							+ Add server
						</button>
					{/if}
				</div>
				{#each coder.mcpServers ?? [] as row (row.id)}
					<div class="mcp-row">
						<label class="mcp-toggle">
							<input
								type="checkbox"
								checked={row.enabled}
								disabled={workspace.workspaceName === null || mcpBusy}
								onchange={(e) => void onToggleMcp(row.id, e.currentTarget.checked)}
							/>
							<span class="mcp-label">{row.label}</span>
						</label>
						<code class="mcp-cmd" title={row.description}>{row.command} {row.args.join(' ')}</code>
						{#if !row.preset}
							<button type="button" class="secondary" disabled={mcpBusy} onclick={() => void onRemoveMcpServer(row.id)}>
								Remove
							</button>
						{/if}
					</div>
				{/each}
				{#if mcpDraft !== null}
					<div class="mcp-draft">
						<input type="text" bind:value={mcpDraft.label} placeholder="Label" spellcheck="false" disabled={mcpBusy} />
						<input
							type="text"
							bind:value={mcpDraft.commandLine}
							placeholder="Command, e.g. npx -y @some/mcp-server"
							spellcheck="false"
							disabled={mcpBusy}
						/>
						<input
							type="text"
							bind:value={mcpDraft.description}
							placeholder="One sentence for the model: what is this server good for?"
							spellcheck="false"
							disabled={mcpBusy}
						/>
						<input
							type="text"
							bind:value={mcpDraft.envLines}
							placeholder="Extra env (optional), KEY=VALUE"
							spellcheck="false"
							disabled={mcpBusy}
						/>
						<div class="mcp-draft-actions">
							<span class="flex-spacer"></span>
							<button type="button" class="secondary" disabled={mcpBusy} onclick={() => (mcpDraft = null)}>
								Cancel
							</button>
							<button type="button" class="primary" disabled={mcpBusy} onclick={() => void onAddMcpServer()}>
								Add
							</button>
						</div>
					</div>
				{/if}
				<span class="hint">
					Enabled servers surface to the agent as <code>mcp_list_tools</code> / <code>mcp_call</code> — it discovers a server's
					tools on demand instead of carrying every schema every turn. Stdio transport only; servers run where the workspace
					runs — in the shell container when it's up, on the host otherwise.
				</span>
				{#if mcpError !== null}
					<span class="error">{mcpError}</span>
				{/if}
			</section>
		{/if}

		<footer>
			{#if saveError}
				<p class="error">{saveError}</p>
			{/if}
			{#if saveBlockedBecauseNoStandard}
				<p class="hint footer-hint">
					Pick a standard model from the catalog below to enable Save. Cheap model is optional — it falls back to the
					standard slug when blank.
				</p>
			{/if}
			<div class="footer-actions">
				<button type="button" class="secondary" onclick={onCancel} disabled={saving}>Cancel</button>
				<button type="button" class="primary" onclick={onSave} disabled={saving || saveBlockedBecauseNoStandard}>
					{saving ? 'Saving…' : 'Save'}
				</button>
			</div>
		</footer>
	</div>
</div>

<style>
	.overlay {
		position: fixed;
		inset: 0;
		background: rgba(0, 0, 0, 0.55);
		display: flex;
		align-items: center;
		justify-content: center;
		z-index: 50;
	}
	.card {
		background: var(--m-bg-1);
		border: 1px solid var(--m-border);
		border-radius: 8px;
		padding: 18px 22px 20px;
		max-width: 820px;
		width: calc(100% - 32px);
		max-height: calc(100vh - 32px);
		display: flex;
		flex-direction: column;
		gap: 14px;
		box-shadow: 0 12px 36px rgba(0, 0, 0, 0.55);
	}
	header {
		display: flex;
		align-items: center;
		justify-content: space-between;
	}
	h2 {
		font-size: 14px;
		font-weight: 600;
		margin: 0;
		color: var(--m-fg);
	}
	.close {
		background: transparent;
		border: 0;
		color: var(--m-fg-muted);
		cursor: pointer;
		font-size: 18px;
		line-height: 1;
		padding: 0 4px;
	}
	.close:hover {
		color: var(--m-fg);
	}
	.fields {
		display: flex;
		flex-direction: column;
		gap: 10px;
	}
	.field {
		display: flex;
		flex-direction: column;
		gap: 4px;
	}
	.label-row {
		display: flex;
		align-items: center;
		justify-content: space-between;
		gap: 8px;
	}
	.label-name {
		font-size: 12px;
		font-weight: 600;
		color: var(--m-fg);
	}
	.tier-flag {
		background: var(--m-accent);
		border: 1px solid var(--m-accent);
		border-radius: 4px;
		color: var(--m-bg);
		font-size: 10px;
		text-transform: uppercase;
		letter-spacing: 0.5px;
		padding: 2px 6px;
	}
	.tier-active > input[type='text'] {
		border-color: var(--m-accent);
	}
	.field input,
	.effort-chips {
		display: flex;
		gap: 0.3rem;
		flex-wrap: wrap;
	}
	.effort-chip {
		padding: 0.15rem 0.6rem;
		border-radius: 999px;
		border: 1px solid rgba(127, 127, 127, 0.35);
		background: none;
		color: var(--fg-muted, #888);
		font-size: 0.78rem;
		cursor: pointer;
	}
	.effort-chip.selected {
		background: var(--accent, #7aa2f7);
		border-color: var(--accent, #7aa2f7);
		color: var(--bg, #1a1b26);
		font-weight: 600;
	}
	.effort-chip.unsupported {
		text-decoration: line-through;
		border-style: dashed;
	}
	.rotation-row {
		display: flex;
		align-items: center;
		gap: 6px;
		margin-bottom: 4px;
	}
	.rotation-slug {
		flex: 1;
		overflow: hidden;
		text-overflow: ellipsis;
		white-space: nowrap;
		font-family: var(--m-font-mono, monospace);
		font-size: 12px;
	}
	.rotation-add {
		flex: 1;
	}
	.rot-btn {
		padding: 2px 8px;
	}
	.rot-btn.danger {
		color: var(--m-danger, #c62828);
	}
	.field select {
		background: var(--m-bg-overlay);
		border: 1px solid var(--m-border);
		border-radius: 4px;
		color: var(--m-fg);
		font-family: var(--m-font-mono, ui-monospace, monospace);
		font-size: 12px;
		padding: 6px 8px;
	}
	/* WebKitGTK paints native `<select>` fields with the OS theme,
	   which on a dark Linux desktop with a light system theme leaves
	   us a glaring white pill — `color-scheme: dark` on `:root`
	   fixes the popup, this strips the native arrow and supplies our
	   own to keep the field flush with our `<input>` look. */
	.field select {
		appearance: none;
		font-family: var(--m-font, system-ui, sans-serif);
		padding-right: 28px;
		background-image: url("data:image/svg+xml;utf8,<svg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 12 12'><path fill='none' stroke='%238a93ab' stroke-width='1.5' stroke-linecap='round' stroke-linejoin='round' d='M3 4.5l3 3 3-3'/></svg>");
		background-repeat: no-repeat;
		background-position: right 8px center;
		background-size: 12px 12px;
	}
	.field input:focus,
	.field select:focus {
		outline: none;
		border-color: var(--m-accent);
	}
	.hf-account {
		display: flex;
		align-items: center;
		justify-content: space-between;
		gap: 8px;
	}
	.subagent-add {
		background: transparent;
		border: 1px solid var(--m-border);
		border-radius: var(--m-radius-sm);
		color: var(--m-fg-muted);
		font: inherit;
		font-size: 11px;
		padding: 1px 7px;
		cursor: pointer;
	}
	.subagent-add:hover {
		color: var(--m-fg);
		background: var(--m-bg-2);
	}
	.subagent-list {
		display: flex;
		flex-direction: column;
		gap: 8px;
	}
	.subagent-entry {
		display: flex;
		flex-direction: column;
		gap: 5px;
		padding: 7px;
		border: 1px solid var(--m-border);
		border-radius: var(--m-radius-md);
		background: var(--m-bg-1);
	}
	.subagent-row {
		display: flex;
		align-items: center;
		gap: 6px;
	}
	.subagent-row .subagent-id {
		flex: 0 0 112px;
		min-width: 0;
	}
	.subagent-row select {
		flex: 0 0 auto;
		max-width: 140px;
	}
	.subagent-row .subagent-model {
		flex: 1;
		min-width: 0;
	}
	.subagent-remove {
		flex: 0 0 auto;
		width: 24px;
		height: 24px;
		padding: 0;
		border: 1px solid transparent;
		border-radius: var(--m-radius-sm);
		background: transparent;
		color: var(--m-fg-muted);
		font-size: 14px;
		line-height: 1;
		cursor: pointer;
	}
	.subagent-remove:hover {
		color: var(--m-danger);
		background: var(--m-bg-2);
	}
	.subagent-note {
		font-family: var(--m-font, system-ui, sans-serif);
	}
	.slack-write-editor {
		display: flex;
		flex-direction: column;
		gap: 8px;
		margin-top: 8px;
		padding-top: 8px;
		border-top: 1px solid var(--m-border);
	}
	.slack-channel-id {
		flex: 0 0 190px;
		min-width: 0;
	}
	.hint {
		font-size: 11px;
		color: var(--m-fg-muted);
		line-height: 1.4;
	}
	.hint code {
		font-size: 10.5px;
		padding: 1px 4px;
		border-radius: 3px;
		background: var(--m-bg-overlay);
	}
	/* The catalog-resolved stats segment of the hint line. Same row
	   as the hint sentence but rendered in the regular foreground so
	   the numbers don't blend into the explanatory copy. */
	.hint .stats {
		color: var(--m-fg);
		font-family: var(--m-font-mono, ui-monospace, monospace);
		font-size: 10.5px;
	}
	/* OpenRouter credit balance line. The headline number carries
	   the visual weight; the parenthetical breakdown stays muted
	   like a hint so the row doesn't compete with the slug fields. */
	.credits-line {
		font-size: 12px;
		color: var(--m-fg);
	}
	.credits-line strong {
		font-family: var(--m-font-mono, ui-monospace, monospace);
	}
	.credits-detail {
		font-size: 11px;
		color: var(--m-fg-muted);
	}
	/* Per-tier context-window cap input. Sits below the slug
	   field on the same `.field` flex column; keeps the visual
	   weight low (small font, muted label) so it reads as a
	   knob rather than another required field. The numeric
	   input shares the slug field's monospace + bg-overlay so
	   the two stack visually without a heavier divider. */
	.cap-row {
		display: flex;
		align-items: center;
		gap: 6px;
		flex-wrap: wrap;
		font-size: 11px;
		color: var(--m-fg-muted);
	}
	.cap-label {
		font-size: 11px;
		color: var(--m-fg-muted);
	}
	.cap-input {
		flex: 0 0 140px;
		min-width: 0;
		background: var(--m-bg-overlay);
		border: 1px solid var(--m-border);
		border-radius: 4px;
		color: var(--m-fg);
		font-family: var(--m-font-mono, ui-monospace, monospace);
		font-size: 11.5px;
		padding: 3px 6px;
	}
	.cap-input:focus {
		outline: none;
		border-color: var(--m-accent);
	}
	.cap-input:disabled {
		opacity: 0.55;
		cursor: not-allowed;
	}
	.cap-unit {
		font-size: 11px;
		color: var(--m-fg-muted);
	}
	.cap-hint {
		font-family: var(--m-font-mono, ui-monospace, monospace);
		font-size: 11px;
		color: var(--m-fg);
	}

	.catalog {
		display: flex;
		flex-direction: column;
		gap: 6px;
		min-height: 0;
		flex: 1;
	}
	.catalog-header {
		display: flex;
		align-items: center;
		gap: 8px;
		justify-content: space-between;
	}
	.catalog-title {
		font-size: 11px;
		text-transform: uppercase;
		letter-spacing: 0.5px;
		color: var(--m-fg-muted);
	}
	.catalog-header input {
		flex: 1;
		max-width: 240px;
		background: var(--m-bg-overlay);
		border: 1px solid var(--m-border);
		border-radius: 4px;
		color: var(--m-fg);
		font-size: 12px;
		padding: 4px 8px;
	}
	.catalog-hint {
		margin: 0;
		font-size: 11px;
		color: var(--m-fg-muted);
	}

	.catalog-list {
		list-style: none;
		margin: 0;
		padding: 0;
		overflow-y: auto;
		max-height: 360px;
		border: 1px solid var(--m-border);
		border-radius: 4px;
		background: var(--m-bg-overlay);
	}
	.model-li {
		border-bottom: 1px solid var(--m-border);
	}
	.model-li:last-child {
		border-bottom: 0;
	}
	.model-row {
		display: flex;
		align-items: center;
		gap: 8px;
		width: 100%;
		text-align: left;
		background: transparent;
		border: 0;
		color: var(--m-fg);
		font-size: 12px;
		padding: 6px 10px;
		cursor: pointer;
	}
	.model-row:hover {
		background: var(--m-bg-2, var(--m-bg-1));
	}
	.model-li.expanded > .model-row {
		background: var(--m-bg-2, var(--m-bg-1));
	}
	.chevron {
		display: inline-block;
		width: 12px;
		color: var(--m-fg-muted);
		font-size: 10px;
		flex-shrink: 0;
	}
	.model-id {
		font-family: var(--m-font-mono, ui-monospace, monospace);
		font-size: 12px;
		color: var(--m-fg);
		flex-shrink: 0;
	}
	.no-tools,
	.no-vision {
		font-size: 9.5px;
		color: var(--m-warning, #f0b86e);
		text-transform: uppercase;
		letter-spacing: 0.5px;
		flex-shrink: 0;
	}
	.model-summary {
		display: flex;
		gap: 10px;
		flex-wrap: wrap;
		font-size: 10.5px;
		color: var(--m-fg-muted);
		margin-left: auto;
	}
	.model-summary .perf {
		color: var(--m-success);
	}

	.provider-table-wrap {
		padding: 0 10px 8px 30px;
		overflow-x: auto;
	}
	.provider-table {
		width: 100%;
		border-collapse: collapse;
		font-size: 11px;
		color: var(--m-fg);
	}
	.provider-table thead th {
		text-align: left;
		font-weight: 500;
		font-size: 10px;
		text-transform: uppercase;
		letter-spacing: 0.5px;
		color: var(--m-fg-muted);
		padding: 4px 8px;
		border-bottom: 1px solid var(--m-border);
	}
	.provider-table tbody td {
		padding: 5px 8px;
		border-bottom: 1px solid var(--m-border);
		font-family: var(--m-font-mono, ui-monospace, monospace);
		font-size: 11px;
	}
	.provider-table tbody tr:last-child td {
		border-bottom: 0;
	}
	.provider-table tbody tr.disabled td {
		color: var(--m-fg-subtle);
	}
	.provider-table tbody tr.picked td {
		background: rgba(126, 163, 255, 0.08);
	}
	.provider-name {
		color: var(--m-fg);
		font-weight: 500;
		font-family: var(--m-font-ui, system-ui, sans-serif) !important;
	}
	.cell-flag {
		display: inline-block;
		margin-left: 6px;
		font-size: 9px;
		font-family: var(--m-font-ui, system-ui, sans-serif);
		color: var(--m-warning, #f0b86e);
		text-transform: uppercase;
		letter-spacing: 0.5px;
	}
	.pick-col {
		text-align: right;
		white-space: nowrap;
	}
	.pick {
		background: transparent;
		border: 1px solid var(--m-border);
		border-radius: 4px;
		color: var(--m-fg);
		font-size: 10.5px;
		padding: 2px 10px;
		cursor: pointer;
	}
	.pick:hover:not([disabled]) {
		background: var(--m-bg-3, var(--m-bg-2));
		border-color: var(--m-border-strong, var(--m-border));
	}
	.pick.picked {
		background: var(--m-accent);
		border-color: var(--m-accent);
		color: var(--m-bg);
	}
	.pick[disabled] {
		opacity: 0.45;
		cursor: not-allowed;
	}

	footer {
		display: flex;
		flex-direction: column;
		gap: 8px;
	}
	.footer-actions {
		display: flex;
		justify-content: flex-end;
		gap: 8px;
	}
	.primary,
	.secondary {
		border-radius: 4px;
		padding: 6px 14px;
		font-size: 12px;
		cursor: pointer;
	}
	.primary {
		background: var(--m-accent);
		border: 1px solid var(--m-accent);
		color: var(--m-bg);
	}
	.primary[disabled] {
		opacity: 0.6;
		cursor: progress;
	}
	.secondary {
		background: transparent;
		border: 1px solid var(--m-border);
		color: var(--m-fg);
	}
	.error {
		margin: 0;
		font-size: 11px;
		color: var(--m-error, #d34c4c);
	}
	.web-key {
		display: flex;
		flex-direction: column;
		gap: 4px;
		padding-top: 10px;
		border-top: 1px solid var(--m-border);
	}
	.hint .link {
		padding: 0;
		border: none;
		background: transparent;
		color: var(--m-accent);
		font: inherit;
		cursor: pointer;
	}
	.hint .link:hover {
		text-decoration: underline;
	}
	.web-key-summary {
		display: flex;
		align-items: center;
		gap: 8px;
	}
	.instructions-text {
		min-height: 80px;
		max-height: 40vh;
		padding: 6px 8px;
		border: 1px solid var(--m-border);
		border-radius: 4px;
		background: var(--m-bg-overlay);
		color: var(--m-fg);
		font: inherit;
		font-size: 12px;
		line-height: 1.5;
		resize: vertical;
	}
	.instructions-text:focus {
		outline: none;
		border-color: var(--m-accent);
	}
	.instructions-actions {
		display: flex;
		align-items: flex-start;
		gap: 6px;
	}
	.instructions-actions .hint {
		flex: 1 1 auto;
	}
	.instructions-actions button {
		flex: 0 0 auto;
		padding: 2px 12px;
		font-size: 11px;
	}
	.web-key-summary .label-name {
		font-size: 12px;
		font-weight: 600;
	}
	.web-key-summary .secondary {
		flex: 0 0 auto;
		padding: 2px 10px;
		font-size: 11px;
	}
	.flex-spacer {
		flex: 1 1 auto;
	}
	.mcp {
		display: flex;
		flex-direction: column;
		gap: 6px;
		padding-top: 10px;
		border-top: 1px solid var(--m-border);
	}
	.mcp .label-row .secondary {
		flex: 0 0 auto;
		padding: 2px 10px;
		font-size: 11px;
	}
	.mcp-workspace {
		font-size: 11px;
		color: var(--m-fg-dim);
	}
	.mcp-row {
		display: flex;
		align-items: center;
		gap: 8px;
	}
	.mcp-toggle {
		display: flex;
		align-items: center;
		gap: 6px;
		flex: 0 0 auto;
		cursor: pointer;
	}
	.mcp-label {
		font-size: 12px;
		font-weight: 600;
	}
	.mcp-cmd {
		flex: 1 1 auto;
		min-width: 0;
		overflow: hidden;
		text-overflow: ellipsis;
		white-space: nowrap;
		font-size: 11px;
		color: var(--m-fg-dim);
	}
	.mcp-row .secondary {
		flex: 0 0 auto;
		padding: 2px 10px;
		font-size: 11px;
	}
	.mcp-draft {
		display: flex;
		flex-direction: column;
		gap: 6px;
		padding: 8px;
		border: 1px solid var(--m-border);
		border-radius: 6px;
	}
	.mcp-draft input {
		min-width: 0;
	}
	.mcp-draft-actions {
		display: flex;
		align-items: center;
		gap: 6px;
	}
	.mcp-draft-actions button {
		flex: 0 0 auto;
		padding: 2px 12px;
		font-size: 11px;
	}
	.web-key-row {
		display: flex;
		gap: 6px;
		align-items: stretch;
	}
	.web-key-row input {
		flex: 1 1 auto;
		min-width: 0;
	}
	.web-key-row button {
		flex: 0 0 auto;
		padding: 0 12px;
		font-size: 11px;
	}
	.key-status {
		font-size: 10px;
		text-transform: uppercase;
		letter-spacing: 0.06em;
		padding: 1px 6px;
		border-radius: 3px;
		border: 1px solid var(--m-border);
	}
	.key-status.configured {
		color: var(--m-success, #38a169);
		border-color: var(--m-success, #38a169);
	}
	.key-status.missing {
		color: var(--m-fg-muted);
	}
	.provider-switcher {
		display: flex;
		flex-wrap: wrap;
		align-items: center;
		gap: 6px;
		padding-bottom: 10px;
		border-bottom: 1px solid var(--m-border);
	}
	.provider-tab {
		background: transparent;
		border: 1px solid var(--m-border);
		border-radius: 4px;
		color: var(--m-fg);
		font-size: 12px;
		padding: 4px 10px;
		cursor: pointer;
		display: inline-flex;
		align-items: center;
		gap: 6px;
	}
	.provider-tab.active {
		background: var(--m-accent);
		border-color: var(--m-accent);
		color: var(--m-bg);
	}
	.provider-tab.add {
		border-style: dashed;
		color: var(--m-fg-muted);
	}
	.provider-add-row {
		display: inline-flex;
		align-items: center;
		gap: 4px;
		padding-left: 4px;
		border-left: 1px solid var(--m-border, transparent);
		margin-left: 4px;
	}
	.provider-add-label {
		font-size: 10px;
		text-transform: uppercase;
		letter-spacing: 0.04em;
		color: var(--m-fg-muted);
		padding-right: 2px;
	}
	.footer-hint {
		font-size: 11px;
		color: var(--m-fg-muted);
		margin: 0;
	}
	.provider-tab-flag {
		font-size: 9px;
		text-transform: uppercase;
		letter-spacing: 0.05em;
		padding: 1px 5px;
		border-radius: 3px;
		border: 1px solid currentColor;
		color: var(--m-fg-muted);
	}
	.provider-tab.active .provider-tab-flag {
		color: var(--m-bg);
	}
	.provider-edit {
		background: transparent;
		border: 1px solid var(--m-border);
		color: var(--m-fg-muted);
		border-radius: 4px;
		font-size: 11px;
		padding: 3px 8px;
		cursor: pointer;
		margin-left: auto;
	}
	.provider-lock-row {
		display: flex;
		flex-wrap: wrap;
		align-items: baseline;
		gap: 12px;
		padding: 8px 0 4px;
		border-bottom: 1px solid var(--m-border);
	}
	.provider-lock-toggle {
		display: inline-flex;
		align-items: center;
		gap: 6px;
		font-size: 12px;
		color: var(--m-fg);
		cursor: pointer;
		user-select: none;
	}
	.provider-lock-toggle input[type='checkbox'] {
		margin: 0;
	}
	.provider-lock-label {
		display: inline-flex;
		align-items: baseline;
		gap: 4px;
	}
	.provider-lock-workspace {
		color: var(--m-fg-muted);
		font-size: 11px;
	}
	.provider-lock-hint {
		font-size: 11px;
		color: var(--m-fg-muted);
	}
	.provider-lock-hint strong {
		color: var(--m-fg);
		font-weight: 500;
	}
	.provider-draft {
		display: flex;
		flex-direction: column;
		gap: 10px;
		padding: 12px;
		background: var(--m-bg-overlay);
		border: 1px solid var(--m-border);
		border-radius: 6px;
	}
	.draft-grid {
		display: grid;
		grid-template-columns: minmax(160px, 1fr) minmax(220px, 2fr);
		gap: 10px 14px;
	}
	.draft-key {
		grid-column: 1 / -1;
	}
	.draft-actions {
		display: flex;
		gap: 8px;
		align-items: center;
		flex-wrap: wrap;
	}
	.flex-spacer {
		flex: 1 1 auto;
	}
	.danger {
		background: transparent;
		border: 1px solid var(--m-error, #d34c4c);
		color: var(--m-error, #d34c4c);
		border-radius: 4px;
		padding: 6px 14px;
		font-size: 12px;
		cursor: pointer;
	}
	.probe-ok {
		margin: 0;
		font-size: 11px;
		color: var(--m-success, #38a169);
	}
	.chatgpt-code {
		font-family: var(--m-font-mono, monospace);
		letter-spacing: 0.08em;
		user-select: all;
	}
	.flat-catalog {
		list-style: none;
		margin: 0;
		padding: 0;
		display: flex;
		flex-direction: column;
		gap: 2px;
		max-height: 320px;
		overflow-y: auto;
	}
	.flat-row {
		display: flex;
		flex-direction: column;
		align-items: stretch;
		gap: 2px;
		width: 100%;
		text-align: left;
		background: transparent;
		border: 1px solid transparent;
		border-radius: 4px;
		color: var(--m-fg);
		padding: 6px 10px;
		font-size: 12px;
		font-family: var(--m-font-mono, ui-monospace, monospace);
		cursor: pointer;
	}
	.flat-row:hover {
		background: var(--m-bg-overlay);
	}
	.flat-row.picked {
		border-color: var(--m-accent);
		background: color-mix(in srgb, var(--m-accent) 12%, transparent);
	}
	.flat-row-main {
		display: flex;
		align-items: baseline;
		gap: 10px;
	}
	.flat-row-meta {
		display: flex;
		align-items: baseline;
		gap: 10px;
		font-family: var(--m-font, system-ui, sans-serif);
		font-size: 10px;
		color: var(--m-fg-muted);
	}
	.flat-row-meta:empty {
		display: none;
	}
	.flat-id {
		flex: 0 0 auto;
	}
	.flat-name {
		flex: 1 1 auto;
		font-family: var(--m-font, system-ui, sans-serif);
		font-size: 11px;
		color: var(--m-fg-muted);
	}
	.flat-owner {
		font-size: 10px;
		color: var(--m-fg-muted);
		font-family: var(--m-font, system-ui, sans-serif);
	}
	.flat-picked {
		font-size: 10px;
		text-transform: uppercase;
		letter-spacing: 0.05em;
		color: var(--m-accent);
		font-family: var(--m-font, system-ui, sans-serif);
	}
	.catalog-refresh {
		background: transparent;
		border: 1px solid var(--m-border);
		color: var(--m-fg-muted);
		border-radius: 4px;
		font-size: 11px;
		padding: 3px 8px;
		cursor: pointer;
	}
</style>
