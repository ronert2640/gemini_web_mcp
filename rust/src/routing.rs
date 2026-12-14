//! AGY-safe model routing (`-task`, `-chat`, `-chat-high`, `-chat-med`, `-chat-low`, `-high`).

use crate::protocol::{GwError, MODELS};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteDecision {
    pub model: String,
    pub mode: &'static str,
    pub effort: &'static str,
}

/// Resolve a requested model name, optional explicit mode, and optional explicit effort.
///
/// Rules:
/// - Bare model names default to `mode="task", effort="default"` unless an explicit
///   thinking effort (`low`/`medium`/`high`) or `mode="chat"` is requested.
/// - Explicit suffixes:
///   - `-task` -> `mode="task", effort="default"`
///   - `-chat-high` -> `mode="chat", effort="high"`
///   - `-chat-med` -> `mode="chat", effort="medium"`
///   - `-chat-low` -> `mode="chat", effort="low"`
///   - `-chat` -> `mode="chat", effort="high"` (AGY alias for `-high`; rejects conflicting explicit `low`/`medium`/`default`)
///   - `-high` -> `mode="chat", effort="high"` (legacy alias)
/// - Any conflicting suffix + explicit mode/effort is rejected with `400 GW_INVALID_REQUEST`.
/// - Invariant: `(mode == "task") == (effort == "default")`.
pub fn route_model(
    raw_model: &str,
    explicit_mode: Option<&str>,
    explicit_effort: Option<&str>,
) -> Result<RouteDecision, GwError> {
    if let Some(m) = explicit_mode {
        if !matches!(m, "chat" | "task" | "session") {
            return Err(GwError::bad_request());
        }
    }
    if let Some(e) = explicit_effort {
        if !matches!(e, "low" | "medium" | "high" | "default") {
            return Err(GwError::bad_request());
        }
    }

    let mut base = raw_model;
    let mut mode: Option<&'static str> = match explicit_mode {
        Some("chat") => Some("chat"),
        Some("task") => Some("task"),
        Some("session") => Some("session"),
        None => None,
        _ => return Err(GwError::bad_request()),
    };
    let mut effort: Option<&'static str> = match explicit_effort {
        Some("low") => Some("low"),
        Some("medium") => Some("medium"),
        Some("high") => Some("high"),
        Some("default") => Some("default"),
        None => None,
        _ => return Err(GwError::bad_request()),
    };

    // Match longest suffixes first (rejecting explicit mode="session" on suffixed models).
    if let Some(stripped) = base.strip_suffix("-chat-high") {
        if matches!(mode, Some("task" | "session")) || matches!(effort, Some(e) if e != "high") {
            return Err(GwError::bad_request());
        }
        base = stripped;
        mode = Some("chat");
        effort = Some("high");
    } else if let Some(stripped) = base.strip_suffix("-chat-med") {
        if matches!(mode, Some("task" | "session")) || matches!(effort, Some(e) if e != "medium") {
            return Err(GwError::bad_request());
        }
        base = stripped;
        mode = Some("chat");
        effort = Some("medium");
    } else if let Some(stripped) = base.strip_suffix("-chat-low") {
        if matches!(mode, Some("task" | "session")) || matches!(effort, Some(e) if e != "low") {
            return Err(GwError::bad_request());
        }
        base = stripped;
        mode = Some("chat");
        effort = Some("low");
    } else if let Some(stripped) = base.strip_suffix("-task") {
        if matches!(mode, Some("chat" | "session")) || matches!(effort, Some(e) if e != "default") {
            return Err(GwError::bad_request());
        }
        base = stripped;
        mode = Some("task");
        effort = Some("default");
    } else if let Some(stripped) = base.strip_suffix("-chat") {
        if matches!(mode, Some("task" | "session")) || matches!(effort, Some(e) if e != "high") {
            return Err(GwError::bad_request());
        }
        base = stripped;
        mode = Some("chat");
        effort = Some("high");
    } else if let Some(stripped) = base.strip_suffix("-high") {
        if matches!(mode, Some("task" | "session")) || matches!(effort, Some(e) if e != "high") {
            return Err(GwError::bad_request());
        }
        base = stripped;
        mode = Some("chat");
        effort = Some("high");
    }

    if !MODELS.contains(&base) {
        return Err(GwError::bad_request());
    }

    let final_mode = match mode {
        Some(m) => m,
        None => match effort {
            None | Some("default") => "task",
            Some(_) => "chat",
        },
    };

    let final_effort = match effort {
        Some(e) => e,
        None => {
            if final_mode == "task" {
                "default"
            } else {
                "high"
            }
        }
    };

    if (final_mode == "task") != (final_effort == "default") {
        return Err(GwError::bad_request());
    }

    Ok(RouteDecision {
        model: base.to_string(),
        mode: final_mode,
        effort: final_effort,
    })
}

/// Complete advertised model list for `GET /v1/models` (21 models: 3 bases × 7 suffixes).
pub fn advertised_models() -> Vec<String> {
    let suffixes = ["", "-task", "-chat", "-high", "-chat-high", "-chat-med", "-chat-low"];
    let mut out = Vec::with_capacity(MODELS.len() * suffixes.len());
    for base in MODELS {
        for suffix in suffixes {
            out.push(format!("{base}{suffix}"));
        }
    }
    out
}
