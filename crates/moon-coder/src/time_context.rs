//! Telling the model what time it is, and how long the user was away.
//!
//! The model has no clock: without this, a session resumed days later
//! carries on as if nothing moved (branches, PRs, CI, background
//! processes), and anything date-relative is a guess. A `<time>`
//! element rides in the user's prompt's trailing `<context>` block,
//! the same envelope and the same byte-stability argument as
//! `<open_terminals>` (see `terminal_context.rs`, ADR 0110): never in
//! the system prompt, where a changing date would bust the cache.
//!
//! It is added only when it says something new: the conversation
//! carries no `<time>` yet (fresh, or compacted away), the user was
//! idle for at least [`IDLE_GAP_MS`], or the local date rolled over
//! since the last one.

use chrono::{DateTime, FixedOffset};

use crate::inference::ChatMessage;
use crate::terminal_context::append_context_element;

const OPEN: &str = "<time>";
const CLOSE: &str = "</time>";

/// Idle time after which the gap is worth telling the model.
const IDLE_GAP_MS: i64 = 60 * 60 * 1000;

/// `prompt` with a `<time>` element appended, or `None` when the
/// conversation's last one is still accurate enough. `last_activity`
/// is when the session last recorded anything, `None` for a session
/// with nothing on disk.
pub(crate) fn announce(
	prompt: &str,
	messages: &[ChatMessage],
	now: DateTime<FixedOffset>,
	last_activity: Option<DateTime<FixedOffset>>,
) -> Option<String> {
	let today = now.format("%Y-%m-%d").to_string();
	let gap_ms = last_activity
		.map(|at| (now - at).num_milliseconds())
		.filter(|gap| *gap >= IDLE_GAP_MS);
	let last_date = last_announced_date(messages);
	if gap_ms.is_none() && last_date == Some(today.as_str()) {
		return None;
	}
	let stamp = now.format("%Y-%m-%d %H:%M %:z (%a)");
	let body = match gap_ms {
		Some(gap) => format!("{stamp}, {} since the previous message", humanize_gap(gap)),
		None => stamp.to_string(),
	};
	Some(append_context_element(prompt, &format!("{OPEN}{body}{CLOSE}")))
}

fn last_announced_date(messages: &[ChatMessage]) -> Option<&str> {
	messages.iter().rev().find_map(|message| {
		let ChatMessage::User { content, .. } = message else {
			return None;
		};
		let start = content.rfind(OPEN)? + OPEN.len();
		content.get(start..start + "YYYY-MM-DD".len())
	})
}

fn humanize_gap(gap_ms: i64) -> String {
	let hours = gap_ms / (60 * 60 * 1000);
	if hours < 48 {
		return plural(hours, "hour");
	}
	plural(hours / 24, "day")
}

fn plural(n: i64, unit: &str) -> String {
	if n == 1 {
		return format!("1 {unit}");
	}
	format!("{n} {unit}s")
}

#[cfg(test)]
mod tests {
	use super::*;

	fn at(rfc3339: &str) -> DateTime<FixedOffset> {
		DateTime::parse_from_rfc3339(rfc3339).unwrap()
	}

	fn history(prompts: &[&str]) -> Vec<ChatMessage> {
		prompts.iter().map(|prompt| ChatMessage::user(*prompt)).collect()
	}

	#[test]
	fn a_fresh_conversation_gets_the_date() {
		let out = announce("hi", &[], at("2026-05-21T09:14:00+02:00"), None).unwrap();
		assert_eq!(
			out,
			"hi\n\n<context>\n<time>2026-05-21 09:14 +02:00 (Thu)</time>\n</context>"
		);
	}

	#[test]
	fn a_quick_follow_up_on_the_same_day_says_nothing() {
		let first = announce("hi", &[], at("2026-05-21T09:14:00+02:00"), None).unwrap();
		let messages = history(&[&first]);
		let now = at("2026-05-21T09:50:00+02:00");
		assert_eq!(
			announce("next", &messages, now, Some(at("2026-05-21T09:20:00+02:00"))),
			None
		);
	}

	#[test]
	fn coming_back_after_a_while_reports_the_gap() {
		let first = announce("hi", &[], at("2026-05-19T17:00:00+02:00"), None).unwrap();
		let messages = history(&[&first]);
		let out = announce(
			"back",
			&messages,
			at("2026-05-21T09:14:00+02:00"),
			Some(at("2026-05-19T17:30:00+02:00")),
		)
		.unwrap();
		assert!(
			out.ends_with("<time>2026-05-21 09:14 +02:00 (Thu), 39 hours since the previous message</time>\n</context>")
		);

		let out = announce(
			"back",
			&messages,
			at("2026-05-21T09:14:00+02:00"),
			Some(at("2026-05-18T09:00:00+02:00")),
		)
		.unwrap();
		assert!(out.contains(", 3 days since the previous message</time>"));
	}

	#[test]
	fn a_date_rollover_is_announced_even_without_a_gap() {
		let first = announce("hi", &[], at("2026-05-20T23:40:00+02:00"), None).unwrap();
		let messages = history(&[&first]);
		let out = announce(
			"still here",
			&messages,
			at("2026-05-21T00:10:00+02:00"),
			Some(at("2026-05-20T23:55:00+02:00")),
		)
		.unwrap();
		assert!(out.ends_with("<time>2026-05-21 00:10 +02:00 (Thu)</time>\n</context>"));
	}

	#[test]
	fn a_compacted_conversation_gets_the_date_again() {
		let messages = history(&["summary of earlier work"]);
		let now = at("2026-05-21T09:14:00+02:00");
		assert!(announce("next", &messages, now, Some(at("2026-05-21T09:10:00+02:00"))).is_some());
	}

	#[test]
	fn the_element_joins_the_composers_context_block() {
		let prompt =
			"explain\n\n<context>\n<code_selection path=\"a.rs\" lines=\"1-2\">\nfn a() {}\n</code_selection>\n</context>";
		let out = announce(prompt, &[], at("2026-05-21T09:14:00+02:00"), None).unwrap();
		assert_eq!(out.matches("<context>").count(), 1);
		assert!(out.ends_with("</code_selection>\n<time>2026-05-21 09:14 +02:00 (Thu)</time>\n</context>"));
	}
}
