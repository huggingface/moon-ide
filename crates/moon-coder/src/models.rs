//! User-facing model picks for the coder.
//!
//! Knobs persisted in [`AppState.coder`][app]:
//!
//! - **Standard model** — drives the main agent loop and every
//!   sub-agent. Pinned to a tool-capable slug because the loop relies
//!   on `tool_calls`.
//! - **Cheap model** — drives the helper round-trips that don't
//!   need tools and shouldn't burn premium tokens: auto-rename
//!   session titles, branch-name suggester, compaction summary,
//!   folder-summary onboarding.
//! - **`bill_to`** — value sent as `X-HF-Bill-To` on every HF
//!   inference request. `None` (the default) bills the user's
//!   personal account; anything else routes the cost to the named
//!   org. **HF-only** — suppressed off the wire when a user
//!   provider is active.
//! - **`providers` / `active_provider`** — user-added
//!   OpenAI-compatible endpoints (OpenRouter, locally-hosted
//!   vLLM / Ollama / …). When `active_provider` is `Some(id)`, the
//!   runner reads the picks off the matching entry instead of the
//!   HF fields; the inference client routes requests to that
//!   endpoint's `base_url` with a `Bearer <api_key>` header drawn
//!   from the [`ProviderKeyring`].
//!
//! The struct is held behind [`SharedCoderModels`] so the Tauri layer
//! can hot-swap a fresh snapshot when the user touches the settings
//! popover. The runner re-reads at the start of every chat-completions
//! call site, so a flip mid-turn just changes which model takes the
//! *next* round-trip — no abort.
//!
//! [app]: ../../../crates/moon-protocol/src/app_state.rs
//! [`ProviderKeyring`]: crate::providers::ProviderKeyring

use std::collections::HashMap;
use std::sync::Arc;

use moon_protocol::coder_models::{
	CoderProviderConfig, CoderProviderLock, ProviderKind, ProviderModelSummary, RouterModel, SubagentModelOption,
};
use tokio::sync::RwLock;

use crate::defaults::{context_window_for, DEFAULT_CHEAP_MODEL, DEFAULT_STANDARD_MODEL};

/// A session's own provider and standard model, overriding the
/// workspace's (`provider: None` = the HF route; an empty `model` =
/// that provider's standard model).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SessionModel {
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub provider: Option<String>,
	#[serde(default)]
	pub model: String,
}

tokio::task_local! {
	/// The running session's provider and model, scoped around each
	/// turn like `inference::SESSION_REASONING_EFFORT`: while set, every
	/// read of the active provider (routing, standard and cheap models,
	/// bill-to) answers for the session's instead.
	pub static SESSION_MODEL: Option<SessionModel>;
}

fn session_pick() -> Option<SessionModel> {
	SESSION_MODEL.try_with(Clone::clone).ok().flatten()
}

#[derive(Debug, Clone)]
pub struct CoderModels {
	/// HF-tier standard slug (optionally `:provider` /
	/// `:fastest` / `:cheapest` / `:preferred` suffixed). Empty
	/// string → fall back to [`DEFAULT_STANDARD_MODEL`]. Read only
	/// when [`active_provider`](Self::active_provider) is `None`;
	/// user providers carry their own picks in their
	/// [`CoderProviderConfig`].
	pub standard: String,
	/// Same shape, for cheap helper calls. Empty →
	/// [`DEFAULT_CHEAP_MODEL`]. Same HF-only semantics as
	/// [`standard`](Self::standard).
	pub cheap: String,
	/// Organization name for `X-HF-Bill-To`. `None` bills the user's
	/// personal account; `Some(org_name)` routes the cost to the org
	/// (the user must be a paying member with permission, otherwise
	/// the router rejects the request). Suppressed when a user
	/// provider is active.
	pub bill_to: Option<String>,
	/// User-added providers, mirrored from
	/// [`moon_protocol::app_state::CoderAppState::providers`]. Each
	/// entry carries its own `standard` / `cheap` picks; the
	/// [`InferenceClient`] resolves the route off the active one
	/// per request.
	///
	/// [`InferenceClient`]: crate::inference::InferenceClient
	pub providers: Vec<CoderProviderConfig>,
	/// Id of the active provider, or `None` for the implicit HF
	/// route. Falls back to HF if the id doesn't match any entry
	/// in [`providers`](Self::providers) — handles the "user
	/// deleted the entry out of band" race.
	pub active_provider: Option<String>,
	/// Model-id → context-length cache distilled from every
	/// `/v1/models` catalog the picker has fetched in this
	/// process. Populated as a side-effect of
	/// [`crate::runner::CoderHandle::list_models`] (HF) and
	/// [`crate::runner::CoderHandle::list_provider_models`] (user
	/// providers), and primed in the background by
	/// [`crate::runner::CoderHandle::prime_context_windows`] on
	/// startup / active-provider change so the very first turn
	/// after a relaunch already has authoritative numbers.
	/// Read by [`Self::context_window`] on every LLM round-trip
	/// to size the usage ring and arm auto-compaction.
	///
	/// Catalogs from different routes are **merged** rather than
	/// replaced — a fetch from OpenRouter mustn't blow away the
	/// HF entries the user might still flip back to.
	///
	/// Value is the **max** over `providers[].context_length` for
	/// the model — most providers serve the same window, but a few
	/// truncate; the runner gives the model the benefit of the doubt
	/// since the router is what enforces the cap. `Arc` keeps cloning
	/// the whole [`CoderModels`] for snapshot reads a pointer copy
	/// regardless of catalog size (~1k entries).
	pub context_windows: Arc<HashMap<String, u32>>,
	/// Model-id → image-input-support cache, populated from the
	/// same catalog fetches as [`context_windows`](Self::context_windows)
	/// (HF: `architecture.input_modalities`; OpenRouter: same
	/// field; Anthropic: hardcoded `true`). Absent slug = unknown
	/// — the wire encoder treats that as "supports images" because
	/// wrongly stripping pixels from a capable model is worse than
	/// an explainable provider error.
	pub vision: Arc<HashMap<String, bool>>,
	/// Model-id → accepted reasoning efforts, for catalogs that say
	/// (ChatGPT lists them; OpenRouter only flags "none"). Absent
	/// slug = unknown, so the user's effort is sent as-is.
	pub reasoning_levels: Arc<HashMap<String, Vec<String>>>,
	/// User-set per-slug context-window caps. Mirrors
	/// [`moon_protocol::app_state::CoderAppState::context_window_overrides`]
	/// at runtime. [`Self::context_window`] applies the cap with
	/// `min(catalog, override)` so the usage ring and the
	/// auto-compaction threshold both respect "this model is
	/// better at 250k even though it advertises 1M".
	pub context_window_overrides: Arc<HashMap<String, u32>>,
	/// User-authored rate-limit fallback chain (full wire slugs, any
	/// models/flavors, tried in order). Deliberately explicit
	/// rather than auto-derived from the router catalog's sibling
	/// flavors: the user knows which providers they trust with a
	/// given task (context window, caching, quality all differ).
	/// Empty = no rotation.
	pub rotation: Arc<Vec<String>>,
	/// User-selected reasoning depth, sent verbatim as the
	/// OpenAI-compatible `reasoning_effort` field when set. `None`
	/// sends nothing (provider default). Hot-swapped through the
	/// same settings path as the picks above.
	pub reasoning_effort: Option<String>,
	/// Additional named model options the parent agent may select on
	/// `task(..., model: "<id>")`. Omitting `model` inherits the
	/// parent session's route.
	pub subagent_models: Vec<SubagentModelOption>,
}

impl Default for CoderModels {
	fn default() -> Self {
		Self {
			standard: DEFAULT_STANDARD_MODEL.to_string(),
			cheap: DEFAULT_CHEAP_MODEL.to_string(),
			bill_to: None,
			providers: Vec::new(),
			active_provider: None,
			context_windows: Arc::new(HashMap::new()),
			vision: Arc::new(HashMap::new()),
			reasoning_levels: Arc::new(HashMap::new()),
			context_window_overrides: Arc::new(HashMap::new()),
			rotation: Arc::new(Vec::new()),
			reasoning_effort: None,
			subagent_models: Vec::new(),
		}
	}
}

/// Clean a list of sub-agent model options: trim strings, drop
/// empty ids, and keep the first entry on duplicate ids.
pub fn sanitize_subagent_models(list: Vec<SubagentModelOption>) -> Vec<SubagentModelOption> {
	let mut seen = std::collections::HashSet::new();
	let mut out = Vec::new();
	for mut item in list {
		item.id = item.id.trim().to_owned();
		item.model = item.model.trim().to_owned();
		item.note = item.note.trim().to_owned();
		if item.id.is_empty() || !seen.insert(item.id.clone()) {
			continue;
		}
		out.push(item);
	}
	out
}

/// Resolved request routing for one round-trip. Computed off
/// [`CoderModels`] on the inference side.
///
/// `Custom` and `OpenRouter` share a wire path (OpenAI-compat
/// `/chat/completions`); they're separate variants so the runner
/// can attach the right `cache_control` markers without sniffing
/// the base URL. `Anthropic` is a different beast — see
/// [`crate::anthropic`] for the translator the inference client
/// branches into when this variant is active.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolvedProvider {
	/// Implicit HF route. The inference client uses
	/// [`crate::defaults::HF_ROUTER_BASE`] as the base URL, the
	/// `Authenticator`'s OAuth bearer (with refresh on 401), and
	/// sends `X-HF-Bill-To` when set.
	HuggingFace,
	/// Free-form OpenAI-compatible endpoint. The client uses
	/// `base_url` verbatim, sends `Authorization: Bearer
	/// <api_key>` when the keyring has an entry, and omits the
	/// bill-to header. The `id` is the keyring lookup key the
	/// inference client uses to fetch the api key per request.
	Custom { id: String, base_url: String },
	/// OpenRouter built-in. Wire path is identical to
	/// [`Self::Custom`]; the variant exists so prompt-cache
	/// markers fire on `anthropic/*` slugs without consulting
	/// the base URL.
	OpenRouter { id: String, base_url: String },
	/// Anthropic native (`/v1/messages`). Auth via `x-api-key`,
	/// system prompt as a top-level field, native `cache_control`
	/// blocks, separate streaming SSE event grammar.
	Anthropic { id: String, base_url: String },
	/// ChatGPT subscription via the Codex backend (Responses API,
	/// OAuth bundle in the keyring slot). See [`crate::chatgpt`].
	ChatGpt { id: String, base_url: String },
	/// Gemini API through its OpenAI-compatible endpoint. Wire path
	/// is [`Self::Custom`]'s; named so the transcript says `google`.
	Gemini { id: String, base_url: String },
}

impl ResolvedProvider {
	/// Keyring lookup id for this route, or `None` for the
	/// implicit HF route (which has no keyring entry — the
	/// `Authenticator` owns the bearer there).
	pub fn provider_id(&self) -> Option<&str> {
		match self {
			Self::HuggingFace => None,
			Self::Custom { id, .. }
			| Self::OpenRouter { id, .. }
			| Self::Anthropic { id, .. }
			| Self::ChatGpt { id, .. }
			| Self::Gemini { id, .. } => Some(id.as_str()),
		}
	}

	/// Endpoint root for this route, or `None` for HF (the
	/// inference client hardcodes `HF_ROUTER_BASE` there).
	pub fn base_url(&self) -> Option<&str> {
		match self {
			Self::HuggingFace => None,
			Self::Custom { base_url, .. }
			| Self::OpenRouter { base_url, .. }
			| Self::Anthropic { base_url, .. }
			| Self::ChatGpt { base_url, .. }
			| Self::Gemini { base_url, .. } => Some(base_url.as_str()),
		}
	}

	/// Human-readable provider name we stamp on persisted
	/// pi-mono assistant messages — `huggingface`, `anthropic`,
	/// `openrouter`, or the user-provider's own id for the
	/// generic [`Self::Custom`] case (e.g. a self-hosted vLLM
	/// pinned under id `local-vllm`).
	pub fn pi_provider_name(&self) -> &str {
		match self {
			Self::HuggingFace => "huggingface",
			Self::Anthropic { .. } => "anthropic",
			Self::OpenRouter { .. } => "openrouter",
			Self::ChatGpt { .. } => "openai-codex",
			Self::Gemini { .. } => "google",
			Self::Custom { id, .. } => id.as_str(),
		}
	}

	/// `provider/model`-shaped slug suitable for
	/// [`crate::sessions::SessionRecord::Assistant::model`].
	/// Combines [`Self::pi_provider_name`] with `model_slug`
	/// using a `/` separator. The pi-mono trace viewer splits
	/// on that boundary to render `provider · model` in its
	/// per-message header — see [`crate::sessions::pi_assistant_message`].
	pub fn pi_provider_model(&self, model_slug: &str) -> String {
		format!("{}/{}", self.pi_provider_name(), model_slug)
	}
}

impl CoderModels {
	/// Active slug for the everyday driver. Reads from the
	/// matching [`CoderProviderConfig`] when a user provider is
	/// active, falling through to the HF [`standard`] when there
	/// isn't one (or the active id doesn't resolve, e.g. the
	/// entry was deleted out of band).
	///
	/// [`standard`]: Self::standard
	pub fn standard(&self) -> String {
		if let Some(model) = self.session_model() {
			return model;
		}
		self.default_standard().to_owned()
	}

	/// The running session's model ([`SESSION_MODEL`]), when it picked
	/// one rather than its provider's default.
	fn session_model(&self) -> Option<String> {
		session_pick()
			.map(|picked| picked.model)
			.filter(|m| !m.trim().is_empty())
	}

	/// The provider the running session routes through: its own pick,
	/// else the workspace's (`None` = HF).
	pub fn effective_provider_id(&self) -> Option<String> {
		match session_pick() {
			Some(picked) => picked.provider,
			None => self.active_provider.clone(),
		}
	}

	/// The standard model from settings, ignoring any session override.
	pub fn default_standard(&self) -> &str {
		match self.active_provider_entry() {
			Some(p) if !p.standard_model.is_empty() => p.standard_model.as_str(),
			Some(_) => DEFAULT_STANDARD_MODEL,
			None => {
				if self.standard.is_empty() {
					DEFAULT_STANDARD_MODEL
				} else {
					self.standard.as_str()
				}
			}
		}
	}

	/// Active cheap slug.
	///
	/// On a user provider with no `cheap_model` set, fall back to
	/// the same provider's `standard_model`. The previous fallback
	/// (the HF `DEFAULT_CHEAP_MODEL` slug) was wrong for any
	/// non-HF route — non-HF hosts simply don't carry that slug —
	/// so a session running on OpenRouter / Anthropic with the
	/// cheap field left blank would 404 on the first auto-rename.
	/// Falling through to standard keeps the cheap call sites
	/// (auto-rename, branch-name suggester, compaction summary)
	/// working without forcing the user to pick two slugs in the
	/// modal.
	pub fn cheap(&self) -> &str {
		match self.active_provider_entry() {
			Some(p) if !p.cheap_model.is_empty() => p.cheap_model.as_str(),
			Some(p) if !p.standard_model.is_empty() => p.standard_model.as_str(),
			Some(_) => DEFAULT_CHEAP_MODEL,
			None => {
				if self.cheap.is_empty() {
					DEFAULT_CHEAP_MODEL
				} else {
					self.cheap.as_str()
				}
			}
		}
	}

	/// `X-HF-Bill-To` value or `None`. Treats an empty string the
	/// same as `None` so the frontend can wire a single text field
	/// without a separate "is set" flag. Returns `None`
	/// unconditionally when a user provider is active — the
	/// header is HF-specific and we don't leak it cross-host.
	pub fn bill_to(&self) -> Option<&str> {
		if self.active_provider_entry().is_some() {
			return None;
		}
		match self.bill_to.as_deref() {
			Some(s) if !s.is_empty() => Some(s),
			_ => None,
		}
	}

	/// Resolve which `(base_url, auth scheme, bill_to)` shape the
	/// next request uses. Falls back to HF when
	/// [`active_provider`](Self::active_provider) is `None` *or*
	/// points at a deleted entry.
	pub fn resolve_route(&self) -> ResolvedProvider {
		Self::route_for_entry(self.active_provider_entry())
	}

	fn route_for_entry(entry: Option<&CoderProviderConfig>) -> ResolvedProvider {
		match entry {
			Some(entry) => match entry.kind {
				ProviderKind::Anthropic => ResolvedProvider::Anthropic {
					id: entry.id.clone(),
					base_url: entry.base_url.clone(),
				},
				ProviderKind::OpenRouter => ResolvedProvider::OpenRouter {
					id: entry.id.clone(),
					base_url: entry.base_url.clone(),
				},
				ProviderKind::ChatGpt => ResolvedProvider::ChatGpt {
					id: entry.id.clone(),
					base_url: entry.base_url.clone(),
				},
				ProviderKind::Gemini => ResolvedProvider::Gemini {
					id: entry.id.clone(),
					base_url: entry.base_url.clone(),
				},
				ProviderKind::Custom => ResolvedProvider::Custom {
					id: entry.id.clone(),
					base_url: entry.base_url.clone(),
				},
			},
			None => ResolvedProvider::HuggingFace,
		}
	}

	/// Configured sub-agent model options whose provider still exists,
	/// with non-empty ids, in user order. This is what the `task` tool
	/// advertises in its `model` enum.
	pub fn usable_subagent_models(&self) -> Vec<SubagentModelOption> {
		self
			.subagent_models
			.iter()
			.filter(|opt| {
				if opt.id.trim().is_empty() {
					return false;
				}
				match &opt.provider {
					CoderProviderLock::Hf => true,
					CoderProviderLock::User { id } => self.providers.iter().any(|p| p.id == *id),
				}
			})
			.cloned()
			.collect()
	}

	/// Human-readable label for a [`SubagentModelOption`]'s target
	/// route (`provider · model` or `provider`), used in the `task`
	/// tool's option list so the model knows what it's picking.
	pub fn subagent_option_label(&self, opt: &SubagentModelOption) -> String {
		let (provider_label, default_model) = match &opt.provider {
			CoderProviderLock::Hf => ("Hugging Face", self.standard.as_str()),
			CoderProviderLock::User { id } => match self.providers.iter().find(|p| p.id == *id) {
				Some(p) => (
					if p.label.is_empty() {
						p.id.as_str()
					} else {
						p.label.as_str()
					},
					p.standard_model.as_str(),
				),
				None => (id.as_str(), ""),
			},
		};
		let model = opt.model.trim();
		let effective = if model.is_empty() { default_model } else { model };
		if effective.is_empty() {
			provider_label.to_owned()
		} else {
			format!("{provider_label}: {effective}")
		}
	}

	/// Resolve a named sub-agent model option (`task(..., model: "<id>")`)
	/// into a [`SessionModel`]. Returns `None` if unknown or pointing at
	/// a deleted provider.
	pub fn resolve_subagent_model(&self, id: &str) -> Option<SessionModel> {
		let needle = id.trim();
		if needle.is_empty() {
			return None;
		}
		let opt = self.subagent_models.iter().find(|opt| opt.id.trim() == needle)?;
		let model = opt.model.trim().to_owned();
		match &opt.provider {
			CoderProviderLock::Hf => Some(SessionModel { provider: None, model }),
			CoderProviderLock::User { id } => {
				if !self.providers.iter().any(|p| p.id == *id) {
					return None;
				}
				Some(SessionModel {
					provider: Some(id.clone()),
					model,
				})
			}
		}
	}

	/// Distinct routes referenced by [`Self::usable_subagent_models`]
	/// (for catalog priming).
	pub fn subagent_routes(&self) -> Vec<ResolvedProvider> {
		let mut routes = Vec::new();
		for opt in self.usable_subagent_models() {
			let route = match &opt.provider {
				CoderProviderLock::Hf => ResolvedProvider::HuggingFace,
				CoderProviderLock::User { id } => {
					let Some(entry) = self.providers.iter().find(|p| p.id == *id) else {
						continue;
					};
					Self::route_for_entry(Some(entry))
				}
			};
			if !routes.contains(&route) {
				routes.push(route);
			}
		}
		routes
	}

	/// Currently active provider entry, or `None` for HF / orphan
	/// id. Logs at `warn` when [`active_provider`](Self::active_provider)
	/// points at an id that isn't in [`providers`](Self::providers)
	/// — happens when the entry was deleted on a separate launch
	/// and the persisted `AppState` survived; we transparently
	/// fall back to HF in that case.
	fn active_provider_entry(&self) -> Option<&CoderProviderConfig> {
		let id = self.effective_provider_id()?;
		let found = self.providers.iter().find(|p| p.id == id);
		if found.is_none() {
			tracing::warn!(
				active_provider = %id,
				"active provider id has no matching entry; falling back to HF"
			);
		}
		found
	}

	/// A provider entry by id.
	pub fn provider(&self, id: &str) -> Option<&CoderProviderConfig> {
		self.providers.iter().find(|p| p.id == id)
	}

	/// Best-effort context-window lookup for `slug`. Tries the
	/// router-derived cache first (with and without the
	/// `:provider` suffix the user may have pinned), then falls
	/// back to the static table in
	/// [`crate::defaults::context_window_for`].
	///
	/// Always returns a non-zero number: the static fallback's
	/// 128k default makes the usage ring and the compaction
	/// threshold render sensibly even for slugs we've never seen
	/// — at the cost of being wrong if the slug is a 1M-window
	/// model. The cache fills in as soon as the picker has been
	/// opened once (HF-only — user providers don't populate the
	/// catalog).
	///
	/// A user-set override from
	/// [`Self::context_window_overrides`] is **authoritative** — it
	/// can raise past the catalog as well as cap below it. Routers
	/// routinely under-advertise (128k listed for models that ship
	/// 1M), and the old `min(catalog, override)` made a wrong
	/// catalog value impossible to correct from the UI. Lookup
	/// tries the full slug then the suffix-stripped base — same
	/// precedence as the catalog lookup, so an override entered
	/// against `Qwen/...:scaleway` applies to that slug only while
	/// one on the bare id applies to every `:provider` flavour.
	/// Values strictly below `1` collapse to no override
	/// (defensive against the frontend persisting a `0` from a
	/// cleared input).
	/// Fallback slugs to try when `wire_model`'s rate-limit backoff
	/// is exhausted: the user's rotation list, minus the model that
	/// just failed. When the failed model is itself in the list the
	/// order starts *after* it and wraps — chain semantics, so a
	/// list of `[a, b, c]` under pressure on `b` tries `c` then
	/// `a`. Empty list = no rotation.
	pub fn rotation_candidates(&self, wire_model: &str) -> Vec<String> {
		let list = &self.rotation;
		if list.is_empty() {
			return Vec::new();
		}
		let start = list.iter().position(|m| m == wire_model).map_or(0, |i| i + 1);
		(0..list.len())
			.map(|k| &list[(start + k) % list.len()])
			.filter(|m| m.as_str() != wire_model)
			.cloned()
			.collect()
	}

	pub fn context_window(&self, slug: &str) -> u32 {
		match self.cap_for(slug).filter(|c| *c > 0) {
			Some(c) => c,
			None => self.catalog_context_window(slug),
		}
	}

	fn catalog_context_window(&self, slug: &str) -> u32 {
		if let Some(&w) = self.context_windows.get(slug) {
			return w;
		}
		let base = strip_provider_suffix(slug);
		if base != slug {
			if let Some(&w) = self.context_windows.get(base) {
				return w;
			}
		}
		context_window_for(slug)
	}

	/// User-set context-window cap for `slug`, or `None` when
	/// none is set. Same lookup discipline as the catalog: full
	/// slug first, then `:provider` suffix stripped, so
	/// model-wide caps apply to every routed flavour.
	pub fn cap_for(&self, slug: &str) -> Option<u32> {
		if let Some(&c) = self.context_window_overrides.get(slug) {
			return Some(c);
		}
		let base = strip_provider_suffix(slug);
		if base != slug {
			if let Some(&c) = self.context_window_overrides.get(base) {
				return Some(c);
			}
		}
		None
	}

	/// Whether `slug` accepts image input, per the catalog-derived
	/// [`vision`](Self::vision) map. `None` = unknown (catalog not
	/// primed, or the provider doesn't advertise modalities);
	/// callers that have to decide treat unknown as "yes". Same
	/// full-slug-then-suffix-stripped lookup as
	/// [`context_window`](Self::context_window).
	pub fn supports_images(&self, slug: &str) -> Option<bool> {
		if let Some(&v) = self.vision.get(slug) {
			return Some(v);
		}
		let base = strip_provider_suffix(slug);
		if base != slug {
			if let Some(&v) = self.vision.get(base) {
				return Some(v);
			}
		}
		None
	}

	/// The user's reasoning effort as it should go on the wire for
	/// `slug`: dropped when the catalog says the model doesn't accept
	/// it (a level picked for another provider's model would 400).
	pub fn effort_for(&self, slug: &str) -> Option<String> {
		self.effort_for_override(slug, None)
	}

	/// [`effort_for`](Self::effort_for) with a per-session override
	/// taking the place of the settings' default.
	pub fn effort_for_override(&self, slug: &str, session: Option<&str>) -> Option<String> {
		let effort = session.map(str::to_string).or_else(|| self.reasoning_effort.clone())?;
		let levels = self
			.reasoning_levels
			.get(slug)
			.or_else(|| self.reasoning_levels.get(strip_provider_suffix(slug)));
		match levels {
			Some(levels) if !levels.contains(&effort) => None,
			_ => Some(effort),
		}
	}

	/// [`supports_images`](Self::supports_images) for the active
	/// standard model, short-circuiting the Anthropic route to
	/// `Some(true)` — every current Claude is vision-capable and
	/// Anthropic's catalog doesn't advertise modalities, so the
	/// map alone would report unknown there.
	pub fn standard_supports_images(&self) -> Option<bool> {
		if matches!(self.resolve_route(), ResolvedProvider::Anthropic { .. }) {
			return Some(true);
		}
		self.supports_images(&self.standard())
	}
}

/// Drop the `:provider` / `:fastest` / `:cheapest` / `:preferred`
/// tail from a model slug, returning the bare `owner/name` form
/// the router catalog keys are stored under.
fn strip_provider_suffix(slug: &str) -> &str {
	match slug.find(':') {
		Some(idx) => &slug[..idx],
		None => slug,
	}
}

/// Distill a `Vec<RouterModel>` from `/v1/models` into the
/// slug→context-length map [`CoderModels::context_windows`] holds.
/// Provider variants of the same model are collapsed by taking
/// the max — see [`CoderModels::context_window`] for the rationale.
pub fn context_windows_from_catalog(catalog: &[RouterModel]) -> HashMap<String, u32> {
	let mut out = HashMap::with_capacity(catalog.len());
	for m in catalog {
		let max = m.providers.iter().filter_map(|p| p.context_length).max();
		if let Some(w) = max {
			out.insert(m.id.clone(), w);
		}
	}
	out
}

/// Same as [`context_windows_from_catalog`] but for a flat user-
/// provider catalog (OpenRouter, LiteLLM, raw vLLM, …). The
/// runner side merges this into [`CoderModels::context_windows`]
/// alongside the HF entries — that way flipping the active
/// provider in the picker doesn't blow the cache away.
pub fn context_windows_from_provider_catalog(catalog: &[ProviderModelSummary]) -> HashMap<String, u32> {
	let mut out = HashMap::new();
	for m in catalog {
		if let Some(w) = m.context_length {
			out.insert(m.id.clone(), w);
		}
	}
	out
}

/// Merge `incoming` slug→window pairs into `base`, returning a
/// fresh `Arc<HashMap>`. New keys win on collision; pre-existing
/// keys not present in `incoming` are preserved. Used by every
/// catalog-fetch site so a route flip in the picker doesn't
/// erase the previous route's windows.
pub fn merge_context_windows(base: &HashMap<String, u32>, incoming: HashMap<String, u32>) -> Arc<HashMap<String, u32>> {
	merge_slug_map(base, incoming)
}

/// Distill a catalog's image-input flags into the slug→vision map
/// [`CoderModels::vision`] holds. Slugs whose catalog entry didn't
/// advertise modalities are left out — absent means unknown, and
/// unknown must stay distinguishable from `false`.
pub fn vision_from_catalog(catalog: &[RouterModel]) -> HashMap<String, bool> {
	let mut out = HashMap::with_capacity(catalog.len());
	for m in catalog {
		if let Some(v) = m.supports_image_input {
			out.insert(m.id.clone(), v);
		}
	}
	out
}

/// Same as [`vision_from_catalog`] but for a flat user-provider
/// catalog (OpenRouter, Anthropic, …).
pub fn vision_from_provider_catalog(catalog: &[ProviderModelSummary]) -> HashMap<String, bool> {
	let mut out = HashMap::new();
	for m in catalog {
		if let Some(v) = m.supports_image_input {
			out.insert(m.id.clone(), v);
		}
	}
	out
}

/// Slug → accepted reasoning efforts for the catalog rows that say.
pub fn reasoning_levels_from_provider_catalog(catalog: &[ProviderModelSummary]) -> HashMap<String, Vec<String>> {
	catalog
		.iter()
		.filter_map(|m| Some((m.id.clone(), m.reasoning_levels.clone()?)))
		.collect()
}

/// Merge `incoming` slug→efforts pairs into `base` — same semantics
/// as [`merge_context_windows`].
pub fn merge_reasoning_levels(
	base: &HashMap<String, Vec<String>>,
	incoming: HashMap<String, Vec<String>>,
) -> Arc<HashMap<String, Vec<String>>> {
	merge_slug_map(base, incoming)
}

/// Merge `incoming` slug→vision pairs into `base` — same semantics
/// as [`merge_context_windows`].
pub fn merge_vision(base: &HashMap<String, bool>, incoming: HashMap<String, bool>) -> Arc<HashMap<String, bool>> {
	merge_slug_map(base, incoming)
}

fn merge_slug_map<V: Clone>(base: &HashMap<String, V>, incoming: HashMap<String, V>) -> Arc<HashMap<String, V>> {
	if base.is_empty() {
		return Arc::new(incoming);
	}
	let mut merged = base.clone();
	for (k, v) in incoming {
		merged.insert(k, v);
	}
	Arc::new(merged)
}

/// Process-wide shared handle. Constructed once at coder startup,
/// updated by the Tauri layer's `coder_set_models` command, read by
/// the runner at every chat-completions call site (snapshot-clone,
/// no awaited read on the hot path beyond the one at turn-start).
pub type SharedCoderModels = Arc<RwLock<CoderModels>>;

pub fn shared(models: CoderModels) -> SharedCoderModels {
	Arc::new(RwLock::new(models))
}

#[cfg(test)]
mod tests {
	use super::*;
	use moon_protocol::coder_models::ProviderModelSummary;

	fn provider_summary(id: &str, ctx: Option<u32>) -> ProviderModelSummary {
		ProviderModelSummary {
			id: id.to_owned(),
			owned_by: None,
			name: None,
			context_length: ctx,
			pricing_in_per_million: None,
			pricing_out_per_million: None,
			supports_image_input: None,
			description: None,
			reasoning_levels: None,
			default_reasoning_level: None,
		}
	}

	#[test]
	fn provider_catalog_skips_models_without_context_length() {
		let catalog = vec![
			provider_summary("anthropic/claude-opus-4", Some(1_000_000)),
			provider_summary("openai/gpt-4o-mini", None),
		];
		let map = context_windows_from_provider_catalog(&catalog);
		assert_eq!(map.get("anthropic/claude-opus-4"), Some(&1_000_000));
		assert!(!map.contains_key("openai/gpt-4o-mini"));
	}

	#[test]
	fn merge_preserves_old_entries_and_overwrites_collisions() {
		let mut base = HashMap::new();
		base.insert("Qwen/Qwen3.5-397B-A17B".to_owned(), 256_000u32);
		base.insert("anthropic/claude-opus-4".to_owned(), 200_000u32);
		let mut incoming = HashMap::new();
		incoming.insert("anthropic/claude-opus-4".to_owned(), 1_000_000u32);
		incoming.insert("openai/gpt-4.1".to_owned(), 1_000_000u32);

		let merged = merge_context_windows(&base, incoming);

		assert_eq!(merged.get("Qwen/Qwen3.5-397B-A17B"), Some(&256_000));
		assert_eq!(merged.get("anthropic/claude-opus-4"), Some(&1_000_000));
		assert_eq!(merged.get("openai/gpt-4.1"), Some(&1_000_000));
	}

	#[test]
	fn supports_images_lookup_strips_provider_suffix_and_reports_unknown() {
		let mut models = CoderModels::default();
		let mut cache = HashMap::new();
		cache.insert("deepseek-ai/DeepSeek-V3".to_owned(), false);
		cache.insert("Qwen/Qwen3-VL".to_owned(), true);
		models.vision = Arc::new(cache);

		assert_eq!(models.supports_images("deepseek-ai/DeepSeek-V3"), Some(false));
		// `:provider`-suffixed slug falls back to the bare id —
		// vision is model-level on the router.
		assert_eq!(models.supports_images("deepseek-ai/DeepSeek-V3:novita"), Some(false));
		assert_eq!(models.supports_images("Qwen/Qwen3-VL:fastest"), Some(true));
		// Not in the catalog → unknown, not false.
		assert_eq!(models.supports_images("mystery/model"), None);
	}

	#[test]
	fn effort_for_drops_levels_the_catalog_rules_out() {
		let mut models = CoderModels {
			reasoning_effort: Some("max".into()),
			..CoderModels::default()
		};
		let mut listed = provider_summary("gpt-x", None);
		listed.reasoning_levels = Some(vec!["low".into(), "max".into()]);
		let mut capped = provider_summary("gpt-old", None);
		capped.reasoning_levels = Some(vec!["low".into(), "high".into()]);
		let mut none = provider_summary("plain", None);
		none.reasoning_levels = Some(Vec::new());
		let catalog = [listed, capped, none, provider_summary("unknown", None)];
		models.reasoning_levels = Arc::new(reasoning_levels_from_provider_catalog(&catalog));
		assert_eq!(models.effort_for("gpt-x").as_deref(), Some("max"));
		assert_eq!(models.effort_for("gpt-old"), None);
		assert_eq!(models.effort_for("plain"), None);
		assert_eq!(models.effort_for("unknown").as_deref(), Some("max"));
		// A session override replaces the default, under the same
		// catalog filter.
		assert_eq!(models.effort_for_override("gpt-x", Some("low")).as_deref(), Some("low"));
		assert_eq!(models.effort_for_override("gpt-old", Some("max")), None);
		models.reasoning_effort = None;
		assert_eq!(
			models.effort_for_override("unknown", Some("high")).as_deref(),
			Some("high")
		);
		assert_eq!(models.effort_for_override("unknown", None), None);
	}

	#[tokio::test]
	async fn a_session_routes_through_its_own_provider() {
		let provider = |id: &str, kind: ProviderKind, standard: &str| CoderProviderConfig {
			id: id.into(),
			label: id.into(),
			kind,
			base_url: format!("https://{id}.example"),
			standard_model: standard.into(),
			cheap_model: String::new(),
			payload_cap_mb: None,
			has_api_key: true,
		};
		let models = CoderModels {
			active_provider: Some("chatgpt".into()),
			providers: vec![
				provider("chatgpt", ProviderKind::ChatGpt, "gpt-x"),
				provider("openrouter", ProviderKind::OpenRouter, "google/gemini-neon"),
			],
			..CoderModels::default()
		};
		assert_eq!(models.standard(), "gpt-x");

		let pick = |provider: Option<&str>, model: &str| {
			Some(SessionModel {
				provider: provider.map(str::to_owned),
				model: model.into(),
			})
		};
		let (route, standard) = SESSION_MODEL
			.scope(pick(Some("openrouter"), ""), async {
				(models.resolve_route(), models.standard())
			})
			.await;
		assert!(matches!(route, ResolvedProvider::OpenRouter { .. }), "{route:?}");
		assert_eq!(standard, "google/gemini-neon", "empty model = the provider's own");

		let standard = SESSION_MODEL
			.scope(pick(Some("openrouter"), "google/gemini-other"), async {
				models.standard()
			})
			.await;
		assert_eq!(standard, "google/gemini-other");

		let route = SESSION_MODEL
			.scope(pick(None, ""), async { models.resolve_route() })
			.await;
		assert_eq!(route, ResolvedProvider::HuggingFace);
	}

	#[tokio::test]
	async fn named_subagent_models_resolve_and_skip_stale_providers() {
		let provider = |id: &str, kind: ProviderKind, standard: &str| CoderProviderConfig {
			id: id.into(),
			label: id.into(),
			kind,
			base_url: format!("https://{id}.example"),
			standard_model: standard.into(),
			cheap_model: String::new(),
			payload_cap_mb: None,
			has_api_key: true,
		};
		let models = CoderModels {
			active_provider: Some("openrouter".into()),
			providers: vec![
				provider("openrouter", ProviderKind::OpenRouter, "google/gemini-neon"),
				provider("chatgpt", ProviderKind::ChatGpt, "gpt-5.4"),
			],
			subagent_models: sanitize_subagent_models(vec![
				SubagentModelOption {
					id: " fast ".into(),
					provider: CoderProviderLock::User { id: "chatgpt".into() },
					model: " gpt-5.4-mini ".into(),
					note: "Quick sweeps".into(),
				},
				SubagentModelOption {
					id: "review".into(),
					provider: CoderProviderLock::Hf,
					model: String::new(),
					note: "Second opinion".into(),
				},
				SubagentModelOption {
					id: "stale".into(),
					provider: CoderProviderLock::User { id: "gone".into() },
					model: String::new(),
					note: "Deleted provider".into(),
				},
				SubagentModelOption {
					id: "fast".into(),
					provider: CoderProviderLock::Hf,
					model: "dup".into(),
					note: "Duplicate dropped".into(),
				},
			]),
			..CoderModels::default()
		};

		let usable: Vec<String> = models.usable_subagent_models().into_iter().map(|o| o.id).collect();
		assert_eq!(usable, vec!["fast", "review"]);

		let fast_pick = models.resolve_subagent_model("fast");
		let (route, standard) = SESSION_MODEL
			.scope(fast_pick, async { (models.resolve_route(), models.standard()) })
			.await;
		assert!(matches!(route, ResolvedProvider::ChatGpt { .. }), "{route:?}");
		assert_eq!(standard, "gpt-5.4-mini");

		let review_pick = models.resolve_subagent_model("review");
		assert_eq!(
			review_pick,
			Some(SessionModel {
				provider: None,
				model: String::new(),
			})
		);
		assert!(models.resolve_subagent_model("stale").is_none());
		assert!(models.resolve_subagent_model("unknown").is_none());
		assert_eq!(models.subagent_routes().len(), 2);
	}

	#[test]
	fn vision_from_provider_catalog_keeps_unknown_out_of_the_map() {
		let mut vision_model = provider_summary("qwen2.5-vl", None);
		vision_model.supports_image_input = Some(true);
		let mut text_model = provider_summary("deepseek-chat", None);
		text_model.supports_image_input = Some(false);
		let unknown = provider_summary("llama3.2", None);

		let map = vision_from_provider_catalog(&[vision_model, text_model, unknown]);
		assert_eq!(map.get("qwen2.5-vl"), Some(&true));
		assert_eq!(map.get("deepseek-chat"), Some(&false));
		assert!(!map.contains_key("llama3.2"));
	}

	#[test]
	fn context_window_lookup_consults_cache_then_strips_provider_suffix_then_static_table() {
		let mut models = CoderModels::default();
		let mut cache = HashMap::new();
		cache.insert("anthropic/claude-opus-4".to_owned(), 1_000_000u32);
		models.context_windows = Arc::new(cache);

		assert_eq!(models.context_window("anthropic/claude-opus-4"), 1_000_000);
		assert_eq!(models.context_window("anthropic/claude-opus-4:fastest"), 1_000_000);
		assert_eq!(models.context_window("Qwen/Qwen3.5-397B-A17B"), 256_000);
	}

	#[test]
	fn user_cap_clamps_catalog_window_and_falls_back_when_no_cap() {
		let mut models = CoderModels::default();
		let mut cache = HashMap::new();
		cache.insert("anthropic/claude-opus-4".to_owned(), 1_000_000u32);
		models.context_windows = Arc::new(cache);
		let mut caps = HashMap::new();
		caps.insert("anthropic/claude-opus-4".to_owned(), 250_000u32);
		models.context_window_overrides = Arc::new(caps);

		assert_eq!(models.context_window("anthropic/claude-opus-4"), 250_000);
		// Provider-suffixed slug: bare-id cap applies through the
		// suffix-strip fallback.
		assert_eq!(models.context_window("anthropic/claude-opus-4:fastest"), 250_000);
		// Different model: no cap, no clamp.
		assert_eq!(models.context_window("Qwen/Qwen3.5-397B-A17B"), 256_000);
	}

	#[test]
	fn rotation_candidates_follow_the_user_list() {
		let models = CoderModels {
			rotation: Arc::new(vec![
				"moonshotai/Kimi-K3:baseten".to_owned(),
				"moonshotai/Kimi-K3:together".to_owned(),
				"deepseek-ai/DeepSeek-V4-Pro-0813:fireworks-ai".to_owned(),
			]),
			..CoderModels::default()
		};

		// Failed model in the list: start after it, wrap, exclude it.
		assert_eq!(
			models.rotation_candidates("moonshotai/Kimi-K3:together"),
			vec![
				"deepseek-ai/DeepSeek-V4-Pro-0813:fireworks-ai",
				"moonshotai/Kimi-K3:baseten"
			]
		);
		// Failed model not in the list: full list in order.
		assert_eq!(
			models.rotation_candidates("zai-org/GLM-5"),
			vec![
				"moonshotai/Kimi-K3:baseten",
				"moonshotai/Kimi-K3:together",
				"deepseek-ai/DeepSeek-V4-Pro-0813:fireworks-ai"
			]
		);
		// No list: no rotation.
		assert!(CoderModels::default()
			.rotation_candidates("moonshotai/Kimi-K3")
			.is_empty());
	}

	#[test]
	fn user_override_is_authoritative_in_both_directions() {
		let mut models = CoderModels::default();
		let mut cache = HashMap::new();
		cache.insert("openai/gpt-4o-mini".to_owned(), 128_000u32);
		models.context_windows = Arc::new(cache);
		let mut caps = HashMap::new();
		caps.insert("openai/gpt-4o-mini".to_owned(), 1_000_000u32);
		models.context_window_overrides = Arc::new(caps);

		// An override *raises* past a stale/under-advertised catalog
		// value (routers list 128k for models that ship 1M) — the
		// old `min()` semantics made that impossible to correct.
		assert_eq!(models.context_window("openai/gpt-4o-mini"), 1_000_000);

		// …and still caps below the catalog.
		let mut caps = HashMap::new();
		caps.insert("openai/gpt-4o-mini".to_owned(), 64_000u32);
		models.context_window_overrides = Arc::new(caps);
		assert_eq!(models.context_window("openai/gpt-4o-mini"), 64_000);
	}

	#[test]
	fn cap_of_zero_is_treated_as_no_cap() {
		// Defensive against the frontend persisting a cleared
		// input as `0` instead of removing the entry: a literal
		// 0-token cap would lock the runner out of every call.
		let mut models = CoderModels::default();
		let mut cache = HashMap::new();
		cache.insert("anthropic/claude-opus-4".to_owned(), 1_000_000u32);
		models.context_windows = Arc::new(cache);
		let mut caps = HashMap::new();
		caps.insert("anthropic/claude-opus-4".to_owned(), 0u32);
		models.context_window_overrides = Arc::new(caps);

		assert_eq!(models.context_window("anthropic/claude-opus-4"), 1_000_000);
	}

	#[test]
	fn provider_specific_cap_does_not_apply_to_other_routes() {
		// Cap pinned with the `:provider` suffix should clamp
		// only the matching wire slug; the bare id stays
		// uncapped.
		let mut models = CoderModels::default();
		let mut cache = HashMap::new();
		cache.insert("anthropic/claude-opus-4".to_owned(), 1_000_000u32);
		models.context_windows = Arc::new(cache);
		let mut caps = HashMap::new();
		caps.insert("anthropic/claude-opus-4:scaleway".to_owned(), 200_000u32);
		models.context_window_overrides = Arc::new(caps);

		assert_eq!(models.context_window("anthropic/claude-opus-4:scaleway"), 200_000);
		assert_eq!(models.context_window("anthropic/claude-opus-4"), 1_000_000);
		assert_eq!(models.context_window("anthropic/claude-opus-4:fastest"), 1_000_000);
	}
}
