use serde_json::{json, Value};

/// Generates the MCP `tools/list` array strictly matching actually implemented daemon capabilities.
/// Unimplemented tools (and `desktop_skill` until Phase 3) are NEVER exposed as hollow stubs.
pub fn tools_list_for_capabilities(ocr_available: bool, capabilities: &[String]) -> Vec<Value> {
    let has_cap = |name: &str| capabilities.iter().any(|c| c == name);

    let mut observe_props = json!({
        "view": { "type": "string", "enum": ["auto", "image", "tree"], "default": "auto" },
        "detail": { "type": "string", "enum": ["brief", "normal", "full"], "default": "normal" }
    });

    if has_cap("observe_window_id") {
        observe_props["window_id"] = json!({
            "type": "string",
            "description": "Foreground window_id to assert."
        });
    }
    if has_cap("observe_region") {
        observe_props["region"] = json!({
            "type": "array",
            "items": { "type": "integer" },
            "minItems": 4,
            "maxItems": 4
        });
    }
    if has_cap("observe_root") {
        observe_props["root"] = json!({ "type": "string" });
    }
    if ocr_available {
        observe_props["ocr"] = json!({ "type": "boolean", "default": false });
    }

    let allow_image_point = has_cap("image_point");
    let element_ref_obj_schema = json!({
        "type": "object",
        "required": ["ref"],
        "properties": { "ref": { "type": "string" } },
        "additionalProperties": false
    });
    let image_point_schema = json!({
        "type": "object",
        "required": ["image_id", "x", "y"],
        "properties": {
            "image_id": { "type": "string", "minLength": 1 },
            "x": { "type": "integer", "minimum": 0 },
            "y": { "type": "integer", "minimum": 0 }
        },
        "additionalProperties": false
    });
    let window_target_schema = json!({
        "type": "object",
        "required": ["window_id"],
        "properties": { "window_id": { "type": "string", "minLength": 1 } },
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
        // Placeholder allowing parent `steps.items.properties.{before,expect}` to enforce the shared
        // condition schema while every `oneOf` branch strictly keeps `additionalProperties: false`.
        let shared_cond = json!({});

        let mut variants = vec![json!({
            "type": "object",
            "required": ["action", "target", "text"],
            "properties": {
                "action": { "const": "type_text" },
                "target": element_ref_obj_schema.clone(),
                "text": { "type": "string" },
                "before": shared_cond.clone(),
                "expect": shared_cond.clone()
            },
            "additionalProperties": false
        })];

        if has_cap("focus") {
            variants.push(json!({
                "type": "object",
                "required": ["action", "window_id"],
                "properties": {
                    "action": { "const": "focus" },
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
                    "action": { "const": "click" },
                    "target": elem_or_point_target.clone(),
                    "button": { "type": "string", "enum": ["left", "right", "middle"] },
                    "count": { "type": "integer", "minimum": 1, "maximum": 3 },
                    "prefer_control": { "type": "boolean" },
                    "before": shared_cond.clone(),
                    "expect": shared_cond.clone()
                },
                "additionalProperties": false
            }));
        }
        if has_cap("hotkey") {
            variants.push(json!({
                "type": "object",
                "required": ["action", "keys"],
                "properties": {
                    "action": { "const": "hotkey" },
                    "keys": {
                        "type": "array",
                        "items": { "type": "string", "minLength": 1 },
                        "minItems": 1
                    },
                    "target": elem_point_or_window_target.clone(),
                    "before": shared_cond.clone(),
                    "expect": shared_cond.clone()
                },
                "additionalProperties": false
            }));
        }
        if has_cap("scroll") {
            variants.push(json!({
                "type": "object",
                "required": ["action"],
                "properties": {
                    "action": { "const": "scroll" },
                    "target": elem_point_or_window_target,
                    "delta_x": { "type": "integer" },
                    "delta_y": { "type": "integer" },
                    "before": shared_cond.clone(),
                    "expect": shared_cond.clone()
                },
                "additionalProperties": false
            }));
        }
        if has_cap("drag") {
            variants.push(json!({
                "type": "object",
                "required": ["action", "from", "to"],
                "properties": {
                    "action": { "const": "drag" },
                    "from": elem_or_point_target.clone(),
                    "to": elem_or_point_target,
                    "button": { "type": "string", "enum": ["left", "right", "middle"] },
                    "steps": { "type": "integer", "minimum": 1, "maximum": 200 },
                    "before": shared_cond.clone(),
                    "expect": shared_cond.clone()
                },
                "additionalProperties": false
            }));
        }
        if has_cap("invoke") {
            variants.push(json!({
                "type": "object",
                "required": ["action", "target"],
                "properties": {
                    "action": { "const": "invoke" },
                    "target": element_ref_obj_schema.clone(),
                    "before": shared_cond.clone(),
                    "expect": shared_cond.clone()
                },
                "additionalProperties": false
            }));
        }
        if has_cap("set_value") {
            variants.push(json!({
                "type": "object",
                "required": ["action", "target", "value"],
                "properties": {
                    "action": { "const": "set_value" },
                    "target": element_ref_obj_schema.clone(),
                    "value": { "type": "string" },
                    "before": shared_cond.clone(),
                    "expect": shared_cond.clone()
                },
                "additionalProperties": false
            }));
        }
        if has_cap("select") {
            variants.push(json!({
                "type": "object",
                "required": ["action", "target"],
                "properties": {
                    "action": { "const": "select" },
                    "target": element_ref_obj_schema,
                    "before": shared_cond.clone(),
                    "expect": shared_cond
                },
                "additionalProperties": false
            }));
        }

        json!({
            "type": "object",
            "properties": {
                "before": condition_schema.clone(),
                "expect": condition_schema
            },
            "oneOf": variants
        })
    };

    let mut tools = vec![json!({
        "name": "desktop_status",
        "description": "Check daemon status, capabilities, owner, or prior operation_id receipt without claiming desktop.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "operation_id": { "type": "string" }
            },
            "additionalProperties": false
        }
    })];

    if has_cap("desktop_windows") {
        tools.push(json!({
            "name": "desktop_windows",
            "description": "List windows and matching tray/taskbar items with bounds and wakeable ids.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string" },
                    "include_tray": { "type": "boolean", "default": false }
                },
                "additionalProperties": false
            }
        }));
    }

    tools.push(json!({
        "name": "desktop_observe",
        "description": "Observe foreground window via compact UIA refs (@sN:eM) and/or frame.",
        "inputSchema": {
            "type": "object",
            "properties": observe_props,
            "additionalProperties": false
        }
    }));

    if has_cap("desktop_zoom") {
        let mut zoom_props = json!({
            "snapshot_id": { "type": "string", "minLength": 1 },
            "region": {
                "type": "array",
                "items": { "type": "integer" },
                "minItems": 4,
                "maxItems": 4
            },
            "detail": { "type": "string", "enum": ["brief", "normal", "full"], "default": "normal" }
        });
        if ocr_available {
            zoom_props["ocr"] = json!({ "type": "boolean", "default": false });
        }
        tools.push(json!({
            "name": "desktop_zoom",
            "description": "Crop cached current-epoch snapshot region [left,top,width,height] to a tiny image_id.",
            "inputSchema": {
                "type": "object",
                "required": ["snapshot_id", "region"],
                "properties": zoom_props,
                "additionalProperties": false
            }
        }));
    }

    let act_desc = if is_phase1a_only {
        "Run verified idempotent type_text steps under operation_id."
    } else {
        "Run verified idempotent desktop steps (element refs, epoch image points, or wakeable window/tray ids)."
    };

    tools.push(json!({
        "name": "desktop_act_batch",
        "description": act_desc,
        "inputSchema": {
            "type": "object",
            "required": ["operation_id", "steps"],
            "properties": {
                "operation_id": { "type": "string", "minLength": 1 },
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
            "description": "Launch, reuse, or wake a tray/single-instance app under operation_id and verify its window.",
            "inputSchema": {
                "type": "object",
                "required": ["operation_id", "app"],
                "properties": {
                    "operation_id": { "type": "string", "minLength": 1 },
                    "app": { "type": "string", "minLength": 1 },
                    "document": { "type": "string", "minLength": 1 },
                    "reuse_existing": { "type": "boolean", "default": true },
                    "timeout_ms": { "type": "integer", "minimum": 500, "maximum": 30000 }
                },
                "additionalProperties": false
            }
        }));
    }

    tools.push(json!({
        "name": "desktop_control",
        "description": "Fast-lane pause, resume, stop, or release active desktop control.",
        "inputSchema": {
            "type": "object",
            "required": ["action"],
            "properties": {
                "action": { "type": "string", "enum": ["pause", "resume", "stop", "release"] }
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
        for v in variants {
            assert_eq!(v["additionalProperties"], false);
        }
        // `focus` strictly disallows `before` and restricts `expect` to `window_focused` only
        let focus_v = variants
            .iter()
            .find(|v| v["properties"]["action"]["const"] == "focus")
            .unwrap();
        assert!(focus_v["properties"].get("before").is_none());
        let focus_expect_props = focus_v["properties"]["expect"]["properties"]
            .as_object()
            .unwrap();
        assert_eq!(focus_expect_props.len(), 1);
        assert!(focus_expect_props.contains_key("window_focused"));
        assert_eq!(focus_v["properties"]["expect"]["additionalProperties"], false);

        // desktop_windows exposes include_tray for compact-by-default taskbar/tray inspection
        let win_tool = tools
            .iter()
            .find(|t| t["name"] == "desktop_windows")
            .unwrap();
        assert!(win_tool["inputSchema"]["properties"]
            .get("include_tray")
            .is_some());

        // Context-budget guard: full 7-tool inline schema stays compact (< 7.5 KiB) with zero $ref compatibility risk
        let serialized_json = serde_json::to_string(&tools).unwrap();
        assert!(!serialized_json.contains("\"$ref\""));
        let serialized_bytes = serialized_json.len();
        assert!(
            serialized_bytes < 7_500,
            "tools/list schema too large for low-context budget: {serialized_bytes} B"
        );
    }
}
