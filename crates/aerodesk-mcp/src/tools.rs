use serde_json::{json, Value};

/// Generates the MCP `tools/list` array strictly matching actually implemented daemon capabilities.
/// Unimplemented tools (and `desktop_skill` until Phase 3) are NEVER exposed as hollow stubs.
pub fn tools_list_for_capabilities(ocr_available: bool, capabilities: &[String]) -> Vec<Value> {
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
            "description": "Optional target window id (must currently be foreground; call focus first otherwise)."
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

    let allow_image_point = has_cap("image_point");
    let element_ref_obj_schema = json!({
        "type": "object",
        "required": ["ref"],
        "properties": {
            "ref": {
                "type": "string",
                "description": "Verified element reference from desktop_observe (e.g. @s8:e2)."
            }
        },
        "additionalProperties": false
    });
    let image_point_schema = json!({
        "type": "object",
        "required": ["image_id", "x", "y"],
        "properties": {
            "image_id": {
                "type": "string",
                "minLength": 1,
                "description": "Epoch-bound image_id returned by desktop_observe or desktop_zoom."
            },
            "x": { "type": "integer", "minimum": 0 },
            "y": { "type": "integer", "minimum": 0 }
        },
        "additionalProperties": false
    });
    let window_target_schema = json!({
        "type": "object",
        "required": ["window_id"],
        "properties": {
            "window_id": {
                "type": "string",
                "minLength": 1,
                "description": "Window id returned by desktop_windows or desktop_observe in the current epoch."
            }
        },
        "additionalProperties": false
    });

    let elem_or_point_target = if allow_image_point {
        json!({ "oneOf": [element_ref_obj_schema.clone(), image_point_schema.clone()] })
    } else {
        element_ref_obj_schema.clone()
    };

    let elem_point_or_window_target = if allow_image_point {
        json!({ "oneOf": [element_ref_obj_schema.clone(), image_point_schema.clone(), window_target_schema.clone()] })
    } else {
        json!({ "oneOf": [element_ref_obj_schema.clone(), window_target_schema.clone()] })
    };

    let any_1b_action = [
        "focus",
        "click",
        "hotkey",
        "scroll",
        "drag",
        "invoke",
        "set_value",
        "select",
    ]
    .iter()
    .any(|a| has_cap(a));
    let is_phase1a_only = !any_1b_action && !allow_image_point;

    let step_schema = if is_phase1a_only {
        json!({
            "type": "object",
            "required": ["action", "target", "text"],
            "properties": {
                "action": { "type": "string", "enum": ["type_text"] },
                "target": element_ref_obj_schema,
                "text": {
                    "type": "string",
                    "description": "Single-line plain text to type (control characters and newlines are rejected in Phase 1A)."
                },
                "before": {
                    "type": "object",
                    "properties": { "value_equals": { "type": "string" } },
                    "additionalProperties": false
                },
                "expect": {
                    "type": "object",
                    "properties": { "value_equals": { "type": "string" } },
                    "additionalProperties": false
                }
            },
            "additionalProperties": false
        })
    } else {
        let condition_schema = json!({
            "type": "object",
            "properties": {
                "value_equals": { "type": "string" },
                "value_contains": { "type": "string" },
                "window_focused": { "type": "string" },
                "element_selected": { "type": "boolean" }
            },
            "additionalProperties": false
        });
        let focus_expect_schema = json!({
            "type": "object",
            "properties": {
                "window_focused": { "type": "string" }
            },
            "additionalProperties": false
        });

        let mut variants = vec![json!({
            "type": "object",
            "required": ["action", "target", "text"],
            "properties": {
                "action": { "type": "string", "const": "type_text" },
                "target": element_ref_obj_schema.clone(),
                "text": { "type": "string" },
                "before": condition_schema.clone(),
                "expect": condition_schema.clone()
            },
            "additionalProperties": false
        })];

        if has_cap("focus") {
            variants.push(json!({
                "type": "object",
                "required": ["action", "window_id"],
                "properties": {
                    "action": { "type": "string", "const": "focus" },
                    "window_id": { "type": "string", "minLength": 1 },
                    "expect": focus_expect_schema
                },
                "additionalProperties": false
            }));
        }
        if has_cap("click") {
            variants.push(json!({
                "type": "object",
                "required": ["action", "target"],
                "properties": {
                    "action": { "type": "string", "const": "click" },
                    "target": elem_or_point_target.clone(),
                    "button": { "type": "string", "enum": ["left", "right", "middle"], "default": "left" },
                    "count": { "type": "integer", "minimum": 1, "maximum": 3, "default": 1 },
                    "prefer_control": { "type": "boolean", "default": false },
                    "before": condition_schema.clone(),
                    "expect": condition_schema.clone()
                },
                "additionalProperties": false
            }));
        }
        if has_cap("hotkey") {
            variants.push(json!({
                "type": "object",
                "required": ["action", "keys"],
                "properties": {
                    "action": { "type": "string", "const": "hotkey" },
                    "keys": {
                        "type": "array",
                        "items": { "type": "string", "minLength": 1 },
                        "minItems": 1
                    },
                    "target": elem_point_or_window_target.clone(),
                    "before": condition_schema.clone(),
                    "expect": condition_schema.clone()
                },
                "additionalProperties": false
            }));
        }
        if has_cap("scroll") {
            variants.push(json!({
                "type": "object",
                "required": ["action"],
                "properties": {
                    "action": { "type": "string", "const": "scroll" },
                    "target": elem_point_or_window_target,
                    "delta_x": { "type": "integer", "default": 0 },
                    "delta_y": { "type": "integer", "default": 0 },
                    "before": condition_schema.clone(),
                    "expect": condition_schema.clone()
                },
                "additionalProperties": false
            }));
        }
        if has_cap("drag") {
            variants.push(json!({
                "type": "object",
                "required": ["action", "from", "to"],
                "properties": {
                    "action": { "type": "string", "const": "drag" },
                    "from": elem_or_point_target.clone(),
                    "to": elem_or_point_target,
                    "button": { "type": "string", "enum": ["left", "right", "middle"], "default": "left" },
                    "steps": { "type": "integer", "minimum": 1, "maximum": 200 },
                    "before": condition_schema.clone(),
                    "expect": condition_schema.clone()
                },
                "additionalProperties": false
            }));
        }
        if has_cap("invoke") {
            variants.push(json!({
                "type": "object",
                "required": ["action", "target"],
                "properties": {
                    "action": { "type": "string", "const": "invoke" },
                    "target": element_ref_obj_schema.clone(),
                    "before": condition_schema.clone(),
                    "expect": condition_schema.clone()
                },
                "additionalProperties": false
            }));
        }
        if has_cap("set_value") {
            variants.push(json!({
                "type": "object",
                "required": ["action", "target", "value"],
                "properties": {
                    "action": { "type": "string", "const": "set_value" },
                    "target": element_ref_obj_schema.clone(),
                    "value": { "type": "string" },
                    "before": condition_schema.clone(),
                    "expect": condition_schema.clone()
                },
                "additionalProperties": false
            }));
        }
        if has_cap("select") {
            variants.push(json!({
                "type": "object",
                "required": ["action", "target"],
                "properties": {
                    "action": { "type": "string", "const": "select" },
                    "target": element_ref_obj_schema,
                    "before": condition_schema.clone(),
                    "expect": condition_schema
                },
                "additionalProperties": false
            }));
        }

        json!({ "oneOf": variants })
    };

    let mut tools = vec![json!({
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
    })];

    if has_cap("desktop_windows") {
        tools.push(json!({
            "name": "desktop_windows",
            "description": "List candidate top-level windows with short window_id, app name, visible title, focus state, and physical bounds. Preserves duplicate titles so callers never guess.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": {
                        "type": "string",
                        "description": "Optional filter matching window title or application name."
                    }
                },
                "additionalProperties": false
            }
        }));
    }

    tools.push(json!({
        "name": "desktop_observe",
        "description": "Observe the foreground or specified window via concise UIA tree and/or frame capture, returning snapshot and element refs (e.g. @s8:e2).",
        "inputSchema": {
            "type": "object",
            "properties": observe_props,
            "additionalProperties": false
        }
    }));

    if has_cap("desktop_zoom") {
        let mut zoom_props = json!({
            "snapshot_id": {
                "type": "string",
                "minLength": 1,
                "description": "Existing current-epoch snapshot_id returned by desktop_observe."
            },
            "region": {
                "type": "array",
                "items": { "type": "integer" },
                "minItems": 4,
                "maxItems": 4,
                "description": "Crop rectangle [left, top, width, height] relative to the referenced snapshot image."
            },
            "detail": {
                "type": "string",
                "enum": ["brief", "normal", "full"],
                "default": "normal"
            }
        });
        if ocr_available {
            zoom_props["ocr"] = json!({
                "type": "boolean",
                "default": false
            });
        }
        tools.push(json!({
            "name": "desktop_zoom",
            "description": "Losslessly crop a region from a cached current-epoch snapshot frame and return an epoch-bound image_id with virtual-desktop coordinate mapping. Returns stale_ref if the original frame expired.",
            "inputSchema": {
                "type": "object",
                "required": ["snapshot_id", "region"],
                "properties": zoom_props,
                "additionalProperties": false
            }
        }));
    }

    let act_desc = if is_phase1a_only {
        "Execute one or more desktop steps under an idempotent operation_id and verify outcomes before confirming. Phase 1A supports type_text with before/expect value_equals verification."
    } else {
        "Execute one or more desktop steps under an idempotent operation_id and verify outcomes before confirming. Supports element refs and epoch-bound image coordinates; stops cleanly with confirmation_required before unauthorized irreversible steps."
    };

    tools.push(json!({
        "name": "desktop_act_batch",
        "description": act_desc,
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
                    "items": step_schema
                }
            },
            "additionalProperties": false
        }
    }));

    if has_cap("desktop_launch_app") {
        tools.push(json!({
            "name": "desktop_launch_app",
            "description": "Launch or reuse a system-resolved application or document entry under a mandatory idempotent operation_id and verify an actual window becomes ready.",
            "inputSchema": {
                "type": "object",
                "required": ["operation_id", "app"],
                "properties": {
                    "operation_id": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Mandatory caller-assigned operation id for idempotent launch and disconnect recovery."
                    },
                    "app": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Application executable name, alias, or resolved path."
                    },
                    "document": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Optional ordinary document file path to open (never arbitrary command-line flags)."
                    },
                    "reuse_existing": {
                        "type": "boolean",
                        "default": true
                    },
                    "timeout_ms": {
                        "type": "integer",
                        "minimum": 500,
                        "maximum": 30000
                    }
                },
                "additionalProperties": false
            }
        }));
    }

    tools.push(json!({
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
    }));

    tools
}

/// Backward-compatible alias used by Phase 1A callers and tests.
pub fn phase1a_tools_list(ocr_available: bool, capabilities: &[String]) -> Vec<Value> {
    tools_list_for_capabilities(ocr_available, capabilities)
}

#[cfg(test)]
mod tests {
    use super::*;
    use aerodesk_protocol::PHASE1B_FULL_CAPABILITIES;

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
        assert!(with_caps[1]["inputSchema"]["properties"]
            .get("window_id")
            .is_some());
    }

    #[test]
    fn phase1b_exposes_seven_live_tools_requires_launch_op_id_and_never_exposes_desktop_skill() {
        let mut caps: Vec<String> = PHASE1B_FULL_CAPABILITIES
            .iter()
            .map(|s| (*s).to_string())
            .collect();
        caps.push("desktop_skill".into());

        let tools = tools_list_for_capabilities(false, &caps);
        let names: Vec<&str> = tools
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        assert_eq!(
            names,
            vec![
                "desktop_status",
                "desktop_windows",
                "desktop_observe",
                "desktop_zoom",
                "desktop_act_batch",
                "desktop_launch_app",
                "desktop_control"
            ]
        );
        assert!(!names.contains(&"desktop_skill"));

        // launch_app requires both operation_id and app, and never exposes scope
        let launch_tool = tools
            .iter()
            .find(|t| t["name"] == "desktop_launch_app")
            .unwrap();
        let req_fields: Vec<&str> = launch_tool["inputSchema"]["required"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert_eq!(req_fields, vec!["operation_id", "app"]);
        assert!(launch_tool["inputSchema"]["properties"].get("scope").is_none());

        // act_batch exposes per-action oneOf variants (including hotkey window target and UIA element_ref obj)
        let act_tool = tools
            .iter()
            .find(|t| t["name"] == "desktop_act_batch")
            .unwrap();
        assert!(act_tool["inputSchema"]["properties"].get("scope").is_none());
        let variants = act_tool["inputSchema"]["properties"]["steps"]["items"]["oneOf"]
            .as_array()
            .unwrap();
        assert_eq!(variants.len(), 9);
    }
}
