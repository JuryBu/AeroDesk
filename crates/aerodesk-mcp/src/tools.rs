use serde_json::{json, Value};

/// Generates the Phase 1A MCP `tools/list` array strictly matching actually implemented capabilities.
/// Unimplemented tools (`desktop_windows`, `desktop_zoom`, `desktop_launch_app`, `desktop_skill`)
/// and unimplemented observation parameters (`window_id`, `region`, `root`) are intentionally omitted
/// unless advertised by the daemon's `hello` capability list.
pub fn phase1a_tools_list(ocr_available: bool, capabilities: &[String]) -> Vec<Value> {
    let has_cap = |name: &str| capabilities.iter().any(|c| c == name);

    let mut observe_props = json!({
        "view": {
            "type": "string",
            "enum": ["auto", "image", "tree"],
            "default": "auto",
            "description": "Observation view: auto, image, or tree."
        },
        "detail": {
            "type": "string",
            "enum": ["brief", "normal", "full"],
            "default": "normal",
            "description": "Response detail budget."
        }
    });

    if has_cap("observe_window_id") {
        observe_props["window_id"] = json!({
            "type": "string",
            "description": "Optional target window id; defaults to current foreground window."
        });
    }
    if has_cap("observe_region") {
        observe_props["region"] = json!({
            "type": "array",
            "items": { "type": "integer" },
            "minItems": 4,
            "maxItems": 4,
            "description": "Optional crop rectangle [left, top, width, height]."
        });
    }
    if has_cap("observe_root") {
        observe_props["root"] = json!({
            "type": "string",
            "description": "Optional UIA root element ref to narrow subtree."
        });
    }
    if ocr_available {
        observe_props["ocr"] = json!({
            "type": "boolean",
            "default": false,
            "description": "Optional local OCR restricted to target region."
        });
    }

    vec![
        json!({
            "name": "desktop_status",
            "description": "Check AeroDesk daemon connectivity, capabilities, public occupancy summary, or query your own prior operation_id receipt. Never claims desktop control or captures screenshots.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "operation_id": {
                        "type": "string",
                        "description": "Optional operation_id to retrieve its latest recorded receipt."
                    }
                },
                "additionalProperties": false
            }
        }),
        json!({
            "name": "desktop_observe",
            "description": "Observe the foreground window via concise UIA tree and/or frame capture, returning snapshot and element refs (e.g. @s8:e2).",
            "inputSchema": {
                "type": "object",
                "properties": observe_props,
                "additionalProperties": false
            }
        }),
        json!({
            "name": "desktop_act_batch",
            "description": "Execute one or more desktop steps under an idempotent operation_id and verify outcomes before confirming. Phase 1A supports type_text with before/expect value_equals verification.",
            "inputSchema": {
                "type": "object",
                "required": ["operation_id", "steps"],
                "properties": {
                    "operation_id": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Unique caller-assigned operation id for idempotency and disconnect recovery."
                    },
                    "steps": {
                        "type": "array",
                        "minItems": 1,
                        "items": {
                            "type": "object",
                            "required": ["action", "target", "text"],
                            "properties": {
                                "action": {
                                    "type": "string",
                                    "enum": ["type_text"]
                                },
                                "target": {
                                    "type": "object",
                                    "required": ["ref"],
                                    "properties": {
                                        "ref": {
                                            "type": "string",
                                            "description": "Verified element reference from desktop_observe (e.g. @s8:e2)."
                                        }
                                    },
                                    "additionalProperties": false
                                },
                                "text": {
                                    "type": "string",
                                    "description": "Single-line plain text to type (control characters and newlines are rejected in Phase 1A)."
                                },
                                "before": {
                                    "type": "object",
                                    "properties": {
                                        "value_equals": { "type": "string" }
                                    },
                                    "additionalProperties": false
                                },
                                "expect": {
                                    "type": "object",
                                    "properties": {
                                        "value_equals": { "type": "string" }
                                    },
                                    "additionalProperties": false
                                }
                            },
                            "additionalProperties": false
                        }
                    }
                },
                "additionalProperties": false
            }
        }),
        json!({
            "name": "desktop_control",
            "description": "Pause, resume (paused sessions only; cannot unilaterally override human takeover), stop, or release your active desktop control session over the fast-lane control channel.",
            "inputSchema": {
                "type": "object",
                "required": ["action"],
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["pause", "resume", "stop", "release"]
                    }
                },
                "additionalProperties": false
            }
        }),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phase1a_exposes_only_implemented_tools_and_params() {
        let tools = phase1a_tools_list(false, &[]);
        let names: Vec<&str> = tools
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        assert_eq!(
            names,
            vec![
                "desktop_status",
                "desktop_observe",
                "desktop_act_batch",
                "desktop_control"
            ]
        );
        assert!(!names.contains(&"desktop_skill"));

        let obs_props = &tools[1]["inputSchema"]["properties"];
        assert!(obs_props.get("ocr").is_none());
        assert!(obs_props.get("window_id").is_none());
        assert!(obs_props.get("region").is_none());
        assert!(obs_props.get("root").is_none());

        let with_caps = phase1a_tools_list(true, &["observe_window_id".into()]);
        assert!(with_caps[1]["inputSchema"]["properties"].get("ocr").is_some());
        assert!(with_caps[1]["inputSchema"]["properties"].get("window_id").is_some());
    }
}
