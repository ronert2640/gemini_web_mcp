//! Prompt framing: single-user verbatim passthrough, `/raw/` boilerplate stripping
//! (Pi blank system, Codex `<environment_context>`/`<permissions instructions>`,
//! AGY `<USER_REQUEST>` wrapper), random-nonce multi-turn delimiter framing, and UTF-16 helpers.

use crate::protocol::{random_hex_8, valid_text, GwError, PROMPT_BYTES};
use crate::sse::WireRoute;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Message {
    pub role: String,
    pub text: String,
}

/// Returns true if `text` is a leading Codex harness environment/permissions user block.
pub fn is_codex_env_block(text: &str) -> bool {
    let trimmed = text.trim();
    (trimmed.starts_with("<environment_context>") && trimmed.ends_with("</environment_context>"))
        || (trimmed.starts_with("<permissions instructions>")
            && trimmed.ends_with("</permissions instructions>"))
}

fn is_valid_agy_tail(mut tail: &str) -> bool {
    loop {
        if let Some(rest) = tail.strip_prefix("\n<ADDITIONAL_METADATA>") {
            let Some(end) = rest.find("</ADDITIONAL_METADATA>") else {
                return false;
            };
            tail = &rest[end + "</ADDITIONAL_METADATA>".len()..];
        } else if let Some(rest) = tail.strip_prefix("\n<USER_SETTINGS_CHANGE>") {
            let Some(end) = rest.find("</USER_SETTINGS_CHANGE>") else {
                return false;
            };
            tail = &rest[end + "</USER_SETTINGS_CHANGE>".len()..];
        } else {
            return tail.trim().is_empty();
        }
    }
}

/// Unwrap AGY `<USER_REQUEST>\n...\n</USER_REQUEST>` followed by optional
/// `<ADDITIONAL_METADATA>` / `<USER_SETTINGS_CHANGE>` blocks (greedy inner match).
pub fn unwrap_agy_user_request(text: &str) -> Option<&str> {
    let after_open = text.strip_prefix("<USER_REQUEST>\n")?;
    for (pos, _) in after_open.rmatch_indices("\n</USER_REQUEST>") {
        let tail = &after_open[pos + "\n</USER_REQUEST>".len()..];
        if is_valid_agy_tail(tail) {
            let inner = &after_open[..pos];
            if !inner.trim().is_empty() {
                return Some(inner);
            }
            return None;
        }
    }
    None
}

/// Zero-copy owned framing for normalized conversation messages with route/profile awareness.
pub fn frame_messages_with_options(
    mut messages: Vec<Message>,
    raw_profile: bool,
    route: Option<WireRoute>,
    allow_blank_system: bool,
) -> Result<String, GwError> {
    if messages.is_empty() {
        return Err(GwError::bad_request());
    }

    if raw_profile {
        let mut non_sys_idx: Vec<usize> = messages
            .iter()
            .enumerate()
            .filter(|(_, m)| m.role != "system" && m.role != "developer")
            .map(|(i, _)| i)
            .collect();

        if route == Some(WireRoute::Responses)
            && non_sys_idx.len() >= 2
            && non_sys_idx.iter().all(|&i| messages[i].role == "user")
        {
            let mut drop_count = 0usize;
            while non_sys_idx.len() - drop_count > 1
                && is_codex_env_block(&messages[non_sys_idx[drop_count]].text)
            {
                drop_count += 1;
            }
            if drop_count > 0 {
                non_sys_idx.drain(0..drop_count);
            }
        }

        if non_sys_idx.len() == 1 && messages[non_sys_idx[0]].role == "user" {
            let idx = non_sys_idx[0];
            let mut text = messages.swap_remove(idx).text;
            if route == Some(WireRoute::Gemini) {
                if let Some(unwrapped) = unwrap_agy_user_request(&text) {
                    text = unwrapped.to_string();
                }
            }
            if !valid_text(&text, PROMPT_BYTES) {
                return Err(GwError::bad_request());
            }
            return Ok(text);
        }
    }

    if allow_blank_system {
        messages.retain(|m| {
            (m.role != "system" && m.role != "developer") || !m.text.trim().is_empty()
        });
    }
    if messages.is_empty() {
        return Err(GwError::bad_request());
    }

    if messages.len() == 1 && messages[0].role == "user" {
        let text = messages.pop().unwrap().text;
        if !valid_text(&text, PROMPT_BYTES) {
            return Err(GwError::bad_request());
        }
        return Ok(text);
    }

    // Generate a collision-free 16-hex cryptographic nonce (matches Python `secrets.token_hex(8)`).
    let mut nonce = random_hex_8();
    while messages.iter().any(|m| m.text.contains(&nonce)) {
        nonce = random_hex_8();
    }

    let framed = frame_multi_turn_with_nonce(&messages, &nonce);
    if !valid_text(&framed, PROMPT_BYTES) {
        return Err(GwError::bad_request());
    }
    Ok(framed)
}

/// Zero-copy owned framing for normalized conversation messages.
pub fn frame_messages_owned(messages: Vec<Message>, raw_profile: bool) -> Result<String, GwError> {
    frame_messages_with_options(messages, raw_profile, None, false)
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
