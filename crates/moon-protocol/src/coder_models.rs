//! Coder model picker types.
//!
//! Wire shapes for `coder_list_models` (the catalog the picker
//! consumes) and `coder_set_models` (the picker's write back). The
//! catalog mirrors `https://router.huggingface.co/v1/models` —
//! trimmed to fields the picker actually renders so a router-side
//! addition doesn't flow into our schema by accident.
//!
//! Filtering / sorting happens client-side. The router returns the
//! list sorted "most popular first" (its words), and we just
//! forward that ordering — the picker preserves it unless the user
//! types something into the search box.
//!
//! The picker also exposes user-added OpenAI-compatible providers
//! (OpenRouter, locally-hosted vLLM/Ollama, …) via
//! [`CoderProviderConfig`]. HF is the always-implicit default; user
//! providers stack alongside it. Switching providers swaps the
//! `(standard_model, cheap_model)` pair the runner reads — slugs
//! aren't portable between hosts, so picks are stored per-provider.
//! API keys live in the OS keyring, never in [`CoderModelSettings`].

use serde::{Deserialize, Serialize};
use ts_rs::TS;

/// One model entry, denormalised from the router response into a
/// shape the picker can render directly. `providers` is the
/// authoritative list of routes available for this model id; the
/// picker renders each as an expandable sub-row with context /
/// pricing / throughput / TTFT, and the user clicks the specific
/// `(model, provider)` pair they want — the runner concatenates
/// `model.id` + `:` + `provider.provider` and saves that as the
/// wire slug.
#[derive(Debug, Clone, Serialize, Deserialize, TS, PartialEq)]
#[ts(export)]
pub struct RouterModel {
	/// Canonical model slug — what goes into the `model` field of
	/// the chat-completions request, **without** any `:provider`
	/// suffix.
	pub id: String,
	/// Org or user that owns the model on the Hub. Surfaced as a
	/// secondary label in the picker so a long list with multiple
	/// `Qwen3.5-*` entries can be visually grouped.
	pub owned_by: String,
	/// `true` iff at least one provider in [`providers`] reports
	/// `supports_tools: true`. The picker uses this to filter the
	/// standard-model list — the main agent loop calls `tool_calls`
	/// every iteration, so a non-tool-capable model wouldn't work
	/// at all there. The cheap-model list is unfiltered because the
	/// cheap call sites (auto-rename, branch-name suggester,
	/// compaction summary) don't use tools.
	pub supports_tools_anywhere: bool,
	/// Whether the model accepts image input, per the router's
	/// `architecture.input_modalities`. Model-level — the router
	/// doesn't expose per-provider modality info. `None` when the
	/// catalog entry didn't carry the field; consumers treat that
	/// as "assume yes" (wrongly stripping images from a capable
	/// model is worse than an explainable provider error).
	#[serde(default)]
	#[ts(optional, type = "boolean | null")]
	pub supports_image_input: Option<bool>,
	/// Provider routes. Each entry corresponds to one of the
	/// `:provider` suffixes the router accepts. The router's
	/// "most-popular first" ordering is preserved here too.
	pub providers: Vec<RouterProvider>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS, PartialEq)]
#[ts(export)]
pub struct RouterProvider {
	/// Provider slug (`novita`, `scaleway`, `together`, …). This
	/// is what gets concatenated after `:` to form the wire model
	/// id — e.g. `Qwen/Qwen3.5-397B-A17B` + `scaleway` →
	/// `Qwen/Qwen3.5-397B-A17B:scaleway`.
	pub provider: String,
	/// Context window in tokens. `None` when the provider didn't
	/// advertise one; the picker shows "—" in that case and the
	/// runner falls back to
	/// [`moon_coder::defaults::context_window_for`] for the usage
	/// ring.
	#[ts(optional, type = "number | null")]
	pub context_length: Option<u32>,
	/// Whether the provider supports `tool_calls`. Picker uses
	/// this per-row to grey out provider chips that the standard
	/// model can't actually route to.
	pub supports_tools: bool,
	/// Optional USD-per-1M-tokens pricing pair. `None` when the
	/// provider didn't expose it — usually a self-hosted route
	/// where pricing is per-deployment rather than per-token.
	#[ts(optional, type = "RouterPricing | null")]
	pub pricing: Option<RouterPricing>,
	/// Mean time-to-first-token in milliseconds, as measured by
	/// the router's internal probes. `None` when the route is too
	/// young to have measurements (e.g. `featherless-ai` entries
	/// on first day a model is exposed) or simply too rarely
	/// hit. Picker surfaces this so the user can compare
	/// latency between providers at a glance.
	#[ts(optional, type = "number | null")]
	pub first_token_latency_ms: Option<f64>,
	/// Mean output throughput in tokens-per-second, again from
	/// the router's probes. Same `None` semantics as
	/// [`first_token_latency_ms`].
	#[ts(optional, type = "number | null")]
	pub throughput: Option<f64>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, TS, PartialEq)]
#[ts(export)]
pub struct RouterPricing {
	/// USD per 1M input tokens.
	pub input: f64,
	/// USD per 1M output tokens.
	pub output: f64,
}

// `RouterPricing` is `PartialEq` not `Eq` because `f64` isn't `Eq`
// (NaN); that's fine, the picker never hashes it.

/// Per-workspace lock on the active provider.
///
/// When set on a [`crate::session::WorkspaceSession`], the
/// runner uses this as the effective active provider regardless
/// of what [`crate::app_state::CoderAppState::active_provider`]
/// says — and a write to the global default (from another
/// workspace's modal) doesn't affect this workspace. Use case:
/// "this repo wants Anthropic for everything; I might toggle the
/// other repos' default between HF and OpenRouter, but this one
/// stays put".
///
/// Why a tagged enum and not `Option<Option<String>>`: the
/// "locked to HF" state needs to be distinguishable from the
/// "no lock" state, but `Option<Option<String>>` collapses to
/// `null` for both at the JSON boundary. The two-variant enum
/// keeps the wire shape unambiguous.
#[derive(Debug, Clone, Serialize, Deserialize, TS, PartialEq, Eq)]
#[ts(export)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CoderProviderLock {
	/// Locked to the implicit HF route. Mirrors the
	/// "`active_provider == None`" arm in the global default.
	Hf,
	/// Locked to a specific user-added provider by id. Must
	/// match one of the entries in
	/// [`crate::app_state::CoderAppState::providers`]; the
	/// runner falls back to HF on a stale lock (e.g. the
	/// provider was deleted out of band) and a `tracing::warn!`
	/// notes the orphan.
	User { id: String },
}

/// Provider and optional model slug for `task` sub-agents,
/// overriding the parent session's. Empty `model` uses that
/// provider's standard model. Workers (`spawn_worker`) are
/// top-level sessions and ignore this pick.
#[derive(Debug, Clone, Serialize, Deserialize, TS, PartialEq, Eq)]
#[ts(export)]
pub struct SubagentModelPick {
	pub provider: CoderProviderLock,
	#[serde(default)]
	pub model: String,
}

/// Read/write payload for `coder_get_model_settings` /
/// `coder_set_model_settings`.
///
/// Mirrors the [`crate::app_state::CoderAppState`] subset the
/// picker cares about. The runner reads `standard_model` /
/// `cheap_model` / `bill_to` straight from
/// [`moon_coder::CoderModels`] (kept in sync on every write); slugs
/// are already in their final `model:provider` form by the time they
/// get here because the picker concatenates on click.
///
/// **Active provider** is `None` for the implicit HF route (the
/// `standard_model` / `cheap_model` / `bill_to` fields apply only
/// in that case), or `Some(id)` matching one of the [`providers`]
/// entries — in which case the runner reads the picks off that
/// provider's record instead. User providers don't have a
/// `bill_to`; the HF-specific header is suppressed off the wire when
/// active.
///
/// [`providers`]: Self::providers
#[derive(Debug, Clone, Default, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct CoderModelSettings {
	pub standard_model: String,
	pub cheap_model: String,
	pub bill_to: String,
	#[serde(default)]
	#[ts(optional, type = "string | null")]
	pub active_provider: Option<String>,
	#[serde(default)]
	pub providers: Vec<CoderProviderConfig>,
	/// Per-slug context-window caps in tokens. See
	/// [`crate::app_state::CoderAppState::context_window_overrides`]
	/// for the wire-shape rationale; this field round-trips the
	/// same map through the picker so the user can edit the cap
	/// next to the model field.
	///
	/// Slug is the full wire id used at the call site (with any
	/// `:provider` suffix for HF, bare id for user providers).
	/// `None` / missing entry = use the model's catalog window
	/// directly. The runner clamps to `min(catalog, cap)` at
	/// every [`moon_coder::CoderModels::context_window`] call
	/// site so the usage ring + auto-compaction respect the cap
	/// the same way they respect the actual window.
	#[serde(default)]
	pub context_window_overrides: std::collections::HashMap<String, u32>,
	/// User-authored rate-limit fallback chain: full wire slugs
	/// (any models, any `:provider` flavors) tried in order when a
	/// request's 429 backoff schedule is exhausted. Per-request
	/// only — the picked model is untouched. Empty = no rotation.
	#[serde(default)]
	pub rotation: Vec<String>,
	/// User-selected reasoning depth, passed verbatim as the
	/// OpenAI-compatible `reasoning_effort` request field when set.
	/// `None` (the default) sends **nothing** — providers apply
	/// their own default. Free-text by design: the ecosystem's
	/// accepted values move fast (`medium`/`high`/`xhigh`/`max`
	/// today); the UIs offer those as one-tap choices.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	#[ts(optional, type = "string | null")]
	pub reasoning_effort: Option<String>,
	/// Per-workspace lock on the active provider. `None` means
	/// "no lock; this workspace follows the global
	/// `active_provider`". `Some(_)` means "this workspace is
	/// pinned, ignore global writes from sibling workspaces".
	///
	/// Round-trips through the picker: read returns the
	/// workspace's current lock; write applies the new lock
	/// (replacing or clearing). When the lock is `Some(_)`, the
	/// `active_provider` field on this struct is interpreted as
	/// "what the workspace's lock should be set to" — the global
	/// default isn't touched. When the lock is `None`, writes
	/// fall through to the global default like before.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	#[ts(optional, type = "CoderProviderLock | null")]
	pub provider_lock: Option<CoderProviderLock>,
	/// Provider and optional model for `task` sub-agents when the
	/// parent session runs on the implicit HF route (mirrors
	/// `standard_model` / `cheap_model`; user providers carry their
	/// own pick on [`CoderProviderConfig::subagent_model`]). `None`
	/// means sub-agents inherit the parent session's provider/model.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	#[ts(optional, type = "SubagentModelPick | null")]
	pub subagent_model: Option<SubagentModelPick>,
	/// Effective standard-model slug the next round-trip will use,
	/// after the runner's fallback chain (active provider's pick →
	/// HF pick → hardcoded default) has been applied. Read-only:
	/// filled by the runner on read so the UI can show "which model
	/// am I talking to" without duplicating the fallback logic;
	/// ignored on write.
	#[serde(default)]
	pub resolved_standard_model: String,
	/// Whether [`resolved_standard_model`](Self::resolved_standard_model)
	/// accepts image input, per the runner's catalog-derived vision
	/// map. Read-only, filled on read like `resolved_standard_model`.
	/// `None` = unknown (catalog not primed yet, or the provider
	/// doesn't advertise modalities) — the composer allows attaching
	/// in that case and the runner strips at the wire if it later
	/// learns better.
	#[serde(default)]
	#[ts(optional, type = "boolean | null")]
	pub resolved_standard_supports_images: Option<bool>,
}

/// Wire-protocol shape of one user-added provider. Three flavours:
///
/// - [`Self::Custom`] — any OpenAI-compatible endpoint the user
///   typed in by hand (local llama.cpp / vLLM / Ollama, LiteLLM,
///   Together, Groq, …). The runner hits `<base_url>/chat/completions`
///   verbatim and passes the API key as `Authorization: Bearer …`
///   when one is configured.
/// - [`Self::OpenRouter`] — same wire shape as `Custom` (OpenAI-
///   compatible), but the picker recognises it as a built-in so the
///   `Add provider` modal can pre-fill the URL and link straight to
///   the API-key dashboard. The runner doesn't behave differently —
///   the only diff today is that prompt-cache markers fire for
///   `anthropic/*` slugs without sniffing the base URL.
/// - [`Self::Anthropic`] — **not** OpenAI-compatible. The runner
///   takes a separate code path that talks `/v1/messages` directly
///   (auth via `x-api-key`, system prompt as a top-level field, tool
///   shape via `tool_use` / `tool_result` blocks, native `cache_control`
///   on prompt-cache markers, separate streaming SSE event grammar).
///   Picker pre-fills the URL and locks the field.
/// - [`Self::ChatGpt`] — a ChatGPT Plus/Pro plan through the Codex
///   backend (OpenAI Responses shape). No API key: the keyring slot
///   holds an OAuth bundle from the Codex device-code sign-in
///   (ADR 0101).
/// - [`Self::Gemini`] — Google's Gemini API through its
///   OpenAI-compatible endpoint, with an AI Studio key. Same wire
///   as [`Self::Custom`]; the picker pre-fills the URL.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, TS, PartialEq, Eq, Default)]
#[ts(export)]
#[serde(rename_all = "snake_case")]
pub enum ProviderKind {
	/// Free-form OpenAI-compat endpoint (default for back-compat
	/// with entries persisted before this enum existed).
	#[default]
	Custom,
	/// OpenRouter built-in. Wire path is OpenAI-compat; the marker
	/// only changes picker UX today.
	OpenRouter,
	/// Anthropic native built-in. Triggers the `/v1/messages` code
	/// path in [`moon_coder::inference`].
	Anthropic,
	/// ChatGPT subscription via the Codex backend. `has_api_key`
	/// means "signed in" for this kind.
	ChatGpt,
	/// Gemini API, OpenAI-compatible endpoint.
	Gemini,
}

/// A started Codex device-code sign-in for a `chat_gpt` provider.
/// The picker shows `user_code` and opens `verification_uri`; the
/// whole struct goes back verbatim on `coder_chatgpt_finish_login`.
#[derive(Debug, Clone, Serialize, Deserialize, TS, PartialEq, Eq)]
#[ts(export)]
pub struct ChatGptDeviceCode {
	pub device_auth_id: String,
	pub user_code: String,
	pub verification_uri: String,
	/// Poll interval in seconds.
	pub interval: u32,
}

/// Who a `chat_gpt` provider is signed in as, read off the ID
/// token's claims after a successful sign-in.
#[derive(Debug, Clone, Serialize, Deserialize, TS, PartialEq, Eq)]
#[ts(export)]
pub struct ChatGptAccount {
	#[ts(optional, type = "string | null")]
	pub email: Option<String>,
	/// `plus` / `pro` / `team` / …, as ChatGPT reports it.
	#[ts(optional, type = "string | null")]
	pub plan_type: Option<String>,
}

/// One rolling usage window of a ChatGPT plan (ADR 0101), from the
/// Codex usage endpoint.
#[derive(Debug, Clone, Serialize, Deserialize, TS, PartialEq)]
#[ts(export)]
pub struct ChatGptUsageWindow {
	/// 0–100.
	pub used_percent: f64,
	/// Window length (5 h, 7 d, …).
	#[ts(optional, type = "number | null")]
	pub window_seconds: Option<u64>,
	/// Unix seconds when the window resets.
	#[ts(optional, type = "number | null")]
	pub resets_at: Option<i64>,
}

/// Plan usage of a ChatGPT-signed-in provider: the short window
/// (`primary`, 5 h) and the long one (`secondary`, weekly).
#[derive(Debug, Clone, Serialize, Deserialize, TS, PartialEq)]
#[ts(export)]
pub struct ChatGptUsage {
	#[ts(optional, type = "string | null")]
	pub plan_type: Option<String>,
	#[ts(optional, type = "ChatGptUsageWindow | null")]
	pub primary: Option<ChatGptUsageWindow>,
	#[ts(optional, type = "ChatGptUsageWindow | null")]
	pub secondary: Option<ChatGptUsageWindow>,
	/// A window is exhausted; requests fail until it resets.
	pub limit_reached: bool,
	/// Extra-usage credits left, when the account has any.
	#[ts(optional, type = "string | null")]
	pub credits_balance: Option<String>,
	/// Banked rate-limit resets the user can spend (in ChatGPT /
	/// Codex), when there are any.
	#[ts(optional, type = "number | null")]
	pub resets_available: Option<u32>,
}

/// One user-added provider — OpenRouter, Anthropic, a local
/// llama.cpp / vLLM / Ollama, a hosted Anthropic-via-proxy, …
/// Persisted into [`crate::app_state::CoderAppState::providers`];
/// the API key lives in the OS keyring under
/// `service=moon-ide`, `account=coder-provider:<id>` and is never
/// surfaced in this struct — only the [`has_api_key`] flag is.
///
/// `id` is opaque and assigned by the backend on
/// `coder_add_provider`. The picker addresses providers by id
/// across read / write / delete; `label` is a free-form human name
/// the user picked.
///
/// [`has_api_key`]: Self::has_api_key
#[derive(Debug, Clone, Serialize, Deserialize, TS, PartialEq)]
#[ts(export)]
pub struct CoderProviderConfig {
	pub id: String,
	pub label: String,
	/// Built-in flavour, or [`ProviderKind::Custom`] for free-form
	/// entries. Defaults to `Custom` on missing so entries
	/// persisted before this field existed deserialize cleanly.
	#[serde(default)]
	pub kind: ProviderKind,
	/// Endpoint root. For `Custom` and `OpenRouter` this is the
	/// OpenAI-compat `/v1` root the runner appends
	/// `/chat/completions` to (e.g. `https://openrouter.ai/api/v1`,
	/// `http://localhost:8080/v1`). For `Anthropic` this is the
	/// API host *without* `/v1` (e.g. `https://api.anthropic.com`)
	/// — the Messages API translator builds the full URL.
	pub base_url: String,
	/// Per-provider standard model slug. Picker-required for
	/// [`ProviderKind::OpenRouter`] and [`ProviderKind::Anthropic`]
	/// (the Save button is disabled until one is picked from the
	/// catalog); free-form entries can stay empty if the user
	/// wants to hand-edit later, in which case the runner errors
	/// at first call.
	#[serde(default)]
	pub standard_model: String,
	/// Per-provider cheap model slug. Same semantics as
	/// [`standard_model`](Self::standard_model). Empty falls back
	/// to the standard slug for the same provider — the previous
	/// behaviour (fall back to the HF cheap default) leaked an
	/// HF-only slug onto every non-HF route.
	#[serde(default)]
	pub cheap_model: String,
	/// Request-payload cap for this provider, in MB (1000-multiples).
	/// Drives the image wire budget: when the outgoing request's
	/// image attachments would push past ~85 % of this, the oldest
	/// screenshots are elided from the wire copy (ADR 0049) —
	/// nothing is deleted from the session. `None` = uncapped
	/// (locally-hosted endpoints don't care). The HF route has a
	/// built-in cap and ignores this field.
	#[serde(default)]
	#[ts(optional, type = "number | null")]
	pub payload_cap_mb: Option<u32>,
	/// Optional provider and model override for `task` sub-agents
	/// spawned by sessions running on this provider. `None` means
	/// sub-agents inherit the parent session's provider/model.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	#[ts(optional, type = "SubagentModelPick | null")]
	pub subagent_model: Option<SubagentModelPick>,
	/// `true` iff the keyring currently holds an entry for this
	/// provider. Server-set, read-only on the picker's side —
	/// editing the key goes through `coder_set_provider_api_key`.
	/// Deserialised as `false` when the field is missing so
	/// inbound shapes from the frontend don't have to set it.
	#[serde(default)]
	pub has_api_key: bool,
}

/// Result of a `coder_probe_provider` call. Returned on the
/// `Add provider` modal's verify gesture so the user can confirm
/// the URL + key combination actually reaches a sane endpoint
/// before saving. Failures land as `MoonError`; this success
/// shape only carries advisory info (model count, optional
/// `id`-shaped names) the picker shows inline.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct ProviderProbeResult {
	/// Number of model entries the probe returned. `0` is
	/// possible (well-formed `/v1/models` with an empty list,
	/// or a 1-token completion fallback that gives no catalog
	/// info). Picker uses this just to render a confirmation
	/// blurb.
	pub model_count: u32,
	/// First few model ids the probe surfaced, capped at a
	/// handful for UI breathability. Empty when the probe
	/// fell back to the chat-completion path.
	pub sample_model_ids: Vec<String>,
}

/// OpenRouter credit status for a configured provider key.
/// Combined result of `GET /key` (per-key usage / optional spend
/// cap) and `GET /credits` (account balance) so the picker
/// renders both with one round trip. Both endpoints authenticate
/// with the inference key itself — no provisioning key needed.
/// All figures are US dollars.
#[derive(Debug, Clone, Serialize, Deserialize, TS, PartialEq)]
#[ts(export)]
pub struct OpenRouterCredits {
	/// Account-level: total credits ever purchased (`/credits`).
	pub total_credits: f64,
	/// Account-level: total spend across the account (`/credits`).
	/// Remaining balance = `total_credits - total_usage`.
	pub total_usage: f64,
	/// Lifetime spend attributed to the current key (`/key`).
	pub key_usage: f64,
	/// Optional per-key spend cap. `None` = uncapped (the common
	/// case) — the key draws on the account balance directly.
	#[ts(optional, type = "number | null")]
	pub key_limit: Option<f64>,
	/// Headroom left under the per-key cap. `None` when uncapped.
	#[ts(optional, type = "number | null")]
	pub key_limit_remaining: Option<f64>,
	/// How often the per-key cap starts over (`daily`, `weekly`,
	/// `monthly`); `None` for a cap that never resets, or no cap.
	#[ts(optional, type = "string | null")]
	pub key_limit_reset: Option<String>,
	/// The key's spend in the current UTC day, week and month.
	pub key_usage_daily: f64,
	pub key_usage_weekly: f64,
	pub key_usage_monthly: f64,
	/// `true` for keys on OpenRouter's free tier (stricter rate
	/// limits; the picker renders a small flag).
	pub is_free_tier: bool,
}

/// One row of a user-added provider's `/v1/models` catalog.
///
/// Minimum required: `id`. Everything else is best-effort and
/// server-dependent — the OpenAI-compat spec only promises `id`
/// and `owned_by`. Servers that emit a richer shape (OpenRouter
/// publishes `name` / `context_length` / per-token `pricing` /
/// `description` at the top level; LiteLLM does similar for routes
/// it knows about) get the picker to render the extra chips
/// without our needing a server-specific catalog endpoint.
///
/// Pricing is normalised to **US dollars per million tokens** at
/// the parse boundary. The wire shape varies — OpenRouter emits
/// strings of dollars-per-token (`"0.000003"`) which we multiply
/// by `1_000_000`; LiteLLM emits per-million floats directly.
/// `None` means the server didn't advertise pricing, not "free".
#[derive(Debug, Clone, Serialize, Deserialize, TS, PartialEq)]
#[ts(export)]
pub struct ProviderModelSummary {
	/// Canonical model slug — what the picker writes into
	/// `standard_model` / `cheap_model` on click and what the
	/// runner feeds to `chat/completions` verbatim.
	pub id: String,
	/// Owner/org slug when the server exposes one (OpenRouter,
	/// LiteLLM). `None` for minimal servers that don't bother.
	#[ts(optional, type = "string | null")]
	pub owned_by: Option<String>,
	/// Long human-readable name when the server provides one
	/// (OpenRouter: `"Anthropic: Claude 3.5 Sonnet"`). Picker
	/// shows it under the slug; `None` falls back to the slug
	/// alone.
	#[serde(default)]
	#[ts(optional, type = "string | null")]
	pub name: Option<String>,
	/// Max prompt context window for this model on this server,
	/// in tokens. Picker renders as a `200k ctx` chip.
	#[serde(default)]
	#[ts(optional, type = "number | null")]
	pub context_length: Option<u32>,
	/// Input price, normalised to $/M tokens. See struct-level
	/// docs for the wire-shape normalisation.
	#[serde(default)]
	#[ts(optional, type = "number | null")]
	pub pricing_in_per_million: Option<f64>,
	/// Output price, normalised to $/M tokens. Same caveat as
	/// [`pricing_in_per_million`](Self::pricing_in_per_million).
	#[serde(default)]
	#[ts(optional, type = "number | null")]
	pub pricing_out_per_million: Option<f64>,
	/// Whether the model accepts image input. `Some` when the
	/// server advertises modalities (OpenRouter's
	/// `architecture.input_modalities`; hardcoded `true` for
	/// Anthropic, where every current Claude is vision-capable);
	/// `None` for servers that don't say (vLLM, Ollama, LiteLLM),
	/// which consumers treat as "assume yes".
	#[serde(default)]
	#[ts(optional, type = "boolean | null")]
	pub supports_image_input: Option<bool>,
	/// Short description when the server provides one. Capped to
	/// the first ~200 chars at the parse boundary so a server
	/// that ships a multi-paragraph README per model doesn't blow
	/// the picker UI. `None` when absent.
	#[serde(default)]
	#[ts(optional, type = "string | null")]
	pub description: Option<String>,
	/// Reasoning-effort values the model accepts, when the catalog
	/// says. `None` = unknown (the picker offers its fixed list);
	/// `Some([])` = the model takes no effort setting. ChatGPT's
	/// catalog lists them; OpenRouter only says whether reasoning is
	/// supported at all.
	#[serde(default)]
	#[ts(optional, type = "string[] | null")]
	pub reasoning_levels: Option<Vec<String>>,
	/// The effort the provider applies when none is sent, when the
	/// catalog says (ChatGPT's `default_reasoning_level`).
	#[serde(default)]
	#[ts(optional, type = "string | null")]
	pub default_reasoning_level: Option<String>,
}
