# ADR 0134: Opt-in allowlisted Slack posting with background reply watch

Amends [ADR 0122](0122-read-only-slack-for-agents.md) ("no posting").

## Context

Users interact with Slack bots (such as internal ops/support bots in a dedicated channel) to look up production state, run diagnostics, or ask questions that live outside the workspace. Read-only Slack ([ADR 0122](0122-read-only-slack-for-agents.md)) lets an agent inspect past threads, but not ask a bot a fresh question and receive its answer. At the same time, giving an agent blanket permission to post anywhere as the user is unsafe.

## Decision

- **Per-workspace channel allowlist (`WorkspaceSession::coder_slack_write_channels`).** By default the list is empty, keeping Slack strictly read-only with no write tool advertised and no `chat:write` scope required. When the user adds one or more channels (channel ID or URL, optional label, optional usage note) in Coder settings → Slack, `slack_post` is advertised with an `enum` of those channel IDs and enforced on the Rust side.
- **Opt-in `chat:write` scope.** Existing read-only user tokens keep working untouched; posting surfaces Slack's `missing_scope` hint if the token doesn't carry `chat:write`.
- **Generic background reply watch (`wait_for_reply: true`).** Bots frequently post an edited/deleted "thinking…" placeholder, react with `:eyes:`, split long answers across multiple messages, attach files, and include Block Kit URL buttons (e.g. a raw-markdown download link). Rather than making the LLM poll in a loop or hardcoding one bot's UX:
  - `slack_read` extracts Block Kit text (`markdown`, `section`, `header`, `table`), URL link buttons (`links`), and `reactions`.
  - `slack_post(..., wait_for_reply: true)` returns immediately with a `watch_id` (`slack_N`) and monitors `conversations.replies` in the background until no working reaction (`:eyes:`, `:hourglass_flowing_sand:`, …) remains on the posted message and the replies' fingerprint (text, edits, files, links) settles, then wakes the session with `<background_result kind="slack">`. `check` and `stop` control the watch like other background work ([ADR 0102](0102-background-work.md)).

## Rejected alternatives

- **Blanket `slack_post` to any channel.** Too easy for an agent to accidentally message a team channel or DM as the user.
- **A bot-specific tool (e.g. `ask_moonbot`).** Couples moon-ide to one bot's channel naming and response layout; allowlisted `slack_post` + generic Block Kit/reaction/settle handling works with any Slack bot or channel.
- **Blocking `slack_post` synchronously until the reply arrives.** Bot runs can take several minutes; blocking ties up the turn and prevents parallel work.
