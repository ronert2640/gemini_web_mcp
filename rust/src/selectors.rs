//! Embedded versioned EN + zh-CN Gemini Web DOM selectors and browser-evaluated `page.js`.
//!
//! Supports runtime override of `selectors.json` via `GWM_SELECTORS_FILE` without recompilation.

use std::fs;
use std::path::Path;

use serde_json::Value;

use crate::protocol::{GwError, INTERNAL_ERROR};

pub const BUNDLED_SELECTORS_JSON: &str = include_str!("../assets/selectors.json");
pub const BUNDLED_PAGE_JS: &str = include_str!("../assets/page.js");

/// Load and validate the selectors manifest (from `custom_path`, `GWM_SELECTORS_FILE`, or bundled).
pub fn load_selectors(custom_path: Option<&Path>) -> Result<Value, GwError> {
    let raw = if let Some(path) = custom_path {
        fs::read_to_string(path).map_err(|_| GwError::bad_gateway(INTERNAL_ERROR))?
    } else if let Some(env_path) = std::env::var_os("GWM_SELECTORS_FILE").filter(|v| !v.is_empty())
    {
        fs::read_to_string(env_path).map_err(|_| GwError::bad_gateway(INTERNAL_ERROR))?
    } else {
        BUNDLED_SELECTORS_JSON.to_string()
    };

    let parsed: Value =
        serde_json::from_str(&raw).map_err(|_| GwError::bad_gateway(INTERNAL_ERROR))?;
    let obj = parsed
        .as_object()
        .ok_or_else(|| GwError::bad_gateway(INTERNAL_ERROR))?;
    if !obj.get("selectors").map(Value::is_object).unwrap_or(false)
        || !obj.get("regex").map(Value::is_object).unwrap_or(false)
    {
        return Err(GwError::bad_gateway(INTERNAL_ERROR));
    }
    Ok(parsed)
}

/// Build the `Runtime.evaluate` JS expression invoking the embedded `page.js` IIFE with `payload`.
pub fn build_page_expression(payload: &Value) -> Result<String, GwError> {
    let encoded = serde_json::to_string(payload).map_err(|_| GwError::bad_gateway(INTERNAL_ERROR))?;
    let mut expr = String::with_capacity(BUNDLED_PAGE_JS.len() + encoded.len() + 8);
    expr.push_str(BUNDLED_PAGE_JS.trim());
    expr.push('(');
    expr.push_str(&encoded);
    expr.push(')');
    Ok(expr)
}
