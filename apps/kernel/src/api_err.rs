//! Structured API error response helpers (`I2.2`).
//!
//! All UI-facing error responses preserve `"ok": false` and `"error"` for
//! backwards compatibility while attaching a stable `"error_code"` (and
//! optional `"error_params"`) for client-side i18n mapping.

use serde_json::{json, Value};

/// Build a structured error JSON payload:
/// `{"ok": false, "error_code": code, "error": en_msg}`.
pub(crate) fn err_json(code: &'static str, en_msg: impl Into<String>) -> Value {
    json!({
        "ok": false,
        "error_code": code,
        "error": en_msg.into(),
    })
}

/// Build a structured error JSON payload with interpolation parameters:
/// `{"ok": false, "error_code": code, "error": en_msg, "error_params": params}`.
#[allow(dead_code)]
pub(crate) fn err_json_params(
    code: &'static str,
    en_msg: impl Into<String>,
    params: Value,
) -> Value {
    json!({
        "ok": false,
        "error_code": code,
        "error": en_msg.into(),
        "error_params": params,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn err_json_has_expected_fields() {
        let v = err_json("ENTITY_REQUIRED", "entity is required");
        assert_eq!(v["ok"], json!(false));
        assert_eq!(v["error_code"], json!("ENTITY_REQUIRED"));
        assert_eq!(v["error"], json!("entity is required"));
        assert!(v.get("error_params").is_none());
    }

    #[test]
    fn err_json_params_has_expected_fields() {
        let v = err_json_params(
            "FIELD_OUT_OF_RANGE",
            "confidence must be between 0 and 1",
            json!({"field": "confidence", "min": 0, "max": 1}),
        );
        assert_eq!(v["ok"], json!(false));
        assert_eq!(v["error_code"], json!("FIELD_OUT_OF_RANGE"));
        assert_eq!(v["error"], json!("confidence must be between 0 and 1"));
        assert_eq!(v["error_params"]["field"], json!("confidence"));
        assert_eq!(v["error_params"]["min"], json!(0));
        assert_eq!(v["error_params"]["max"], json!(1));
    }
}
