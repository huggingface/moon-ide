# ADR 0133: Remove the Claude Code provider integration

Supersedes [ADR 0131](0131-claude-subscription-through-claude-code.md) and restores the rejection of driving `claude -p` from [ADR 0101](0101-chatgpt-subscription-provider.md).

## Context

[ADR 0131](0131-claude-subscription-through-claude-code.md) added a `claude_code` provider kind that installed the `claude` CLI on first use and delegated whole turns to `claude -p` in stream-json mode. Because Claude Code owned the loop, prompt, compaction, tools and session state, those sessions behaved unlike every other provider (no rewinding, no moon-ide tools without an MCP bridge, separate install lifecycle).

## Decision

Delete the `claude_code` provider integration outright: the `ProviderKind::ClaudeCode` variant, the `claude_code` runner and installer, `SessionHeader::claude_code`, plan-usage handling for Claude plans, and the desktop/companion UI presets. Claude models remain available via the `anthropic` (API key) and `open_router` providers.

Any `claude_code` provider left in an existing `state.json` is dropped under the usual schema-drift fallback; unused `~/.moon-persist/claude` directories or keyring entries are left untouched.

## Rejected alternatives

- **Finish Phase 18.4 (expose moon-ide's tools over MCP to `claude -p`).** Keeps a second, divergent turn loop and CLI install path for one provider.
