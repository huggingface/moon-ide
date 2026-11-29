//! Encoding for image attachments — the one place that turns
//! captured pixels into the `data:` URL the wire carries.
//!
//! Screenshots reach us as PNG (playwright, MCP servers, OS capture
//! shortcuts) and PNG is the worst case for request size: flat UI
//! colour compresses well, but lossless WebP of the same pixels is
//! another ~40% smaller. That ratio is worth a C dependency because
//! an image is re-sent on *every* round-trip for the rest of the
//! session — a screenshot's bytes are paid once per turn, not once
//! — and because the HF router caps a request body at 5 MiB
//! (ADR 0049). Re-encoding at capture is also the only shrink that
//! leaves prompt caching alone: the bytes are settled before they
//! enter the history, so nothing has to rewrite the prefix later.
//!
//! Measured over a 21-screenshot session (1440x900 playwright
//! frames, 5.03 MB of base64): lossless WebP at `method = 4` landed
//! 2.85 MB at 0.22 s/frame, pixel-identical. JPEG is not an option
//! — q95 came out *larger* than the source PNG (flat colour is
//! JPEG's worst case) and lower qualities blur exactly the small
//! text and 1px borders a UI review is looking at. A 256-colour
//! palette is smaller still, but it bands gradients and shadows,
//! which is the same objection.

use std::collections::HashSet;
use std::hash::{Hash, Hasher};

use base64::Engine;

use crate::inference::{ChatMessage, ImageAttachment};

/// libwebp effort knob: 0 (fast, weak) … 6 (slow, strong). Over the
/// sample above, 4 produced 2.14 MB of WebP against 6's 1.83 MB —
/// 85% of the win for a seventh of the CPU (0.22 s vs 1.6 s per
/// frame). Capture happens while the user waits, so 4 it is.
const WEBP_METHOD: i32 = 4;

/// Transport format for re-encoded attachments. Lossless WebP: it
/// shaves ~43% off a screenshot's base64 and Anthropic / OpenAI /
/// Gemini / most vLLM servers decode it fine. The one holdout is
/// strict vision loaders (Kimi K3 via the HF router), which reject a
/// lossless WebP with "cannot identify image file" and 400 the whole
/// request. We keep the saving anyway and recover at send time: a
/// 400 that names an image decode problem downconverts the latest
/// WebP back to PNG and retries once (see [`downconvert_latest_webp`]
/// and the runner's turn loop).
const REENCODE_TO: Option<&str> = Some("image/webp");

const PNG_MIME: &str = "image/png";

/// Longest edge, in pixels, an attachment may have (ADR 0099).
/// Anthropic rejects the *whole* request once it carries more than
/// 20 images and any one of them exceeds 2000 px on a side, so a
/// single HiDPI screenshot poisons every later turn of a long
/// session. Vision models downscale to ~1568 px internally anyway.
const MAX_EDGE: u32 = 2000;

/// Build an attachment from raw image bytes: downscale anything
/// over [`MAX_EDGE`], then re-encode PNG sources as lossless WebP
/// when that comes out smaller.
///
/// CPU-bound (~0.2 s for a 1440x900 frame): call it from
/// [`tokio::task::spawn_blocking`], not straight off an async task.
pub(crate) fn attachment_from_bytes(bytes: &[u8], mime: &str) -> ImageAttachment {
	let fitted = fit_to_max_edge(bytes, mime);
	let (bytes, mime) = match &fitted {
		Some((fitted_bytes, fitted_mime)) => (fitted_bytes.as_slice(), *fitted_mime),
		None => (bytes, mime),
	};
	let shrunk = shrink(bytes, mime);
	let (payload, mime) = match (shrunk.as_deref(), REENCODE_TO) {
		(Some(webp), Some(webp_mime)) => (webp, webp_mime),
		_ => (bytes, mime),
	};
	to_attachment(payload, mime)
}

/// Downscale an attachment already in `data:` URL form if it is
/// over [`MAX_EDGE`], leaving the format alone otherwise. Used on
/// session reload, so histories captured before the cap existed
/// stop 400ing; the JSONL keeps the original pixels.
pub(crate) fn fit_attachment(attachment: ImageAttachment) -> ImageAttachment {
	let Some((_, payload)) = attachment.data_url.split_once(";base64,") else {
		return attachment;
	};
	// Reload and session search run this over every stored image;
	// the header alone usually settles it without decoding megabytes.
	let head = &payload[..payload.len().min(HEADER_PROBE_CHARS)];
	let probed = base64::engine::general_purpose::STANDARD
		.decode(head)
		.ok()
		.and_then(|head_bytes| dimensions(&head_bytes, &attachment.mime));
	if probed.is_some_and(|(width, height)| width.max(height) <= MAX_EDGE) {
		return attachment;
	}
	let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(payload) else {
		return attachment;
	};
	let Some((fitted, mime)) = fit_to_max_edge(&bytes, &attachment.mime) else {
		return attachment;
	};
	to_attachment(&fitted, mime)
}

/// Base64 prefix (a multiple of 4) decoded to probe dimensions: PNG
/// and WebP put them in the first 30 bytes, JPEG after its EXIF/APP
/// segments, which 3 kB covers for screenshots.
const HEADER_PROBE_CHARS: usize = 4096;

fn dimensions(bytes: &[u8], mime: &str) -> Option<(u32, u32)> {
	let format = image::ImageFormat::from_mime_type(mime)?;
	image::ImageReader::with_format(std::io::Cursor::new(bytes), format)
		.into_dimensions()
		.ok()
}

fn to_attachment(payload: &[u8], mime: &str) -> ImageAttachment {
	ImageAttachment {
		data_url: format!(
			"data:{mime};base64,{}",
			base64::engine::general_purpose::STANDARD.encode(payload)
		),
		mime: mime.to_string(),
	}
}

/// `Some((bytes, mime))` when the image decodes and its longest edge
/// exceeds [`MAX_EDGE`]: resized to fit, aspect preserved. JPEG stays
/// JPEG (a photo re-encoded losslessly would balloon); everything
/// else comes out as PNG, which [`shrink`] then turns into WebP on
/// the capture path.
fn fit_to_max_edge(bytes: &[u8], mime: &str) -> Option<(Vec<u8>, &'static str)> {
	let format = image::ImageFormat::from_mime_type(mime)?;
	let (width, height) = dimensions(bytes, mime)?;
	if width.max(height) <= MAX_EDGE {
		return None;
	}
	let resized = image::load_from_memory_with_format(bytes, format).ok()?.resize(
		MAX_EDGE,
		MAX_EDGE,
		image::imageops::FilterType::Lanczos3,
	);
	tracing::debug!(width, height, "downscaled oversized image attachment");
	let mut out = Vec::new();
	if format == image::ImageFormat::Jpeg {
		let encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 90);
		image::DynamicImage::ImageRgb8(resized.into_rgb8())
			.write_with_encoder(encoder)
			.ok()?;
		return Some((out, "image/jpeg"));
	}
	resized
		.write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png)
		.ok()?;
	Some((out, PNG_MIME))
}

/// Same, for a payload that already arrived base64-encoded (MCP
/// `image` blocks, pasted composer attachments). A payload we can't
/// decode rides on verbatim — the provider may still make sense of
/// it, and dropping the image the user is asking about would be a
/// worse failure than sending bytes we couldn't inspect.
pub(crate) fn attachment_from_base64(data: &str, mime: &str) -> ImageAttachment {
	let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(data) else {
		return ImageAttachment {
			data_url: format!("data:{mime};base64,{data}"),
			mime: mime.to_string(),
		};
	};
	attachment_from_bytes(&bytes, mime)
}

/// Re-encode an attachment that's already in `data:` URL form,
/// passing it through untouched when it isn't base64.
pub(crate) fn reencode(attachment: ImageAttachment) -> ImageAttachment {
	let Some((_, payload)) = attachment.data_url.split_once(";base64,") else {
		return attachment;
	};
	attachment_from_base64(payload, &attachment.mime)
}

/// Re-encode a batch off the async runtime. Empty in, empty out
/// without touching the thread pool.
pub(crate) async fn reencode_all(attachments: Vec<ImageAttachment>) -> Vec<ImageAttachment> {
	let mut out = Vec::with_capacity(attachments.len());
	for attachment in attachments {
		let before = attachment.data_url.len();
		// The clone is the fallback if the encode task dies: losing
		// a screenshot the user is asking about is worse than a
		// memcpy.
		let fallback = attachment.clone();
		let encoded = tokio::task::spawn_blocking(move || reencode(attachment))
			.await
			.unwrap_or_else(|err| {
				tracing::warn!(error = %err, "image re-encode task died; keeping the attachment verbatim");
				fallback
			});
		if encoded.data_url.len() < before {
			tracing::debug!(
				before,
				after = encoded.data_url.len(),
				"re-encoded image attachment as lossless webp"
			);
		}
		out.push(encoded);
	}
	out
}

/// Limits on what the wire carries, in both bytes and attachments.
///
/// `ceiling` / `floor`: base64 bytes. The HF router rejects a request
/// body over 5 MiB (moon-landing's `express.json({ limit: "5MB" })`),
/// and everything else in a long session — tool output, source files,
/// the system prompt, tool definitions — is bounded by compaction at
/// 80% of the context window, so roughly 1 MB of text. Images get the
/// rest, minus margin.
///
/// `max_count`: distinct attachments on the wire at once, a
/// provider-side limit the byte budget can't see. Scaleway
/// hard-rejects with `400 Too many images were provided, we currently
/// limit the number of images per conversation to 60` — and after
/// ADR 0049's WebP re-encode made images small enough that the byte
/// budget never fires, the count became the binding constraint. We
/// leave margin below 60.
///
/// The byte hysteresis (`ceiling` vs `floor`) is what keeps prompt
/// caching viable: dropping an image rewrites the prompt prefix from
/// that point on, so cutting deep and rarely costs one recompute per
/// ~2 MB of new screenshots rather than one per turn.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ImageWireBudget {
	pub(crate) ceiling: usize,
	pub(crate) floor: usize,
	pub(crate) max_count: u32,
}

/// Raise these (or return `None` from
/// [`crate::inference::InferenceClient::image_wire_budget`]) when
/// the router's limits move — nothing is destroyed by elision, so a
/// bigger budget immediately puts the images back.
pub(crate) const HF_IMAGE_WIRE_BUDGET: ImageWireBudget = ImageWireBudget {
	ceiling: 3_500_000,
	floor: 1_500_000,
	max_count: 50,
};

/// Rough bytes of everything but images that `messages` puts on the
/// wire: message text and tool-call arguments. JSON escaping and
/// framing add a little, which the budget's headroom covers.
pub(crate) fn text_bytes(messages: &[ChatMessage]) -> usize {
	messages
		.iter()
		.map(|m| match m {
			ChatMessage::System { content } => content.len(),
			ChatMessage::User { content, .. } => content.len(),
			ChatMessage::Tool { content, .. } => content.len(),
			ChatMessage::Assistant {
				content, tool_calls, ..
			} => content.as_deref().map_or(0, str::len) + tool_calls.iter().map(|c| c.function.arguments.len()).sum::<usize>(),
		})
		.sum()
}

/// Bytes of image payload `messages` would put on the wire, ignoring
/// anything already marked for elision.
pub(crate) fn wire_bytes(messages: &[ChatMessage], elided: &HashSet<u64>) -> usize {
	images_in_order(messages)
		.filter(|img| !elided.contains(&image_key(img)))
		.map(|img| img.data_url.len())
		.sum()
}

/// Distinct payloads on the wire, ignoring anything already marked
/// for elision. Counted by hash, so byte-identical screenshots — a
/// duplicate MCP screenshot, the same frame pasted twice — cost one
/// slot against `max_count`, matching how they cost one cache entry.
pub(crate) fn wire_image_count(messages: &[ChatMessage], elided: &HashSet<u64>) -> usize {
	images_in_order(messages)
		.map(image_key)
		.filter(|key| !elided.contains(key))
		.collect::<HashSet<u64>>()
		.len()
}

/// Mark oldest-first until the payload is back under `budget.floor`
/// *and* the attachment count is back under `budget.max_count`. The
/// byte leg only plans new drops once the payload has crossed
/// `budget.ceiling`; the count leg fires the moment it overflows —
/// both hard limits, neither negotiable.
///
/// `elided` is the session's running set and only ever grows, which
/// is what makes the wire prefix stable between events. Keying on
/// the payload rather than a position keeps it correct across
/// compaction (which deletes messages outright) and incidentally
/// dedupes: two byte-identical screenshots share a key, so they
/// elide together.
pub(crate) fn plan_elision(messages: &[ChatMessage], budget: ImageWireBudget, elided: &mut HashSet<u64>) -> usize {
	let mut bytes = wire_bytes(messages, elided);
	let mut count = wire_image_count(messages, elided);
	let over_bytes = bytes > budget.ceiling;
	let over_count = count > budget.max_count as usize;
	if !over_bytes && !over_count {
		return 0;
	}
	let mut newly_elided = 0;
	for image in images_in_order(messages) {
		// Bytes get hysteresis, count doesn't: a hard provider cap
		// can't be rode up against the way a cache-cost trade-off can.
		let bytes_ok = bytes <= budget.floor;
		let count_ok = count <= budget.max_count as usize;
		if bytes_ok && count_ok {
			break;
		}
		if !elided.insert(image_key(image)) {
			continue;
		}
		bytes = bytes.saturating_sub(image.data_url.len());
		count -= 1;
		newly_elided += 1;
	}
	newly_elided
}

/// Drop the marked images from a *copy* of the history that's about
/// to go on the wire, leaving a note in the text so the model reads
/// "there was an image here and it's gone" rather than silently
/// seeing a claim of an attachment it can't find.
///
/// The session's own history is untouched: the panel still renders
/// every screenshot, reload still replays them, and raising the
/// budget brings them straight back.
pub(crate) fn apply_elision(messages: &mut [ChatMessage], elided: &HashSet<u64>) {
	if elided.is_empty() {
		return;
	}
	for message in messages {
		let (content, images) = match message {
			ChatMessage::User { content, images } => (content, images),
			ChatMessage::Tool { content, images, .. } => (content, images),
			_ => continue,
		};
		let before = images.len();
		images.retain(|image| !elided.contains(&image_key(image)));
		let dropped = before - images.len();
		if dropped == 0 {
			continue;
		}
		content.push_str(&format!(
			"\n[{dropped} earlier image(s) dropped from context to keep the request under the provider's size limit — read the file again if you still need to look at it]"
		));
	}
}

fn images_in_order(messages: &[ChatMessage]) -> impl Iterator<Item = &ImageAttachment> {
	messages.iter().flat_map(|message| match message {
		ChatMessage::User { images, .. } | ChatMessage::Tool { images, .. } => images.as_slice(),
		_ => &[],
	})
}

fn image_key(image: &ImageAttachment) -> u64 {
	let mut hasher = std::collections::hash_map::DefaultHasher::new();
	image.data_url.hash(&mut hasher);
	hasher.finish()
}

/// `Some(webp)` only when re-encoding is on, the source is a PNG we
/// can decode, and the result is actually smaller. JPEG and WebP
/// sources are already compressed — transcoding those losslessly
/// inflates them, so they're left alone.
fn shrink(bytes: &[u8], mime: &str) -> Option<Vec<u8>> {
	REENCODE_TO?;
	if mime != PNG_MIME {
		return None;
	}
	let webp = png_to_lossless_webp(bytes)?;
	(webp.len() < bytes.len()).then_some(webp)
}

/// Decode a PNG and re-encode it as lossless WebP. `None` for
/// anything that isn't 8-bit RGB / RGBA after the standard
/// expansions — 16-bit and greyscale PNGs are rare as screenshots
/// and small enough that the conversion isn't worth the extra
/// channel shuffling.
fn png_to_lossless_webp(bytes: &[u8]) -> Option<Vec<u8>> {
	let mut decoder = png::Decoder::new(std::io::Cursor::new(bytes));
	decoder.set_transformations(png::Transformations::normalize_to_color8());
	let mut reader = decoder.read_info().ok()?;
	let mut buf = vec![0; reader.output_buffer_size()?];
	let info = reader.next_frame(&mut buf).ok()?;
	buf.truncate(info.buffer_size());

	let encoder = match reader.output_color_type() {
		(png::ColorType::Rgb, png::BitDepth::Eight) => webp::Encoder::from_rgb(&buf, info.width, info.height),
		(png::ColorType::Rgba, png::BitDepth::Eight) => webp::Encoder::from_rgba(&buf, info.width, info.height),
		_ => return None,
	};
	let mut config = webp::WebPConfig::new().ok()?;
	config.lossless = 1;
	// In lossless mode libwebp reads `quality` as how hard to try
	// rather than how much to throw away, so 100 costs time, not
	// fidelity.
	config.quality = 100.0;
	config.method = WEBP_METHOD;
	Some(encoder.encode_advanced(&config).ok()?.to_vec())
}

/// Decode a lossless WebP back to PNG. Used on session reload: a
/// history captured while `REENCODE_TO` was `Some("image/webp")`
/// holds WebP payloads that strict vision loaders (Kimi K3) reject
/// with "cannot identify image file", so the rebuilt wire converts
/// them back to the universally-accepted PNG. `None` when the bytes
/// don't decode — the caller keeps the original attachment then.
pub(crate) fn webp_to_png(webp_bytes: &[u8]) -> Option<Vec<u8>> {
	// WebPImage derefs to the decoded pixel bytes; layout() says
	// whether they are RGB or RGBA.
	let decoded = webp::Decoder::new(webp_bytes).decode()?;
	let (w, h) = (decoded.width(), decoded.height());
	let (color, pixels): (png::ColorType, &[u8]) = match decoded.layout() {
		webp::PixelLayout::Rgba => (png::ColorType::Rgba, &decoded),
		webp::PixelLayout::Rgb => (png::ColorType::Rgb, &decoded),
	};
	let mut out = Vec::new();
	{
		let mut encoder = png::Encoder::new(std::io::Cursor::new(&mut out), w, h);
		encoder.set_color(color);
		encoder.set_depth(png::BitDepth::Eight);
		encoder.write_header().ok()?.write_image_data(pixels).ok()?;
	}
	Some(out)
}

/// Convert an attachment whose mime is `image/webp` back to PNG,
/// for replaying histories captured while the webp re-encode was on.
/// Anything else passes through unchanged.
/// A stored image as the model is sent it: histories captured while
/// the webp re-encode was on hold webp payloads that strict vision
/// loaders (Kimi K3) 400 on, so they go back to PNG, and anything
/// over the edge cap is scaled down. Decoding is the cost, so this
/// runs on the history the model gets, not on every load.
pub(crate) fn for_model(attachment: ImageAttachment) -> ImageAttachment {
	fit_attachment(webp_attachment_to_png(attachment))
}

pub(crate) fn webp_attachment_to_png(attachment: ImageAttachment) -> ImageAttachment {
	if attachment.mime != "image/webp" {
		return attachment;
	}
	let Some((_, payload)) = attachment.data_url.split_once(";base64,") else {
		return attachment;
	};
	let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(payload) else {
		return attachment;
	};
	match webp_to_png(&bytes) {
		Some(png_bytes) => ImageAttachment {
			data_url: format!(
				"data:{PNG_MIME};base64,{}",
				base64::engine::general_purpose::STANDARD.encode(png_bytes)
			),
			mime: PNG_MIME.to_string(),
		},
		None => attachment,
	}
}

/// Whether this error is a provider 400 blaming an image it could not
/// decode — the trigger for the WebP→PNG downconvert-and-retry in the
/// turn loop. Matches the message Kimi K3's loader emits; broad enough
/// to catch the same rejection phrased slightly differently by another
/// strict backend, narrow enough not to fire on unrelated 400s (the
/// too-many-images / oversized-body 400s have their own wording).
pub(crate) fn is_image_decode_400(err: &crate::CoderError) -> bool {
	let crate::CoderError::Http { status, body, .. } = err else {
		return false;
	};
	if *status != 400 {
		return false;
	}
	let body = body.to_lowercase();
	body.contains("cannot identify image")
		|| body.contains("failed to open image")
		|| body.contains("could not decode image")
}

/// Replace the most recent WebP image attachment in `messages` with
/// its PNG form, returning whether anything changed. Walks from the
/// tail and converts exactly one image — the newest, i.e. the one
/// being sent for the first time this call. Older WebPs already
/// survived a round-trip on this provider, so they are not the image
/// the 400 blames and are left alone (converting them would also
/// rewrite a prompt prefix the router may have cached). The runner
/// calls this on an image-decode 400 and retries once.
pub(crate) fn downconvert_latest_webp(messages: &mut [crate::inference::ChatMessage]) -> bool {
	for message in messages.iter_mut().rev() {
		let images = match message {
			crate::inference::ChatMessage::User { images, .. } | crate::inference::ChatMessage::Tool { images, .. } => images,
			_ => continue,
		};
		for attachment in images.iter_mut().rev() {
			if attachment.mime != "image/webp" {
				continue;
			}
			let original = std::mem::replace(
				attachment,
				ImageAttachment {
					data_url: String::new(),
					mime: String::new(),
				},
			);
			let converted = webp_attachment_to_png(original);
			if converted.mime == PNG_MIME {
				*attachment = converted;
				return true;
			}
			*attachment = converted;
		}
	}
	false
}

#[cfg(test)]
mod tests {
	use super::*;

	/// A gradient over a flat field: compresses like a screenshot
	/// (large uniform areas) without being so trivial that PNG
	/// already wins.
	fn sample_png(width: u32, height: u32) -> (Vec<u8>, Vec<u8>) {
		let mut pixels = Vec::with_capacity((width * height * 3) as usize);
		for y in 0..height {
			for x in 0..width {
				let banded = if x < width / 2 {
					[30, 60, 120]
				} else {
					[(x % 256) as u8, (y % 256) as u8, 200]
				};
				pixels.extend_from_slice(&banded);
			}
		}
		let mut out = Vec::new();
		let mut encoder = png::Encoder::new(std::io::Cursor::new(&mut out), width, height);
		encoder.set_color(png::ColorType::Rgb);
		encoder.set_depth(png::BitDepth::Eight);
		encoder.write_header().unwrap().write_image_data(&pixels).unwrap();
		(out, pixels)
	}

	#[test]
	fn png_attachments_become_smaller_lossless_webp() {
		let (png, pixels) = sample_png(320, 240);
		let attachment = attachment_from_bytes(&png, PNG_MIME);
		assert_eq!(attachment.mime, "image/webp");
		let payload = attachment.data_url.split_once(";base64,").unwrap().1;
		let webp = base64::engine::general_purpose::STANDARD.decode(payload).unwrap();
		assert!(
			webp.len() < png.len(),
			"webp {} should undercut png {}",
			webp.len(),
			png.len()
		);
		// The whole point is that the model sees the same pixels.
		let decoded = webp::Decoder::new(&webp).decode().expect("webp decodes");
		assert_eq!(
			&*decoded,
			pixels.as_slice(),
			"lossless re-encode must be pixel-identical"
		);
	}

	#[test]
	fn stored_images_load_as_stored_and_reach_the_model_as_png() {
		let (png, _) = sample_png(64, 64);
		let webp_att = attachment_from_bytes(&png, PNG_MIME);
		let payload = webp_att.data_url.split_once(";base64,").unwrap().1;
		let row = serde_json::json!({
			"type": "message",
			"message": {
				"role": "toolResult",
				"toolCallId": "c1",
				"toolName": "read_file",
				"content": [{ "type": "image", "data": payload, "mimeType": "image/webp" }],
			},
		});
		// Loading doesn't decode: a long session holds many of these.
		let records = crate::sessions::pi_wire_to_records(&row);
		let crate::sessions::SessionRecord::Tool { images, .. } = &records[0] else {
			panic!("expected a tool record");
		};
		assert_eq!(images[0], webp_att);
		let sent = for_model(images[0].clone());
		assert_eq!(sent.mime, PNG_MIME);
		assert!(sent.data_url.starts_with("data:image/png;base64,"));
	}

	#[test]
	fn downconvert_latest_webp_swaps_webp_for_png() {
		let (png, _) = sample_png(64, 64);
		let webp_att = attachment_from_bytes(&png, PNG_MIME);
		assert_eq!(webp_att.mime, "image/webp");
		let mut messages = vec![
			crate::inference::ChatMessage::user("look"),
			crate::inference::ChatMessage::Tool {
				tool_call_id: "c1".into(),
				tool_name: Some("read_file".into()),
				content: "img".into(),
				images: vec![webp_att],
			},
		];
		assert!(downconvert_latest_webp(&mut messages));
		let crate::inference::ChatMessage::Tool { images, .. } = &messages[1] else {
			panic!("expected tool message");
		};
		assert_eq!(images[0].mime, PNG_MIME, "webp should become png on retry");
		assert!(images[0].data_url.starts_with("data:image/png;base64,"));
		// Idempotent once nothing is webp left.
		assert!(!downconvert_latest_webp(&mut messages));
	}

	#[test]
	fn is_image_decode_400_matches_kimi_rejection() {
		let err = crate::CoderError::Http {
			endpoint: "x".into(),
			status: 400,
			body: "Failed to open image: cannot identify image file".into(),
			request_id: None,
		};
		assert!(is_image_decode_400(&err));
		let other = crate::CoderError::Http {
			endpoint: "x".into(),
			status: 413,
			body: "request entity too large".into(),
			request_id: None,
		};
		assert!(!is_image_decode_400(&other));
	}

	#[test]
	fn non_png_sources_pass_through_untouched() {
		// Pretend-JPEG bytes: re-encoding a lossy source losslessly
		// would inflate it, so the source has to survive verbatim.
		let jpeg = vec![0xFF, 0xD8, 0xFF, 0xE0, 1, 2, 3, 4];
		let attachment = attachment_from_bytes(&jpeg, "image/jpeg");
		assert_eq!(attachment.mime, "image/jpeg");
		let payload = attachment.data_url.split_once(";base64,").unwrap().1;
		assert_eq!(base64::engine::general_purpose::STANDARD.decode(payload).unwrap(), jpeg);
	}

	#[test]
	fn undecodable_png_keeps_the_original_bytes() {
		let garbage = b"not a png at all".to_vec();
		let attachment = attachment_from_bytes(&garbage, PNG_MIME);
		assert_eq!(attachment.mime, PNG_MIME);
		let payload = attachment.data_url.split_once(";base64,").unwrap().1;
		assert_eq!(
			base64::engine::general_purpose::STANDARD.decode(payload).unwrap(),
			garbage
		);
	}

	#[test]
	fn reencode_rewrites_a_data_url_in_place() {
		let (png, _) = sample_png(160, 120);
		let original = ImageAttachment {
			data_url: format!(
				"data:image/png;base64,{}",
				base64::engine::general_purpose::STANDARD.encode(&png)
			),
			mime: PNG_MIME.to_string(),
		};
		let shrunk = reencode(original.clone());
		assert_eq!(shrunk.mime, "image/webp");
		assert!(shrunk.data_url.len() < original.data_url.len());
	}

	#[test]
	fn reencode_leaves_malformed_and_non_png_attachments_alone() {
		let malformed = ImageAttachment {
			data_url: "data:image/png,oops-no-base64-marker".to_string(),
			mime: PNG_MIME.to_string(),
		};
		assert_eq!(reencode(malformed.clone()), malformed);

		let webp_already = ImageAttachment {
			data_url: "data:image/webp;base64,AAAA".to_string(),
			mime: "image/webp".to_string(),
		};
		assert_eq!(reencode(webp_already.clone()), webp_already);
	}

	fn decoded_dimensions(attachment: &ImageAttachment) -> (u32, u32) {
		let payload = attachment.data_url.split_once(";base64,").unwrap().1;
		let bytes = base64::engine::general_purpose::STANDARD.decode(payload).unwrap();
		dimensions(&bytes, &attachment.mime).expect("attachment decodes")
	}

	#[test]
	fn oversized_captures_are_downscaled_to_the_max_edge() {
		let (png, _) = sample_png(3062, 1461);
		let attachment = attachment_from_bytes(&png, PNG_MIME);
		assert_eq!(attachment.mime, "image/webp");
		assert_eq!(decoded_dimensions(&attachment), (2000, 954));
	}

	#[test]
	fn fit_attachment_downscales_stored_oversized_images_only() {
		let (tall, _) = sample_png(1920, 4313);
		let stored = to_attachment(&tall, PNG_MIME);
		let fitted = fit_attachment(stored);
		assert_eq!(fitted.mime, PNG_MIME);
		assert_eq!(decoded_dimensions(&fitted), (890, 2000));

		let (small, _) = sample_png(1440, 900);
		let within = to_attachment(&small, PNG_MIME);
		assert_eq!(fit_attachment(within.clone()), within);
	}

	#[tokio::test]
	async fn reencode_all_is_a_no_op_on_an_empty_batch() {
		assert!(reencode_all(Vec::new()).await.is_empty());
	}

	/// One tool message per image, payload padded to `kb` so the
	/// budget arithmetic is readable.
	fn history_with_images(sizes_kb: &[usize]) -> Vec<ChatMessage> {
		let mut messages = vec![ChatMessage::System { content: "sys".into() }];
		for (idx, kb) in sizes_kb.iter().enumerate() {
			messages.push(ChatMessage::Tool {
				tool_call_id: format!("call_{idx}"),
				tool_name: None,
				content: "{\"content\":\"[image attached]\"}".into(),
				images: vec![{
					// Exact `kb`, prefix included, so the budget
					// arithmetic below is exact too.
					let prefix = format!("data:image/webp;base64,{idx}");
					let padding = "A".repeat(kb * 1000 - prefix.len());
					ImageAttachment {
						data_url: format!("{prefix}{padding}"),
						mime: "image/webp".into(),
					}
				}],
			});
		}
		messages
	}

	const TEST_BUDGET: ImageWireBudget = ImageWireBudget {
		ceiling: 1_000_000,
		floor: 400_000,
		// Generous so the byte tests aren't also fighting a count cap;
		// count tests set their own.
		max_count: 10_000,
	};

	#[test]
	fn payload_under_the_ceiling_is_left_alone() {
		let messages = history_with_images(&[200, 200, 200]);
		let mut elided = HashSet::new();
		assert_eq!(plan_elision(&messages, TEST_BUDGET, &mut elided), 0);
		assert!(elided.is_empty());
	}

	#[test]
	fn crossing_the_ceiling_drops_oldest_first_down_to_the_floor() {
		// 6 x 200 kB = 1.2 MB, over the 1 MB ceiling. Dropping the
		// four oldest lands at 400 kB, i.e. the floor.
		let messages = history_with_images(&[200, 200, 200, 200, 200, 200]);
		let mut elided = HashSet::new();
		assert_eq!(plan_elision(&messages, TEST_BUDGET, &mut elided), 4);
		assert!(wire_bytes(&messages, &elided) <= TEST_BUDGET.floor);

		// Hysteresis: the same history a turn later must not shift
		// the prefix again, or every round-trip would invalidate the
		// provider's prompt cache.
		assert_eq!(plan_elision(&messages, TEST_BUDGET, &mut elided), 0);

		// The two survivors are the newest two.
		let kept: Vec<&ImageAttachment> = images_in_order(&messages)
			.filter(|image| !elided.contains(&image_key(image)))
			.collect();
		assert_eq!(kept.len(), 2);
		assert!(kept[0].data_url.starts_with("data:image/webp;base64,4"));
		assert!(kept[1].data_url.starts_with("data:image/webp;base64,5"));
	}

	#[test]
	fn elision_strips_the_wire_copy_and_leaves_a_note() {
		let messages = history_with_images(&[200, 200, 200, 200, 200, 200]);
		let mut elided = HashSet::new();
		plan_elision(&messages, TEST_BUDGET, &mut elided);

		let mut wire = messages.clone();
		apply_elision(&mut wire, &elided);
		assert_eq!(wire_bytes(&wire, &HashSet::new()), wire_bytes(&messages, &elided));

		let stripped = wire.iter().filter(|message| match message {
			ChatMessage::Tool { images, content, .. } => images.is_empty() && content.contains("dropped from context"),
			_ => false,
		});
		assert_eq!(stripped.count(), 4, "each stripped message should say so");

		// The session's own history is untouched — the panel still
		// renders these and a raised budget restores them.
		assert_eq!(images_in_order(&messages).count(), 6);
	}

	#[test]
	fn byte_identical_images_share_a_key_and_elide_together() {
		let duplicate = ImageAttachment {
			data_url: format!("data:image/webp;base64,{}", "A".repeat(600_000)),
			mime: "image/webp".into(),
		};
		let messages = vec![
			ChatMessage::Tool {
				tool_call_id: "call_0".into(),
				tool_name: None,
				content: "{}".into(),
				images: vec![duplicate.clone()],
			},
			ChatMessage::Tool {
				tool_call_id: "call_1".into(),
				tool_name: None,
				content: "{}".into(),
				images: vec![duplicate],
			},
		];
		let mut elided = HashSet::new();
		assert_eq!(plan_elision(&messages, TEST_BUDGET, &mut elided), 1);
		assert_eq!(elided.len(), 1);
		assert_eq!(wire_bytes(&messages, &elided), 0, "both copies leave the wire");
	}

	/// Bytes tiny (the WebP world), count the binding limit — the
	/// shape that actually produced the 400 in the wild.
	#[test]
	fn the_count_cap_drops_oldest_when_bytes_are_fine() {
		let budget = ImageWireBudget {
			max_count: 3,
			..TEST_BUDGET
		};
		// 6 x 1 kB = 6 kB, nowhere near the byte ceiling — but 6
		// attachments against a cap of 3.
		let messages = history_with_images(&[1, 1, 1, 1, 1, 1]);
		let mut elided = HashSet::new();
		assert_eq!(plan_elision(&messages, budget, &mut elided), 3);
		assert_eq!(wire_image_count(&messages, &elided), 3);
		assert_eq!(wire_bytes(&messages, &elided), 3_000, "the three newest survive");

		let kept: Vec<&ImageAttachment> = images_in_order(&messages)
			.filter(|image| !elided.contains(&image_key(image)))
			.collect();
		assert!(kept[0].data_url.starts_with("data:image/webp;base64,3"));
	}

	/// Duplicates share one slot against the count cap, just as they
	/// share one cache entry — counting them per occurrence would
	/// elide images the provider never counted.
	#[test]
	fn duplicates_count_once_against_the_cap() {
		let budget = ImageWireBudget {
			max_count: 2,
			..TEST_BUDGET
		};
		let mut messages = history_with_images(&[1, 1]);
		messages.push(ChatMessage::Tool {
			tool_call_id: "call_dup".into(),
			tool_name: None,
			content: "{}".into(),
			images: vec![ImageAttachment {
				data_url: format!("data:image/webp;base64,{}", "A".repeat(1000)),
				mime: "image/webp".into(),
			}],
		});
		// Copy the duplicate into a second message: 4 attachments,
		// 3 distinct payloads, cap 2.
		let dup = match &messages[2] {
			ChatMessage::Tool { images, .. } => images[0].clone(),
			_ => unreachable!(),
		};
		messages.push(ChatMessage::Tool {
			tool_call_id: "call_dup2".into(),
			tool_name: None,
			content: "{}".into(),
			images: vec![dup],
		});
		assert_eq!(wire_image_count(&messages, &HashSet::new()), 3);

		let mut elided = HashSet::new();
		assert_eq!(
			plan_elision(&messages, budget, &mut elided),
			1,
			"one distinct payload must go"
		);
		assert_eq!(wire_image_count(&messages, &elided), 2);
	}
}
