//! Pure client-approved tool-call bridge (`EXECUTABLE = false`, never executes tools locally).
//!
//! Opt-in `--tool-bridge` mode translates declared OpenAI Chat, OpenAI Responses, Anthropic,
//! and Gemini tool schemas into `<client_tools>` prompt instructions and parses emitted
//! `<client_tool_call id="..." name="...">...</client_tool_call>` blocks into native protocol tool calls.

use serde_json::{json, Value};

use crate::protocol::random_hex_8;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NormalizedTool {
    pub name: String,
    pub description: String,
    pub parameters: Value,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedToolCall {
    pub id: String,
    pub name: String,
    pub arguments: String,
}

/// Normalize tool definitions across OpenAI Chat, OpenAI Responses, and Anthropic schemas.
pub fn normalize_tools(raw_tools: Option<&Value>) -> Vec<NormalizedTool> {
    let Some(arr) = raw_tools.and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in arr {
        let Some(obj) = item.as_object() else {
            continue;
        };
        if obj.get("type").and_then(Value::as_str) == Some("function") {
            if let Some(fn_obj) = obj.get("function").and_then(Value::as_object) {
                let name = fn_obj
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim();
                if !name.is_empty() {
                    out.push(NormalizedTool {
                        name: name.to_string(),
                        description: fn_obj
                            .get("description")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string(),
                        parameters: fn_obj
                            .get("parameters")
                            .cloned()
                            .unwrap_or_else(|| json!({"type": "object", "properties": {}})),
                    });
                }
                continue;
            }
        }
        if let Some(name) = obj.get("name").and_then(Value::as_str).map(str::trim) {
            if !name.is_empty() {
                out.push(NormalizedTool {
                    name: name.to_string(),
                    description: obj
                        .get("description")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    parameters: obj
                        .get("input_schema")
                        .or_else(|| obj.get("parameters"))
                        .cloned()
                        .unwrap_or_else(|| json!({"type": "object", "properties": {}})),
                });
            }
        }
    }
    out
}

/// Build `<client_tools>` system instruction for client-side tool invocation.
pub fn build_tool_bridge_instruction(tools: &[NormalizedTool], tool_choice: Option<&Value>) -> String {
    if tools.is_empty() {
        return String::new();
    }
    let schemas: Vec<Value> = tools
        .iter()
        .map(|t| {
            json!({
                "name": t.name,
                "description": t.description,
                "parameters": t.parameters,
            })
        })
        .collect();
    let choice_hint = match tool_choice {
        Some(Value::String(s)) if s == "required" => {
            "You MUST invoke at least one tool in this turn.".to_string()
        }
        Some(Value::Object(map)) => {
            if map.get("type").and_then(Value::as_str) == Some("any") {
                "You MUST invoke at least one tool in this turn.".to_string()
            } else {
                let target = map
                    .get("name")
                    .and_then(Value::as_str)
                    .or_else(|| {
                        map.get("function")
                            .and_then(Value::as_object)
                            .and_then(|f| f.get("name"))
                            .and_then(Value::as_str)
                    });
                if let Some(name) = target {
                    format!("You MUST invoke the tool named \"{name}\".")
                } else {
                    "Call a tool only when needed to answer accurately.".to_string()
                }
            }
        }
        _ => "Call a tool only when needed to answer accurately.".to_string(),
    };
    let schema_json = serde_json::to_string_pretty(&schemas).unwrap_or_else(|_| "[]".into());
    format!(
        "<client_tools>\n\
         You have access to the following external tools provided by the user's client:\n\
         {schema_json}\n\n\
         To call a tool, output one or more XML blocks in this exact format:\n\
         <client_tool_call id=\"call_1\" name=\"TOOL_NAME\">{{\"param\": \"value\"}}</client_tool_call>\n\
         Rules:\n\
         - The body inside <client_tool_call> MUST be a single valid JSON object matching the tool's parameters.\n\
         - Do NOT wrap <client_tool_call> in markdown code fences.\n\
         - After emitting tool call(s), stop and wait for tool results.\n\
         - {choice_hint}\n\
         </client_tools>"
    )
}

fn parse_xml_attr(attrs: &str, key: &str) -> Option<String> {
    let lower = attrs.to_ascii_lowercase();
    let needle = format!("{key}=");
    let bytes = lower.as_bytes();
    let mut search = 0usize;
    while let Some(rel) = lower[search..].find(&needle) {
        let pos = search + rel;
        // Require identifier boundary before key (so `data-name="x"` never matches `name=`).
        let boundary_ok = pos == 0
            || bytes[pos - 1].is_ascii_whitespace()
            || bytes[pos - 1] == b'"'
            || bytes[pos - 1] == b'\'';
        if !boundary_ok {
            search = pos + 1;
            continue;
        }
        let rest = attrs[pos + needle.len()..].trim_start();
        if let Some(after) = rest.strip_prefix('"') {
            let end = after.find('"')?;
            return Some(after[..end].to_string());
        } else if let Some(after) = rest.strip_prefix('\'') {
            let end = after.find('\'')?;
            return Some(after[..end].to_string());
        } else {
            let end = rest
                .find(|c: char| c.is_whitespace() || c == '>')
                .unwrap_or(rest.len());
            return Some(rest[..end].to_string());
        }
    }
    None
}

/// Extract `<client_tool_call ...>...</client_tool_call>` blocks from model output.
pub fn extract_tool_calls(text: &str) -> (String, Vec<ParsedToolCall>) {
    let mut clean = String::with_capacity(text.len());
    let mut calls = Vec::new();
    let mut cursor = 0usize;
    let lower = text.to_ascii_lowercase();
    let open_prefix = "<client_tool_call";
    let close_tag = "</client_tool_call>";

    while let Some(rel_start) = lower[cursor..].find(open_prefix) {
        let start = cursor + rel_start;
        let after_prefix = start + open_prefix.len();
        // Enforce tag-name boundary: must be followed by whitespace or `>` (rejects `<client_tool_calls>`).
        let next_b = lower.as_bytes().get(after_prefix).copied();
        if !matches!(next_b, Some(b'>') | Some(b' ') | Some(b'\t') | Some(b'\n') | Some(b'\r')) {
            clean.push_str(&text[cursor..after_prefix]);
            cursor = after_prefix;
            continue;
        }
        let Some(rel_gt) = text[after_prefix..].find('>') else {
            break;
        };
        let gt = after_prefix + rel_gt;
        let Some(rel_close) = lower[gt + 1..].find(close_tag) else {
            // Stray unclosed `<client_tool_call>` in prose: preserve it and continue scanning.
            clean.push_str(&text[cursor..gt + 1]);
            cursor = gt + 1;
            continue;
        };
        let close_start = gt + 1 + rel_close;
        // If another valid `<client_tool_call` appears before `</client_tool_call>`, skip the stray opening tag.
        if let Some(nested) = lower[gt + 1..close_start].find(open_prefix) {
            let nested_abs = gt + 1 + nested;
            if matches!(
                lower.as_bytes().get(nested_abs + open_prefix.len()).copied(),
                Some(b'>') | Some(b' ') | Some(b'\t') | Some(b'\n') | Some(b'\r')
            ) {
                clean.push_str(&text[cursor..nested_abs]);
                cursor = nested_abs;
                continue;
            }
        }
        let close_end = close_start + close_tag.len();

        let attrs = &text[after_prefix..gt];
        let body = text[gt + 1..close_start].trim();

        let mut name = parse_xml_attr(attrs, "name").unwrap_or_default();
        let id = parse_xml_attr(attrs, "id").unwrap_or_else(|| format!("call_{}", random_hex_8()));
        let mut args_str: Option<String> = None;

        if body.is_empty() {
            args_str = Some("{}".to_string());
        } else if let Ok(parsed) = serde_json::from_str::<Value>(body) {
            if parsed.is_object() {
                if name.is_empty() {
                    if let Some(n) = parsed.get("name").and_then(Value::as_str) {
                        name = n.to_string();
                        let arg_val = parsed
                            .get("arguments")
                            .or_else(|| parsed.get("input"))
                            .cloned()
                            .unwrap_or_else(|| json!({}));
                        if arg_val.is_object() {
                            args_str = Some(serde_json::to_string(&arg_val).unwrap_or_else(|_| "{}".into()));
                        }
                    }
                } else {
                    args_str = Some(serde_json::to_string(&parsed).unwrap_or_else(|_| "{}".into()));
                }
            }
        }

        if !name.is_empty() {
            if let Some(arguments) = args_str {
                clean.push_str(&text[cursor..start]);
                calls.push(ParsedToolCall {
                    id,
                    name,
                    arguments,
                });
                cursor = close_end;
                continue;
            }
        }
        // Invalid/non-JSON block: preserve original text instead of corrupting output.
        clean.push_str(&text[cursor..close_end]);
        cursor = close_end;
    }

    clean.push_str(&text[cursor..]);
    (clean.trim().to_string(), calls)
}
