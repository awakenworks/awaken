#![no_main]

use awaken_tool_contract::sensitive::{REDACTED, capture_arguments, redact_arguments};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(data) else {
        return;
    };
    // Exercise schema-driven redaction with arbitrary untrusted JSON as both
    // schema and arguments; must never panic and must always redact explicitly
    // marked sensitive roots.
    let _ = redact_arguments(&value, &value);
    let _ = capture_arguments(&value, &value);

    let sensitive_schema = serde_json::json!({
        "type": "object",
        "properties": {
            "secret": { "type": "string", "x-sensitive": true },
            "password": { "type": "string", "format": "password" },
            "token": { "type": "string", "writeOnly": true }
        }
    });
    let redacted = redact_arguments(&sensitive_schema, &value);
    if let Some(obj) = redacted.as_object() {
        for key in ["secret", "password", "token"] {
            if let Some(v) = obj.get(key) {
                assert_eq!(v, &serde_json::Value::String(REDACTED.to_string()));
            }
        }
    }
});
