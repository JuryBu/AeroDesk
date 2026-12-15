use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::caller::CallerCard;
use crate::types::ErrorCode;

/// Maximum single UTF-8 JSONL frame size (16 MiB, protects against runaway allocations while allowing high-res frames).
pub const MAX_JSONL_LINE_BYTES: usize = 16 * 1024 * 1024;

/// Distinguishes regular business connections from fast-lane control connections (`pause`/`stop`/`shutdown`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum IpcChannelKind {
    #[default]
    Business,
    Control,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HelloParams {
    pub version: u32,
    #[serde(default)]
    pub channel: IpcChannelKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caller: Option<CallerCard>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HelloResult {
    pub version: u32,
    pub ocr_available: bool,
    pub capabilities: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<u32>,
}

/// Single JSONL request sent over Named Pipe from MCP bridge / Winter client to daemon.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IpcRequest {
    /// Connection-scoped request id (never reused as cross-reconnect operation_id).
    pub id: u64,
    pub method: String,
    #[serde(default)]
    pub params: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caller: Option<CallerCard>,
    #[serde(default)]
    pub channel: IpcChannelKind,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IpcError {
    pub code: ErrorCode,
    pub message: String,
}

/// Single JSONL response returned by daemon.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IpcResponse {
    pub id: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<IpcError>,
}

impl IpcResponse {
    pub fn ok(id: u64, result: Value) -> Self {
        Self {
            id,
            result: Some(result),
            error: None,
        }
    }

    pub fn err(id: u64, code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            id,
            result: None,
            error: Some(IpcError {
                code,
                message: message.into(),
            }),
        }
    }
}

/// Encodes a serializable frame as a single UTF-8 JSONL line terminated by `\n`.
pub fn encode_jsonl_line<T: Serialize>(value: &T) -> Result<String, serde_json::Error> {
    let mut line = serde_json::to_string(value)?;
    line.push('\n');
    Ok(line)
}

/// Decodes a single UTF-8 JSONL line with size guard.
pub fn decode_jsonl_line<T: for<'de> Deserialize<'de>>(line: &str) -> Result<T, String> {
    if line.len() > MAX_JSONL_LINE_BYTES {
        return Err(format!(
            "IPC frame exceeded max size {} bytes",
            MAX_JSONL_LINE_BYTES
        ));
    }
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return Err("empty IPC line".into());
    }
    serde_json::from_str(trimmed).map_err(|e| format!("invalid JSONL frame: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn jsonl_roundtrip_preserves_embedded_newlines() {
        let req = IpcRequest {
            id: 1,
            method: "hello".into(),
            params: json!({"version": 1, "note": "line1\nline2"}),
            caller: None,
            channel: IpcChannelKind::Business,
        };
        let encoded = encode_jsonl_line(&req).unwrap();
        assert_eq!(encoded.matches('\n').count(), 1);
        let decoded: IpcRequest = decode_jsonl_line(&encoded).unwrap();
        assert_eq!(decoded, req);
    }
}
