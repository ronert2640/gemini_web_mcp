//! AGY-safe model routing (`-task`, `-chat`, `-chat-high`, `-chat-med`, `-chat-low`, `-high`, `-regular`).

use crate::protocol::{GwError, AUTO_EFFORT, AUTO_MODEL, MODELS};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteDecision {
    pub model: String,
    pub mode: &'static str,
    pub effort: &'static str,
}

/// Resolve a requested model name, optional explicit mode, and optional explicit effort.
///
/// Rules:
/// - Bare model names default to Temporary Chat (`mode="chat"`) with per-model effort
///   (`"gemini-4-hydrogen"` -> `"low"`, `"gemini-4-carbon"`/`"gemini-4-neon"` -> `"high"`),
///   unless `GWM_DEFAULT_MODE=task` is set (which defaults bare models to `mode="task", effort="default"`)
///   or an explicit `mode` / `effort` is requested.
/// - Explicit `effort="default"` with `mode=None` selects `mode="task"`; explicit `low`/`medium`/`high`
///   with `mode=None` selects `mode="chat"`.
/// - Explicit suffixes:
///   - `-regular` -> `mode="regular"`, with manual or per-model default effort.
///   - `-task` -> `mode="task", effort="default"`
///   - `-chat-high` -> `mode="chat", effort="high"`
///   - `-chat-med` -> `mode="chat", effort="medium"`
///   - `-chat-low` -> `mode="chat", effort="low"`
///   - `-chat` -> `mode="chat", effort="high"` (AGY alias for `-high`; rejects conflicting explicit `low`/`medium`/`default`)
///   - `-high` -> `mode="chat", effort="high"` (legacy alias)
/// - Any conflicting suffix + explicit mode/effort is rejected with `400 GW_INVALID_REQUEST`.
/// - `gemini-auto` explicitly selects the web UI's Auto option in Temporary Chat; its effort is `auto`.
/// - Explicit `mode="regular"` starts a persisted ordinary chat with a fixed model and manual effort.
/// - Invariant: `(mode == "task") == (effort == "default")`.
pub fn route_model(
    raw_model: &str,
    explicit_mode: Option<&str>,
    explicit_effort: Option<&str>,
) -> Result<RouteDecision, GwError> {
    if raw_model == AUTO_MODEL {
        if !matches!(explicit_mode, None | Some("chat"))
            || !matches!(explicit_effort, None | Some(AUTO_EFFORT))
        {
            return Err(GwError::bad_request());
        }
        return Ok(RouteDecision {
            model: AUTO_MODEL.into(),
            mode: "chat",
            effort: AUTO_EFFORT,
        });
    }
    if let Some(m) = explicit_mode {
        if !matches!(m, "chat" | "task" | "regular" | "session") {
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
        Some("regular") => Some("regular"),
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

    // Match explicit route suffixes; saved chat aliases let model-only clients opt into history.
    if let Some(stripped) = base.strip_suffix("-regular") {
        if matches!(mode, Some("task" | "chat" | "session")) || effort == Some("default") {
            return Err(GwError::bad_request());
        }
        base = stripped;
        mode = Some("regular");
    } else if let Some(stripped) = base.strip_suffix("-chat-high") {
        if matches!(mode, Some("task" | "regular" | "session")) || matches!(effort, Some(e) if e != "high") {
            return Err(GwError::bad_request());
        }
        base = stripped;
        mode = Some("chat");
        effort = Some("high");
    } else if let Some(stripped) = base.strip_suffix("-chat-med") {
        if matches!(mode, Some("task" | "regular" | "session")) || matches!(effort, Some(e) if e != "medium") {
            return Err(GwError::bad_request());
        }
        base = stripped;
        mode = Some("chat");
        effort = Some("medium");
    } else if let Some(stripped) = base.strip_suffix("-chat-low") {
        if matches!(mode, Some("task" | "regular" | "session")) || matches!(effort, Some(e) if e != "low") {
            return Err(GwError::bad_request());
        }
        base = stripped;
        mode = Some("chat");
        effort = Some("low");
    } else if let Some(stripped) = base.strip_suffix("-task") {
        if matches!(mode, Some("chat" | "regular" | "session")) || matches!(effort, Some(e) if e != "default") {
            return Err(GwError::bad_request());
        }
        base = stripped;
        mode = Some("task");
        effort = Some("default");
    } else if let Some(stripped) = base.strip_suffix("-chat") {
        if matches!(mode, Some("task" | "regular" | "session")) || matches!(effort, Some(e) if e != "high") {
            return Err(GwError::bad_request());
        }
        base = stripped;
        mode = Some("chat");
        effort = Some("high");
    } else if let Some(stripped) = base.strip_suffix("-high") {
        if matches!(mode, Some("task" | "regular" | "session")) || matches!(effort, Some(e) if e != "high") {
            return Err(GwError::bad_request());
        }
        base = stripped;
        mode = Some("chat");
        effort = Some("high");
    }

    if !MODELS.contains(&base) || base == AUTO_MODEL {
        return Err(GwError::bad_request());
    }

    let final_mode = match mode {
        Some(m) => m,
        None => match effort {
            Some("default") => "task",
            Some(_) => "chat",
            None => {
                if std::env::var("GWM_DEFAULT_MODE")
                    .ok()
                    .as_deref()
                    .map(|s| s.trim().eq_ignore_ascii_case("task"))
                    .unwrap_or(false)
                {
                    "task"
                } else {
                    "chat"
                }
            }
        },
    };

    let final_effort = match effort {
        Some(e) => e,
        None => {
            if final_mode == "task" {
                "default"
            } else if base == "gemini-4-hydrogen" {
                "low"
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

/// Advertised base model list for `GET /v1/models`.
pub fn advertised_models() -> Vec<String> {
    MODELS.iter().map(|model| (*model).into()).collect()
}
