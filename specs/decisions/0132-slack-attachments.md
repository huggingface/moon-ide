# ADR 0132: Agents can read Slack attachments

## Context

[ADR 0122](0122-read-only-slack-for-agents.md) left files out. Threads
often carry the thing they discuss as an attachment (an HTML write-up,
a log, a screenshot), and an agent reading the thread saw only its
name.

## Decision

A third tool, `slack_file`, reads one attachment by its id (which
`slack_read` now lists with name, type and size) or its Slack URL.

- **One more read scope, `files:read`.** Existing tokens need the app
  reinstalled with it; until then the tool says so.
- **Text as text, images as images.** HTML loses its style sheets,
  scripts, inline SVG and `data:` URLs, which cost tokens and carry no
  meaning for the model. Other binaries are refused.
- **Bounded:** 5 MB download, 80k characters returned.
- **The token only goes to Slack's hosts:** a download URL elsewhere is
  refused rather than sent the bearer.

## Rejected alternatives

- **Downloading every attachment with the thread.** Most are never
  needed, and images would fill the context.
- **Converting HTML to Markdown.** A new dependency for little gain:
  models read HTML fine once the noise is gone.
