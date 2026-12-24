use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};

use aerodesk_protocol::CallerCard;
use chrono::Utc;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BridgeOpEntry {
    pub operation_id: String,
    pub recorded_at_utc: String,
    pub resolved: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct PersistedCallerOps {
    version: u32,
    caller_key: String,
    entries: Vec<BridgeOpEntry>,
}

/// Bridge-side pre-forward operation_id mapping isolated PER CALLER under `%LOCALAPPDATA%\AeroDesk\bridge-ops\<hash>.json`.
///
/// Guarantees:
/// - Persists `operation_id` BEFORE forwarding mutating calls to daemon.
/// - Per-caller file sharding eliminates concurrent overwrite races across multiple running host bridges.
/// - Unbound ephemeral bridges (`stable_binding == false`) stay strictly in memory and never persist or inherit prior sessions.
#[derive(Debug)]
pub struct BridgeOpStore {
    file_path: Option<PathBuf>,
    caller_key: String,
    entries: Vec<BridgeOpEntry>,
    load_error: Option<String>,
}

impl BridgeOpStore {
    fn caller_file_path(root: &Path, caller: &CallerCard) -> PathBuf {
        let mut hasher = Sha256::new();
        hasher.update(caller.host.trim().as_bytes());
        hasher.update([0u8]);
        hasher.update(caller.client_id.trim().as_bytes());
        let digest = hex::encode(hasher.finalize());
        root.join("bridge-ops").join(format!("{}.json", &digest[..16]))
    }

    pub fn load_for_caller(data_root: impl AsRef<Path>, caller: &CallerCard) -> Self {
        let caller_key = caller.identity_key();
        if !caller.stable_binding {
            return Self {
                file_path: None,
                caller_key,
                entries: Vec::new(),
                load_error: None,
            };
        }

        let file_path = Self::caller_file_path(data_root.as_ref(), caller);
        let mut entries = Vec::new();
        let mut load_error = None;

        if file_path.exists() {
            match fs::read_to_string(&file_path) {
                Ok(raw) => match serde_json::from_str::<PersistedCallerOps>(&raw) {
                    Ok(parsed) if parsed.caller_key == caller_key => {
                        entries = parsed.entries;
                    }
                    Ok(_) => {
                        let msg = format!(
                            "caller hash file {} mismatched caller key; refusing overwrite",
                            file_path.display()
                        );
                        eprintln!("[aero-desk mcp] error: {msg}");
                        load_error = Some(msg);
                    }
                    Err(err) => {
                        let backup = file_path.with_extension(format!(
                            "json.corrupt.{}",
                            Utc::now().timestamp()
                        ));
                        let _ = fs::copy(&file_path, &backup);
                        let msg = format!(
                            "corrupt bridge ops file ({err}); preserved and backed up to {}",
                            backup.display()
                        );
                        eprintln!("[aero-desk mcp] error: {msg}");
                        load_error = Some(msg);
                    }
                },
                Err(err) => {
                    let msg = format!("unable to read {}: {err}", file_path.display());
                    eprintln!("[aero-desk mcp] error: {msg}");
                    load_error = Some(msg);
                }
            }
        }

        Self {
            file_path: Some(file_path),
            caller_key,
            entries,
            load_error,
        }
    }

    pub fn load_error(&self) -> Option<&str> {
        self.load_error.as_deref()
    }

    /// Persists an operation_id BEFORE sending the mutating RPC over Named Pipe.
    pub fn record_before_forward(&mut self, operation_id: &str) -> Result<(), String> {
        if let Some(err) = &self.load_error {
            return Err(format!(
                "refusing to overwrite unreadable/corrupt bridge store: {err}"
            ));
        }
        if !self.entries.iter().any(|e| e.operation_id == operation_id) {
            self.entries.push(BridgeOpEntry {
                operation_id: operation_id.to_string(),
                recorded_at_utc: Utc::now().to_rfc3339(),
                resolved: false,
            });
            // Keep bounded history (latest 200 resolved + all unresolved).
            let resolved_count = self.entries.iter().filter(|e| e.resolved).count();
            if resolved_count > 200 {
                let mut to_drop = resolved_count - 200;
                self.entries.retain(|e| {
                    if e.resolved && to_drop > 0 {
                        to_drop -= 1;
                        false
                    } else {
                        true
                    }
                });
            }
            self.flush()?;
        }
        Ok(())
    }

    /// Marks an operation_id as resolved once a definitive outcome (`succeeded` / `failed` / `cancelled`) is confirmed.
    pub fn mark_resolved(&mut self, operation_id: &str) {
        if let Some(entry) = self
            .entries
            .iter_mut()
            .find(|e| e.operation_id == operation_id)
        {
            if !entry.resolved {
                entry.resolved = true;
                let _ = self.flush();
            }
        }
    }

    pub fn is_unresolved(&self, operation_id: &str) -> bool {
        self.entries
            .iter()
            .any(|e| e.operation_id == operation_id && !e.resolved)
    }

    pub fn unresolved(&self) -> Vec<BridgeOpEntry> {
        self.entries
            .iter()
            .filter(|e| !e.resolved)
            .cloned()
            .collect()
    }

    fn flush(&self) -> Result<(), String> {
        if let Some(err) = &self.load_error {
            return Err(format!("bridge store locked due to load error: {err}"));
        }
        let Some(path) = &self.file_path else {
            return Ok(());
        };
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("failed to create bridge-ops directory: {e}"))?;
        }
        let payload = PersistedCallerOps {
            version: 1,
            caller_key: self.caller_key.clone(),
            entries: self.entries.clone(),
        };
        let bytes = serde_json::to_vec_pretty(&payload)
            .map_err(|e| format!("failed to serialize bridge ops: {e}"))?;
        atomic_write_file(path, &bytes)
    }
}

fn atomic_write_file(dest: &Path, bytes: &[u8]) -> Result<(), String> {
    let unique_name = format!(
        "{}.{}.{}.tmp",
        dest.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("bridge"),
        std::process::id(),
        uuid::Uuid::new_v4()
    );
    let tmp = dest.with_file_name(unique_name);

    {
        let mut file =
            File::create(&tmp).map_err(|e| format!("failed to create temp bridge file: {e}"))?;
        file.write_all(bytes)
            .map_err(|e| format!("failed to write temp bridge file: {e}"))?;
        file.sync_all()
            .map_err(|e| format!("failed to sync temp bridge file: {e}"))?;
    }

    replace_file_atomically(&tmp, dest).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        e
    })
}

#[cfg(windows)]
fn replace_file_atomically(src: &Path, dst: &Path) -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt;

    const MOVEFILE_REPLACE_EXISTING: u32 = 0x1;
    const MOVEFILE_WRITE_THROUGH: u32 = 0x8;

    extern "system" {
        fn MoveFileExW(
            existing_file_name: *const u16,
            new_file_name: *const u16,
            flags: u32,
        ) -> i32;
    }

    let src_w: Vec<u16> = src.as_os_str().encode_wide().chain(Some(0)).collect();
    let dst_w: Vec<u16> = dst.as_os_str().encode_wide().chain(Some(0)).collect();
    let ok = unsafe {
        MoveFileExW(
            src_w.as_ptr(),
            dst_w.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    };
    if ok != 0 {
        Ok(())
    } else {
        Err(format!(
            "MoveFileExW failed: {}",
            std::io::Error::last_os_error()
        ))
    }
}

#[cfg(not(windows))]
fn replace_file_atomically(src: &Path, dst: &Path) -> Result<(), String> {
    fs::rename(src, dst).map_err(|e| format!("failed to rename temp bridge file: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn per_caller_sharding_prevents_concurrent_bridge_overwrite_and_ephemeral_stays_in_memory() {
        let root = std::env::temp_dir()
            .join("aerodesk_tests")
            .join(format!("bridge_shard_{}", uuid::Uuid::new_v4()));
        let caller_a = CallerCard::new("antigravity", "conv-a", None, true);
        let caller_b = CallerCard::new("codex", "conv-b", None, true);
        let ephemeral = CallerCard::new("antigravity", "ephemeral-1", None, false);

        // Two bridges write concurrently without overwriting each other's files
        let mut store_a = BridgeOpStore::load_for_caller(&root, &caller_a);
        let mut store_b = BridgeOpStore::load_for_caller(&root, &caller_b);
        store_a.record_before_forward("draft-a").unwrap();
        store_b.record_before_forward("draft-b").unwrap();

        let mut store_eph = BridgeOpStore::load_for_caller(&root, &ephemeral);
        store_eph.record_before_forward("draft-eph").unwrap();

        // Reload both stable callers: both records intact!
        let reloaded_a = BridgeOpStore::load_for_caller(&root, &caller_a);
        let reloaded_b = BridgeOpStore::load_for_caller(&root, &caller_b);
        assert_eq!(reloaded_a.unresolved().len(), 1);
        assert_eq!(reloaded_a.unresolved()[0].operation_id, "draft-a");
        assert_eq!(reloaded_b.unresolved().len(), 1);
        assert_eq!(reloaded_b.unresolved()[0].operation_id, "draft-b");

        // Reload ephemeral caller: never persisted or inherited!
        let reloaded_eph = BridgeOpStore::load_for_caller(&root, &ephemeral);
        assert!(reloaded_eph.unresolved().is_empty());

        let _ = fs::remove_dir_all(&root);
    }
}
