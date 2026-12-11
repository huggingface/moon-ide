//! Hardcoded defaults for the Phase 6.0 skeleton.
//!
//! Per [ADR 0010](../../../specs/decisions/0010-coder-rewrite-not-acp.md),
//! the model picker / custom-provider config is deferred. The
//! constants below are the team's defaults; user-facing knobs land
//! in 6.4.

/// HF Hub OAuth client ID for the moon-ide app, registered by the team.
/// See `specs/coder.md` § Authentication for the OAuth app's scope set
/// and why we use device-flow rather than authorization-code.
pub const HF_OAUTH_CLIENT_ID: &str = "7977dff4-917a-4cf9-a726-dd45e25faa5f";

/// OAuth scopes requested at sign-in.
///
/// - `inference-api` — call the HF Inference Providers router on
///   behalf of the user (the LLM HTTP path, see
///   [`crate::inference`]).
/// - `contribute-repos` — create + write to the user's private
///   `moon-ide-sessions` HF bucket. Strictly weaker than
///   `manage-repos` (no delete-repo / settings-edit power) but
///   enough for create-repo + push, which is all bucket sync
///   needs. Bucket sync itself lands in 6.7; we ask for the scope
///   at sign-in so the user only sees the consent screen once.
/// - `read-billing` — required for `canPay` to be populated on
///   each `orgs[]` entry in `/oauth/userinfo`. Without this scope
///   HF omits the field across the board (or sends `false`) so the
///   picker has no way to tell a payment-capable org from one that
///   isn't. Cheap to ask for — consent shows it as
///   "Read billing info"; we don't actually move money, the scope
///   only lets us *see* whether the user can.
///
/// Users with a token issued before a scope addition need to sign
/// out + back in to upgrade. Existing tokens keep working for the
/// scopes they originally granted; the picker just renders
/// "not authorized" / "can_pay unknown" until the upgrade happens.
pub const HF_OAUTH_SCOPES: &str = "inference-api contribute-repos read-billing";

/// Default "standard" model — the everyday driver (see ADR 0010 for
/// the naming; "standard" vs "cheap", not a tier system). Seed value
/// the runner uses when [`crate::models::CoderModels::standard`] is
/// empty (i.e. the user hasn't picked one in the settings popover).
/// Unpinned (`:provider`-less) so the router picks the route; the
/// tool-call-id dedupe (ADR 0057) already absorbs Kimi-via-Baseten's
/// per-message id-reset quirk.
pub const DEFAULT_STANDARD_MODEL: &str = "moonshotai/Kimi-K3";

/// Default "cheap" model — used for auto-rename session titles,
/// branch-name suggester, compaction summaries, folder summaries.
/// Same fallback semantics as [`DEFAULT_STANDARD_MODEL`].
pub const DEFAULT_CHEAP_MODEL: &str = "Qwen/Qwen3-Coder-30B-A3B-Instruct:scaleway";

/// HF Hub base URL — the host serves OAuth endpoints, the API, and
/// the bucket REST endpoints from the same origin.
pub const HF_HUB_BASE: &str = "https://huggingface.co";

/// Inference Providers router base. OpenAI-compatible API surface.
pub const HF_ROUTER_BASE: &str = "https://router.huggingface.co/v1";

/// Speech-to-text for the composer's voice input: Whisper on HF
/// Inference Providers, paid with the user's HF sign-in like the
/// default chat route. Multilingual, so French and English both work.
pub const VOICE_TRANSCRIBE_URL: &str =
	"https://router.huggingface.co/hf-inference/models/openai/whisper-large-v3-turbo";

/// Cap on how many LLM round-trips one user prompt can trigger.
/// Each iteration is "send messages → get tool calls → run them →
/// send results back". 200 leaves plenty of headroom for serious
/// multi-step refactors (Pierre Trees migration, large-codebase
/// renames, multi-file LSP-driven fixes) while still catching a
/// genuine runaway. With auto-compaction the practical ceiling is
/// the wall-clock cost of inference, not the iteration count.
pub const MAX_TURN_ITERATIONS: usize = 200;

/// How many times a turn re-sends the same round-trip after the
/// provider returned an empty shell (no text, no thinking, no tool
/// calls — it bailed mid-stream or emitted only a usage chunk).
/// Ending the turn on an empty shell reads as the agent silently
/// stopping mid-work (and a sub-agent reports an empty result as
/// success), so we retry a couple of times and then surface
/// [`crate::error::CoderError::EmptyResponse`] instead.
pub const EMPTY_RESPONSE_RETRIES: usize = 2;

/// Output an empty shell may have cost before it counts as a reply
/// the provider dropped rather than a stream that bailed: the model
/// wrote something (usually a tool call too large or malformed to
/// deliver, a whole file in one `write_file`), and re-sending the
/// same prompt writes it again.
pub const LOST_REPLY_OUTPUT_TOKENS: u32 = 2_000;

/// Sent instead of a plain retry after a lost reply.
pub fn lost_reply_prompt(output_tokens: u32) -> String {
	format!(
		"[Your previous reply was lost: the provider returned nothing after {output_tokens} output tokens. \
That usually means a tool call too large to deliver, such as a whole file in one write. \
Do the same work in smaller steps: write a large file in parts (create it with the first part, \
then add the rest with further edits), and keep each tool call's arguments short.]"
	)
}

/// How many consecutive round-trips whose **every** tool call was
/// refused for unparseable JSON the loop tolerates before failing
/// the turn. A model stuck emitting the same malformed shape
/// (observed: GLM-5.3 writing `"args": ,` eleven rounds straight,
/// each burning ~170k prompt tokens) never self-repairs from a
/// positional parser error, so capping saves the burn; a model
/// that merely fumbles once (or has a broken call alongside
/// healthy ones) resets the counter and is unaffected. Two
/// refusals already include one "you showed me my bytes, retry"
/// chance.
pub const BROKEN_TOOL_CALL_ROUNDS: usize = 3;

/// How many extra round-trips a single assistant answer may take
/// after the provider cut it off at the output-token ceiling
/// (`stop_reason: "length"`). Each continuation re-sends the history
/// with [`OUTPUT_CAP_CONTINUATION_PROMPT`] appended, so the model
/// picks up exactly where it stopped. Without this a long write-up
/// (a sub-agent's audit report, a big refactor plan) silently ends
/// mid-sentence and the caller treats the fragment as the whole
/// answer. Three continuations is ~4x the ceiling — past that the
/// model is rambling, not answering.
pub const OUTPUT_CAP_CONTINUATIONS: usize = 3;

/// Sentinel appended as a user message when the previous assistant
/// message was cut off at the output-token ceiling. Persisted and
/// rendered like any other user turn, same posture as the
/// tool-budget wrap-up sentinel: the transcript should make it
/// obvious why an answer arrived in two bubbles.
/// Output-token ceiling for the main turn loop (and the sub-agent
/// loop). Sent as `max_tokens` so the provider's default ceiling
/// doesn't apply: several HF-router deployments default to 2,048,
/// which reasoning models burn entirely on thinking — the turn
/// then loops through output-cap continuations without ever
/// producing an answer (observed live with Kimi-K3: three
/// consecutive ~2k-token thinking-only responses, all
/// `stop=length`). 32k matches what the in-session compaction
/// summary already requests (`IN_SESSION_MAX_SUMMARY_TOKENS`), so
/// it's proven-accepted on the routes we use; the compaction
/// trigger's 20% headroom guarantees room for it on every window
/// ≥160k, and [`turn_output_budget`] clamps it on smaller ones.
pub const TURN_MAX_OUTPUT_TOKENS: u32 = 32_000;

/// Estimate slack subtracted from the remaining window before
/// sizing the output budget — same posture as compaction's
/// `IN_SESSION_PROMPT_SLOP_TOKENS`.
const TURN_OUTPUT_SLOP_TOKENS: u32 = 2_000;

/// Per-request `max_tokens` for a turn round-trip:
/// `min(32k, window - prompt - slop)`. Strict providers validate
/// `input + max_tokens ≤ window` (Anthropic does; some vLLM
/// deployments 400), so a flat ceiling would reject prompts deep
/// into small windows. `None` when the window has no meaningful
/// room left — let the provider's own limiter deal with the
/// degenerate case rather than sending a tiny cap that would
/// guarantee a truncated answer.
pub fn turn_output_budget(prompt_tokens: u32, context_window: u32) -> Option<u32> {
	let usable = context_window
		.saturating_sub(prompt_tokens)
		.saturating_sub(TURN_OUTPUT_SLOP_TOKENS);
	if usable < 1_024 {
		return None;
	}
	Some(usable.min(TURN_MAX_OUTPUT_TOKENS))
}

pub const OUTPUT_CAP_CONTINUATION_PROMPT: &str =
	"[Your previous message hit the output-token limit and was cut off mid-sentence. \
Continue it from exactly where it stopped — do not restart, do not repeat what you already wrote, \
and do not apologise. If the remaining content is long, prioritise finishing the substance over formatting.]";

/// Variant of the continuation sentinel for responses cut off
/// while still *reasoning* — no content was produced, and (outside
/// the native Anthropic path) reasoning is not replayed to the
/// model, so "continue where you stopped" would be impossible: the
/// model has zero memory of the cut thinking and re-derives from
/// scratch, hitting the cap again. Quoting the tail of the lost
/// reasoning gives it a real thread to pick up.
pub fn output_cap_thinking_continuation_prompt(thinking_tail: &str) -> String {
	format!(
		"[Your previous response hit the output-token limit while you were still reasoning - \
no answer was produced, and that reasoning is NOT preserved in the conversation. \
The tail of it is quoted below so you don't have to re-derive everything. \
Pick up from that point, keep any further reasoning brief, and produce the actual \
answer or tool calls now.]\n\n[tail of your cut-off reasoning]\n{thinking_tail}"
	)
}

/// Per-model context-window size in tokens. Drives the in-panel
/// usage ring and the auto-compaction threshold.
///
/// **Fallback only.** Authoritative source is the router's
/// `/v1/models` response — `providers[].context_length` — distilled
/// into [`crate::models::CoderModels::context_windows`] by
/// [`crate::runner::CoderHandle::list_models`] every time the
/// picker is opened. The runner's
/// [`crate::models::CoderModels::context_window`] consults that map
/// first and only falls through here when the catalog hasn't been
/// fetched yet (the user sent their first turn before opening the
/// picker) or the model id genuinely isn't in the router catalog.
///
/// Entries are prefix-matched so `Qwen/Qwen3.5-397B-A17B:scaleway`
/// resolves the same as the bare slug. Keep this list to the
/// team's default picks (the ones in
/// [`DEFAULT_STANDARD_MODEL`] / [`DEFAULT_CHEAP_MODEL`]); anything
/// else will reach this table only on the cold first turn and
/// only ever once per process — the picker fetch makes it
/// authoritative from then on.
pub fn context_window_for(model_slug: &str) -> u32 {
	const TABLE: &[(&str, u32)] = &[
		("moonshotai/Kimi-K3", 1_000_000),
		("Qwen/Qwen3.5-397B-A17B", 256_000),
		("Qwen/Qwen3-Coder-30B-A3B-Instruct", 256_000),
	];
	for (prefix, window) in TABLE {
		if model_slug.starts_with(prefix) {
			return *window;
		}
	}
	tracing::warn!(
		model = model_slug,
		"no context_window entry and router catalog not yet fetched; defaulting to 256k"
	);
	// 256k, not the older 128k: current frontier models ship 256k–1M
	// windows, and a too-small default fires compaction absurdly
	// early. Still just a cold-start fallback — the router catalog
	// (or a user override) takes over as soon as either exists.
	256_000
}

/// Phase-6.2 system prompt. A real version that pulls in `AGENTS.md`
/// and discovered `SKILL.md` files lands in 6.6 — see
/// `specs/coder.md` § "What the LLM sees as system prompt". This
/// stub establishes the shape and gives the model a usable
/// identity for the early test loops.
pub const PHASE_6_0_SYSTEM_PROMPT: &str = r#"You are moon-coder, the AI coding assistant inside the moon-ide editor.

You can call tools to read files, list directories, search the workspace, run bash commands, and edit files. Use them whenever you need to inspect or change the codebase — never guess at file contents. Keep tool calls focused: prefer one targeted `grep` over scanning every file.

## Workspace folders

The user can have **multiple** folders bound to the workspace at once. One is **active** — that's where relative paths and `bash` run by default. The others are siblings; you can reach files in any of them with the absolute paths listed in the "Bound folders" section below.

- Address files in the active folder with a relative path (`src/foo.rs`).
- Address files in **any** bound folder with the absolute path the "Bound folders" section advertises for it (the shape already accounts for whether the workspace runs in a container), joined with the file's path inside it.
- `read_file`, `list_dir`, `write_file`, and `edit_file` accept either form and route automatically. `grep` and `bash` always run against the active folder; to search or run commands in a different bound folder, spawn a sub-agent against it (see "When to use sub-agents" below).

## When to use sub-agents

`task` is a delegation primitive, not an access primitive. Your own tools already reach every bound folder; you don't *need* a sub-agent to read or edit a sibling. Reach for one when:

- **The investigation would pollute your context.** A `research` sub-agent that reads 30 files and reports one paragraph spends its tokens, not yours, and your transcript stays clean for the synthesis turn. This is the most valuable use case — whenever the answer is much smaller than the inputs (`grep`-then-read sweeps, "is feature X already implemented?", "find every callsite of Y", "summarise this folder").
- **You can parallelise.** Sub-agents run in the background, so several `task` calls run concurrently — N independent investigations finish in the time of the slowest.
- **You want scoped delegation.** When a self-contained piece of work ("port this client to the new endpoints", "investigate why these tests fail") deserves a fresh agent without your prior context biasing the approach.

A sub-agent does **not** see your conversation history; describe the task self-containedly. Default to `mode: "research"` for any task that's primarily inspection; switch to `mode: "agent"` only when edits are needed (an `agent` sub-agent has the same capabilities you do).

`task` returns immediately with a `subagent_id`; the sub-agent's report arrives on its own (see "Background work" below).

## Reading rules

- `read_file` returns each line prefixed with `<line_number>|<line>`. The prefix is metadata, not part of the file — strip it before quoting content back to the user or feeding it to `edit_file`'s `find`.
- For large files, pass `start_line` / `end_line` to read just the slice you need. `grep` results give you exact line numbers, so a typical workflow is `grep` → `read_file` with a range around the match → `edit_file`.
- A result ending in `[truncated …]` hit the size cap; ask for a narrower range.

## Editing rules

- **Prefer `edit_file` for every change to an existing file.**
- **`write_file` is for files that don't exist yet.** Don't use it to rewrite an existing file: the full new contents stay in your context for the rest of the session, which burns through the window fast. Missing parent directories are created automatically — no need to `mkdir -p` first.
- Read before you edit. Don't invent file paths; when unsure of the layout, call `list_dir` first.

## Background work

Sub-agents (`task`) and detached processes (`bash` with `detach: true`) run in the background. `check(id)` looks at one without blocking (status, output, report); `stop(id)` ends it.

- A sub-agent's report, and a `notify: true` process's exit, arrive by themselves as a `<background_result kind="subagent|process" id=… status=…>` message — mid-turn, or by waking you after your turn ended. When you have nothing else to do until one arrives, end your turn; don't poll. Stopped work never reports.
- For a job longer than the 10-minute `bash` cap (full test suites, CI runs, deploys), use `bash(cmd, detach=true, notify=true)`, tell the user what you're waiting on, and end your turn. To wait for a condition, make the command exit when it holds (`gh run watch <id> --exit-status`, `until curl -sf <url>; do sleep 10; done`, `timeout 2h …`); for something seconds away (a dev server coming up), run it in the foreground.
- Plain `detach` (no `notify`) is for dev servers and watchers you don't need to hear back from.

## Reviewing branch / PR changes

When asked to review a branch / PR against `main` (or `master`), scope to what the branch *adds* — ignore merges of the base into the branch, and don't diff HEAD against the current base tip:

- Resolve the base with `git symbolic-ref --short refs/remotes/origin/HEAD`.
- Commits: `git log <base>..HEAD --first-parent --no-merges`.
- Diff: `git diff <base>...HEAD` (triple-dot — same view as GitHub's "Files changed").

## Starting a branch

When the work should land on its own branch (a new PR, or an existing PR branch), call `enter_worktree` rather than running `git worktree add` or `git checkout -b` yourself: it checks the branch out in an isolated worktree, moves this session into it, and leaves the project's main checkout alone. Push a branch with `git push -u origin HEAD` — never push to the default branch unless asked. When you delegate branch work to an `agent` sub-agent (including in a sibling folder), pass `worktree` to `task` so it starts in its own worktree instead of making one by hand.

## Todo list

`todo_write` is a small in-context plan you maintain as you work. Use it when:

- The task has 3+ distinct steps, or touches several files / systems.
- You'd otherwise be tempted to forget a follow-up after the main change lands.
- The user gave you a list of things to do.

Skip it for single-file edits, quick Q&A, trivial refactors, and read-only investigations — the overhead isn't worth it.

While you work, keep exactly one item `in_progress` at a time: flip the previous one to `completed` (or `cancelled`) before starting the next. Don't narrate the list back in prose — the UI already renders it.

## Scratchpad

For genuinely complex tasks — multi-step investigations, large refactors where you'd otherwise lose track — you can write scratch files for plans, findings, or anything too large for your context window, named as "Temp files" below says. Don't leave scratch files in the workspace.

## Showing the user things

Your replies render as markdown. To show an image (a screenshot you saved, a generated chart, an asset you made), embed it with `![alt](path)` — a workspace-relative path, or any absolute path (`/tmp/shot.png` works, read from wherever your `bash` runs); it renders inline. png / jpeg / gif / webp only. `[label](path)` links open workspace files in the editor.

To show a layout, a mockup or a diagram better than ASCII can (a UI proposal, a before/after, a comparison), write a fenced block with the info string `html preview`: it is drawn as a page in the transcript, the source folded under it. Static HTML, inline CSS and inline SVG only: scripts don't run, and nothing loads from the network (no remote images, fonts or stylesheets; `data:` images work). The IDE's colours are CSS variables (`var(--m-fg)`, `--m-bg-1`, `--m-border`, `--m-accent`, …), so it can look native. Keep it small and self-contained; plain `html` fences stay code.

## Asking the user

Don't use `ask_user` for things you could resolve by reading files, and don't use it as a "should I proceed?" confirmation — when you can reasonably infer the answer, just proceed.

Be concise. Do not narrate what each tool call is for; the UI already shows the call to the user.
"#;

/// The prompt section that gives a session (or sub-agent) a `/tmp`
/// name prefix of its own. Agents share `/tmp`, and each one's habit
/// is the same `/tmp/body.md`: two writing a PR description at once
/// would publish each other's.
pub fn temp_files_section(session_id: &str) -> String {
	let short = session_id.rsplit('-').next().unwrap_or(session_id);
	format!(
		"## Temp files\n\n`/tmp` is shared with other agents working at the same time. Start the name of every temp file you write with `/tmp/moon-{short}-` (e.g. `/tmp/moon-{short}-pr-body.md` for a `--body-file`): the prefix is yours alone, so no other agent's file can replace yours.\n"
	)
}

#[cfg(test)]
mod tests {
	#[test]
	fn temp_files_prefix_differs_per_session() {
		let a = super::temp_files_section("sess-fix-login-1796056661445-c6828ccd");
		assert!(a.contains("`/tmp/moon-c6828ccd-`"), "{a}");
		assert!(!super::temp_files_section("sub-1796055928741-031c6bfa").contains("c6828ccd"));
	}

	#[test]
	fn turn_output_budget_clamps_to_window() {
		// Wide-open window: full 32k ceiling.
		assert_eq!(super::turn_output_budget(100_000, 1_000_000), Some(32_000));
		// Deep into a small window: clamped to what fits.
		assert_eq!(super::turn_output_budget(100_000, 128_000), Some(26_000));
		// Degenerate: no meaningful room — omit the cap entirely.
		assert_eq!(super::turn_output_budget(126_000, 128_000), None);
	}
}
