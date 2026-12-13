//! Prompt framing: single-user verbatim passthrough, `/raw/` boilerplate stripping,
//! random-nonce multi-turn delimiter framing, and UTF-16 length / chunking helpers.

use crate::protocol::{random_hex_16, valid_text, GwError, PROMPT_BYTES};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Message {
    pub role: String,
    pub text: String,
}

/// Zero-copy owned framing for normalized conversation messages.
pub fn frame_messages_owned(mut messages: Vec<Message>, raw_profile: bool) -> Result<String, GwError> {
    if messages.is_empty() {
        return Err(GwError::bad_request());
    }

    if raw_profile {
        let user_count = messages.iter().filter(|m| m.role == "user").count();
        let has_assistant = messages.iter().any(|m| m.role == "assistant");
        if user_count == 1 && !has_assistant {
            let text = messages
                .into_iter()
                .find(|m| m.role == "user")
                .unwrap()
                .text;
            if !valid_text(&text, PROMPT_BYTES) {
                return Err(GwError::bad_request());
            }
            return Ok(text);
        }
    } else if messages.len() == 1 && messages[0].role == "user" {
        let text = messages.pop().unwrap().text;
        if !valid_text(&text, PROMPT_BYTES) {
            return Err(GwError::bad_request());
        }
        return Ok(text);
    }

    // Generate a collision-free cryptographic nonce that does not appear in any message.
    let mut nonce = random_hex_16();
    while messages.iter().any(|m| m.text.contains(&nonce)) {
        nonce = random_hex_16();
    }

    let framed = frame_multi_turn_with_nonce(&messages, &nonce);
    if !valid_text(&framed, PROMPT_BYTES) {
        return Err(GwError::bad_request());
    }
    Ok(framed)
}

/// Borrowed wrapper kept for tests & callers with slices.
pub fn frame_messages(messages: &[Message], raw_profile: bool) -> Result<String, GwError> {
    frame_messages_owned(messages.to_vec(), raw_profile)
}

/// Deterministic helper for formatting multi-turn blocks with a given nonce.
pub fn frame_multi_turn_with_nonce(messages: &[Message], nonce: &str) -> String {
    let total_text: usize = messages.iter().map(|m| m.text.len()).sum();
    let mut out = String::with_capacity(total_text + messages.len() * 96 + 160);
    out.push_str(
        "Continue the conversation represented by the delimited message blocks below.\n",
    );
    for (idx, msg) in messages.iter().enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        out.push_str("<<<GW_MSG_");
        out.push_str(nonce);
        out.push_str(" role=");
        out.push_str(&msg.role);
        out.push_str(">>>\n");
        out.push_str(&msg.text);
        out.push_str("\n<<<GW_END_");
        out.push_str(nonce);
        out.push_str(">>>");
    }
    out
}

/// Exact UTF-16 code-unit length (matches JavaScript `String.prototype.length`).
pub fn utf16_len(s: &str) -> usize {
    s.chars().map(char::len_utf16).sum()
}

/// Split `s` into slices whose UTF-16 length is at most `max_units`, never splitting
/// a UTF-8 character or UTF-16 surrogate pair.
pub fn split_utf16_safe(s: &str, max_units: usize) -> Vec<&str> {
    assert!(max_units >= 2, "max_units must fit at least one surrogate pair");
    if s.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut start = 0usize;
    let mut acc_units = 0usize;
    for (idx, ch) in s.char_indices() {
        let u = ch.len_utf16();
        if acc_units + u > max_units && idx > start {
            out.push(&s[start..idx]);
            start = idx;
            acc_units = 0;
        }
        acc_units += u;
    }
    if start < s.len() {
        out.push(&s[start..]);
    }
    out
}
