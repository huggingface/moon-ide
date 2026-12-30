//! The coder's read-only Slack connection (ADR 0122).

use serde::{Deserialize, Serialize};
use ts_rs::TS;

/// The Slack workspace and user behind a moon-ide workspace's Slack
/// token. The token itself never leaves the OS keyring.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct SlackConnection {
	/// Slack workspace name.
	pub team: String,
	/// The user the token reads as.
	pub user: String,
	/// The Slack workspace's URL (`https://<team>.slack.com/`).
	pub url: String,
}

/// One Slack channel this workspace's agents are allowed to post to
/// via `slack_post`. Persisted per workspace in
/// `WorkspaceSession::coder_slack_write_channels`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct SlackWriteChannel {
	/// Slack channel ID (`C…`, `G…`, `D…`).
	pub channel_id: String,
	/// Human label (e.g. `#eliott-moonbot`). Resolved from Slack if
	/// omitted on save.
	#[serde(default)]
	pub name: String,
	/// Optional note advertised to the agent (e.g. when to post here
	/// or which bot to mention).
	#[serde(default)]
	pub note: String,
}

/// What the settings UI shows about Slack for this workspace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct SlackStatus {
	/// `None` when the workspace has no token.
	pub connection: Option<SlackConnection>,
	/// User-token scopes the Slack app needs for reading, for the setup steps.
	pub scopes: Vec<String>,
	/// Additional user-token scope needed when writable channels are configured (`chat:write`).
	#[serde(default)]
	pub write_scopes: Vec<String>,
	/// Channels the agent is allowed to post to in this workspace.
	/// Empty = strictly read-only (`slack_post` is not advertised).
	#[serde(default)]
	pub write_channels: Vec<SlackWriteChannel>,
}
