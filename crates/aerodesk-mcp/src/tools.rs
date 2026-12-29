use serde_json::{json, Map, Value};

/// Generates the MCP `tools/list` array strictly matching actually implemented daemon capabilities.
/// Unimplemented tools (including `desktop_skill` when not advertised) are NEVER exposed as hollow stubs.
pub fn tools_list_for_capabilities(ocr_available: bool, capabilities: &[String]) -> Vec<Value> {
    let has_cap = |name: &str| capabilities.iter().any(|c| c == name);

    let mut observe_props = json!({
        "view": { "type": "string", "enum": ["auto", "image", "tree", "both"] },
        "detail": { "type": "string", "enum": ["brief", "normal", "full"] },
        "max_edge": { "type": "integer", "minimum": 320, "maximum": 2560 },
        "copy_to_clipboard": { "type": "boolean" },
        "caller_label": { "type": "string" },
        "mode": { "type": "string", "enum": ["normal", "turbo"] }
    });

    if has_cap("observe_window_id") {
        observe_props["window_id"] = json!({ "type": "string" });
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
        observe_props["ocr"] = json!({ "type": "boolean" });
    }

    let allow_image_point = has_cap("image_point");
    let element_ref_obj_schema = json!({
        "type": "object",
        "required": ["ref"],
        "properties": { "ref": { "type": "string" } },
        "additionalProperties": false
    });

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
        let elem_or_point_target = if allow_image_point {
            json!({
                "type": "object",
                "properties": {
                    "ref": { "type": "string" },
                    "image_id": { "type": "string" },
                    "x": { "type": "integer" },
                    "y": { "type": "integer" }
                },
                "additionalProperties": false,
                "oneOf": [
                    { "required": ["ref"], "maxProperties": 1 },
                    { "required": ["image_id", "x", "y"], "maxProperties": 3 }
                ]
            })
        } else {
            element_ref_obj_schema.clone()
        };
        let has_window_target = has_cap("hotkey") || has_cap("scroll");
        let has_button_action = has_cap("click") || has_cap("drag");
        let parent_target_schema = if has_window_target {
            if allow_image_point {
                json!({
                    "type": "object",
                    "properties": {
                        "ref": { "type": "string" },
                        "image_id": { "type": "string" },
                        "x": { "type": "integer" },
                        "y": { "type": "integer" },
                        "window_id": { "type": "string" }
                    },
                    "additionalProperties": false,
                    "oneOf": [
                        { "required": ["ref"], "maxProperties": 1 },
                        { "required": ["image_id", "x", "y"], "maxProperties": 3 },
                        { "required": ["window_id"], "maxProperties": 1 }
                    ]
                })
            } else {
                json!({
                    "type": "object",
                    "properties": {
                        "ref": { "type": "string" },
                        "window_id": { "type": "string" }
                    },
                    "additionalProperties": false,
                    "oneOf": [
                        { "required": ["ref"], "maxProperties": 1 },
                        { "required": ["window_id"], "maxProperties": 1 }
                    ]
                })
            }
        } else {
            elem_or_point_target.clone()
        };

        let condition_schema = json!({
            "type": "object",
            "properties": {
                "value_equals": { "type": "string" },
                "value_contains": { "type": "string" },
                "window_focused": { "type": "string", "description": "window_id only (not title)" },
                "element_selected": { "type": "boolean" }
            },
            "additionalProperties": false
        });
        let focus_expect_schema = json!({
            "type": "object",
            "properties": {
                "window_focused": {}
            },
            "additionalProperties": false
        });

        // Shared placeholders allow parent `steps.items.properties` to enforce full target/button/condition
        // schemas once while every `oneOf` branch strictly keeps `additionalProperties: false` and narrows
        // allowed target shapes without any external `$ref`.
        let shared_prop = json!({});
        let ref_only_target = if !has_window_target && !allow_image_point {
            shared_prop.clone()
        } else {
            json!({ "required": ["ref"] })
        };
        let click_target = if !has_window_target {
            shared_prop.clone()
        } else if allow_image_point {
            json!({ "oneOf": [{ "required": ["ref"] }, { "required": ["image_id"] }] })
        } else {
            json!({ "required": ["ref"] })
        };

        let mut variants = vec![json!({
            "required": ["action", "target", "text"],
            "properties": {
                "action": { "const": "type_text" },
                "target": ref_only_target.clone(),
                "text": { "type": "string" },
                "before": shared_prop.clone(),
                "expect": shared_prop.clone()
            },
            "additionalProperties": false
        })];

        if has_cap("focus") {
            variants.push(json!({
                "required": ["action", "window_id"],
                "properties": {
                    "action": { "const": "focus" },
                    "window_id": { "type": "string" },
                    "expect": focus_expect_schema
                },
                "additionalProperties": false
            }));
        }
        if has_cap("click") {
            variants.push(json!({
                "required": ["action", "target"],
                "properties": {
                    "action": { "const": "click" },
                    "target": click_target,
                    "button": shared_prop.clone(),
                    "count": { "type": "integer", "minimum": 1, "maximum": 3 },
                    "prefer_control": { "type": "boolean" },
                    "before": shared_prop.clone(),
                    "expect": shared_prop.clone()
                },
                "additionalProperties": false
            }));
        }
        if has_cap("hotkey") {
            variants.push(json!({
                "required": ["action", "keys"],
                "properties": {
                    "action": { "const": "hotkey" },
                    "keys": {
                        "type": "array",
                        "items": { "type": "string" },
                        "minItems": 1
                    },
                    "target": shared_prop.clone(),
                    "before": shared_prop.clone(),
                    "expect": shared_prop.clone()
                },
                "additionalProperties": false
            }));
        }
        if has_cap("scroll") {
            variants.push(json!({
                "required": ["action"],
                "properties": {
                    "action": { "const": "scroll" },
                    "target": shared_prop.clone(),
                    "delta_x": { "type": "integer" },
                    "delta_y": { "type": "integer" },
                    "before": shared_prop.clone(),
                    "expect": shared_prop.clone()
                },
                "additionalProperties": false
            }));
        }
        if has_cap("drag") {
            variants.push(json!({
                "required": ["action", "from", "to"],
                "properties": {
                    "action": { "const": "drag" },
                    "from": elem_or_point_target.clone(),
                    "to": elem_or_point_target,
                    "button": shared_prop.clone(),
                    "steps": { "type": "integer", "minimum": 1, "maximum": 200 },
                    "before": shared_prop.clone(),
                    "expect": shared_prop.clone()
                },
                "additionalProperties": false
            }));
        }
        if has_cap("invoke") {
            variants.push(json!({
                "required": ["action", "target"],
                "properties": {
                    "action": { "const": "invoke" },
                    "target": ref_only_target.clone(),
                    "before": shared_prop.clone(),
                    "expect": shared_prop.clone()
                },
                "additionalProperties": false
            }));
        }
        if has_cap("set_value") {
            variants.push(json!({
                "required": ["action", "target", "value"],
                "properties": {
                    "action": { "const": "set_value" },
                    "target": ref_only_target.clone(),
                    "value": { "type": "string" },
                    "before": shared_prop.clone(),
                    "expect": shared_prop.clone()
                },
                "additionalProperties": false
            }));
        }
        if has_cap("select") {
            variants.push(json!({
                "required": ["action", "target"],
                "properties": {
                    "action": { "const": "select" },
                    "target": ref_only_target,
                    "before": shared_prop.clone(),
                    "expect": shared_prop
                },
                "additionalProperties": false
            }));
        }

        let mut step_props = Map::new();
        step_props.insert("target".into(), parent_target_schema);
        if has_button_action {
            step_props.insert(
                "button".into(),
                json!({ "type": "string", "enum": ["left", "right", "middle"] }),
            );
        }
        step_props.insert("before".into(), condition_schema.clone());
        step_props.insert("expect".into(), condition_schema);

        json!({
            "type": "object",
            "properties": Value::Object(step_props),
            "oneOf": variants
        })
    };

    let mut tools = vec![json!({
        "name": "desktop_status",
        "description": "Check owner/op; no claim.",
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
            "description": "List windows/tray (query,caller_label,mode=normal|turbo). Focus wakeable; observe non_activating.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string" },
                    "include_tray": { "type": "boolean" },
                    "caller_label": { "type": "string" },
                    "mode": { "type": "string", "enum": ["normal", "turbo"] }
                },
                "additionalProperties": false
            }
        }));
    }

    tools.push(json!({
        "name": "desktop_observe",
        "description": "view=both: img+@sN:eM (truncated->full; max_edge=1600/1920); clip=img/both/region.",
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
                "maxItems": 4,
                "description": "Img [left,top,w,h] 0..WxH (no *scale)."
            },
            "detail": { "type": "string", "enum": ["brief", "normal", "full"] },
            "copy_to_clipboard": { "type": "boolean" }
        });
        if ocr_available {
            zoom_props["ocr"] = json!({ "type": "boolean" });
        }
        tools.push(json!({
            "name": "desktop_zoom",
            "description": "One crop. View<=90s; copy latest; click<=30s.",
            "inputSchema": {
                "type": "object",
                "required": ["snapshot_id", "region"],
                "properties": zoom_props,
                "additionalProperties": false
            }
        }));
    }

    let act_desc = if is_phase1a_only {
        "Verified idempotent type_text steps."
    } else {
        "post_observe=both; prefer invoke/click @ref; set_value no focus."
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
                },
                "post_observe": { "type": "string", "enum": ["none", "auto", "tree", "image", "both"] },
                "caller_label": { "type": "string" },
                "mode": { "type": "string", "enum": ["normal", "turbo"] }
            },
            "additionalProperties": false
        }
    }));

    if has_cap("desktop_launch_app") {
        tools.push(json!({
            "name": "desktop_launch_app",
            "description": "Launch/wake app/.exe/UWP (no Win+S); post_observe=both.",
            "inputSchema": {
                "type": "object",
                "required": ["operation_id", "app"],
                "properties": {
                    "operation_id": { "type": "string", "minLength": 1 },
                    "app": { "type": "string", "minLength": 1 },
                    "document": { "type": "string" },
                    "reuse_existing": { "type": "boolean" },
                    "timeout_ms": { "type": "integer", "minimum": 500, "maximum": 30000 },
                    "post_observe": { "type": "string", "enum": ["none", "auto", "tree", "image", "both"] },
                    "caller_label": { "type": "string" },
                    "mode": { "type": "string", "enum": ["normal", "turbo"] }
                },
                "additionalProperties": false
            }
        }));
    }

    // Strictly expose only user/agent control actions; internal remote_hold/remote_release are never exposed in MCP.
    tools.push(json!({
        "name": "desktop_control",
        "description": "release: close self-opened windows/tabs & restore scene (keep user/results); pause/resume/stop.",
        "inputSchema": {
            "type": "object",
            "required": ["action"],
            "properties": {
                "action": { "type": "string", "enum": ["pause", "resume", "stop", "release"] }
            },
            "additionalProperties": false
        }
    }));

    if has_cap("desktop_skill") {
        tools.push(json!({
            "name": "desktop_skill",
            "description": "Manage recipes (hints auto).",
            "inputSchema": {
                "type": "object",
                "required": ["action"],
                "properties": {
                    "action": { "type": "string", "enum": ["list", "get", "save", "mark", "rollback"] },
                    "skill_id": { "type": "string" },
                    "app": { "type": "string" },
                    "title": { "type": "string" },
                    "skill": { "type": "object" },
                    "success": { "type": "boolean" },
                    "note": { "type": "string" }
                },
                "additionalProperties": false
            }
        }));
    }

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
        assert!(obs_props.get("copy_to_clipboard").is_some());

        let with_caps = phase1a_tools_list(true, &["observe_window_id".into()]);
        assert!(with_caps[1]["inputSchema"]["properties"].get("ocr").is_some());
        assert!(with_caps[1]["inputSchema"]["properties"]
            .get("window_id")
            .is_some());
    }

    #[test]
    fn phase1b_without_skill_cap_exposes_seven_live_tools_and_hides_desktop_skill() {
        let caps: Vec<String> = PHASE1B_FULL_CAPABILITIES
            .iter()
            .map(|s| (*s).to_string())
            .collect();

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

        // observe and zoom expose copy_to_clipboard and never expose scope; zoom warns against double-scaling
        let obs_tool = tools
            .iter()
            .find(|t| t["name"] == "desktop_observe")
            .unwrap();
        assert_eq!(
            obs_tool["inputSchema"]["properties"]["copy_to_clipboard"]["type"],
            "boolean"
        );
        assert_eq!(
            obs_tool["inputSchema"]["properties"]["max_edge"]["type"],
            "integer"
        );
        assert!(obs_tool["inputSchema"]["properties"].get("scope").is_none());
        let zoom_tool = tools
            .iter()
            .find(|t| t["name"] == "desktop_zoom")
            .unwrap();
        assert_eq!(
            zoom_tool["inputSchema"]["properties"]["copy_to_clipboard"]["type"],
            "boolean"
        );
        assert!(zoom_tool["inputSchema"]["properties"].get("scope").is_none());
        let region_desc = zoom_tool["inputSchema"]["properties"]["region"]["description"]
            .as_str()
            .unwrap();
        assert!(region_desc.contains("[left,top,w,h]"));
        assert!(region_desc.contains("scale"));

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

        // desktop_control strictly restricts MCP actions (never remote_hold/remote_release)
        let ctrl_tool = tools
            .iter()
            .find(|t| t["name"] == "desktop_control")
            .unwrap();
        let ctrl_actions: Vec<&str> = ctrl_tool["inputSchema"]["properties"]["action"]["enum"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert_eq!(ctrl_actions, vec!["pause", "resume", "stop", "release"]);

        // act_batch exposes per-action oneOf variants with shared parent target/button/condition schemas
        let act_tool = tools
            .iter()
            .find(|t| t["name"] == "desktop_act_batch")
            .unwrap();
        assert!(act_tool["inputSchema"]["properties"].get("scope").is_none());
        assert_eq!(
            act_tool["inputSchema"]["properties"]["post_observe"]["enum"],
            json!(["none", "auto", "tree", "image", "both"])
        );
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
        assert!(
            act_tool["inputSchema"]["properties"]["steps"]["items"]["properties"]["expect"]
                ["properties"]["window_focused"]["description"]
                .as_str()
                .is_some_and(|d| d.contains("window_id")),
            "window_focused schema must guide models to pass window_id rather than title"
        );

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

    #[test]
    fn phase3_with_desktop_skill_and_ocr_exposes_eight_tools_within_6800_bytes() {
        let mut caps: Vec<String> = PHASE1B_FULL_CAPABILITIES
            .iter()
            .map(|s| (*s).to_string())
            .collect();
        caps.push("desktop_skill".into());

        let tools = tools_list_for_capabilities(true, &caps);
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
                "desktop_control",
                "desktop_skill"
            ]
        );

        let skill_tool = tools
            .iter()
            .find(|t| t["name"] == "desktop_skill")
            .unwrap();
        assert_eq!(skill_tool["inputSchema"]["additionalProperties"], false);
        assert_eq!(skill_tool["inputSchema"]["required"], json!(["action"]));
        assert_eq!(
            skill_tool["inputSchema"]["properties"]["action"]["enum"],
            json!(["list", "get", "save", "mark", "rollback"])
        );
        for field in ["skill_id", "app", "title", "skill", "success", "note"] {
            assert!(
                skill_tool["inputSchema"]["properties"].get(field).is_some(),
                "desktop_skill missing field {field}"
            );
        }
        assert!(skill_tool["inputSchema"]["properties"].get("scope").is_none());

        let ctrl_tool = tools
            .iter()
            .find(|t| t["name"] == "desktop_control")
            .unwrap();
        assert_eq!(
            ctrl_tool["inputSchema"]["properties"]["action"]["enum"],
            json!(["pause", "resume", "stop", "release"])
        );
        let ctrl_desc = ctrl_tool["description"].as_str().unwrap_or("");
        assert!(
            ctrl_desc.contains("close self-opened windows/tabs")
                && ctrl_desc.contains("restore scene")
                && ctrl_desc.contains("keep user/results"),
            "desktop_control description must remind callers to restore scene before release: {ctrl_desc}"
        );
        for name in [
            "desktop_windows",
            "desktop_observe",
            "desktop_launch_app",
            "desktop_act_batch",
        ] {
            let tool = tools.iter().find(|t| t["name"] == name).unwrap();
            assert_eq!(
                tool["inputSchema"]["properties"]["caller_label"]["type"],
                "string",
                "{name} must expose optional caller_label"
            );
            assert_eq!(
                tool["inputSchema"]["properties"]["mode"]["enum"],
                json!(["normal", "turbo"]),
                "{name} must expose optional mode=normal|turbo"
            );
        }

        let serialized_json = serde_json::to_string(&tools).unwrap();
        assert!(!serialized_json.contains("\"$ref\""));
        assert!(!serialized_json.contains("remote_hold"));
        assert!(!serialized_json.contains("remote_release"));
        let serialized_bytes = serialized_json.len();
        assert!(
            serialized_bytes < 7_500,
            "8-tool schema exceeded hard 7500 B budget: {serialized_bytes} B"
        );
        assert!(
            serialized_bytes < 6_800,
            "8-tool schema with ocr=true exceeded compact 6800 B target: {serialized_bytes} B"
        );
    }
}
