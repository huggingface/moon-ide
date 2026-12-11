//! Inference HTTP client.
//!
//! OpenAI-compatible API surface. Two routing modes:
//!
//! - **Hugging Face** (default): `https://router.huggingface.co/v1`,
//!   OAuth access token from [`crate::auth::Authenticator`] with
//!   refresh-on-401, and `X-HF-Bill-To` on every request.
//! - **Custom OpenAI-compatible** (OpenRouter, local vLLM / Ollama /
//!   llama.cpp, …): user-supplied `base_url`, optional
//!   `Bearer <api_key>` drawn from
//!   [`crate::providers::ProviderKeyring`], no bill-to. No
//!   automatic refresh — a 401 from a user provider means the key
//!   is wrong / revoked and the user has to fix it in the picker.
//!
//! The route is resolved off [`SharedCoderModels::resolve_route`]
//! once per request, so a settings flip mid-turn applies on the
//! very next call.
//!
//! Both the non-streaming `chat_completion` and the streaming
//! `chat_completion_stream` paths exist. The runner uses the
//! streaming variant for live tokens (Phase 6.1); the non-streaming
//! one stays around for places that don't want a callback shape
//! (sub-agents, future test fixtures).

use std::borrow::Cow;
use std::sync::Arc;
use std::time::Duration;

use futures_util::StreamExt as _;
use serde::{Deserialize, Deserializer, Serialize};

use crate::auth::Authenticator;
use crate::defaults::HF_ROUTER_BASE;
use crate::error::{request_id_of, CoderError};
use crate::models::{ResolvedProvider, SharedCoderModels};
use crate::providers::ProviderKeyring;

/// Ceiling on the TCP+TLS connect phase for inference HTTP requests.
/// Protects against black-holed endpoints that accept the connection
/// then never respond — without this a stuck handshake parks the turn
/// in an uncancellable state. See [`InferenceClient::new`].
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

/// Per-request timeout for non-streaming inference calls (the
/// `chat_completion` JSON path and the `/v1/models` catalog fetch).
/// Streaming sends deliberately omit this — a long generation is
/// legitimate and is bounded by the cancel token + SSE liveness
/// instead.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(120);

/// Transient-status backoff (429 rate limits plus the 502/503/504
/// gateway/overload class): retries sleep 2 s doubling per attempt
/// up to a 2 min ceiling (2, 4, 8, 16, 32, 64, 120), then the
/// status surfaces to the caller like any other HTTP error. A
/// numeric `Retry-After` from the provider wins over the schedule
/// when it asks for a longer wait, clamped to the same ceiling.
/// Plain 500s deliberately don't retry — they're as often a
/// deterministic bug (a request the provider can't serve) as a
/// blip, and burning the whole ladder on one wastes minutes.
pub(crate) const RATE_LIMIT_MAX_RETRIES: u32 = 7;

/// Retries each *rotated* sibling flavor gets after the pinned
/// flavor exhausted the full schedule — one quick 2 s backoff, not
/// another multi-minute ladder, so rotating through 3-4 siblings
/// stays snappy.
pub(crate) const ROTATION_MAX_RETRIES: u32 = 1;
const RATE_LIMIT_BACKOFF_CAP: Duration = Duration::from_secs(120);

/// Statuses worth the backoff ladder — and, once it's exhausted,
/// model rotation. See the module doc above `RATE_LIMIT_MAX_RETRIES`.
fn is_transient_status(status: reqwest::StatusCode) -> bool {
	status == reqwest::StatusCode::TOO_MANY_REQUESTS
		|| status == reqwest::StatusCode::BAD_GATEWAY
		|| status == reqwest::StatusCode::SERVICE_UNAVAILABLE
		|| status == reqwest::StatusCode::GATEWAY_TIMEOUT
}

pub(crate) fn rate_limit_delay(attempt: u32, retry_after: Option<Duration>) -> Duration {
	let backoff = Duration::from_secs(2u64 << attempt.min(6));
	retry_after
		.map_or(backoff, |ra| ra.max(backoff))
		.min(RATE_LIMIT_BACKOFF_CAP)
}

/// Numeric-seconds `Retry-After` header, when present. The
/// http-date form is rare on inference providers and not worth a
/// date parser — an unparseable value just falls back to the
/// exponential schedule.
pub(crate) fn retry_after_of(response: &reqwest::Response) -> Option<Duration> {
	let raw = response.headers().get(reqwest::header::RETRY_AFTER)?.to_str().ok()?;
	raw.trim().parse::<u64>().ok().map(Duration::from_secs)
}

/// Send `builder`, retrying on 429 with [`rate_limit_delay`]'s
/// exponential backoff. Cancel-aware in both phases: the in-flight
/// request and the backoff sleep each race the cancel token, so Esc
/// aborts a rate-limited turn immediately instead of after the wait.
///
/// Every chat-completion request body we build is plain JSON, so
/// `try_clone` always succeeds; the `None` arm is a defensive
/// single-shot for a hypothetical streaming body that can't be
/// replayed.
///
/// Large bodies are gzipped where the origin accepts it — see
/// [`crate::request_compression`].
pub(crate) async fn send_with_rate_limit_retry(
	endpoint: &str,
	model: &str,
	builder: reqwest::RequestBuilder,
	max_retries: u32,
	cancel: &tokio_util::sync::CancellationToken,
) -> Result<reqwest::Response, CoderError> {
	let mut attempt: u32 = 0;
	loop {
		let Some(this_try) = builder.try_clone() else {
			let send = builder.send();
			return tokio::select! {
				biased;
				_ = cancel.cancelled() => Err(CoderError::Aborted),
				resp = send => resp.map_err(CoderError::from),
			};
		};
		let (client, request) = this_try.build_split();
		let request = request.map_err(CoderError::from)?;
		let send = crate::request_compression::execute(&client, request);
		let response = tokio::select! {
			biased;
			_ = cancel.cancelled() => return Err(CoderError::Aborted),
			resp = send => resp.map_err(CoderError::from)?,
		};
		if !is_transient_status(response.status()) || attempt >= max_retries {
			return Ok(response);
		}
		let delay = rate_limit_delay(attempt, retry_after_of(&response));
		attempt += 1;
		tracing::warn!(
			endpoint,
			status = %response.status(),
			attempt,
			delay_s = delay.as_secs(),
			"provider returned a transient error; backing off before retrying"
		);
		// Live UI notice ("retrying in Xs") — no-op outside a turn.
		crate::runner::emit_turn_event(crate::CoderEvent::RetryBackoff {
			model: model.to_owned(),
			status: response.status().as_u16(),
			attempt,
			max_attempts: max_retries,
			delay_ms: delay.as_millis() as u64,
			rotated_to: None,
		});
		tokio::select! {
			biased;
			_ = cancel.cancelled() => return Err(CoderError::Aborted),
			_ = tokio::time::sleep(delay) => {}
		}
	}
}

/// OpenRouter's request body limit (its 413 says 8388608 bytes).
const OPENROUTER_BODY_CAP: usize = 8_388_608;

/// The byte limit a 413 body states (`maximum allowed size of N
/// bytes`), when it states one.
fn stated_cap(body: &str) -> Option<usize> {
	let lower = body.to_ascii_lowercase();
	let at = lower.find("size of ")? + "size of ".len();
	let digits: String = lower[at..].chars().take_while(char::is_ascii_digit).collect();
	let cap = digits.parse::<usize>().ok()?;
	lower[at + digits.len()..]
		.trim_start()
		.starts_with("byte")
		.then_some(cap)
}

/// Some providers (DeepInfra at least) serialize "this chunk has no
/// tool calls" as `tool_calls: null` instead of just omitting the
/// field. Serde's `#[serde(default)]` covers *missing*, not
/// *explicit-null*, so we need a custom deserializer that maps both
/// to `T::default()`. Used on every `Vec` field that's part of an
/// inference response — adding it costs nothing and we'd rather
/// not have streams die mid-token because a provider was generous
/// with `null`s.
fn null_or_missing_as_default<'de, T, D>(deserializer: D) -> Result<T, D::Error>
where
	T: Default + Deserialize<'de>,
	D: Deserializer<'de>,
{
	let opt = Option::<T>::deserialize(deserializer)?;
	Ok(opt.unwrap_or_default())
}

/// One image the user attached to a prompt (typically by pasting a
/// screenshot into the composer). `data_url` is the canonical
/// representation — `data:<mime>;base64,<payload>` — and is what
/// gets shipped to the model verbatim inside an `image_url` content
/// block. `mime` is cached separately so we don't have to re-parse
/// the prefix every time we serialise. We never store the raw
/// bytes: the data-URL form is what providers want on the wire and
/// what the JSONL transcript replays back into context, so going
/// through bytes would be an extra encode/decode round-trip with no
/// upside.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ImageAttachment {
	pub data_url: String,
	pub mime: String,
}

/// One reasoning block the model emitted on an assistant turn,
/// preserved verbatim so it can be replayed back to the provider on
/// the next round-trip.
///
/// **Only the native Anthropic path (`kind=anthropic`) populates
/// these.** Anthropic's extended / adaptive thinking models
/// (Fable 5, Mythos 5, Opus 4.7+, …) emit cryptographically signed
/// `thinking` blocks, and the Messages API *requires* the unmodified
/// block to be echoed back in the assistant turn that precedes a
/// `tool_result` — drop it and the next tool round-trip 400s with
/// `thinking blocks in the latest assistant message cannot be
/// modified`. We can't reconstruct the signature, so we carry the
/// whole block opaque from one turn to the next.
///
/// Every other provider (HF router, OpenAI-compat custom, OpenRouter)
/// leaves this empty: their reasoning either isn't signed or isn't
/// required on replay, so it rides in the human-readable `thinking`
/// string instead and never round-trips. Because the field is
/// `skip_serializing_if = "Vec::is_empty"` everywhere it appears,
/// non-Anthropic wire bodies stay byte-for-byte unchanged.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ThinkingBlock {
	/// A regular thinking block. `thinking` is the (possibly empty,
	/// when `display: "omitted"`) summary text; `signature` is the
	/// opaque encrypted full-thinking token the API hands back and
	/// expects verbatim on replay.
	Thinking {
		#[serde(default)]
		thinking: String,
		#[serde(default)]
		signature: String,
	},
	/// A safety-redacted thinking block. `data` is opaque encrypted
	/// content with no readable summary; replay it unchanged.
	RedactedThinking {
		#[serde(default)]
		data: String,
	},
	/// The ChatGPT route's Responses output items for this turn
	/// (ADR 0101): reasoning items verbatim (their
	/// `encrypted_content` is the only copy, since requests go out
	/// with `store: false`), message and function-call items reduced to
	/// their ids, all in output order. Replayed only to the same
	/// `model`; every other route ignores it.
	ResponsesOutput {
		model: String,
		#[serde(default)]
		items: Vec<serde_json::Value>,
	},
	/// OpenRouter's `reasoning_details` for this turn, merged from the
	/// stream. Gemini's thought signatures ride in them (encrypted
	/// entries), and Gemini refuses a replayed tool call without its
	/// signature, so they go back on the assistant message verbatim.
	/// Replayed on the OpenRouter route only.
	ReasoningDetails {
		#[serde(default)]
		items: Vec<serde_json::Value>,
	},
}

/// One message in the conversation, in the OpenAI chat-completions
/// shape. We keep the wire shape verbatim so the router doesn't need
/// adapter code.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "role", rename_all = "lowercase")]
pub enum ChatMessage {
	System {
		content: String,
	},
	User {
		content: String,
		/// Images the user attached to this prompt. Empty for the
		/// vast majority of messages; non-empty only when the user
		/// pasted (or otherwise dropped) an image into the composer.
		/// On the wire we hoist these into the content-as-blocks
		/// shape (`{"type":"image_url", ...}`), so a User with no
		/// images keeps emitting the cheap string-content payload
		/// that every router has prefix-cached.
		#[serde(default, skip_serializing_if = "Vec::is_empty")]
		images: Vec<ImageAttachment>,
	},
	Assistant {
		#[serde(default, skip_serializing_if = "Option::is_none")]
		content: Option<String>,
		/// Signed/redacted reasoning blocks from the native Anthropic
		/// path, replayed verbatim before the `tool_use` blocks on the
		/// next round-trip. Empty for every other provider, so the
		/// OpenAI-compat wire body is unaffected (see [`ThinkingBlock`]).
		#[serde(
			default,
			deserialize_with = "null_or_missing_as_default",
			skip_serializing_if = "Vec::is_empty"
		)]
		thinking_blocks: Vec<ThinkingBlock>,
		#[serde(
			default,
			deserialize_with = "null_or_missing_as_default",
			skip_serializing_if = "Vec::is_empty"
		)]
		tool_calls: Vec<ToolCall>,
	},
	Tool {
		tool_call_id: String,
		/// Tool name, echoed onto the wire as `name` when present.
		/// Strict routers (Kimi K3 via the HF router) accept a tool
		/// message that "carries `tool`/`name`" as an alternative to
		/// order-matching the preceding assistant tool_call — which
		/// is the only resolution we used to rely on, and it breaks
		/// on their strict path. Carrying the name makes every tool
		/// result self-resolving. Unknown for synthesized orphans.
		#[serde(default, skip_serializing_if = "Option::is_none")]
		tool_name: Option<String>,
		content: String,
		/// Images the tool returned (a `read_file` on a PNG, a
		/// playwright screenshot block). On the OpenAI-compat wire
		/// these are hoisted into a synthetic user message after the
		/// tool run — strict providers type `tool` content as
		/// string-only (see [`build_wire_messages`]). Empty for
		/// virtually every call.
		#[serde(default, skip_serializing_if = "Vec::is_empty")]
		images: Vec<ImageAttachment>,
	},
}

impl ChatMessage {
	/// Convenience constructor for a text-only user message — the
	/// shape every caller wants when there's no pasted image.
	/// Lets us keep the struct-with-images variant explicit at the
	/// one site (the composer) that actually attaches images.
	pub fn user(content: impl Into<String>) -> Self {
		Self::User {
			content: content.into(),
			images: Vec::new(),
		}
	}
}

/// One tool call the model emitted. The `function.arguments` field
/// is a JSON-encoded string (this is OpenAI's wire convention; the
/// router preserves it). Callers must `serde_json::from_str` the
/// string before treating it as structured data.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCall {
	pub id: String,
	#[serde(rename = "type", default = "default_tool_type")]
	pub kind: String,
	pub function: FunctionCall,
	/// Provider data a tool call came with that must go back with it
	/// on replay, verbatim: Gemini's thought signature
	/// (`{"google": {"thought_signature": …}}`), without which it
	/// refuses the next request.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub extra_content: Option<serde_json::Value>,
}

impl ToolCall {
	/// Whether `function.arguments` is a JSON object we could hand
	/// to the dispatcher. The wire convention (and every
	/// chat-completions provider) requires this of replayed history
	/// too — the HF router 400s the whole request otherwise.
	pub fn args_parse(&self) -> bool {
		if self.function.arguments.trim().is_empty() {
			return true;
		}
		serde_json::from_str::<serde_json::Value>(&self.function.arguments).is_ok()
	}
}

fn default_tool_type() -> String {
	"function".into()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FunctionCall {
	pub name: String,
	pub arguments: String,
}

/// Wire-format message: the JSON shape we actually serialise and
/// send to the provider. Differs from [`ChatMessage`] only in
/// that `content` can be a blocks array — that's how Anthropic
/// prompt-caching markers ride on an OpenAI-compatible request
/// body (via OpenRouter routing to `anthropic/*`). Non-caching
/// providers see byte-for-byte the same wire shape they did
/// before because [`WireContent::String`] serialises untagged.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "role", rename_all = "lowercase")]
enum WireMessage<'a> {
	System {
		content: WireContent<'a>,
	},
	User {
		content: WireContent<'a>,
	},
	Assistant {
		#[serde(skip_serializing_if = "Option::is_none")]
		content: Option<&'a str>,
		#[serde(skip_serializing_if = "cow_tool_calls_is_empty")]
		tool_calls: Cow<'a, [ToolCall]>,
		#[serde(skip_serializing_if = "Option::is_none")]
		reasoning_details: Option<&'a [serde_json::Value]>,
	},
	Tool {
		tool_call_id: &'a str,
		#[serde(skip_serializing_if = "Option::is_none")]
		name: Option<&'a str>,
		content: WireContent<'a>,
	},
}

/// A message's `content` field on the wire. `String` is the
/// common path (everything we used to send for text-only
/// messages with no caching); `Blocks` kicks in when we want to
/// attach `cache_control` to a text block, when the user pasted
/// images into the prompt, or both. Untagged so Serde picks the
/// variant by JSON shape.
#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
enum WireContent<'a> {
	String(&'a str),
	Blocks(Vec<WireBlock<'a>>),
}

/// One block inside a content-as-array message. `text` blocks
/// carry prose (and optionally an Anthropic `cache_control`
/// marker); `image_url` blocks carry user-attached images as
/// data URLs. Both shapes are OpenAI vision-API compatible —
/// OpenRouter normalises `image_url` into Anthropic's `image`
/// block on the way through.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum WireBlock<'a> {
	Text {
		text: &'a str,
		#[serde(skip_serializing_if = "Option::is_none")]
		cache_control: Option<CacheControl>,
	},
	ImageUrl {
		image_url: WireImageUrl<'a>,
	},
}

#[derive(Debug, Clone, Serialize)]
struct WireImageUrl<'a> {
	url: &'a str,
}

/// Anthropic prompt-caching marker. `ephemeral` is the only
/// `type` OpenRouter/Anthropic accept today; we leave `ttl` off
/// so it defaults to 5 minutes (which is plenty — the next turn
/// in an active conversation always lands well inside that
/// window, and the 1h TTL costs 5x more on the cache-write side
/// without buying us anything for an interactive agent loop).
#[derive(Debug, Clone, Copy, Serialize)]
struct CacheControl {
	#[serde(rename = "type")]
	kind: &'static str,
}

impl CacheControl {
	const EPHEMERAL: Self = Self { kind: "ephemeral" };
}

/// Text block substituted for each image attachment when the
/// active model doesn't accept image input. Emitted in place so
/// the model knows pixels existed at that position (and the user's
/// transcript history keeps the real attachment — switching back
/// to a vision model restores them on the next round-trip).
const IMAGE_OMITTED_NOTE: &str = "[image omitted: the active model does not accept image input]";

/// Text block that opens the synthetic user message carrying
/// tool-result images (see [`build_wire_messages`]).
const TOOL_IMAGES_PREAMBLE: &str = "[image(s) attached from the preceding tool result(s)]";

/// Build the wire message list from a slice of [`ChatMessage`]s,
/// optionally attaching `cache_control: ephemeral` to the
/// indexes listed in `cached_indexes`. Pass an empty slice to
/// keep the original string-content shape — that's what every
/// non-Anthropic round-trip does, so we keep the cheap path
/// cheap.
///
/// Tool messages always keep string content (or a single
/// cache-marked text block) on this wire: OpenAI's schema types
/// `tool` content as string-only and strict providers enforce it
/// (deepinfra behind the HF router 422s a content-parts array
/// there). Images a tool returned are hoisted into one synthetic
/// user message emitted after the contiguous run of tool
/// messages, so parallel tool results stay adjacent to their
/// assistant turn. See ADR 0072.
///
/// `images_ok = false` strips every image attachment down to
/// [`IMAGE_OMITTED_NOTE`] — the guard that keeps a session with
/// screenshots in its history usable after a switch to a
/// text-only model (the HF router 400s the whole request
/// otherwise).
/// `replay_reasoning`: send each assistant turn's OpenRouter
/// `reasoning_details` back with it. Only OpenRouter takes them; a
/// strict endpoint would refuse the unknown field after a switch.
fn build_wire_messages<'a>(
	messages: &'a [ChatMessage],
	cached_indexes: &[usize],
	images_ok: bool,
	replay_reasoning: bool,
) -> Vec<WireMessage<'a>> {
	let mut out = Vec::with_capacity(messages.len());
	let mut pending_tool_images: Vec<&'a ImageAttachment> = Vec::new();
	for (idx, msg) in messages.iter().enumerate() {
		if !matches!(msg, ChatMessage::Tool { .. }) {
			flush_tool_images(&mut out, &mut pending_tool_images, images_ok);
		}
		let cache_here = cached_indexes.contains(&idx);
		let wire = match msg {
			ChatMessage::System { content } => WireMessage::System {
				content: wire_text_content(content, cache_here),
			},
			ChatMessage::User { content, images } => WireMessage::User {
				content: wire_user_content(content, images, cache_here, images_ok),
			},
			ChatMessage::Assistant {
				content,
				tool_calls,
				thinking_blocks,
			} => {
				// A reply that was reasoning and nothing else is kept in
				// the session (its thoughts are shown), but reasoning is
				// not replayed, so here it would be a bare
				// `{"role":"assistant"}`. Strict providers 400 the whole
				// request on that, at every round-trip from then on.
				// Left out, like the Anthropic encoder leaves it out.
				let has_text = content.as_deref().is_some_and(|text| !text.trim().is_empty());
				if tool_calls.is_empty() && !has_text {
					continue;
				}
				// Of `thinking_blocks`, only OpenRouter's reasoning
				// details ride on this wire (below).
				// `cache_breakpoint_indexes` never targets an
				// assistant turn (it skips backwards to the
				// previous tool / user message), so `cache_here`
				// is `false` for every assistant message and we
				// keep the simple string-content shape.
				//
				// Replayed tool calls must carry parseable JSON
				// arguments — strict routers (the HF router, for
				// one) validate the whole request body and 400 it
				// on the first invalid blob, killing the session
				// at every subsequent round-trip. A broken blob is
				// the model's own truncated call, already refused
				// at dispatch time and answered with a tool result
				// naming the cause; here it only needs to be
				// well-formed, so it degrades to `{}` rather than
				// blocking the request.
				WireMessage::Assistant {
					content: content.as_deref(),
					// Replayed tool calls must carry parseable JSON in
					// `function.arguments` — strict routers (the HF
					// router, for one) validate the request body and
					// 400 it on the first invalid blob, killing the
					// session at every subsequent round-trip. A broken
					// blob is the model's own truncated call, already
					// refused at dispatch and answered with a tool
					// result naming the cause; here it only needs to
					// be well-formed, so it degrades to `{}`. The
					// healthy path borrows verbatim — no allocation,
					// byte-identical wire body (routers prefix-cache
					// on the literal request bytes).
					tool_calls: repair_wire_tool_calls(tool_calls),
					reasoning_details: if replay_reasoning {
						thinking_blocks.iter().find_map(|block| match block {
							ThinkingBlock::ReasoningDetails { items } if !items.is_empty() => Some(items.as_slice()),
							_ => None,
						})
					} else {
						None
					},
				}
			}
			ChatMessage::Tool {
				tool_call_id,
				tool_name,
				content,
				images,
			} => {
				pending_tool_images.extend(images.iter());
				WireMessage::Tool {
					tool_call_id,
					name: tool_name.as_deref(),
					content: wire_text_content(content, cache_here),
				}
			}
		};
		out.push(wire);
	}
	flush_tool_images(&mut out, &mut pending_tool_images, images_ok);
	out
}

/// `skip_serializing_if` predicate for the `Cow<[ToolCall]>` wire
/// field — Serde can't see through the `Cow` to use
/// `<[ToolCall]>::is_empty` directly.
fn cow_tool_calls_is_empty(calls: &[ToolCall]) -> bool {
	calls.is_empty()
}

/// Borrow an assistant turn's tool calls verbatim when every
/// `function.arguments` blob parses as JSON (the overwhelmingly
/// common case — no allocation, byte-identical wire body), or
/// produce an owned copy where each broken blob degrades to `{}`.
/// Kept next to [`build_wire_messages`], the only caller.
fn repair_wire_tool_calls<'a>(calls: &'a [ToolCall]) -> Cow<'a, [ToolCall]> {
	if calls.iter().all(ToolCall::args_parse) {
		return Cow::Borrowed(calls);
	}
	let repaired = calls
		.iter()
		.map(|c| {
			if c.args_parse() {
				c.clone()
			} else {
				let mut fixed = c.clone();
				fixed.function.arguments = "{}".to_string();
				fixed
			}
		})
		.collect::<Vec<_>>();
	let repaired_count = repaired.iter().filter(|c| c.function.arguments == "{}").count();
	tracing::warn!(
		count = repaired_count,
		"repaired unparseable tool-call arguments to an empty object for the wire body"
	);
	Cow::Owned(repaired)
}

/// Emit the synthetic user message carrying the images collected
/// from the contiguous tool run that just ended: a preamble text
/// block, then one block per image ([`push_image_blocks`] shape).
/// No-op when the run had no images, which is virtually every
/// call — the wire body is then byte-for-byte what it always was.
fn flush_tool_images<'a>(out: &mut Vec<WireMessage<'a>>, pending: &mut Vec<&'a ImageAttachment>, images_ok: bool) {
	if pending.is_empty() {
		return;
	}
	let mut blocks: Vec<WireBlock<'a>> = Vec::with_capacity(pending.len() + 1);
	blocks.push(WireBlock::Text {
		text: TOOL_IMAGES_PREAMBLE,
		cache_control: None,
	});
	for img in pending.drain(..) {
		if images_ok {
			blocks.push(WireBlock::ImageUrl {
				image_url: WireImageUrl { url: &img.data_url },
			});
		} else {
			blocks.push(WireBlock::Text {
				text: IMAGE_OMITTED_NOTE,
				cache_control: None,
			});
		}
	}
	out.push(WireMessage::User {
		content: WireContent::Blocks(blocks),
	});
}

fn wire_text_content(content: &str, cache_here: bool) -> WireContent<'_> {
	if !cache_here {
		return WireContent::String(content);
	}
	WireContent::Blocks(vec![WireBlock::Text {
		text: content,
		cache_control: Some(CacheControl::EPHEMERAL),
	}])
}

/// Build the wire content for a User message, hoisting into the
/// blocks shape whenever there's an image attached or a cache
/// marker to apply. The text block always lands first; images
/// follow in attachment order. `cache_control` rides on the text
/// block so the cache write captures the prose half of the turn.
fn wire_user_content<'a>(
	content: &'a str,
	images: &'a [ImageAttachment],
	cache_here: bool,
	images_ok: bool,
) -> WireContent<'a> {
	if images.is_empty() {
		return wire_text_content(content, cache_here);
	}
	let mut blocks: Vec<WireBlock<'a>> = Vec::with_capacity(images.len() + 1);
	blocks.push(WireBlock::Text {
		text: content,
		cache_control: cache_here.then_some(CacheControl::EPHEMERAL),
	});
	push_image_blocks(&mut blocks, images, images_ok);
	WireContent::Blocks(blocks)
}

/// One `image_url` block per attachment when the model takes
/// images; one [`IMAGE_OMITTED_NOTE`] text block per attachment
/// when it doesn't (per attachment, not one summary note, so the
/// model can still count what it isn't seeing).
fn push_image_blocks<'a>(blocks: &mut Vec<WireBlock<'a>>, images: &'a [ImageAttachment], images_ok: bool) {
	for img in images {
		if images_ok {
			blocks.push(WireBlock::ImageUrl {
				image_url: WireImageUrl { url: &img.data_url },
			});
		} else {
			blocks.push(WireBlock::Text {
				text: IMAGE_OMITTED_NOTE,
				cache_control: None,
			});
		}
	}
}

/// Build the error for a failed round-trip, and for the two
/// image-related rejections where the bare provider message isn't
/// actionable: 413, whose body is a flat `request entity too
/// large`, and a 400 complaining about image count. Say how big
/// what we sent actually was and how much of it was pixels — without
/// those numbers the only visible cause is "the last thing I did",
/// which in practice is whatever small image tipped a body that had
/// been growing for an hour (ADR 0049).
fn request_error(
	endpoint: &str,
	status: reqwest::StatusCode,
	text: String,
	request_id: Option<String>,
	body: &ChatCompletionRequest<'_>,
	messages: &[ChatMessage],
) -> CoderError {
	let too_many_images = status == reqwest::StatusCode::BAD_REQUEST && text.to_lowercase().contains("too many images");
	if status != reqwest::StatusCode::PAYLOAD_TOO_LARGE && !too_many_images {
		return CoderError::http(endpoint, status.as_u16(), text, request_id);
	}
	let total = serde_json::to_vec(body).map(|json| json.len()).unwrap_or(0);
	let images: Vec<usize> = messages
		.iter()
		.flat_map(|message| match message {
			ChatMessage::User { images, .. } | ChatMessage::Tool { images, .. } => images.as_slice(),
			_ => &[],
		})
		.map(|image| image.data_url.len())
		.collect();
	let mb = |bytes: usize| bytes as f64 / 1_000_000.0;
	let detail = format!(
		"{text} — sent {:.1} MB, of which {} image attachment(s) account for {:.1} MB",
		mb(total),
		images.len(),
		mb(images.iter().sum())
	);
	tracing::warn!(
		body_bytes = total,
		images = images.len(),
		"provider rejected the request as too large"
	);
	CoderError::http(endpoint, status.as_u16(), detail, request_id)
}

/// Tool definition handed to the model in the request. Mirrors
/// OpenAI's `{ "type": "function", "function": { ... } }` shape.
#[derive(Debug, Clone, Serialize)]
pub struct ToolDefinition {
	#[serde(rename = "type")]
	pub kind: &'static str,
	pub function: FunctionDef,
}

#[derive(Debug, Clone, Serialize)]
pub struct FunctionDef {
	pub name: String,
	pub description: String,
	pub parameters: serde_json::Value,
}

impl ToolDefinition {
	pub fn function(name: impl Into<String>, description: impl Into<String>, parameters: serde_json::Value) -> Self {
		Self {
			kind: "function",
			function: FunctionDef {
				name: name.into(),
				description: description.into(),
				parameters,
			},
		}
	}
}

#[derive(Debug, Clone, Serialize)]
struct ChatCompletionRequest<'a> {
	model: &'a str,
	messages: Vec<WireMessage<'a>>,
	#[serde(skip_serializing_if = "<[ToolDefinition]>::is_empty")]
	tools: &'a [ToolDefinition],
	#[serde(skip_serializing_if = "Option::is_none")]
	tool_choice: Option<&'static str>,
	/// Caller-supplied output ceiling. Normally absent — providers
	/// apply their own defaults — and only set by callers that must
	/// prove `input + output ≤ window` up front (the in-session
	/// compaction summary).
	#[serde(skip_serializing_if = "Option::is_none")]
	max_tokens: Option<u32>,
	/// `true` requests SSE deltas. The router enforces "completions
	/// without tool calls return a single delta" so we get the same
	/// shape either way; just buffered when streaming is off.
	stream: bool,
	/// `include_usage: true` makes OpenAI-compatible providers emit
	/// a final SSE chunk with `usage: { prompt_tokens, … }` right
	/// before `[DONE]`. Powers the per-turn token counter and the
	/// auto-compaction trigger. Some providers ignore this flag and
	/// never emit usage; the runner falls back to a bytes/4 estimate
	/// in that case.
	#[serde(skip_serializing_if = "Option::is_none")]
	stream_options: Option<StreamOptions>,
	/// User-selected reasoning depth, passed **verbatim** when set
	/// (`medium`/`high`/`xhigh`/`max` today). `None` omits the
	/// field entirely — providers apply their own default, which
	/// is the explicit "cleared" contract of the picker.
	#[serde(skip_serializing_if = "Option::is_none")]
	reasoning_effort: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
struct StreamOptions {
	include_usage: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ChatCompletionResponse {
	pub choices: Vec<Choice>,
	#[serde(default)]
	pub usage: Option<TokenUsage>,
}

tokio::task_local! {
	/// Session id of the turn driving the current inference call.
	/// Scoped by `spawn_turn_loop` (and the sub-agent runner) around
	/// the whole turn future, so every request it makes — main
	/// round-trips, compaction summaries, retries — carries the same
	/// identity. Hashed into an `X-HF-Session-Id` UUID on HF-route
	/// requests: the router turns it into fireworks-ai's
	/// `x-session-affinity` so a session's prompt cache pins to one
	/// replica (concurrent sessions each pin their own instead of
	/// all riding the requester-id fallback).
	pub static SESSION_HINT: String;
}

tokio::task_local! {
	/// The session header's `reasoning_effort` for the turn running
	/// in this task, scoped around each `run_turn` like
	/// [`SESSION_HINT`]. Detached sub-agents get their parent's value
	/// re-scoped onto their own task.
	pub static SESSION_REASONING_EFFORT: Option<String>;
}

tokio::task_local! {
	/// Turn-scoped sticky fallback, set when rotation lands on a
	/// working model: `(original, fallback)`. Later dispatches in
	/// the same turn whose wire model equals `original` go straight
	/// to `fallback` instead of re-eating the primary's whole
	/// backoff ladder every round-trip — and staying put keeps the
	/// fallback provider's prompt cache warm across the turn's
	/// iterations. Scoped (with a fresh `None`) around each turn /
	/// sub-agent loop, so it evaporates at turn end and the next
	/// turn starts from the user's pick again. The `original` guard
	/// keeps a standard-model stickiness from hijacking cheap-model
	/// calls made mid-turn.
	pub static TURN_STICKY_MODEL: std::sync::Mutex<Option<(String, String)>>;
}

/// The model dispatch should *start* with for a request pinned to
/// `original` — the turn's sticky fallback when one is set, else
/// `original` itself. `None`-scope (calls outside a turn) means no
/// stickiness.
fn sticky_start_model(original: &str) -> Option<String> {
	TURN_STICKY_MODEL
		.try_with(|slot| {
			let guard = slot.lock().expect("sticky model lock poisoned");
			match guard.as_ref() {
				Some((orig, fallback)) if orig == original => Some(fallback.clone()),
				_ => None,
			}
		})
		.ok()
		.flatten()
}

/// The model that requests pinned to `original` are actually going
/// to right now — the turn's sticky fallback when rotation rescued
/// this turn, else `original`. Drives the UI's "which model is
/// serving me" indicator.
pub fn effective_model(original: &str) -> String {
	sticky_start_model(original).unwrap_or_else(|| original.to_owned())
}

/// Record (or clear, with `fallback == original`) the turn's sticky
/// fallback. No-op outside a turn scope.
fn set_sticky_model(original: &str, fallback: &str) {
	let _ = TURN_STICKY_MODEL.try_with(|slot| {
		let mut guard = slot.lock().expect("sticky model lock poisoned");
		*guard = if fallback == original {
			None
		} else {
			Some((original.to_owned(), fallback.to_owned()))
		};
	});
}

/// Deterministic RFC-shaped UUID from the scoped session hint.
/// The router validates with `z.uuid()`, so the version/variant
/// nibbles are forced to `4`/`8`. `None` outside a turn scope
/// (title passes, probes) — the router then falls back to the
/// requester id, which is fine for one-off calls.
pub(crate) fn session_affinity_uuid() -> Option<String> {
	let hint = SESSION_HINT.try_with(|s| s.clone()).ok()?;
	use std::hash::{Hash, Hasher};
	let mut h1 = std::collections::hash_map::DefaultHasher::new();
	hint.hash(&mut h1);
	let mut h2 = std::collections::hash_map::DefaultHasher::new();
	(0xa5a5_5a5au32, &hint).hash(&mut h2);
	let mut hex = format!("{:016x}{:016x}", h1.finish(), h2.finish());
	hex.replace_range(12..13, "4");
	hex.replace_range(16..17, "8");
	Some(format!(
		"{}-{}-{}-{}-{}",
		&hex[0..8],
		&hex[8..12],
		&hex[12..16],
		&hex[16..20],
		&hex[20..32]
	))
}

/// OpenAI-compatible usage report. `prompt_tokens` is the
/// load-bearing field for the project: it tells us *exactly* how
/// much of the model's context window the next round-trip will
/// have to fit the system prompt + history into. `completion_tokens`
/// is just the model's output for this single response.
///
/// `cache_read_input_tokens` / `cache_creation_input_tokens` are
/// Anthropic's prompt-caching split, exposed verbatim by
/// OpenRouter when the request used `cache_control: ephemeral`
/// markers. They're a *breakdown* of `prompt_tokens`, not in
/// addition to it — i.e. `prompt_tokens` is the full input,
/// `cache_read_input_tokens` says "X of those were served from
/// cache at the 90 % discount" and `cache_creation_input_tokens`
/// says "Y of those were written to cache at a 25 % surcharge".
/// Default `0` for providers that don't emit the fields and for
/// requests that didn't hit any cache yet.
///
/// OpenAI-compatible routers (the HF router included) report the
/// cached share as `prompt_tokens_details.cached_tokens` instead;
/// the deserializer folds that into `cache_read_input_tokens` when
/// the Anthropic-style field is absent, so "is my prompt cached?"
/// reads the same everywhere downstream (usage ring, companion).
#[derive(Debug, Clone, Copy, Default, Serialize)]
pub struct TokenUsage {
	pub prompt_tokens: u32,
	pub completion_tokens: u32,
	pub total_tokens: u32,
	pub cache_read_input_tokens: u32,
	pub cache_creation_input_tokens: u32,
}

impl<'de> Deserialize<'de> for TokenUsage {
	fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
	where
		D: serde::Deserializer<'de>,
	{
		#[derive(Default, Deserialize)]
		struct Details {
			#[serde(default)]
			cached_tokens: u32,
		}
		#[derive(Deserialize)]
		struct Raw {
			#[serde(default)]
			prompt_tokens: u32,
			#[serde(default)]
			completion_tokens: u32,
			#[serde(default)]
			total_tokens: u32,
			#[serde(default)]
			cache_read_input_tokens: u32,
			#[serde(default)]
			cache_creation_input_tokens: u32,
			#[serde(default)]
			prompt_tokens_details: Option<Details>,
		}
		let raw = Raw::deserialize(deserializer)?;
		let openai_cached = raw.prompt_tokens_details.unwrap_or_default().cached_tokens;
		Ok(TokenUsage {
			prompt_tokens: raw.prompt_tokens,
			completion_tokens: raw.completion_tokens,
			total_tokens: raw.total_tokens,
			cache_read_input_tokens: if raw.cache_read_input_tokens > 0 {
				raw.cache_read_input_tokens
			} else {
				openai_cached
			},
			cache_creation_input_tokens: raw.cache_creation_input_tokens,
		})
	}
}

#[derive(Debug, Clone, Deserialize)]
pub struct Choice {
	pub message: AssistantResponse,
	#[serde(default)]
	pub finish_reason: Option<String>,
}

/// Slimmed view of `choices[].message`. Different from
/// [`ChatMessage::Assistant`] because the wire shape uses a flat
/// `role` field that we don't echo back; this keeps deserialisation
/// simple without coupling to the input enum's tagging.
///
/// `thinking` carries the model's reasoning trace when the
/// underlying provider exposes one. Different providers use
/// different field names — DeepSeek and Qwen send
/// `reasoning_content`, others send `reasoning` — so the
/// deserializer accepts both as aliases. We don't echo this string
/// back to the model: most providers don't expect their own
/// reasoning in the history. The native Anthropic path is the
/// exception — its signed reasoning rides in `thinking_blocks`
/// (not this string) and *is* replayed verbatim, because the
/// Messages API requires it on tool round-trips.
#[derive(Debug, Clone, Deserialize)]
pub struct AssistantResponse {
	#[serde(default)]
	pub content: Option<String>,
	#[serde(default, alias = "reasoning_content", alias = "reasoning")]
	pub thinking: Option<String>,
	/// Signed/redacted reasoning blocks, populated only by the native
	/// Anthropic path. Carried alongside the human-readable `thinking`
	/// string because Anthropic requires them echoed back verbatim on
	/// the next tool round-trip (see [`ThinkingBlock`]).
	#[serde(default, deserialize_with = "null_or_missing_as_default", skip_serializing)]
	pub thinking_blocks: Vec<ThinkingBlock>,
	#[serde(default, deserialize_with = "null_or_missing_as_default")]
	pub tool_calls: Vec<ToolCall>,
	/// Provider-reported usage for the round-trip that produced
	/// this response. `None` when the provider didn't emit a
	/// usage chunk; the runner falls back to a bytes/4 estimate
	/// in that case. Skipped on serialization (we don't echo this
	/// back to the model) and not part of the wire `Assistant`
	/// message — see `response_to_message` in `runner.rs`.
	#[serde(default, skip_serializing)]
	pub usage: Option<TokenUsage>,
	/// Provider-reported stop reason, normalised to pi's
	/// `stopReason` vocabulary via [`normalize_stop_reason`]
	/// (`stop` | `length` | `toolUse` | `error` | `aborted`).
	/// Populated by each provider's finalize path; `None` only on
	/// the test fixtures that build a response by hand. Persisted
	/// onto the session JSONL's assistant row (not echoed back to
	/// the model — skipped on serialization like `usage`).
	#[serde(default, skip_serializing)]
	pub stop_reason: Option<String>,
}

impl AssistantResponse {
	/// True when the provider stopped generating because it ran
	/// into the output-token ceiling rather than because the model
	/// was done. The text we hold is a fragment — usually cut
	/// mid-sentence — so callers must either continue the message
	/// or tell the user it's incomplete, never treat it as a final
	/// answer.
	pub fn hit_output_cap(&self) -> bool {
		self.stop_reason.as_deref() == Some("length")
	}
}

/// Normalise a provider-reported finish/stop reason into pi's
/// `stopReason` vocabulary: `stop` | `length` | `toolUse` |
/// `error` | `aborted`. Covers the OpenAI chat-completions values
/// (`stop` / `length` / `tool_calls` / `content_filter`) and the
/// Anthropic Messages values (`end_turn` / `max_tokens` /
/// `stop_sequence` / `tool_use` / `pause_turn` / `refusal`). When
/// the provider omitted the field or sent something we don't
/// recognise, fall back to the structural signal: a turn that
/// emitted tool calls is `toolUse`, otherwise `stop`.
pub(crate) fn normalize_stop_reason(raw: Option<&str>, has_tool_calls: bool) -> String {
	let mapped = match raw.map(str::trim) {
		Some("tool_calls") | Some("tool_use") => Some("toolUse"),
		Some("length") | Some("max_tokens") | Some("model_length") => Some("length"),
		Some("content_filter") | Some("refusal") => Some("error"),
		Some("stop") | Some("end_turn") | Some("stop_sequence") | Some("pause_turn") => Some("stop"),
		_ => None,
	};
	mapped
		.unwrap_or(if has_tool_calls { "toolUse" } else { "stop" })
		.to_string()
}

/// One SSE chunk in the OpenAI streaming shape. Fields use the same
/// `delta` indirection: each chunk's `choices[0].delta` carries
/// either a content fragment or a tool-call fragment, never both at
/// once in practice (some providers do mix; the accumulator below
/// handles both).
#[derive(Debug, Clone, Deserialize)]
struct StreamChunk {
	#[serde(default, deserialize_with = "null_or_missing_as_default")]
	choices: Vec<StreamChoice>,
	/// Final-chunk usage report. Only present on the very last
	/// chunk of a stream when `stream_options.include_usage` was
	/// set in the request. Most chunks have `choices` and no
	/// `usage`; the final usage chunk has empty `choices` and a
	/// populated `usage`.
	#[serde(default)]
	usage: Option<TokenUsage>,
}

#[derive(Debug, Clone, Deserialize)]
struct StreamChoice {
	#[serde(default)]
	delta: StreamDelta,
	/// Provider-reported reason for the stream end (`stop`,
	/// `tool_calls`, `length`, …). The runner doesn't branch on
	/// this to decide recursion — `tool_calls.is_empty()` already
	/// tells us that — but the streaming accumulator captures the
	/// last non-null value to stamp `stopReason` on the persisted
	/// assistant record.
	#[serde(default)]
	finish_reason: Option<String>,
}

/// Per-chunk delta. Every field is optional — a chunk may carry
/// just `role`, just `content`, just `reasoning_content`, just
/// `tool_calls`, or some mix.
///
/// `role` itself is not consumed by the runner (we always know we
/// asked for an assistant turn) but we accept the field so its
/// presence in a chunk doesn't trip `deny_unknown_fields` if a
/// future Serde knob turns that on.
///
/// Reasoning streams under one of two field names depending on the
/// provider — DeepSeek / Qwen use `reasoning_content`, others use
/// `reasoning`. We accept both. A single chunk carrying both is
/// theoretical; if it ever lands we concatenate both into the
/// thinking buffer in `accumulate_chunk`.
#[derive(Debug, Clone, Default, Deserialize)]
struct StreamDelta {
	#[serde(default, rename = "role")]
	#[allow(dead_code)]
	_role: Option<String>,
	#[serde(default)]
	content: Option<String>,
	#[serde(default)]
	reasoning_content: Option<String>,
	#[serde(default)]
	reasoning: Option<String>,
	#[serde(default, deserialize_with = "null_or_missing_as_default")]
	tool_calls: Vec<ToolCallDelta>,
	#[serde(default, deserialize_with = "null_or_missing_as_default")]
	reasoning_details: Vec<serde_json::Value>,
}

/// A streaming tool call shows up across multiple chunks. `index`
/// identifies *which* call this fragment belongs to (the model can
/// emit multiple parallel tool calls); `id` and `function.name`
/// arrive on the first fragment, then `function.arguments` arrives
/// piecewise as a partial JSON string we concatenate.
#[derive(Debug, Clone, Deserialize)]
struct ToolCallDelta {
	#[serde(default)]
	index: usize,
	#[serde(default)]
	id: Option<String>,
	#[serde(default, rename = "type")]
	kind: Option<String>,
	#[serde(default)]
	function: Option<FunctionCallDelta>,
	#[serde(default)]
	extra_content: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct FunctionCallDelta {
	#[serde(default)]
	name: Option<String>,
	#[serde(default)]
	arguments: Option<String>,
}

/// Inference HTTP client. Cheap to clone; the underlying
/// `reqwest::Client` does its own connection pooling. Holds
/// references to:
///
/// - [`Authenticator`] for HF OAuth tokens (refresh-on-401),
/// - [`SharedCoderModels`] for the active route + `bill_to`,
/// - [`ProviderKeyring`] for per-provider API keys.
///
/// Every request reads the active route fresh off [`SharedCoderModels`]
/// so a settings flip mid-turn applies to the very next round-trip.
#[derive(Clone)]
pub struct InferenceClient {
	http: reqwest::Client,
	auth: Authenticator,
	/// HF default override, only consulted when the resolved route
	/// is [`ResolvedProvider::HuggingFace`]. Tests inject a mock
	/// router here via [`Self::with_hf_base_url`]; the production
	/// code leaves it at [`HF_ROUTER_BASE`].
	hf_base_url: String,
	models: SharedCoderModels,
	provider_keys: ProviderKeyring,
	chatgpt: crate::chatgpt_auth::ChatGptAuth,
	/// Body caps providers stated in a 413 (`… maximum allowed size of
	/// N bytes`), by provider id, for the providers with no cap set.
	learned_caps: Arc<std::sync::Mutex<std::collections::HashMap<String, usize>>>,
}

/// Resolved request routing for one round-trip.
///
/// Built by [`InferenceClient::resolve_route_for_request`] off
/// [`SharedCoderModels::resolve_route`] + a keyring lookup. The
/// `kind` discriminator drives both the wire shape (OpenAI-compat
/// vs Anthropic native) and the auth-failure recovery story (HF
/// gets one transparent token refresh; everything else surfaces
/// 401 verbatim so the user fixes the key in the picker).
#[derive(Debug, Clone)]
pub(crate) struct ResolvedRoute {
	pub(crate) base_url: String,
	pub(crate) auth_token: Option<String>,
	pub(crate) bill_to: Option<String>,
	pub(crate) kind: RouteKind,
	/// Keyring id of the user provider; `None` on the HF route.
	pub(crate) provider_id: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RouteKind {
	HuggingFace,
	Custom,
	OpenRouter,
	Anthropic,
	ChatGpt,
}

impl ResolvedRoute {
	pub(crate) fn is_huggingface(&self) -> bool {
		matches!(self.kind, RouteKind::HuggingFace)
	}
}

/// Decide which message indexes should carry an Anthropic
/// `cache_control: ephemeral` marker for this request. Returns
/// an empty list when the route/model don't support prompt
/// caching (every non-OpenRouter route, plus OpenRouter routes
/// to non-Anthropic models) — that's the path that preserves
/// the original string-content wire shape.
///
/// ## Strategy
///
/// Two breakpoints, well under Anthropic's 4-per-request cap:
///
/// 1. **System prompt** (index 0). The biggest static piece in
///    every request — about 6–8 K tokens of base prompt + folder
///    summary + bound-folders block. Marking it once means every
///    subsequent call within the 5-min TTL reads the entire
///    system prompt off cache at a 90 % discount instead of
///    paying full input price.
///
/// 2. **Last non-assistant message in the list** (the most
///    recent user prompt or tool result). The cache is written
///    for the entire prefix up to and including this marker;
///    the *next* round-trip's prefix is exactly "this prefix
///    plus the new assistant turn plus any new tool results",
///    so the longest-matching-prefix lookup at the start of
///    that next call comes back as a hit. Assistant turns get
///    skipped because our [`WireMessage::Assistant`] keeps
///    string-content (assistant content is often empty when the
///    model emitted tool calls only — there's no text block to
///    attach `cache_control` to), and walking back to the
///    previous tool / user message lands on something that
///    always has non-empty string content we *can* mark.
///
/// Anthropic silently ignores cache breakpoints on spans below
/// the 1024-token minimum, so a very short conversation pays no
/// cache-write surcharge and gets no hits — no special-case
/// needed here.
fn cache_breakpoint_indexes(messages: &[ChatMessage], route: &ResolvedRoute, model: &str) -> Vec<usize> {
	if !supports_anthropic_caching(route, model) {
		return Vec::new();
	}
	if messages.is_empty() {
		return Vec::new();
	}
	let mut indexes = vec![0_usize];
	let last = messages.len() - 1;
	if last == 0 {
		return indexes;
	}
	let mut anchor = last;
	while anchor > 0 && matches!(messages[anchor], ChatMessage::Assistant { .. }) {
		anchor -= 1;
	}
	if anchor > 0 {
		indexes.push(anchor);
	}
	indexes
}

/// True when the resolved route is OpenRouter (`openrouter.ai`
/// in the base URL) and the model id looks like an Anthropic
/// model (`anthropic/...` — the slug OpenRouter exposes for
/// every Claude variant). OpenRouter is currently the only
/// path through which we hit Anthropic models: the HF router
/// doesn't proxy them, and a "custom" provider pointing
/// directly at `api.anthropic.com` would need a heavier
/// translation layer (the native `/v1/messages` shape diverges
/// from `/v1/chat/completions` in too many places to fake).
fn supports_anthropic_caching(route: &ResolvedRoute, model: &str) -> bool {
	if !matches!(route.kind, RouteKind::OpenRouter) {
		return false;
	}
	is_anthropic_model(model)
}

fn is_anthropic_model(model: &str) -> bool {
	model.starts_with("anthropic/")
}

impl InferenceClient {
	pub fn new(
		auth: Authenticator,
		models: SharedCoderModels,
		provider_keys: ProviderKeyring,
	) -> Result<Self, CoderError> {
		// `connect_timeout` caps the TCP+TLS handshake so a black-holed
		// endpoint (proxy that accepts the connection then stalls, DNS
		// hang, …) can't park a turn forever. We deliberately do NOT set a
		// client-wide `.timeout()` here: a streaming generation can run
		// for minutes and a blanket timeout would kill legitimate long
		// turns. Non-streaming sends opt into a per-request timeout
		// instead (see `send_once`). Streaming sends rely on the
		// cancel-token `select!` plus the SSE read loop's own liveness.
		let http = reqwest::Client::builder()
			.user_agent(concat!("moon-ide/", env!("CARGO_PKG_VERSION")))
			.connect_timeout(CONNECT_TIMEOUT)
			.build()
			.map_err(CoderError::from)?;
		Ok(Self {
			http,
			auth,
			hf_base_url: HF_ROUTER_BASE.to_string(),
			models,
			chatgpt: crate::chatgpt_auth::ChatGptAuth::new(provider_keys.clone()),
			learned_caps: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
			provider_keys,
		})
	}

	/// Override the HF router base URL. Test-only — production
	/// uses [`HF_ROUTER_BASE`]. Has no effect on user providers
	/// (they bring their own `base_url`).
	pub fn with_hf_base_url(mut self, base_url: impl Into<String>) -> Self {
		self.hf_base_url = base_url.into();
		self
	}

	/// Resolve the request route fresh off the shared models +
	/// keyring. Called at the top of every request so a settings
	/// flip mid-turn applies to the next call without rewiring.
	///
	/// HF path: fetch (or refresh) the OAuth access token; HF
	/// returns `NotSignedIn` cleanly when the user hasn't done
	/// the device flow.
	///
	/// Custom path: snapshot the keyring entry (None = no auth
	/// header, the local-llama.cpp case). Returns an error only
	/// when the resolved entry is missing a `base_url` — a
	/// defensive check; the picker rejects empty URLs at save
	/// time, this guards against a hand-edited `state.json`.
	async fn resolve_route_for_request(&self) -> Result<ResolvedRoute, CoderError> {
		let snapshot = self.models.read().await.clone();
		let resolved = snapshot.resolve_route();
		if matches!(resolved, ResolvedProvider::HuggingFace) {
			let access = self.auth.current_access_token().await?;
			return Ok(ResolvedRoute {
				base_url: self.hf_base_url.clone(),
				auth_token: Some(access),
				bill_to: snapshot.bill_to().map(str::to_owned),
				kind: RouteKind::HuggingFace,
				provider_id: None,
			});
		}
		let (kind, id, base_url) = match resolved {
			ResolvedProvider::HuggingFace => unreachable!(),
			// Gemini's OpenAI-compatible endpoint takes the custom wire.
			ResolvedProvider::Custom { id, base_url } | ResolvedProvider::Gemini { id, base_url } => {
				(RouteKind::Custom, id, base_url)
			}
			ResolvedProvider::OpenRouter { id, base_url } => (RouteKind::OpenRouter, id, base_url),
			ResolvedProvider::Anthropic { id, base_url } => (RouteKind::Anthropic, id, base_url),
			ResolvedProvider::ChatGpt { id, base_url } => (RouteKind::ChatGpt, id, base_url),
		};
		if base_url.trim().is_empty() {
			return Err(CoderError::Internal(format!(
				"active provider {id} has empty base_url; fix it in the model-settings popover"
			)));
		}
		let trimmed = base_url.trim_end_matches('/').to_owned();
		// The ChatGPT slot holds an OAuth bundle, not a bearer key;
		// `crate::chatgpt` resolves (and refreshes) it per request.
		let auth_token = if kind == RouteKind::ChatGpt {
			None
		} else {
			self.provider_keys.get(&id)
		};
		Ok(ResolvedRoute {
			base_url: trimmed,
			auth_token,
			bill_to: None,
			kind,
			provider_id: Some(id),
		})
	}

	/// How much image payload the next request may carry, or `None`
	/// when the route imposes no interesting limit.
	///
	/// Only the HF router gets a budget: moon-landing caps
	/// `/v1/chat/completions` bodies at 5 MiB, while Anthropic
	/// accepts 32 MB and a user's own `base_url` is their business.
	/// Deliberately does not go through
	/// [`Self::resolve_route_for_request`] — that can hit the
	/// network for an OAuth refresh, and this runs once per
	/// round-trip just to read a number.
	pub(crate) async fn image_wire_budget(&self, messages: &[ChatMessage]) -> Option<crate::images::ImageWireBudget> {
		let snapshot = self.models.read().await.clone();
		let provider_id = match snapshot.resolve_route() {
			ResolvedProvider::HuggingFace => return Some(crate::images::HF_IMAGE_WIRE_BUDGET),
			ResolvedProvider::Custom { id, .. }
			| ResolvedProvider::OpenRouter { id, .. }
			| ResolvedProvider::Anthropic { id, .. }
			| ResolvedProvider::ChatGpt { id, .. }
			| ResolvedProvider::Gemini { id, .. } => id,
		};
		// User providers: the configured payload cap, else one the
		// provider stated in a 413, else the documented cap of a
		// built-in (local endpoints have none). Ceiling at 85 % of
		// the cap leaves headroom for the text part of the request;
		// floor at half the ceiling gives the same hysteresis shape
		// as the HF budget.
		let entry = snapshot.providers.iter().find(|p| p.id == provider_id)?;
		let learned = self
			.learned_caps
			.lock()
			.ok()
			.and_then(|caps| caps.get(&provider_id).copied());
		let cap = match (entry.payload_cap_mb, learned) {
			(Some(mb), _) => (mb as usize).saturating_mul(1_000_000),
			(None, Some(bytes)) => bytes,
			(None, None) if entry.kind == moon_protocol::coder_models::ProviderKind::OpenRouter => OPENROUTER_BODY_CAP,
			(None, None) => return None,
		};
		// The cap is on the whole body: the text takes its share first.
		let ceiling = (cap * 85 / 100).saturating_sub(crate::images::text_bytes(messages));
		Some(crate::images::ImageWireBudget {
			ceiling,
			floor: ceiling / 2,
			max_count: 50,
		})
	}

	/// Remembers the body cap a 413 names, for the provider the turn
	/// routes through. True when it is new or lower than the one in
	/// use, i.e. when re-sending with more images elided can help.
	pub(crate) async fn learn_cap_from_413(&self, err: &CoderError) -> bool {
		let CoderError::Http { status: 413, body, .. } = err else {
			return false;
		};
		let Some(cap) = stated_cap(body) else {
			return false;
		};
		let Some(id) = self
			.models
			.read()
			.await
			.resolve_route()
			.provider_id()
			.map(str::to_owned)
		else {
			return false;
		};
		let Ok(mut caps) = self.learned_caps.lock() else {
			return false;
		};
		if caps.get(&id).is_some_and(|known| *known <= cap) {
			return false;
		}
		caps.insert(id, cap);
		true
	}

	/// Cancel-aware wrapper around [`resolve_route_for_request`].
	///
	/// The inner method can hit the network (HF OAuth token refresh)
	/// and historically ran *before* any cancel-aware `select!`,
	/// which meant a stalled OAuth endpoint parked the turn in an
	/// uncancellable `.await`: the cancel token tripped but nothing
	/// polled it, so Esc did nothing and `busy` never cleared. Racing
	/// it against `cancel` here ensures an abort lands as soon as the
	/// token fires, regardless of which phase the turn is in.
	async fn resolve_route_or_abort(
		&self,
		cancel: &tokio_util::sync::CancellationToken,
	) -> Result<ResolvedRoute, CoderError> {
		tokio::select! {
			biased;
			_ = cancel.cancelled() => Err(CoderError::Aborted),
			route = self.resolve_route_for_request() => route,
		}
	}

	/// Whether `model` accepts image input, per the catalog-derived
	/// vision map ([`CoderModels::supports_images`]). Unknown →
	/// `true`: wrongly stripping pixels from a capable model is
	/// worse than an explainable provider error. Consulted once per
	/// round-trip on the OpenAI-compat path only — the Anthropic
	/// branch never strips (every current Claude is vision-capable).
	///
	/// [`CoderModels::supports_images`]: crate::models::CoderModels::supports_images
	async fn images_supported(&self, model: &str) -> bool {
		self.models.read().await.supports_images(model).unwrap_or(true)
	}

	/// Cancel-aware wrapper around [`Authenticator::refresh_now`],
	/// used on the 401-retry path. Same rationale as
	/// [`resolve_route_or_abort`]: the refresh round trip is a bare
	/// `.await` that Esc must be able to interrupt.
	async fn refresh_or_abort(&self, cancel: &tokio_util::sync::CancellationToken) -> Result<String, CoderError> {
		tokio::select! {
			biased;
			_ = cancel.cancelled() => Err(CoderError::Aborted),
			token = self.auth.refresh_now() => token,
		}
	}

	/// GET `/v1/models` against the HF router → rich
	/// [`RouterModel`] catalog with per-route pricing / throughput.
	/// Only valid when the active provider is HF; the runner gates
	/// the call before forwarding from the Tauri command.
	///
	/// Auth uses the user's OAuth token; the router gates model
	/// visibility on the token's scopes + the user's plan, so the
	/// list a free user sees is a subset of what a Pro user sees.
	/// We don't try to second-guess that — we just forward.
	///
	/// Bill-to header is **not** sent for the catalog call. The
	/// router returns the same catalog regardless and we want a
	/// failed `coder_set_models { bill_to = "org" }` to still let
	/// the picker reload after the user fixes the org name.
	pub async fn list_hf_models(&self) -> Result<Vec<moon_protocol::coder_models::RouterModel>, CoderError> {
		use moon_protocol::coder_models::{RouterModel, RouterPricing, RouterProvider};
		let token = self.auth.current_access_token().await?;
		let endpoint = format!("{}/models", self.hf_base_url);
		let response = self
			.http
			.get(&endpoint)
			.timeout(REQUEST_TIMEOUT)
			.bearer_auth(&token)
			.send()
			.await
			.map_err(CoderError::from)?;
		let status = response.status();
		let request_id = request_id_of(&response);
		let body = response.text().await.map_err(CoderError::from)?;
		if !status.is_success() {
			return Err(CoderError::http(endpoint, status.as_u16(), body, request_id));
		}

		// Mirror the wire shape just for the decode step — we
		// translate to the trimmed protocol shape immediately so
		// the rest of the codebase doesn't see the verbose
		// `architecture`/`is_model_author` cruft.
		#[derive(Deserialize)]
		struct ListBody {
			data: Vec<RawModel>,
		}
		#[derive(Deserialize)]
		struct RawModel {
			id: String,
			#[serde(default)]
			owned_by: String,
			#[serde(default)]
			architecture: Option<RawArchitecture>,
			#[serde(default)]
			providers: Vec<RawProvider>,
		}
		#[derive(Deserialize)]
		struct RawArchitecture {
			#[serde(default)]
			input_modalities: Vec<String>,
		}
		#[derive(Deserialize)]
		struct RawProvider {
			provider: String,
			#[serde(default)]
			context_length: Option<u32>,
			#[serde(default)]
			supports_tools: bool,
			#[serde(default)]
			pricing: Option<RawPricing>,
			#[serde(default)]
			first_token_latency_ms: Option<f64>,
			#[serde(default)]
			throughput: Option<f64>,
		}
		#[derive(Deserialize)]
		struct RawPricing {
			input: f64,
			output: f64,
		}

		let raw: ListBody = crate::auth::decode_body(&endpoint, &body)?;
		let mut out = Vec::with_capacity(raw.data.len());
		for m in raw.data {
			let providers: Vec<RouterProvider> = m
				.providers
				.into_iter()
				.map(|p| RouterProvider {
					provider: p.provider,
					context_length: p.context_length,
					supports_tools: p.supports_tools,
					pricing: p.pricing.map(|p| RouterPricing {
						input: p.input,
						output: p.output,
					}),
					first_token_latency_ms: p.first_token_latency_ms,
					throughput: p.throughput,
				})
				.collect();
			let supports_tools_anywhere = providers.iter().any(|p| p.supports_tools);
			// Vision is model-level on the router: `architecture`
			// carries `input_modalities`, the per-provider entries
			// don't. Absent architecture → `None` (unknown), which
			// downstream treats as "assume yes".
			let supports_image_input = m.architecture.map(|a| a.input_modalities.iter().any(|m| m == "image"));
			out.push(RouterModel {
				id: m.id,
				owned_by: m.owned_by,
				supports_tools_anywhere,
				supports_image_input,
				providers,
			});
		}
		Ok(out)
	}

	/// `GET <base_url>/models` against a user-added provider.
	///
	/// All OpenAI-compat servers ship `{ data: [{ id, owned_by? }] }`
	/// at minimum. Many ship more: OpenRouter adds
	/// `name` / `context_length` / `pricing` / `description`;
	/// LiteLLM exposes pricing for routes it has rates for; vLLM
	/// emits `max_model_len` (treated as context length). We
	/// parse all of those tolerantly — fields the server
	/// doesn't emit deserialize as `None` and the picker just
	/// doesn't render them.
	///
	/// Pricing comes back from OpenRouter as strings of
	/// dollars-per-token (`"0.000003"`); we multiply by
	/// `1_000_000` so the protocol type carries a uniform
	/// "$/M tokens" number regardless of source. LiteLLM emits
	/// per-million numbers directly under
	/// `input_cost_per_million_tokens` and we forward those
	/// untouched.
	///
	/// Errors propagate verbatim — a 404 from a minimal server
	/// that skips `/v1/models` lands back at the picker; the user
	/// can still type a model slug directly into the field.
	pub async fn list_provider_models(
		&self,
		base_url: &str,
		api_key: Option<&str>,
		kind: moon_protocol::coder_models::ProviderKind,
	) -> Result<Vec<moon_protocol::coder_models::ProviderModelSummary>, CoderError> {
		use moon_protocol::coder_models::ProviderKind;
		if matches!(kind, ProviderKind::Anthropic) {
			return crate::anthropic::list_models(&self.http, base_url, api_key).await;
		}
		let trimmed = base_url.trim_end_matches('/');
		let endpoint = format!("{trimmed}/models");
		let mut req = self.http.get(&endpoint);
		if let Some(key) = api_key {
			req = req.bearer_auth(key);
		}
		let response = req.send().await.map_err(CoderError::from)?;
		let status = response.status();
		let request_id = request_id_of(&response);
		let body = response.text().await.map_err(CoderError::from)?;
		if !status.is_success() {
			return Err(CoderError::http(endpoint, status.as_u16(), body, request_id));
		}

		let raw: provider_catalog::ListBody = crate::auth::decode_body(&endpoint, &body)?;
		let mut models: Vec<_> = raw.into_models().into_iter().map(provider_catalog::flatten).collect();
		// Gemini lists `models/gemini-…`; the bare name is what the
		// picker shows and what chat completions documents.
		if matches!(kind, ProviderKind::Gemini) {
			for model in &mut models {
				if let Some(bare) = model.id.strip_prefix("models/") {
					model.id = bare.to_owned();
				}
			}
		}
		Ok(models)
	}

	/// The ChatGPT plan's model catalog for provider `id`.
	pub async fn list_chatgpt_models(
		&self,
		id: &str,
		base_url: &str,
	) -> Result<Vec<moon_protocol::coder_models::ProviderModelSummary>, CoderError> {
		crate::chatgpt::list_models(&self.http, &self.chatgpt, id, base_url).await
	}

	/// Plan usage of ChatGPT provider `id` (ADR 0101).
	pub async fn chatgpt_usage(
		&self,
		id: &str,
		base_url: &str,
	) -> Result<moon_protocol::coder_models::ChatGptUsage, CoderError> {
		crate::chatgpt::usage(&self.http, &self.chatgpt, id, base_url).await
	}

	/// Transcribe a WAV clip for the composer's voice input
	/// ([`crate::defaults::VOICE_TRANSCRIBE_URL`]).
	pub async fn transcribe(&self, wav: Vec<u8>) -> Result<String, CoderError> {
		#[derive(serde::Deserialize)]
		struct Transcript {
			text: String,
		}
		let token = self.auth.current_access_token().await?;
		let endpoint = crate::defaults::VOICE_TRANSCRIBE_URL;
		let response = self
			.http
			.post(endpoint)
			.timeout(REQUEST_TIMEOUT)
			.bearer_auth(&token)
			.header(reqwest::header::CONTENT_TYPE, "audio/wav")
			.body(wav)
			.send()
			.await
			.map_err(CoderError::from)?;
		let status = response.status();
		let request_id = request_id_of(&response);
		let body = response.text().await.map_err(CoderError::from)?;
		if !status.is_success() {
			return Err(CoderError::http(endpoint, status.as_u16(), body, request_id));
		}
		let parsed: Transcript = serde_json::from_str(&body)
			.map_err(|err| CoderError::Internal(format!("unexpected transcription response: {err}")))?;
		Ok(parsed.text.trim().to_owned())
	}

	/// Start a Codex device-code sign-in (ADR 0101).
	pub async fn chatgpt_start_login(&self) -> Result<moon_protocol::coder_models::ChatGptDeviceCode, CoderError> {
		crate::chatgpt_auth::start_device_login(&self.http).await
	}

	/// Wait for the user to approve `code`, then store the tokens in
	/// provider `id`'s keyring slot.
	pub async fn chatgpt_finish_login(
		&self,
		id: &str,
		code: &moon_protocol::coder_models::ChatGptDeviceCode,
	) -> Result<moon_protocol::coder_models::ChatGptAccount, CoderError> {
		let tokens = crate::chatgpt_auth::poll_device_login(&self.http, code).await?;
		self.chatgpt.save(id, &tokens)?;
		Ok(tokens.account())
	}

	/// Who provider `id` is signed in as, from the cached bundle.
	pub fn chatgpt_account(&self, id: &str) -> Option<moon_protocol::coder_models::ChatGptAccount> {
		self.chatgpt.account(id)
	}

	/// Reasoning effort for `model`: the running session's override
	/// when the turn set one, else the settings' default.
	async fn effort_for(&self, model: &str) -> Option<String> {
		let session = SESSION_REASONING_EFFORT.try_with(Clone::clone).ok().flatten();
		self.models.read().await.effort_for_override(model, session.as_deref())
	}

	async fn chatgpt_request<'a>(
		&'a self,
		route: &'a ResolvedRoute,
		model: &'a str,
	) -> crate::chatgpt::ChatGptRequest<'a> {
		crate::chatgpt::ChatGptRequest {
			http: &self.http,
			auth: &self.chatgpt,
			route,
			provider_id: route.provider_id.as_deref().unwrap_or_default(),
			model,
			reasoning_effort: self.effort_for(model).await,
		}
	}

	/// OpenRouter credit status: `GET {base_url}/key` (per-key
	/// usage + optional spend cap) plus `GET {base_url}/credits`
	/// (account balance). Both authenticate with the inference
	/// key itself — no provisioning key needed. OpenRouter-only:
	/// these are OpenRouter management endpoints, not part of the
	/// OpenAI-compat surface, so the runner gates the call on
	/// `ProviderKind::OpenRouter`.
	pub async fn openrouter_credits(
		&self,
		base_url: &str,
		api_key: &str,
	) -> Result<moon_protocol::coder_models::OpenRouterCredits, CoderError> {
		let trimmed = base_url.trim_end_matches('/');
		let key: openrouter_credits::KeyBody = self.openrouter_get(&format!("{trimmed}/key"), api_key).await?;
		let credits: openrouter_credits::CreditsBody = self.openrouter_get(&format!("{trimmed}/credits"), api_key).await?;
		Ok(moon_protocol::coder_models::OpenRouterCredits {
			total_credits: credits.data.total_credits,
			total_usage: credits.data.total_usage,
			key_usage: key.data.usage,
			key_limit: key.data.limit,
			key_limit_remaining: key.data.limit_remaining,
			key_limit_reset: key.data.limit_reset,
			key_usage_daily: key.data.usage_daily,
			key_usage_weekly: key.data.usage_weekly,
			key_usage_monthly: key.data.usage_monthly,
			is_free_tier: key.data.is_free_tier,
		})
	}

	/// One authenticated GET against an OpenRouter management
	/// endpoint, with the same error surfacing as the catalog
	/// fetch: non-2xx propagates the body verbatim, decode
	/// failures log the raw payload via [`crate::auth::decode_body`].
	async fn openrouter_get<T: serde::de::DeserializeOwned>(
		&self,
		endpoint: &str,
		api_key: &str,
	) -> Result<T, CoderError> {
		let response = self
			.http
			.get(endpoint)
			.bearer_auth(api_key)
			.send()
			.await
			.map_err(CoderError::from)?;
		let status = response.status();
		let request_id = request_id_of(&response);
		let body = response.text().await.map_err(CoderError::from)?;
		if !status.is_success() {
			return Err(CoderError::http(
				endpoint.to_string(),
				status.as_u16(),
				body,
				request_id,
			));
		}
		crate::auth::decode_body(endpoint, &body)
	}

	/// One non-streaming chat-completions round trip.
	///
	/// HF: auto-refresh on 401 — the first response that comes
	/// back as `Unauthorized` triggers a refresh-then-retry; the
	/// second 401 surfaces as `NotSignedIn` to force the panel
	/// back into the device-flow modal.
	///
	/// Custom providers: 401 is surfaced verbatim. There's no
	/// refresh token; the user has to fix the key in the picker.
	///
	/// Every route retries 429s with exponential backoff before the
	/// error surfaces — see [`send_with_rate_limit_retry`].
	pub async fn chat_completion(
		&self,
		model: &str,
		messages: &[ChatMessage],
		tools: &[ToolDefinition],
		cancel: &tokio_util::sync::CancellationToken,
	) -> Result<AssistantResponse, CoderError> {
		let route = self.resolve_route_or_abort(cancel).await?;
		if route.kind == RouteKind::Anthropic {
			return crate::anthropic::chat_completion(&self.http, &route, model, messages, tools, cancel).await;
		}
		if route.kind == RouteKind::ChatGpt {
			let req = self.chatgpt_request(&route, model).await;
			return crate::chatgpt::chat_completion(req, messages, tools, cancel).await;
		}
		let mut route = route;
		let endpoint = format!("{}/chat/completions", route.base_url);
		let cache_indexes = cache_breakpoint_indexes(messages, &route, model);
		let images_ok = self.images_supported(model).await;
		let body = ChatCompletionRequest {
			model,
			messages: build_wire_messages(messages, &cache_indexes, images_ok, route.kind == RouteKind::OpenRouter),
			tools,
			tool_choice: if tools.is_empty() { None } else { Some("auto") },
			max_tokens: None,
			stream: false,
			stream_options: None,
			reasoning_effort: self.effort_for(model).await,
		};

		let mut response = self.send_once(&endpoint, &route, &body, cancel).await?;

		if response.status() == reqwest::StatusCode::UNAUTHORIZED && route.is_huggingface() {
			tracing::info!("HF inference returned 401; refreshing token and retrying once");
			let refreshed = self.refresh_or_abort(cancel).await?;
			route.auth_token = Some(refreshed);
			response = self.send_once(&endpoint, &route, &body, cancel).await?;
		}

		let status = response.status();
		let request_id = request_id_of(&response);
		let recv = response.text();
		let text = tokio::select! {
			biased;
			_ = cancel.cancelled() => return Err(CoderError::Aborted),
			out = recv => out.map_err(CoderError::from)?,
		};
		if !status.is_success() {
			return Err(request_error(&endpoint, status, text, request_id, &body, messages));
		}

		let parsed: ChatCompletionResponse = crate::auth::decode_body(&endpoint, &text)?;
		let usage = parsed.usage;
		parsed
			.choices
			.into_iter()
			.next()
			.map(|c| {
				let finish_reason = c.finish_reason;
				let mut msg = c.message;
				msg.usage = usage;
				msg.stop_reason = Some(normalize_stop_reason(
					finish_reason.as_deref(),
					!msg.tool_calls.is_empty(),
				));
				msg
			})
			.ok_or_else(|| CoderError::decode(&endpoint, "response had no choices"))
	}

	/// Streaming chat-completions round trip.
	///
	/// Calls `on_event` for every parsed delta as bytes arrive
	/// (`StreamEvent::ContentDelta` / `StreamEvent::ToolCallDelta`),
	/// then returns the assembled [`AssistantResponse`] once the
	/// stream ends. The accumulated response is what the runner
	/// pushes back into the chat history — the UI side already saw
	/// the same content via the events.
	///
	/// Same auth-refresh story as [`Self::chat_completion`]: a 401
	/// triggers one retry. SSE consumption itself is wrapped in
	/// `tokio::select!` against `cancel` so an Esc-abort drops the
	/// connection without waiting for the next chunk.
	///
	/// `max_tokens` optionally caps the reply length. `None` keeps
	/// each provider path's default (Anthropic's per-model ceiling;
	/// nothing sent on the OpenAI shape). Callers whose prompt sits
	/// close to the context window pass `Some` so `input +
	/// max_tokens` provably fits — Anthropic rejects the request
	/// otherwise.
	pub async fn chat_completion_stream<F>(
		&self,
		model: &str,
		messages: &[ChatMessage],
		tools: &[ToolDefinition],
		max_tokens: Option<u32>,
		cancel: &tokio_util::sync::CancellationToken,
		mut on_event: F,
	) -> Result<AssistantResponse, CoderError>
	where
		F: FnMut(StreamEvent<'_>),
	{
		let route = self.resolve_route_or_abort(cancel).await?;
		if route.kind == RouteKind::Anthropic {
			return crate::anthropic::chat_completion_stream(
				&self.http, &route, model, messages, tools, max_tokens, cancel, on_event,
			)
			.await;
		}
		if route.kind == RouteKind::ChatGpt {
			// No `max_tokens`: the Codex backend rejects an output cap.
			let req = self.chatgpt_request(&route, model).await;
			return crate::chatgpt::chat_completion_stream(req, messages, tools, cancel, on_event).await;
		}
		let mut route = route;
		let endpoint = format!("{}/chat/completions", route.base_url);
		let cache_indexes = cache_breakpoint_indexes(messages, &route, model);
		let images_ok = self.images_supported(model).await;
		let body = ChatCompletionRequest {
			model,
			messages: build_wire_messages(messages, &cache_indexes, images_ok, route.kind == RouteKind::OpenRouter),
			tools,
			tool_choice: if tools.is_empty() { None } else { Some("auto") },
			max_tokens,
			stream: true,
			// `include_usage: true` makes the provider emit a final
			// SSE chunk with the round-trip's `prompt_tokens` /
			// `completion_tokens` / `total_tokens`. `consume_sse_stream`
			// captures it; the runner reads
			// `AssistantResponse.usage` to drive the context-usage
			// indicator and the auto-compaction trigger.
			stream_options: Some(StreamOptions { include_usage: true }),
			reasoning_effort: self.effort_for(model).await,
		};

		let mut response = self.send_once_stream(&endpoint, &route, &body, cancel).await?;

		if response.status() == reqwest::StatusCode::UNAUTHORIZED && route.is_huggingface() {
			tracing::info!("HF inference returned 401; refreshing token and retrying once");
			let refreshed = self.refresh_or_abort(cancel).await?;
			route.auth_token = Some(refreshed);
			response = self.send_once_stream(&endpoint, &route, &body, cancel).await?;
		}

		let status = response.status();
		if !status.is_success() {
			let request_id = request_id_of(&response);
			// Drain the body for the error message; failures aren't
			// SSE-shaped, they're a plain JSON error body.
			let recv = response.text();
			let text = tokio::select! {
				biased;
				_ = cancel.cancelled() => return Err(CoderError::Aborted),
				out = recv => out.map_err(CoderError::from)?,
			};
			// A strict vision loader (Kimi K3) 400s a lossless-WebP
			// screenshot with "cannot identify image file". Downconvert
			// the latest webp on a cloned wire copy back to PNG and
			// resend once, keeping the session's stored webp untouched.
			let err = request_error(&endpoint, status, text.clone(), request_id.clone(), &body, messages);
			if crate::images::is_image_decode_400(&err) {
				let mut fallback_messages = messages.to_vec();
				if crate::images::downconvert_latest_webp(&mut fallback_messages) {
					tracing::warn!("image decode 400; resent the latest webp as png and retrying once");
					let fallback_body = ChatCompletionRequest {
						model,
						messages: build_wire_messages(
							&fallback_messages,
							&cache_indexes,
							images_ok,
							route.kind == RouteKind::OpenRouter,
						),
						tools,
						tool_choice: body.tool_choice,
						max_tokens,
						stream: true,
						stream_options: body.stream_options,
						reasoning_effort: body.reasoning_effort.clone(),
					};
					let mut retry = self.send_once_stream(&endpoint, &route, &fallback_body, cancel).await?;
					if retry.status() == reqwest::StatusCode::UNAUTHORIZED && route.is_huggingface() {
						let refreshed = self.refresh_or_abort(cancel).await?;
						route.auth_token = Some(refreshed);
						retry = self.send_once_stream(&endpoint, &route, &fallback_body, cancel).await?;
					}
					if retry.status().is_success() {
						return consume_sse_stream(retry, cancel, |chunk| {
							apply_chunk(chunk, &mut on_event);
						})
						.await;
					}
				}
			}
			return Err(err);
		}

		consume_sse_stream(response, cancel, |chunk| {
			apply_chunk(chunk, &mut on_event);
		})
		.await
	}

	async fn send_once(
		&self,
		endpoint: &str,
		route: &ResolvedRoute,
		body: &ChatCompletionRequest<'_>,
		cancel: &tokio_util::sync::CancellationToken,
	) -> Result<reqwest::Response, CoderError> {
		self.dispatch(endpoint, route, body, false, cancel).await
	}

	async fn send_once_stream(
		&self,
		endpoint: &str,
		route: &ResolvedRoute,
		body: &ChatCompletionRequest<'_>,
		cancel: &tokio_util::sync::CancellationToken,
	) -> Result<reqwest::Response, CoderError> {
		self.dispatch(endpoint, route, body, true, cancel).await
	}

	/// Header + timeout assembly shared by first sends and rotated
	/// retries. Non-streaming requests cap the whole round trip so
	/// a provider that accepts then stalls can't park the turn;
	/// streaming sends skip the timeout (long generations are
	/// legitimate, bounded by the cancel token) and add the
	/// `accept: text/event-stream` nudge instead.
	fn request_builder(&self, endpoint: &str, route: &ResolvedRoute, streaming: bool) -> reqwest::RequestBuilder {
		let mut builder = self.http.post(endpoint);
		builder = if streaming {
			builder.header("accept", "text/event-stream")
		} else {
			builder.timeout(REQUEST_TIMEOUT)
		};
		if let Some(token) = route.auth_token.as_deref() {
			builder = builder.bearer_auth(token);
		}
		if let Some(org) = route.bill_to.as_deref() {
			builder = builder.header(BILL_TO_HEADER, org);
		}
		if route.kind == RouteKind::HuggingFace {
			if let Some(sid) = session_affinity_uuid() {
				builder = builder.header(SESSION_ID_HEADER, sid);
			}
		}
		builder
	}

	/// One send with the full transient-status backoff (429/502/503/
	/// 504) — and, when the model is still failing after the whole
	/// schedule, **rotation**: the
	/// same request is retried against the user-configured fallback
	/// chain ([`CoderModels::rotation`] — full wire slugs, any
	/// models or `:provider` flavors), each with a single quick
	/// retry. First *successful* response wins; a fallback that
	/// errors for any other reason (wrong route, bad slug) is
	/// skipped rather than surfaced. Rotation is per-request — the
	/// user's picked slug is untouched, and the next round-trip
	/// starts from it again (that provider holds the session's
	/// prompt cache). If the whole chain fails, the original error
	/// surfaces exactly as before.
	async fn dispatch(
		&self,
		endpoint: &str,
		route: &ResolvedRoute,
		body: &ChatCompletionRequest<'_>,
		streaming: bool,
		cancel: &tokio_util::sync::CancellationToken,
	) -> Result<reqwest::Response, CoderError> {
		let original = body.model;
		// A fallback that already rescued this turn goes first —
		// re-eating the primary's whole ladder on every subsequent
		// round-trip would stall the turn for minutes each
		// iteration, and staying on the fallback keeps its prompt
		// cache warm.
		let sticky = sticky_start_model(original);
		let first_model = sticky.clone().unwrap_or_else(|| original.to_owned());
		let Ok(mut wire) = serde_json::to_value(body) else {
			let builder = self.request_builder(endpoint, route, streaming).json(body);
			return send_with_rate_limit_retry(endpoint, original, builder, RATE_LIMIT_MAX_RETRIES, cancel).await;
		};
		wire["model"] = serde_json::Value::String(first_model.clone());
		let builder = self.request_builder(endpoint, route, streaming).json(&wire);
		let response = send_with_rate_limit_retry(endpoint, &first_model, builder, RATE_LIMIT_MAX_RETRIES, cancel).await?;
		if !is_transient_status(response.status()) {
			return Ok(response);
		}
		// Rotation chain for the *pinned* model; when a sticky
		// fallback took the first slot, the pinned model itself
		// re-enters at the end of the chain (it may have recovered).
		let mut chain = { self.models.read().await.rotation_candidates(original) };
		if sticky.is_some() {
			chain.push(original.to_owned());
		}
		chain.retain(|m| m != &first_model);
		if chain.is_empty() {
			return Ok(response);
		}
		for fallback in chain {
			tracing::warn!(
				model = first_model,
				status = %response.status(),
				rotated_to = %fallback,
				"transient error persisted through backoff; rotating to fallback model"
			);
			// Rotation notice for the UI (`delay_ms: 0` — the wait
			// already happened on the failing model).
			crate::runner::emit_turn_event(crate::CoderEvent::RetryBackoff {
				model: first_model.clone(),
				status: response.status().as_u16(),
				attempt: 0,
				max_attempts: 0,
				delay_ms: 0,
				rotated_to: Some(fallback.clone()),
			});
			wire["model"] = serde_json::Value::String(fallback.clone());
			let builder = self.request_builder(endpoint, route, streaming).json(&wire);
			let resp = send_with_rate_limit_retry(endpoint, &fallback, builder, ROTATION_MAX_RETRIES, cancel).await?;
			if resp.status().is_success() {
				// Remember the rescuer for the rest of the turn
				// (clears when the rescuer IS the pinned model —
				// the primary recovered).
				set_sticky_model(original, &fallback);
				return Ok(resp);
			}
			tracing::warn!(
				rotated_to = %fallback,
				status = %resp.status(),
				"rotation fallback failed; trying next"
			);
		}
		Ok(response)
	}
}

/// Lowercase per the HF docs example (`x-hf-bill-to`). Reqwest is
/// case-insensitive on the way out but we keep the docs' casing for
/// grep-ability against moon-landing's `Middlewares.ts`.
const BILL_TO_HEADER: &str = "x-hf-bill-to";

/// Router-side prompt-cache affinity hint (must parse as a UUID or
/// the router ignores it) — see `session_affinity_uuid`. Casing per
/// moon-landing's `CustomHttpHeaders.ts`.
const SESSION_ID_HEADER: &str = "X-HF-Session-Id";

/// One parsed delta, handed to the streaming caller's callback as
/// bytes arrive. Borrowed strings keep the hot path allocation-free
/// — the runner copies into owned `String`s only when it actually
/// builds a `CoderEvent`.
#[derive(Debug)]
pub enum StreamEvent<'a> {
	/// Append `delta` to the assistant's text content.
	ContentDelta { delta: &'a str },
	/// Append `delta` to the assistant's *reasoning* trace.
	/// Provider-dependent: DeepSeek / Qwen reasoning models stream
	/// thinking under `reasoning_content`, others under
	/// `reasoning`. Both field names map to the same callback shape
	/// here. Models that don't expose reasoning at all simply never
	/// fire this variant.
	ThinkingDelta { delta: &'a str },
	/// A tool-call fragment landed. Mostly informational — the
	/// runner does not surface these; the registry only dispatches
	/// once the whole call is assembled at end-of-stream.
	ToolCallDelta {
		index: usize,
		id: Option<&'a str>,
		name: Option<&'a str>,
		arguments_delta: Option<&'a str>,
	},
}

/// Pulls the SSE byte stream off `response` and feeds parsed chunks
/// to `on_chunk`. The accumulator state (`content_buf`,
/// `thinking_buf`, `tool_call_bufs`) lives here too so the public
/// API stays a single async function returning the assembled
/// [`AssistantResponse`].
async fn consume_sse_stream<F>(
	response: reqwest::Response,
	cancel: &tokio_util::sync::CancellationToken,
	mut on_chunk: F,
) -> Result<AssistantResponse, CoderError>
where
	F: FnMut(&StreamChunk),
{
	let mut content_buf = String::new();
	let mut thinking_buf = String::new();
	let mut tool_call_bufs: Vec<ToolCallBuffer> = Vec::new();
	let mut details: Vec<serde_json::Value> = Vec::new();
	let mut usage: Option<TokenUsage> = None;
	let mut finish_reason: Option<String> = None;
	let mut byte_stream = response.bytes_stream();
	let mut sse_buf: Vec<u8> = Vec::new();

	loop {
		let next = tokio::select! {
			biased;
			_ = cancel.cancelled() => return Err(CoderError::Aborted),
			chunk = byte_stream.next() => chunk,
		};
		let Some(chunk) = next else {
			break;
		};
		let bytes = chunk.map_err(CoderError::from)?;
		sse_buf.extend_from_slice(&bytes);

		// Drain whole events out of the buffer. SSE event boundaries
		// are `\n\n` (and `\r\n\r\n` for chunked transfers via some
		// proxies); we accept either by matching on the trailing
		// blank line.
		while let Some(end) = find_event_boundary(&sse_buf) {
			let event_bytes = sse_buf.drain(..end.boundary_end).collect::<Vec<u8>>();
			let event_text = std::str::from_utf8(&event_bytes[..end.body_end])
				.map_err(|err| CoderError::decode("inference stream", format!("invalid utf-8 in SSE event: {err}")))?;
			for data in extract_data_lines(event_text) {
				if data == "[DONE]" {
					return Ok(finalize_response(
						content_buf,
						thinking_buf,
						tool_call_bufs,
						details,
						usage,
						finish_reason,
					));
				}
				let chunk: StreamChunk = serde_json::from_str(data).map_err(|err| {
					CoderError::decode(
						"inference stream",
						format!("could not parse SSE chunk: {err}; raw={}", truncate_for_log(data)),
					)
				})?;
				accumulate_chunk(
					&chunk,
					&mut content_buf,
					&mut thinking_buf,
					&mut tool_call_bufs,
					&mut details,
				);
				if let Some(reason) = chunk.choices.first().and_then(|c| c.finish_reason.clone()) {
					finish_reason = Some(reason);
				}
				if let Some(u) = chunk.usage {
					// Last-write-wins: providers occasionally emit a
					// usage block on multiple chunks (e.g. thinking
					// vs final phases). The terminal chunk's numbers
					// are what we care about.
					usage = Some(u);
				}
				on_chunk(&chunk);
			}
		}
	}

	// Some providers close the stream without an explicit `[DONE]`
	// — treat clean EOF as success.
	Ok(finalize_response(
		content_buf,
		thinking_buf,
		tool_call_bufs,
		details,
		usage,
		finish_reason,
	))
}

/// Working state for one in-progress tool call. Only `arguments` is
/// genuinely delta-streamed (the provider chunks the JSON-encoded
/// argument string into arbitrary slices); `id`, `kind`, and `name`
/// are *set-once* identifiers. The OpenAI-compatible chat-completions
/// SSE schema doesn't strictly require these to appear on the first
/// chunk only, and providers routed through HF Inference vary in
/// practice — some send `id` once, others re-emit the full value on
/// every chunk for idempotence. Concatenating those re-sends would
/// bloat the call `id` to hundreds of KB and re-feed the bloated id
/// on every subsequent prompt, so the accumulator overwrites rather
/// than appends.
#[derive(Debug, Default)]
struct ToolCallBuffer {
	/// The provider's `index` for this call. Not unique: some (Gemini)
	/// send every parallel call at index 0, told apart only by `id`.
	index: usize,
	id: String,
	kind: String,
	name: String,
	arguments: String,
	extra_content: Option<serde_json::Value>,
}

fn accumulate_chunk(
	chunk: &StreamChunk,
	content: &mut String,
	thinking: &mut String,
	tool_calls: &mut Vec<ToolCallBuffer>,
	details: &mut Vec<serde_json::Value>,
) {
	let Some(choice) = chunk.choices.first() else {
		return;
	};
	for detail in &choice.delta.reasoning_details {
		merge_reasoning_detail(details, detail);
	}
	if let Some(text) = choice.delta.content.as_deref() {
		content.push_str(text);
	}
	if let Some(text) = choice.delta.reasoning_content.as_deref() {
		thinking.push_str(text);
	}
	if let Some(text) = choice.delta.reasoning.as_deref() {
		thinking.push_str(text);
	}
	for tc in &choice.delta.tool_calls {
		let slot = tool_call_slot(tool_calls, tc);
		if let Some(id) = tc.id.as_deref() {
			if !id.is_empty() {
				id.clone_into(&mut slot.id);
			}
		}
		if let Some(kind) = tc.kind.as_deref() {
			if !kind.is_empty() {
				kind.clone_into(&mut slot.kind);
			}
		}
		if tc.extra_content.is_some() {
			slot.extra_content.clone_from(&tc.extra_content);
		}
		if let Some(func) = tc.function.as_ref() {
			if let Some(name) = func.name.as_deref() {
				if !name.is_empty() {
					name.clone_into(&mut slot.name);
				}
			}
			if let Some(args) = func.arguments.as_deref() {
				slot.arguments.push_str(args);
			}
		}
	}
}

/// The buffer a streamed fragment belongs to: the latest call at the
/// fragment's `index`, unless the fragment carries a different `id`,
/// which starts a new call. Without the `id` check, two parallel
/// calls sent at the same index merge into one with `{..}{..}` as
/// arguments.
fn tool_call_slot<'a>(tool_calls: &'a mut Vec<ToolCallBuffer>, tc: &ToolCallDelta) -> &'a mut ToolCallBuffer {
	let new_id = tc.id.as_deref().filter(|id| !id.is_empty());
	let existing = tool_calls.iter().rposition(|slot| slot.index == tc.index);
	let reuse = existing.filter(|&at| match new_id {
		Some(id) => tool_calls[at].id.is_empty() || tool_calls[at].id == id,
		None => true,
	});
	let at = match reuse {
		Some(at) => at,
		None => {
			tool_calls.push(ToolCallBuffer {
				index: tc.index,
				..ToolCallBuffer::default()
			});
			tool_calls.len() - 1
		}
	};
	&mut tool_calls[at]
}

/// Fold one streamed `reasoning_details` entry into the turn's list.
/// A text or summary entry streams in pieces sharing its `index`:
/// their strings join, and the rest (a `signature` arriving last)
/// takes the latest non-null value. Anything else is its own entry.
fn merge_reasoning_detail(details: &mut Vec<serde_json::Value>, detail: &serde_json::Value) {
	let index = detail.get("index");
	let kind = detail.get("type");
	let same = details
		.last_mut()
		.filter(|last| index.is_some() && last.get("index") == index && last.get("type") == kind);
	let (Some(last), Some(piece)) = (same, detail.as_object()) else {
		details.push(detail.clone());
		return;
	};
	let Some(last) = last.as_object_mut() else {
		return;
	};
	for (key, value) in piece {
		match (key.as_str(), value) {
			("text" | "summary" | "data", serde_json::Value::String(more)) => match last.get_mut(key) {
				Some(serde_json::Value::String(so_far)) => so_far.push_str(more),
				_ => {
					last.insert(key.clone(), value.clone());
				}
			},
			(_, serde_json::Value::Null) => {}
			_ => {
				last.insert(key.clone(), value.clone());
			}
		}
	}
}

fn apply_chunk<F>(chunk: &StreamChunk, on_event: &mut F)
where
	F: FnMut(StreamEvent<'_>),
{
	let Some(choice) = chunk.choices.first() else {
		return;
	};
	if let Some(text) = choice.delta.content.as_deref() {
		if !text.is_empty() {
			on_event(StreamEvent::ContentDelta { delta: text });
		}
	}
	if let Some(text) = choice.delta.reasoning_content.as_deref() {
		if !text.is_empty() {
			on_event(StreamEvent::ThinkingDelta { delta: text });
		}
	}
	if let Some(text) = choice.delta.reasoning.as_deref() {
		if !text.is_empty() {
			on_event(StreamEvent::ThinkingDelta { delta: text });
		}
	}
	for tc in &choice.delta.tool_calls {
		on_event(StreamEvent::ToolCallDelta {
			index: tc.index,
			id: tc.id.as_deref(),
			name: tc.function.as_ref().and_then(|f| f.name.as_deref()),
			arguments_delta: tc.function.as_ref().and_then(|f| f.arguments.as_deref()),
		});
	}
}

fn finalize_response(
	content: String,
	thinking: String,
	tool_calls: Vec<ToolCallBuffer>,
	details: Vec<serde_json::Value>,
	usage: Option<TokenUsage>,
	finish_reason: Option<String>,
) -> AssistantResponse {
	let tool_calls: Vec<ToolCall> = tool_calls
		.into_iter()
		.filter(|b| !b.id.is_empty() || !b.name.is_empty())
		.map(|b| ToolCall {
			id: b.id,
			kind: if b.kind.is_empty() { default_tool_type() } else { b.kind },
			function: FunctionCall {
				name: b.name,
				arguments: b.arguments,
			},
			extra_content: b.extra_content,
		})
		.collect();
	// The normalised reason loses what an empty reply's provider
	// actually said (Gemini's MALFORMED_FUNCTION_CALL, say).
	if tool_calls.is_empty() && content.trim().is_empty() && thinking.trim().is_empty() {
		tracing::warn!(
			finish_reason = ?finish_reason,
			output_tokens = usage.as_ref().map(|u| u.completion_tokens),
			"empty reply from the provider"
		);
	}
	let stop_reason = Some(normalize_stop_reason(finish_reason.as_deref(), !tool_calls.is_empty()));
	AssistantResponse {
		content: if content.is_empty() { None } else { Some(content) },
		thinking: if thinking.is_empty() { None } else { Some(thinking) },
		thinking_blocks: if details.is_empty() {
			Vec::new()
		} else {
			vec![ThinkingBlock::ReasoningDetails { items: details }]
		},
		tool_calls,
		usage,
		stop_reason,
	}
}

#[derive(Debug)]
pub(crate) struct EventBoundary {
	/// Offset (exclusive) of the last byte of the event body — i.e.
	/// the position of the trailing `\n` that immediately precedes
	/// the blank-line separator.
	pub(crate) body_end: usize,
	/// Offset (exclusive) of the byte *after* the blank-line
	/// separator. Drain `0..boundary_end` to consume the event.
	pub(crate) boundary_end: usize,
}

/// Find the next `\n\n` (or `\r\n\r\n`) boundary in the buffer.
/// Returns `None` when the buffer doesn't yet contain a complete
/// event — the caller pulls more bytes and tries again.
pub(crate) fn find_event_boundary(buf: &[u8]) -> Option<EventBoundary> {
	if let Some(idx) = find_subsequence(buf, b"\r\n\r\n") {
		return Some(EventBoundary {
			body_end: idx,
			boundary_end: idx + 4,
		});
	}
	if let Some(idx) = find_subsequence(buf, b"\n\n") {
		return Some(EventBoundary {
			body_end: idx,
			boundary_end: idx + 2,
		});
	}
	None
}

fn find_subsequence(haystack: &[u8], needle: &[u8]) -> Option<usize> {
	haystack.windows(needle.len()).position(|w| w == needle)
}

/// Pull every `data: ...` line out of one SSE event. Lines starting
/// with `:` are comments (provider keep-alives); blank lines never
/// reach this function because `find_event_boundary` already
/// trimmed at the boundary.
pub(crate) fn extract_data_lines(event: &str) -> Vec<&str> {
	let mut out = Vec::new();
	for line in event.split('\n') {
		let line = line.strip_suffix('\r').unwrap_or(line);
		if line.is_empty() {
			continue;
		}
		if line.starts_with(':') {
			continue;
		}
		if let Some(rest) = line.strip_prefix("data:") {
			out.push(rest.strip_prefix(' ').unwrap_or(rest));
		}
	}
	out
}

pub(crate) fn truncate_for_log(s: &str) -> String {
	const LIMIT: usize = 256;
	if s.len() <= LIMIT {
		return s.to_string();
	}
	let mut idx = LIMIT;
	while idx > 0 && !s.is_char_boundary(idx) {
		idx -= 1;
	}
	format!("{}…", &s[..idx])
}

/// Convenience wrapper used by the runner so the type can be dropped
/// through `Arc<...>` without dragging the auth handle along
/// separately.
pub type SharedInference = Arc<InferenceClient>;

/// Tolerant parser for OpenAI-compat `/v1/models` responses.
///
/// Three classes of server we want to read:
///
/// - **Minimal** (Ollama, llama.cpp): just `{ id, owned_by? }`.
/// - **OpenRouter**: adds `name`, `context_length`, pricing as
///   strings of `$/token`, and a `description`. Pricing lives
///   under `pricing.prompt` / `pricing.completion` for the
///   prompt-/completion-side respectively.
/// - **LiteLLM** when run as a router: pricing under
///   `input_cost_per_token` / `output_cost_per_token` (numbers,
///   per token), context length sometimes nested under
///   `litellm_provider` config blocks. We pick what we can; the
///   rest stays `None`.
/// - **vLLM**: exposes `max_model_len` instead of
///   `context_length`. We accept either as the source for the
///   context window.
///
/// Anything we can't parse stays `None`; the picker degrades to
/// the minimal view. Pricing is normalised to **$/million
/// tokens** at this boundary so the protocol type and UI never
/// have to second-guess units.
/// Wire shapes for OpenRouter's `/key` and `/credits` management
/// endpoints. Tolerant on purpose — fields OpenRouter adds later
/// are ignored, and every figure defaults to zero / absent so a
/// shape drift degrades the display instead of erroring the modal.
mod openrouter_credits {
	use serde::Deserialize;

	#[derive(Deserialize)]
	pub(super) struct KeyBody {
		pub(super) data: KeyData,
	}

	#[derive(Deserialize)]
	pub(super) struct KeyData {
		#[serde(default)]
		pub(super) usage: f64,
		#[serde(default)]
		pub(super) limit: Option<f64>,
		#[serde(default)]
		pub(super) limit_remaining: Option<f64>,
		#[serde(default)]
		pub(super) limit_reset: Option<String>,
		#[serde(default)]
		pub(super) usage_daily: f64,
		#[serde(default)]
		pub(super) usage_weekly: f64,
		#[serde(default)]
		pub(super) usage_monthly: f64,
		#[serde(default)]
		pub(super) is_free_tier: bool,
	}

	#[derive(Deserialize)]
	pub(super) struct CreditsBody {
		pub(super) data: CreditsData,
	}

	#[derive(Deserialize)]
	pub(super) struct CreditsData {
		#[serde(default)]
		pub(super) total_credits: f64,
		#[serde(default)]
		pub(super) total_usage: f64,
	}
}

mod provider_catalog {
	use serde::Deserialize;

	use moon_protocol::coder_models::ProviderModelSummary;

	/// `/models` comes in three shapes in the wild: OpenAI's
	/// `{ "data": [...] }`, a bare `[...]` (Together, some vLLM
	/// builds), and `{ "models": [...] }` (Ollama-flavoured
	/// gateways). Accept all three — the alternative is a provider
	/// that probes fine but shows an empty picker, or a confusing
	/// "invalid type" decode error at add time.
	#[derive(Deserialize)]
	#[serde(untagged)]
	pub(super) enum ListBody {
		Wrapped {
			#[serde(default, alias = "models")]
			data: Vec<RawModel>,
		},
		Bare(Vec<RawModel>),
	}

	impl ListBody {
		pub(super) fn into_models(self) -> Vec<RawModel> {
			match self {
				ListBody::Wrapped { data } => data,
				ListBody::Bare(models) => models,
			}
		}
	}

	#[derive(Deserialize)]
	pub(super) struct RawModel {
		id: String,
		#[serde(default)]
		owned_by: Option<String>,
		/// OpenRouter ships this as the long human name; OpenAI's
		/// own catalog doesn't include it.
		#[serde(default)]
		name: Option<String>,
		#[serde(default)]
		description: Option<String>,
		/// OpenRouter: integer context window. We also accept
		/// `max_model_len` (vLLM) as a synonym; both populate
		/// this field at deserialize time via the catch-all
		/// inside `flatten`.
		#[serde(default)]
		context_length: Option<u32>,
		#[serde(default)]
		max_model_len: Option<u32>,
		/// OpenRouter shape: `{ prompt: "0.000003", completion: "0.000015" }`,
		/// strings of dollars per token. Other fields
		/// (`image`, `request`, …) ignored on purpose.
		#[serde(default)]
		pricing: Option<OpenRouterPricing>,
		/// LiteLLM shape: per-token floats at the top level.
		#[serde(default)]
		input_cost_per_token: Option<f64>,
		#[serde(default)]
		output_cost_per_token: Option<f64>,
		/// Some LiteLLM deployments pre-multiply for the user.
		/// Trust those verbatim.
		#[serde(default)]
		input_cost_per_million_tokens: Option<f64>,
		#[serde(default)]
		output_cost_per_million_tokens: Option<f64>,
		/// OpenRouter shape: `{ input_modalities: ["text","image"], … }`.
		/// Absent on vLLM / Ollama / LiteLLM — vision stays unknown
		/// there.
		#[serde(default)]
		architecture: Option<RawArchitecture>,
		/// OpenRouter: request parameters the model honours. Says
		/// whether reasoning is supported at all, not which levels.
		#[serde(default)]
		supported_parameters: Option<Vec<String>>,
	}

	#[derive(Deserialize)]
	pub(super) struct RawArchitecture {
		#[serde(default)]
		input_modalities: Vec<String>,
	}

	#[derive(Deserialize)]
	struct OpenRouterPricing {
		/// Prompt-side price. OpenRouter sends a string; we
		/// also accept numbers in case the server normalises.
		#[serde(default)]
		prompt: Option<StringOrFloat>,
		#[serde(default)]
		completion: Option<StringOrFloat>,
	}

	#[derive(Deserialize)]
	#[serde(untagged)]
	enum StringOrFloat {
		Float(f64),
		String(String),
	}

	impl StringOrFloat {
		fn as_f64(&self) -> Option<f64> {
			match self {
				Self::Float(v) => Some(*v),
				Self::String(s) => s.trim().parse::<f64>().ok(),
			}
		}
	}

	/// Truncate a description to a sane cap so a server that
	/// returns a full README per model doesn't blow up the picker
	/// UI. Chosen by eyeball — most OpenRouter descriptions are
	/// ≤ 200 chars, the few that aren't get clipped without
	/// fanfare.
	const DESCRIPTION_CAP: usize = 240;

	pub(super) fn flatten(raw: RawModel) -> ProviderModelSummary {
		let context_length = raw.context_length.or(raw.max_model_len);
		let pricing_in_per_million = raw
			.input_cost_per_million_tokens
			.or_else(|| raw.input_cost_per_token.map(|v| v * 1_000_000.0))
			.or_else(|| {
				raw
					.pricing
					.as_ref()
					.and_then(|p| p.prompt.as_ref())
					.and_then(|v| v.as_f64())
					.map(|v| v * 1_000_000.0)
			});
		let pricing_out_per_million = raw
			.output_cost_per_million_tokens
			.or_else(|| raw.output_cost_per_token.map(|v| v * 1_000_000.0))
			.or_else(|| {
				raw
					.pricing
					.as_ref()
					.and_then(|p| p.completion.as_ref())
					.and_then(|v| v.as_f64())
					.map(|v| v * 1_000_000.0)
			});
		let description = raw.description.map(|s| {
			let trimmed = s.trim();
			if trimmed.chars().count() <= DESCRIPTION_CAP {
				trimmed.to_owned()
			} else {
				// Clip on a char boundary; never panic.
				let mut out = String::with_capacity(DESCRIPTION_CAP + 1);
				for (i, c) in trimmed.chars().enumerate() {
					if i >= DESCRIPTION_CAP {
						break;
					}
					out.push(c);
				}
				out.push('…');
				out
			}
		});
		let supports_image_input = raw
			.architecture
			.map(|a| a.input_modalities.iter().any(|m| m == "image"));
		// A parameter list without any reasoning knob means the
		// model ignores (or rejects) an effort; otherwise unknown.
		let reasoning_levels = raw
			.supported_parameters
			.filter(|params| !params.iter().any(|p| p == "reasoning" || p == "reasoning_effort"))
			.map(|_| Vec::new());
		ProviderModelSummary {
			id: raw.id,
			owned_by: raw.owned_by,
			name: raw.name.filter(|s| !s.is_empty()),
			context_length,
			pricing_in_per_million,
			pricing_out_per_million,
			supports_image_input,
			description: description.filter(|s| !s.is_empty()),
			reasoning_levels,
			default_reasoning_level: None,
		}
	}

	#[cfg(test)]
	mod tests {
		use super::*;

		#[test]
		fn parses_openrouter_shape() {
			let raw = r#"{
				"data": [{
					"id": "anthropic/claude-3.5-sonnet",
					"name": "Anthropic: Claude 3.5 Sonnet",
					"context_length": 200000,
					"pricing": {"prompt": "0.000003", "completion": "0.000015"},
					"architecture": {"input_modalities": ["text", "image"], "output_modalities": ["text"]},
					"description": "Anthropic's flagship..."
				}]
			}"#;
			let parsed: ListBody = serde_json::from_str(raw).unwrap();
			let row = flatten(parsed.into_models().into_iter().next().unwrap());
			assert_eq!(row.id, "anthropic/claude-3.5-sonnet");
			assert_eq!(row.name.as_deref(), Some("Anthropic: Claude 3.5 Sonnet"));
			assert_eq!(row.context_length, Some(200_000));
			assert!((row.pricing_in_per_million.unwrap() - 3.0).abs() < 1e-9);
			assert!((row.pricing_out_per_million.unwrap() - 15.0).abs() < 1e-9);
			assert_eq!(row.supports_image_input, Some(true));
		}

		#[test]
		fn text_only_modalities_report_no_image_input() {
			let raw = r#"{
				"data": [{
					"id": "deepseek/deepseek-chat",
					"architecture": {"input_modalities": ["text"]}
				}]
			}"#;
			let parsed: ListBody = serde_json::from_str(raw).unwrap();
			let row = flatten(parsed.into_models().into_iter().next().unwrap());
			assert_eq!(row.supports_image_input, Some(false));
		}

		#[test]
		fn parses_minimal_ollama_shape() {
			let raw = r#"{
				"data": [{"id": "llama3.2", "owned_by": "library"}]
			}"#;
			let parsed: ListBody = serde_json::from_str(raw).unwrap();
			let row = flatten(parsed.into_models().into_iter().next().unwrap());
			assert_eq!(row.id, "llama3.2");
			assert_eq!(row.owned_by.as_deref(), Some("library"));
			assert!(row.pricing_in_per_million.is_none());
			assert!(row.context_length.is_none());
			// No `architecture` → vision unknown, not false.
			assert!(row.supports_image_input.is_none());
		}

		#[test]
		fn vllm_max_model_len_maps_to_context_length() {
			let raw = r#"{
				"data": [{"id": "qwen2.5-72b", "max_model_len": 32768}]
			}"#;
			let parsed: ListBody = serde_json::from_str(raw).unwrap();
			let row = flatten(parsed.into_models().into_iter().next().unwrap());
			assert_eq!(row.context_length, Some(32_768));
		}

		#[test]
		fn litellm_per_token_pricing_normalises_to_per_million() {
			let raw = r#"{
				"data": [{
					"id": "gpt-4o-mini",
					"input_cost_per_token": 0.00000015,
					"output_cost_per_token": 0.0000006
				}]
			}"#;
			let parsed: ListBody = serde_json::from_str(raw).unwrap();
			let row = flatten(parsed.into_models().into_iter().next().unwrap());
			assert!((row.pricing_in_per_million.unwrap() - 0.15).abs() < 1e-9);
			assert!((row.pricing_out_per_million.unwrap() - 0.60).abs() < 1e-9);
		}
	}
}

#[cfg(test)]
mod tests {
	#[test]
	fn sticky_fallback_is_turn_scoped_and_model_guarded() {
		let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
		rt.block_on(super::TURN_STICKY_MODEL.scope(std::sync::Mutex::new(None), async {
			assert_eq!(super::sticky_start_model("a"), None);
			super::set_sticky_model("a", "b");
			assert_eq!(super::sticky_start_model("a").as_deref(), Some("b"));
			// Guard: a different pinned model isn't hijacked.
			assert_eq!(super::sticky_start_model("cheap-model"), None);
			// Rescuer == pinned clears the stickiness (primary recovered).
			super::set_sticky_model("a", "a");
			assert_eq!(super::sticky_start_model("a"), None);
		}));
		// Outside any turn scope: inert.
		assert_eq!(super::sticky_start_model("a"), None);
		super::set_sticky_model("a", "b");
		assert_eq!(super::sticky_start_model("a"), None);
	}

	#[test]
	fn session_affinity_uuid_is_rfc_shaped_and_deterministic() {
		let scope = super::SESSION_HINT.scope("sess-abc123".to_string(), async {
			let a = super::session_affinity_uuid().unwrap();
			let b = super::session_affinity_uuid().unwrap();
			assert_eq!(a, b);
			// 8-4-4-4-12, version 4, variant 8 — the router's
			// z.uuid() must accept it or the hint is silently
			// dropped.
			let parts: Vec<&str> = a.split('-').collect();
			assert_eq!(parts.iter().map(|p| p.len()).collect::<Vec<_>>(), vec![8, 4, 4, 4, 12]);
			assert!(parts[2].starts_with('4'));
			assert!(parts[3].starts_with('8'));
		});
		tokio::runtime::Builder::new_current_thread()
			.build()
			.unwrap()
			.block_on(scope);
		// Outside any scope: no hint, no header.
		assert!(super::session_affinity_uuid().is_none());
	}

	#[test]
	fn provider_catalog_accepts_bare_array_and_models_key() {
		use super::provider_catalog::ListBody;
		// Together's `/v1/models` is a bare array; Ollama-flavoured
		// gateways use `models`. Both must yield the same rows as
		// the OpenAI `data` shape.
		for raw in [
			r#"{"data":[{"id":"a"}]}"#,
			r#"[{"id":"a"}]"#,
			r#"{"models":[{"id":"a"}]}"#,
		] {
			let parsed: ListBody = serde_json::from_str(raw).unwrap_or_else(|e| panic!("{raw}: {e}"));
			assert_eq!(parsed.into_models().len(), 1, "shape: {raw}");
		}
	}

	#[test]
	fn openai_style_cached_tokens_fold_into_cache_read() {
		// The HF router (OpenAI wire shape) reports the cached share
		// under `prompt_tokens_details` — folded into the Anthropic-
		// style field so downstream reads one place.
		let raw = r#"{"prompt_tokens":4000,"completion_tokens":200,"total_tokens":4200,"prompt_tokens_details":{"cached_tokens":3210}}"#;
		let usage: super::TokenUsage = serde_json::from_str(raw).unwrap();
		assert_eq!(usage.cache_read_input_tokens, 3210);
		// Anthropic-style field wins when both are present.
		let both = r#"{"prompt_tokens":10,"cache_read_input_tokens":7,"prompt_tokens_details":{"cached_tokens":3}}"#;
		let usage: super::TokenUsage = serde_json::from_str(both).unwrap();
		assert_eq!(usage.cache_read_input_tokens, 7);
	}

	#[test]
	fn tool_message_carries_name_when_known() {
		// Kimi K3's router accepts a tool message that carries
		// `name` as an alternative to order-matching the preceding
		// assistant tool_call. Our wire must emit it.
		let msgs = vec![
			ChatMessage::Assistant {
				content: None,
				thinking_blocks: vec![],
				tool_calls: vec![ToolCall {
					id: "call_1".into(),
					kind: "function".into(),
					function: FunctionCall {
						name: "bash".into(),
						arguments: "{}".into(),
					},
					extra_content: None,
				}],
			},
			ChatMessage::Tool {
				tool_call_id: "call_1".into(),
				tool_name: Some("bash".into()),
				content: "ok".into(),
				images: vec![],
			},
		];
		let wire = build_wire_messages(&msgs, &[], false, false);
		let v = serde_json::to_value(&wire).unwrap();
		assert_eq!(v[1]["role"], "tool");
		assert_eq!(v[1]["tool_call_id"], "call_1");
		assert_eq!(v[1]["name"], "bash", "tool name must ride the wire for Kimi K3");
	}

	#[test]
	fn reasoning_effort_serializes_only_when_set() {
		// The picker's contract: cleared (None) sends NOTHING —
		// the provider default applies; a set value rides the wire
		// verbatim.
		#[derive(serde::Serialize)]
		struct Wrap {
			#[serde(skip_serializing_if = "Option::is_none")]
			reasoning_effort: Option<String>,
		}
		let cleared = serde_json::to_value(Wrap { reasoning_effort: None }).unwrap();
		assert!(
			cleared.get("reasoning_effort").is_none(),
			"cleared must omit the field: {cleared}"
		);
		let set = serde_json::to_value(Wrap {
			reasoning_effort: Some("xhigh".into()),
		})
		.unwrap();
		assert_eq!(set["reasoning_effort"], "xhigh");
	}

	use super::*;

	#[test]
	fn extract_data_skips_comments_and_keepalives() {
		let event = ": ping\ndata: hello\n";
		assert_eq!(extract_data_lines(event), vec!["hello"]);
	}

	#[test]
	fn normalize_stop_reason_maps_provider_vocabularies() {
		// OpenAI chat-completions values.
		assert_eq!(normalize_stop_reason(Some("stop"), false), "stop");
		assert_eq!(normalize_stop_reason(Some("tool_calls"), false), "toolUse");
		assert_eq!(normalize_stop_reason(Some("length"), false), "length");
		assert_eq!(normalize_stop_reason(Some("content_filter"), false), "error");
		// Anthropic Messages values.
		assert_eq!(normalize_stop_reason(Some("end_turn"), false), "stop");
		assert_eq!(normalize_stop_reason(Some("tool_use"), true), "toolUse");
		assert_eq!(normalize_stop_reason(Some("max_tokens"), false), "length");
		assert_eq!(normalize_stop_reason(Some("refusal"), false), "error");
		// Missing / unrecognised falls back to the structural signal.
		assert_eq!(normalize_stop_reason(None, true), "toolUse");
		assert_eq!(normalize_stop_reason(None, false), "stop");
		assert_eq!(normalize_stop_reason(Some("weird_new_reason"), false), "stop");
	}

	#[test]
	fn hit_output_cap_only_on_a_length_stop() {
		let with = |reason: Option<&str>| AssistantResponse {
			content: Some("partial".into()),
			thinking: None,
			thinking_blocks: Vec::new(),
			tool_calls: Vec::new(),
			usage: None,
			stop_reason: reason.map(str::to_owned),
		};
		assert!(with(Some("length")).hit_output_cap());
		assert!(!with(Some("stop")).hit_output_cap());
		assert!(!with(Some("toolUse")).hit_output_cap());
		// Hand-built fixtures (and providers that omit the field)
		// must not read as truncated.
		assert!(!with(None).hit_output_cap());
	}

	#[test]
	fn extract_data_handles_multi_data_lines() {
		// SSE allows multiple `data:` lines per event; the spec
		// joins them with `\n`. OpenAI doesn't do this in practice,
		// but supporting it is free and prevents a future provider
		// change from breaking us.
		let event = "data: a\ndata: b\n";
		assert_eq!(extract_data_lines(event), vec!["a", "b"]);
	}

	#[test]
	fn finalize_response_drops_empty_buffers() {
		// Some providers emit a "warm-up" tool-call slot that never
		// gets an id or name. Filter it so the chat-history append
		// doesn't carry a phantom call.
		let buf = vec![ToolCallBuffer::default()];
		let resp = finalize_response(String::new(), String::new(), buf, Vec::new(), None, None);
		assert!(resp.tool_calls.is_empty());
		assert!(resp.content.is_none());
		assert!(resp.thinking.is_none());
	}

	#[test]
	fn stream_chunk_parses_explicit_nulls_for_array_fields() {
		// DeepInfra (and likely others) serialize "no value" as an
		// explicit `null` rather than omitting the field. Without
		// the `null_or_missing_as_default` deserializer this chunk
		// rejects with "invalid type: null, expected a sequence"
		// and the stream dies mid-token. Pin the behaviour.
		let raw = r#"{
			"choices": [{
				"delta": {
					"role": "assistant",
					"content": "",
					"reasoning_content": null,
					"tool_calls": null
				},
				"finish_reason": null
			}]
		}"#;
		let chunk: StreamChunk = serde_json::from_str(raw).expect("parses with explicit nulls");
		assert_eq!(chunk.choices.len(), 1);
		assert!(chunk.choices[0].delta.tool_calls.is_empty());

		// A `choices: null` chunk (some providers emit one as the
		// final usage-only frame) also has to round-trip.
		let usage_chunk = r#"{"choices": null, "usage": {"prompt_tokens": 1, "completion_tokens": 2, "total_tokens": 3}}"#;
		let chunk: StreamChunk = serde_json::from_str(usage_chunk).expect("parses choices: null");
		assert!(chunk.choices.is_empty());
		assert!(chunk.usage.is_some());
	}

	#[test]
	fn accumulate_chunk_concatenates_arguments() {
		// Realistic streaming sequence: id + name in chunk 1,
		// arguments split across two chunks.
		let chunks = [
			r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_x","type":"function","function":{"name":"read_file","arguments":""}}]}}]}"#,
			r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"{\"path\":\""}}]}}]}"#,
			r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"foo.rs\"}"}}]}}]}"#,
		];
		let mut content = String::new();
		let mut thinking = String::new();
		let mut tcs = Vec::new();
		for raw in chunks {
			let chunk: StreamChunk = serde_json::from_str(raw).unwrap();
			accumulate_chunk(&chunk, &mut content, &mut thinking, &mut tcs, &mut Vec::new());
		}
		let resp = finalize_response(content, thinking, tcs, Vec::new(), None, None);
		assert_eq!(resp.tool_calls.len(), 1);
		assert_eq!(resp.tool_calls[0].id, "call_x");
		assert_eq!(resp.tool_calls[0].function.name, "read_file");
		assert_eq!(resp.tool_calls[0].function.arguments, r#"{"path":"foo.rs"}"#);
	}

	#[test]
	fn openrouter_reasoning_details_merge_and_go_back_on_openrouter_only() {
		let chunks = [
			r#"{"choices":[{"delta":{"reasoning":"Look","reasoning_details":[{"type":"reasoning.text","text":"Look","index":0,"format":"google-gemini-v1"}]}}]}"#,
			r#"{"choices":[{"delta":{"reasoning":" first.","reasoning_details":[{"type":"reasoning.text","text":" first.","index":0,"signature":null}]}}]}"#,
			r#"{"choices":[{"delta":{"reasoning_details":[{"type":"reasoning.encrypted","data":"sig==","index":1,"format":"google-gemini-v1"}],"tool_calls":[{"index":0,"id":"c1","type":"function","function":{"name":"read_file","arguments":"{}"}}]}}]}"#,
		];
		let mut content = String::new();
		let mut thinking = String::new();
		let mut tcs = Vec::new();
		let mut details = Vec::new();
		for raw in chunks {
			let chunk: StreamChunk = serde_json::from_str(raw).unwrap();
			accumulate_chunk(&chunk, &mut content, &mut thinking, &mut tcs, &mut details);
		}
		let resp = finalize_response(content, thinking, tcs, details, None, None);
		assert_eq!(resp.thinking.as_deref(), Some("Look first."));
		let ThinkingBlock::ReasoningDetails { items } = &resp.thinking_blocks[0] else {
			panic!("expected reasoning details, got {:?}", resp.thinking_blocks);
		};
		assert_eq!(items.len(), 2);
		assert_eq!(items[0]["text"], "Look first.");
		assert_eq!(items[0]["format"], "google-gemini-v1");
		assert_eq!(items[1]["data"], "sig==");

		let messages = vec![ChatMessage::Assistant {
			content: None,
			thinking_blocks: resp.thinking_blocks.clone(),
			tool_calls: resp.tool_calls.clone(),
		}];
		let sent = serde_json::to_value(build_wire_messages(&messages, &[], true, true)).unwrap();
		assert_eq!(sent[0]["reasoning_details"][1]["data"], "sig==");
		let elsewhere = serde_json::to_value(build_wire_messages(&messages, &[], true, false)).unwrap();
		assert!(elsewhere[0].get("reasoning_details").is_none());
	}

	#[test]
	fn a_gemini_thought_signature_goes_back_with_its_call() {
		let chunks = [
			r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1","type":"function","function":{"name":"read_file","arguments":"{}"},"extra_content":{"google":{"thought_signature":"sig=="}}}]}}]}"#,
			r#"{"choices":[{"delta":{"tool_calls":[{"index":1,"id":"c2","type":"function","function":{"name":"grep","arguments":"{}"}}]}}]}"#,
		];
		let mut content = String::new();
		let mut thinking = String::new();
		let mut tcs = Vec::new();
		for raw in chunks {
			let chunk: StreamChunk = serde_json::from_str(raw).unwrap();
			accumulate_chunk(&chunk, &mut content, &mut thinking, &mut tcs, &mut Vec::new());
		}
		let resp = finalize_response(content, thinking, tcs, Vec::new(), None, None);
		let wire = serde_json::to_value(&resp.tool_calls).unwrap();
		assert_eq!(wire[0]["extra_content"]["google"]["thought_signature"], "sig==");
		// Only the call it came with: the next one carries nothing.
		assert!(wire[1].get("extra_content").is_none());
	}

	#[test]
	fn parallel_calls_sharing_an_index_stay_separate() {
		// Gemini's OpenAI-compatible stream sends each parallel call
		// whole, all at index 0 (or with no index at all).
		let chunks = [
			r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1","type":"function","function":{"name":"bash","arguments":"{\"cmd\":\"a\"}"}}]}}]}"#,
			r#"{"choices":[{"delta":{"tool_calls":[{"id":"c2","type":"function","function":{"name":"bash","arguments":"{\"cmd\":\"b\"}"}}]}}]}"#,
		];
		let mut tcs = Vec::new();
		for raw in chunks {
			let chunk: StreamChunk = serde_json::from_str(raw).unwrap();
			accumulate_chunk(
				&chunk,
				&mut String::new(),
				&mut String::new(),
				&mut tcs,
				&mut Vec::new(),
			);
		}
		let resp = finalize_response(String::new(), String::new(), tcs, Vec::new(), None, None);
		let calls: Vec<_> = resp
			.tool_calls
			.iter()
			.map(|c| (c.id.as_str(), c.function.arguments.as_str()))
			.collect();
		assert_eq!(calls, [("c1", r#"{"cmd":"a"}"#), ("c2", r#"{"cmd":"b"}"#)]);
	}

	#[test]
	fn accumulate_chunk_set_once_for_id_and_name_when_provider_re_emits() {
		// Some providers routed through HF Inference re-send the
		// full `id` (and sometimes `name`) on every delta chunk for
		// idempotence, not just the first. A naive `push_str`
		// accumulator concatenates them and ships >100 KB tool-call
		// ids back to the model on the next iteration — confirmed
		// in the field on real sessions. Pin the set-once
		// behaviour: id, type, and name overwrite; only arguments
		// accumulate.
		let id_chunk = r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_x","type":"function","function":{"name":"write_file","arguments":""}}]}}]}"#;
		let arg_chunk_with_id = r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_x","type":"function","function":{"name":"write_file","arguments":"a"}}]}}]}"#;
		let mut content = String::new();
		let mut thinking = String::new();
		let mut tcs = Vec::new();
		// One initial chunk plus a thousand follow-up chunks each
		// re-emitting the full id/name alongside one byte of args.
		let chunk: StreamChunk = serde_json::from_str(id_chunk).unwrap();
		accumulate_chunk(&chunk, &mut content, &mut thinking, &mut tcs, &mut Vec::new());
		for _ in 0..1000 {
			let chunk: StreamChunk = serde_json::from_str(arg_chunk_with_id).unwrap();
			accumulate_chunk(&chunk, &mut content, &mut thinking, &mut tcs, &mut Vec::new());
		}
		let resp = finalize_response(content, thinking, tcs, Vec::new(), None, None);
		assert_eq!(resp.tool_calls.len(), 1);
		assert_eq!(
			resp.tool_calls[0].id, "call_x",
			"id must not concatenate across re-emits"
		);
		assert_eq!(
			resp.tool_calls[0].function.name, "write_file",
			"name must not concatenate across re-emits"
		);
		assert_eq!(
			resp.tool_calls[0].kind, "function",
			"type must not concatenate across re-emits"
		);
		assert_eq!(
			resp.tool_calls[0].function.arguments.len(),
			1000,
			"arguments is the only field that should accumulate"
		);
	}

	#[test]
	fn accumulate_chunk_collects_reasoning_under_either_field_name() {
		// Some providers emit `reasoning_content` (DeepSeek, Qwen),
		// others use `reasoning`. We accept both; concatenation
		// order follows wire order.
		let chunks = [
			r#"{"choices":[{"delta":{"reasoning_content":"Let me think. "}}]}"#,
			r#"{"choices":[{"delta":{"reasoning":"Maybe a "}}]}"#,
			r#"{"choices":[{"delta":{"reasoning_content":"plan helps."}}]}"#,
			r#"{"choices":[{"delta":{"content":"Hello"}}]}"#,
		];
		let mut content = String::new();
		let mut thinking = String::new();
		let mut tcs = Vec::new();
		for raw in chunks {
			let chunk: StreamChunk = serde_json::from_str(raw).unwrap();
			accumulate_chunk(&chunk, &mut content, &mut thinking, &mut tcs, &mut Vec::new());
		}
		let resp = finalize_response(content, thinking, tcs, Vec::new(), None, None);
		assert_eq!(resp.content.as_deref(), Some("Hello"));
		assert_eq!(resp.thinking.as_deref(), Some("Let me think. Maybe a plan helps."));
	}

	#[test]
	fn assistant_response_message_form_accepts_reasoning_alias() {
		// Non-streaming response shape: the underlying provider
		// can return reasoning under either field name, and we
		// must round-trip it as `thinking`.
		let raw = r#"{"content":"hi","reasoning_content":"thought trail"}"#;
		let resp: AssistantResponse = serde_json::from_str(raw).unwrap();
		assert_eq!(resp.content.as_deref(), Some("hi"));
		assert_eq!(resp.thinking.as_deref(), Some("thought trail"));
	}

	#[test]
	fn cache_breakpoints_empty_for_non_openrouter_route() {
		// HF route → no caching, regardless of model id.
		let route = ResolvedRoute {
			base_url: "https://router.huggingface.co/v1".into(),
			auth_token: None,
			bill_to: None,
			kind: RouteKind::HuggingFace,
			provider_id: None,
		};
		let messages = vec![ChatMessage::System { content: "sys".into() }, ChatMessage::user("hi")];
		assert!(cache_breakpoint_indexes(&messages, &route, "anthropic/claude-sonnet-4.5").is_empty());

		// Custom (non-OpenRouter, non-Anthropic) route → no caching
		// either, even if the slug happens to start with
		// `anthropic/`. The Anthropic-native variant takes a
		// completely separate code path; it doesn't run through
		// `cache_breakpoint_indexes` at all.
		let route = ResolvedRoute {
			base_url: "https://example.com/v1".into(),
			auth_token: None,
			bill_to: None,
			kind: RouteKind::Custom,
			provider_id: None,
		};
		assert!(cache_breakpoint_indexes(&messages, &route, "anthropic/claude-sonnet-4.5").is_empty());

		// OpenRouter with a non-Anthropic slug → no caching.
		let route = ResolvedRoute {
			base_url: "https://openrouter.ai/api/v1".into(),
			auth_token: None,
			bill_to: None,
			kind: RouteKind::OpenRouter,
			provider_id: None,
		};
		assert!(cache_breakpoint_indexes(&messages, &route, "openai/gpt-4o").is_empty());
	}

	#[test]
	fn cache_breakpoints_marks_system_and_last_non_assistant() {
		let route = ResolvedRoute {
			base_url: "https://openrouter.ai/api/v1".into(),
			auth_token: None,
			bill_to: None,
			kind: RouteKind::OpenRouter,
			provider_id: None,
		};
		let model = "anthropic/claude-sonnet-4.5";

		// Just a system prompt: only index 0 marked.
		let messages = vec![ChatMessage::System { content: "sys".into() }];
		assert_eq!(cache_breakpoint_indexes(&messages, &route, model), vec![0]);

		// System + user: both marked.
		let messages = vec![ChatMessage::System { content: "sys".into() }, ChatMessage::user("hi")];
		assert_eq!(cache_breakpoint_indexes(&messages, &route, model), vec![0, 1]);

		// System + user + assistant (with tool calls, empty content):
		// last is assistant → walk back to user at index 1.
		let messages = vec![
			ChatMessage::System { content: "sys".into() },
			ChatMessage::user("hi"),
			ChatMessage::Assistant {
				content: None,
				thinking_blocks: Vec::new(),
				tool_calls: vec![ToolCall {
					id: "call_1".into(),
					kind: "function".into(),
					function: FunctionCall {
						name: "ls".into(),
						arguments: "{}".into(),
					},
					extra_content: None,
				}],
			},
		];
		assert_eq!(cache_breakpoint_indexes(&messages, &route, model), vec![0, 1]);

		// System + user + assistant + tool: anchor on the tool
		// (index 3), the most up-to-date stable prefix for next call.
		let messages = vec![
			ChatMessage::System { content: "sys".into() },
			ChatMessage::user("hi"),
			ChatMessage::Assistant {
				content: None,
				thinking_blocks: Vec::new(),
				tool_calls: vec![ToolCall {
					id: "call_1".into(),
					kind: "function".into(),
					function: FunctionCall {
						name: "ls".into(),
						arguments: "{}".into(),
					},
					extra_content: None,
				}],
			},
			ChatMessage::Tool {
				tool_call_id: "call_1".into(),
				tool_name: None,
				content: "/etc /var".into(),
				images: Vec::new(),
			},
		];
		assert_eq!(cache_breakpoint_indexes(&messages, &route, model), vec![0, 3]);
	}

	#[test]
	fn wire_messages_no_cache_serialises_as_string_content() {
		// The cheap-path is the load-bearing case: every non-Anthropic
		// request has to come out byte-for-byte the same as the
		// pre-caching wire shape, otherwise we'd break every provider
		// that doesn't expect blocks-form content.
		let messages = vec![
			ChatMessage::System { content: "sys".into() },
			ChatMessage::user("hi"),
			ChatMessage::Tool {
				tool_call_id: "call_1".into(),
				tool_name: None,
				content: "ok".into(),
				images: Vec::new(),
			},
		];
		let wire = build_wire_messages(&messages, &[], true, false);
		let json = serde_json::to_string(&wire).unwrap();
		assert!(json.contains(r#"{"role":"system","content":"sys"}"#));
		assert!(json.contains(r#"{"role":"user","content":"hi"}"#));
		assert!(json.contains(r#"{"role":"tool","tool_call_id":"call_1","content":"ok"}"#));
		// Crucial regression guard: no `cache_control` and no
		// blocks-array shape leaked when caching is off.
		assert!(!json.contains("cache_control"));
		assert!(!json.contains(r#""type":"text""#));
	}

	#[test]
	fn wire_messages_with_cache_emits_blocks_only_on_marked_indexes() {
		let messages = vec![
			ChatMessage::System { content: "sys".into() },
			ChatMessage::user("hi"),
			ChatMessage::Tool {
				tool_call_id: "call_1".into(),
				tool_name: None,
				content: "ok".into(),
				images: Vec::new(),
			},
		];
		// Mark system + tool (typical 2-breakpoint placement for
		// an in-flight turn). User in between stays string-form.
		let wire = build_wire_messages(&messages, &[0, 2], true, false);
		let json = serde_json::to_string(&wire).unwrap();
		assert!(json
			.contains(r#"{"role":"system","content":[{"type":"text","text":"sys","cache_control":{"type":"ephemeral"}}]}"#));
		// User remains string content (not in `cached_indexes`).
		assert!(json.contains(r#"{"role":"user","content":"hi"}"#));
		// Tool gets the blocks shape with cache_control on the
		// single text block; tool_call_id is preserved.
		assert!(json.contains(
			r#"{"role":"tool","tool_call_id":"call_1","content":[{"type":"text","text":"ok","cache_control":{"type":"ephemeral"}}]}"#
		));
	}

	#[test]
	fn wire_tool_with_images_hoists_them_into_a_user_message() {
		// Strict OpenAI-compat backends (deepinfra behind the HF
		// router) 422 a content-parts array on a `tool` message —
		// tool content must stay a string; pixels ride in a
		// synthetic user message right after the tool run.
		let messages = vec![ChatMessage::Tool {
			tool_call_id: "call_1".into(),
			tool_name: None,
			content: "[image file — image/png, attached]".into(),
			images: vec![ImageAttachment {
				data_url: "data:image/png;base64,QUJD".into(),
				mime: "image/png".into(),
			}],
		}];
		let wire = build_wire_messages(&messages, &[], true, false);
		let json = serde_json::to_string(&wire).unwrap();
		assert!(json.contains(r#"{"role":"tool","tool_call_id":"call_1","content":"[image file — image/png, attached]"}"#));
		assert!(json.contains(&format!(
			r#"{{"role":"user","content":[{{"type":"text","text":"{TOOL_IMAGES_PREAMBLE}"}},{{"type":"image_url","image_url":{{"url":"data:image/png;base64,QUJD"}}}}]}}"#
		)));
	}

	#[test]
	fn wire_parallel_tool_images_hoist_after_the_whole_run() {
		// Two tool results answering one assistant turn: the
		// synthetic user message must come after both, never
		// between them — OpenAI-compat validators require tool
		// messages to directly follow the tool-calling assistant.
		let tool = |id: &str, url: &str| ChatMessage::Tool {
			tool_call_id: id.into(),
			tool_name: None,
			content: "ok".into(),
			images: vec![ImageAttachment {
				data_url: url.into(),
				mime: "image/png".into(),
			}],
		};
		let messages = vec![
			tool("c1", "data:image/png;base64,AAAA"),
			tool("c2", "data:image/png;base64,BBBB"),
			ChatMessage::user("next"),
		];
		let wire = build_wire_messages(&messages, &[], true, false);
		let json = serde_json::to_string(&wire).unwrap();
		let hoisted = json.find(TOOL_IMAGES_PREAMBLE).unwrap();
		assert!(json.find(r#""tool_call_id":"c1""#).unwrap() < hoisted);
		assert!(json.find(r#""tool_call_id":"c2""#).unwrap() < hoisted);
		assert!(hoisted < json.find(r#""content":"next""#).unwrap());
		// Both images land in the single hoisted message.
		assert_eq!(json.matches(TOOL_IMAGES_PREAMBLE).count(), 1);
		assert!(json.contains("AAAA") && json.contains("BBBB"));
	}

	#[test]
	fn wire_user_with_images_emits_blocks_with_image_url() {
		let messages = vec![
			ChatMessage::System { content: "sys".into() },
			ChatMessage::User {
				content: "what's in this".into(),
				images: vec![ImageAttachment {
					data_url: "data:image/png;base64,AAAA".into(),
					mime: "image/png".into(),
				}],
			},
		];
		let wire = build_wire_messages(&messages, &[], true, false);
		let json = serde_json::to_string(&wire).unwrap();
		assert!(json.contains(r#"{"role":"system","content":"sys"}"#));
		assert!(json.contains(
			r#""role":"user","content":[{"type":"text","text":"what's in this"},{"type":"image_url","image_url":{"url":"data:image/png;base64,AAAA"}}]"#
		));
	}

	#[test]
	fn wire_user_with_images_and_cache_marks_text_block_only() {
		let messages = vec![ChatMessage::User {
			content: "hi".into(),
			images: vec![ImageAttachment {
				data_url: "data:image/jpeg;base64,BBBB".into(),
				mime: "image/jpeg".into(),
			}],
		}];
		let wire = build_wire_messages(&messages, &[0], true, false);
		let json = serde_json::to_string(&wire).unwrap();
		assert!(json.contains(r#""type":"text","text":"hi","cache_control":{"type":"ephemeral"}"#));
		assert!(json.contains(r#""type":"image_url","image_url":{"url":"data:image/jpeg;base64,BBBB"}"#));
	}

	#[test]
	fn wire_strips_images_to_text_notes_for_non_vision_models() {
		// A session with screenshots in history must stay usable
		// after switching to a text-only model: every image block
		// (user attachment or tool result) degrades to the omission
		// note instead of 400-ing the whole request.
		let messages = vec![
			ChatMessage::User {
				content: "look".into(),
				images: vec![ImageAttachment {
					data_url: "data:image/png;base64,AAAA".into(),
					mime: "image/png".into(),
				}],
			},
			ChatMessage::Tool {
				tool_call_id: "c1".into(),
				tool_name: None,
				content: "screenshot taken".into(),
				images: vec![ImageAttachment {
					data_url: "data:image/webp;base64,BBBB".into(),
					mime: "image/webp".into(),
				}],
			},
		];
		let wire = build_wire_messages(&messages, &[], false, false);
		let json = serde_json::to_string(&wire).unwrap();
		assert!(!json.contains("image_url"));
		assert!(!json.contains("AAAA"));
		assert!(!json.contains("BBBB"));
		assert_eq!(json.matches(IMAGE_OMITTED_NOTE).count(), 2);
		// The tool message itself stays string-content; its omission
		// note rides in the hoisted user message.
		assert!(json.contains(r#"{"role":"tool","tool_call_id":"c1","content":"screenshot taken"}"#));
	}

	#[test]
	fn wire_user_no_images_no_cache_keeps_string_content() {
		// Regression guard: adding the images field must not
		// change the cheap path's wire shape — every router with
		// a prefix cache keyed on the literal request bytes
		// would otherwise miss on the next turn.
		let messages = vec![ChatMessage::User {
			content: "hi".into(),
			images: Vec::new(),
		}];
		let wire = build_wire_messages(&messages, &[], true, false);
		let json = serde_json::to_string(&wire).unwrap();
		assert_eq!(json, r#"[{"role":"user","content":"hi"}]"#);
	}

	#[test]
	fn wire_repairs_broken_tool_call_arguments_to_valid_json() {
		// The HF router validates `tool_calls[].function.arguments` as
		// JSON on replayed history and 400s the whole request on the
		// first invalid blob ("Invalid JSON in tool call arguments") —
		// a truncated `write_file` would otherwise kill every
		// subsequent round-trip of the session. The broken blob is
		// already answered by a refusal tool result; on the wire it
		// only needs to be well-formed, so it degrades to `{}`.
		// Valid sibling calls in the same assistant turn replay
		// untouched, and the ids survive so the tool results stay
		// paired.
		let messages = vec![ChatMessage::Assistant {
			content: None,
			thinking_blocks: Vec::new(),
			tool_calls: vec![
				ToolCall {
					id: "call_broken".into(),
					kind: "function".into(),
					function: FunctionCall {
						name: "write_file".into(),
						arguments: r#"{"path":"/a","content":"trunc"#.into(),
					},
					extra_content: None,
				},
				ToolCall {
					id: "call_ok".into(),
					kind: "function".into(),
					function: FunctionCall {
						name: "read_file".into(),
						arguments: r#"{"path":"/b"}"#.into(),
					},
					extra_content: None,
				},
			],
		}];
		let wire = build_wire_messages(&messages, &[], true, false);
		let json = serde_json::to_string(&wire).unwrap();
		assert!(!json.contains("trunc"));
		assert!(json.contains(r#""id":"call_broken""#));
		assert!(json.contains(r#""arguments":"{}""#));
		assert!(json.contains(r#""id":"call_ok""#));
		assert!(json.contains(r#""arguments":"{\"path\":\"/b\"}""#));
	}

	#[test]
	fn wire_valid_tool_call_arguments_replay_byte_identical() {
		// Regression guard: the repair path must never touch a
		// healthy session — routers prefix-cache on the literal
		// request bytes, and a spurious re-encode (even a
		// semantically equal one) would miss every cache.
		let messages = vec![ChatMessage::Assistant {
			content: Some("running it".into()),
			thinking_blocks: Vec::new(),
			tool_calls: vec![ToolCall {
				id: "call_1".into(),
				kind: "function".into(),
				function: FunctionCall {
					name: "read_file".into(),
					arguments: r#"{"path":"/a"}"#.into(),
				},
				extra_content: None,
			}],
		}];
		let wire = build_wire_messages(&messages, &[], true, false);
		let json = serde_json::to_string(&wire).unwrap();
		assert_eq!(
			json,
			r#"[{"role":"assistant","content":"running it","tool_calls":[{"id":"call_1","type":"function","function":{"name":"read_file","arguments":"{\"path\":\"/a\"}"}}]}]"#
		);
	}

	#[test]
	fn wire_leaves_out_an_assistant_turn_with_nothing_to_send() {
		// A model that answered in its reasoning field alone (seen with
		// an open model behind the HF router): kept in the session,
		// but on this wire it has no content, no reasoning and no
		// tool calls, which a strict provider rejects outright.
		let user = |text: &str| ChatMessage::User {
			content: text.into(),
			images: Vec::new(),
		};
		let assistant = |content: Option<&str>, tool_calls: Vec<ToolCall>| ChatMessage::Assistant {
			content: content.map(Into::into),
			thinking_blocks: Vec::new(),
			tool_calls,
		};
		let call = ToolCall {
			id: "call_1".into(),
			kind: "function".into(),
			function: FunctionCall {
				name: "task_steer".into(),
				arguments: "{}".into(),
			},
			extra_content: None,
		};
		let messages = vec![
			user("first"),
			assistant(None, vec![call]),
			ChatMessage::Tool {
				tool_call_id: "call_1".into(),
				tool_name: None,
				content: "ok".into(),
				images: Vec::new(),
			},
			assistant(None, Vec::new()),
			assistant(Some("  \n"), Vec::new()),
			user("a sub-agent report"),
			assistant(Some("an answer"), Vec::new()),
		];
		let wire = serde_json::to_value(build_wire_messages(&messages, &[], true, false)).unwrap();
		let shape: Vec<(&str, bool)> = wire
			.as_array()
			.unwrap()
			.iter()
			.map(|message| (message["role"].as_str().unwrap(), message.get("tool_calls").is_some()))
			.collect();
		assert_eq!(
			shape,
			[
				("user", false),
				("assistant", true),
				("tool", false),
				("user", false),
				("assistant", false)
			]
		);
		assert_eq!(wire[4]["content"], "an answer");
	}

	#[test]
	fn token_usage_accepts_anthropic_cache_fields() {
		// OpenRouter streams these alongside the usual prompt /
		// completion / total when the request had cache_control
		// markers. We have to parse them or the breakdown goes
		// silently to zero in the tooltip.
		let raw = r#"{"prompt_tokens":4000,"completion_tokens":200,"total_tokens":4200,"cache_read_input_tokens":3500,"cache_creation_input_tokens":480}"#;
		// (OpenAI-style `prompt_tokens_details.cached_tokens` is
		// covered by `openai_style_cached_tokens_fold_into_cache_read`.)
		let usage: TokenUsage = serde_json::from_str(raw).unwrap();
		assert_eq!(usage.prompt_tokens, 4000);
		assert_eq!(usage.cache_read_input_tokens, 3500);
		assert_eq!(usage.cache_creation_input_tokens, 480);

		// Providers that don't emit the fields parse as zero;
		// the runner emits 0 to the panel, which the tooltip
		// then suppresses entirely.
		let raw = r#"{"prompt_tokens":100,"completion_tokens":50,"total_tokens":150}"#;
		let usage: TokenUsage = serde_json::from_str(raw).unwrap();
		assert_eq!(usage.cache_read_input_tokens, 0);
		assert_eq!(usage.cache_creation_input_tokens, 0);
	}

	#[test]
	fn rate_limit_delay_doubles_from_2s_and_caps_at_2min() {
		use std::time::Duration;
		let schedule: Vec<u64> = (0..RATE_LIMIT_MAX_RETRIES)
			.map(|attempt| rate_limit_delay(attempt, None).as_secs())
			.collect();
		assert_eq!(schedule, vec![2, 4, 8, 16, 32, 64, 120]);
		// A longer provider-requested wait wins over the schedule…
		assert_eq!(rate_limit_delay(0, Some(Duration::from_secs(30))).as_secs(), 30);
		// …a shorter one doesn't shrink the backoff…
		assert_eq!(rate_limit_delay(3, Some(Duration::from_secs(1))).as_secs(), 16);
		// …and nothing exceeds the 2 min ceiling.
		assert_eq!(rate_limit_delay(0, Some(Duration::from_secs(900))).as_secs(), 120);
		assert_eq!(rate_limit_delay(60, None).as_secs(), 120);
	}

	#[test]
	fn find_event_boundary_handles_lf_and_crlf() {
		assert!(find_event_boundary(b"data: x\n\nrest").is_some());
		assert!(find_event_boundary(b"data: x\r\n\r\nrest").is_some());
		assert!(find_event_boundary(b"data: x\n").is_none());
	}
	#[test]
	fn a_413_names_its_byte_cap() {
		let openrouter =
			r#"{"error":{"message":"Request body exceeds the maximum allowed size of 8388608 bytes","code":413}}"#;
		assert_eq!(stated_cap(openrouter), Some(8_388_608));
		assert_eq!(stated_cap("request entity too large"), None);
		assert_eq!(stated_cap("maximum allowed size of 12 MB"), None);
	}
}
