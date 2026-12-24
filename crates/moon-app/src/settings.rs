//! Shared model/provider settings surface
//! (`coder_get_model_settings` / `coder_set_model_settings`).
//!
//! Shared so the desktop's commands and the companion dispatcher in
//! `moon-remote` execute the exact same body: runner poke,
//! per-workspace provider lock in `session.json`, global defaults in
//! `state.json`. The desktop wraps these in `MoonError`; the bridge
//! dispatcher stringifies.

use camino::Utf8PathBuf;
use moon_coder::CoderHandle;
use moon_core::app_state as app_state_store;
use moon_core::session as core_session;
use moon_protocol::coder_models::{CoderModelSettings, CoderProviderConfig, CoderProviderLock};
use moon_protocol::MoonError;

/// Where this process persists settings: the global `state.json`
/// (`config_dir`) and the per-workspace `session.json`
/// (`workspaces_dir` + `workspace_id`). `workspace_id` is `None` in
/// the desktop's preboot mode — provider-lock reads/writes no-op.
#[derive(Debug, Clone)]
pub struct SettingsContext {
	pub config_dir: Utf8PathBuf,
	pub workspaces_dir: Utf8PathBuf,
	pub workspace_id: Option<String>,
}

/// Read the per-workspace provider lock from `session.json`. `None`
/// for processes without a bound workspace and on any I/O / parse
/// failure (logged).
pub async fn workspace_provider_lock(ctx: &SettingsContext) -> Option<CoderProviderLock> {
	let id = ctx.workspace_id.as_deref()?;
	match core_session::load(&ctx.workspaces_dir, id).await {
		Ok(session) => session.coder_provider_lock,
		Err(err) => {
			tracing::warn!(error = %err, "could not load session for provider-lock read");
			None
		}
	}
}

/// The workspace's MCP server list (presets + custom), each with
/// its per-workspace enabled flag. Read of `session.json`; no
/// workspace bound degrades to the preset list with everything
/// disabled so the companion card can still render.
pub async fn mcp_servers(ctx: &SettingsContext) -> Result<Vec<moon_protocol::coder_mcp::McpServerStatus>, MoonError> {
	let Some(id) = ctx.workspace_id.as_deref() else {
		return Ok(moon_coder::mcp::server_rows(&Default::default()));
	};
	let session = core_session::load(&ctx.workspaces_dir, id).await?;
	Ok(moon_coder::mcp::server_rows(&session.coder_mcp))
}

/// Flip one server's enabled flag for this workspace. The next
/// agent turn advertises (or stops advertising) the MCP meta-tools
/// accordingly. Disabling also kills the server's live connection
/// so the child process doesn't linger.
pub async fn mcp_set_enabled(
	coder: &CoderHandle,
	ctx: &SettingsContext,
	server_id: &str,
	enabled: bool,
) -> Result<(), MoonError> {
	let Some(workspace_id) = ctx.workspace_id.clone() else {
		return Err(MoonError::invalid("no workspace bound to this process"));
	};
	let mut session = core_session::load(&ctx.workspaces_dir, &workspace_id).await?;
	let known = moon_coder::mcp::server_rows(&session.coder_mcp);
	if !known.iter().any(|row| row.config.id == server_id) {
		return Err(MoonError::invalid(format!("unknown MCP server `{server_id}`")));
	}
	let currently = session.coder_mcp.enabled.iter().any(|e| e == server_id);
	if currently == enabled {
		return Ok(());
	}
	if enabled {
		session.coder_mcp.enabled.push(server_id.to_owned());
	} else {
		session.coder_mcp.enabled.retain(|e| e != server_id);
		coder.mcp_drop_connection(server_id).await;
	}
	core_session::save(&ctx.workspaces_dir, &workspace_id, &session).await
}

/// Apply `lock` to this workspace's `session.json`. `Some(_)`
/// replaces the existing lock; `None` clears it. No-ops without a
/// bound workspace. Load-then-save round-trip preserves every other
/// session field.
pub async fn write_workspace_provider_lock(
	ctx: &SettingsContext,
	lock: Option<CoderProviderLock>,
) -> Result<(), MoonError> {
	let Some(id) = ctx.workspace_id.as_deref() else {
		return Ok(());
	};
	let mut session = core_session::load(&ctx.workspaces_dir, id).await?;
	if session.coder_provider_lock == lock {
		return Ok(());
	}
	session.coder_provider_lock = lock;
	core_session::save(&ctx.workspaces_dir, id, &session).await
}

/// Add (or update) a user provider and its API key, then push the
/// refreshed list into the live runner — the headless twin of the
/// desktop's `coder_save_provider` + `coder_set_provider_api_key`
/// pair, fused so the phone's "add provider" is one round-trip.
/// Returns the updated settings for the caller to repaint from.
pub async fn add_provider(
	coder: &CoderHandle,
	ctx: &SettingsContext,
	mut config: CoderProviderConfig,
	api_key: &str,
) -> Result<CoderModelSettings, MoonError> {
	// Key first: even if the state write fails, a stored key for an
	// unknown id is harmless; the reverse (entry with `has_api_key`
	// implied but no key) 401s every call.
	if !api_key.is_empty() {
		coder.set_provider_api_key(&config.id, api_key)?;
	}
	// `has_api_key` is keyring-derived; never trust the caller.
	config.has_api_key = false;
	let cfg = config.clone();
	let (providers, global_active) = app_state_store::mutate(&ctx.config_dir, move |s| {
		if let Some(existing) = s.coder.providers.iter_mut().find(|p| p.id == cfg.id) {
			*existing = cfg;
		} else {
			s.coder.providers.push(cfg);
		}
		(s.coder.providers.clone(), s.coder.active_provider.clone())
	})
	.await?;
	// A pinned workspace's effective provider isn't the global
	// `active` — same lock resolution as the desktop's save path.
	let effective_active = match workspace_provider_lock(ctx).await {
		Some(CoderProviderLock::Hf) => None,
		Some(CoderProviderLock::User { id }) => Some(id),
		None => global_active,
	};
	coder.set_providers(providers, effective_active).await;
	coder.announce_model_settings_changed();
	get_model_settings(coder, ctx).await
}

/// Take up the providers as `state.json` has them now. Every window
/// is its own process and writes the whole list on save, so one that
/// kept its boot-time list would neither offer a provider another
/// window added nor keep it past its next save. The active provider
/// stays this window's own.
async fn adopt_providers_from_disk(coder: &CoderHandle, ctx: &SettingsContext) {
	let on_disk = match app_state_store::load(&ctx.config_dir).await {
		Ok(state) => state.coder.providers,
		Err(err) => {
			tracing::warn!(error = %err, "model settings: could not re-read the providers");
			return;
		}
	};
	let models = coder.current_models().await;
	let same = models.providers.len() == on_disk.len()
		&& models.providers.iter().zip(&on_disk).all(|(live, disk)| {
			let mut live = live.clone();
			live.has_api_key = disk.has_api_key;
			live == *disk
		});
	if same {
		return;
	}
	coder.set_providers(on_disk, models.active_provider).await;
}

/// Current model/provider settings: the runner's live view plus the
/// workspace's provider lock. The read/write payload of the picker
/// and the companion's provider card.
pub async fn get_model_settings(coder: &CoderHandle, ctx: &SettingsContext) -> Result<CoderModelSettings, MoonError> {
	adopt_providers_from_disk(coder, ctx).await;
	let models = coder.current_models().await;
	let provider_lock = workspace_provider_lock(ctx).await;
	// Resolve before the fields move out of `models` below.
	let resolved_standard_model = models.standard().to_owned();
	let resolved_standard_supports_images = models.standard_supports_images();
	Ok(CoderModelSettings {
		standard_model: models.standard,
		cheap_model: models.cheap,
		bill_to: models.bill_to.unwrap_or_default(),
		active_provider: models.active_provider,
		providers: models.providers,
		// Clone out of the `Arc<HashMap>`: the picker mutates the map
		// locally and round-trips it back through the set path;
		// sharing the `Arc` would risk a write through a stale clone.
		context_window_overrides: (*models.context_window_overrides).clone(),
		rotation: (*models.rotation).clone(),
		reasoning_effort: models.reasoning_effort.clone(),
		provider_lock,
		subagent_model: models.subagent_model,
		resolved_standard_model,
		resolved_standard_supports_images,
	})
}

/// Persist + apply new picker settings. Pokes the runner so the next
/// round-trip uses the new picks, persists the per-workspace lock to
/// `session.json` first (a transient failure must not promote a
/// workspace pin to the global default), then the global defaults to
/// `state.json`. API keys never travel through this path — they're
/// keyring-only via the per-id key commands.
pub async fn set_model_settings(
	coder: &CoderHandle,
	ctx: &SettingsContext,
	settings: CoderModelSettings,
) -> Result<(), MoonError> {
	let bill_to = if settings.bill_to.is_empty() {
		None
	} else {
		Some(settings.bill_to.clone())
	};
	let providers: Vec<CoderProviderConfig> = settings
		.providers
		.into_iter()
		.map(|mut p| {
			if let Some(sub) = &mut p.subagent_model {
				sub.model = sub.model.trim().to_owned();
			}
			p
		})
		.collect();
	let providers_for_runner = providers.clone();
	let active_for_runner = settings.active_provider.clone();
	let overrides_for_runner = settings.context_window_overrides.clone();
	let provider_lock = settings.provider_lock.clone();
	coder
		.set_user_picks(settings.standard_model.clone(), settings.cheap_model.clone(), bill_to)
		.await;
	// Runner always gets the effective active provider (lock if
	// pinned, else the global). The picker pre-resolved this onto
	// `settings.active_provider`, so we forward verbatim.
	coder.set_providers(providers_for_runner, active_for_runner).await;
	coder.set_context_window_overrides(overrides_for_runner).await;
	let subagent_model = settings.subagent_model.map(|mut p| {
		p.model = p.model.trim().to_owned();
		p
	});
	coder.set_rotation(settings.rotation.clone()).await;
	coder.set_reasoning_effort(settings.reasoning_effort.clone()).await;
	coder.set_subagent_model(subagent_model.clone()).await;

	write_workspace_provider_lock(ctx, provider_lock.clone()).await?;

	let lock_active_provider = match &provider_lock {
		Some(CoderProviderLock::Hf) => Some(None),
		Some(CoderProviderLock::User { id }) => Some(Some(id.clone())),
		None => None,
	};
	app_state_store::mutate(&ctx.config_dir, move |s| {
		s.coder.standard_model = settings.standard_model;
		s.coder.cheap_model = settings.cheap_model;
		s.coder.bill_to = settings.bill_to;
		// Only the unlocked path writes back to the global active
		// provider — locked saves keep the global frozen so other
		// workspaces aren't dragged along.
		if lock_active_provider.is_none() {
			s.coder.active_provider = settings.active_provider;
		}
		// Strip `has_api_key` before persisting — it's keyring-derived,
		// not state.
		s.coder.providers = providers
			.into_iter()
			.map(|mut p| {
				p.has_api_key = false;
				p
			})
			.collect();
		// Drop `0`-valued caps on persist: already "no cap" at the
		// runtime boundary; keeping them would litter `state.json`.
		s.coder.context_window_overrides = settings
			.context_window_overrides
			.into_iter()
			.filter(|(_, v)| *v > 0)
			.collect();
		// Same trim posture as the runner boundary.
		s.coder.rotation = settings
			.rotation
			.into_iter()
			.map(|m| m.trim().to_owned())
			.filter(|m| !m.is_empty())
			.collect();
		s.coder.reasoning_effort = settings.reasoning_effort;
		s.coder.subagent_model = subagent_model;
	})
	.await?;
	coder.announce_model_settings_changed();
	Ok(())
}
