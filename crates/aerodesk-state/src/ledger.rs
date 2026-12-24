use std::collections::HashMap;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};

use aerodesk_protocol::{
    ActBatchResult, ActionEffect, ActionPhase, CallerCard, ConfirmationPrompt, ErrorCode, Evidence,
    NextHint, OperationRecordSummary,
};
use chrono::Utc;
use serde::{Deserialize, Serialize};

/// Upper bound of retained terminal records (all unresolved records are always preserved).
const MAX_TERMINAL_RECORDS: usize = 1000;

/// Minimal persisted record per `(caller_identity, operation_id)`.
/// Intentionally stores ONLY SHA-256 fingerprint, target ref id, phase/effect, and progress — never plaintext user input.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredOperation {
    pub caller_key: String,
    pub operation_id: String,
    pub request_fingerprint: String,
    pub target_hint: Option<String>,
    pub phase: ActionPhase,
    pub effect: ActionEffect,
    pub completed: usize,
    pub stopped_at: Option<usize>,
    pub code: Option<ErrorCode>,
    /// Exact V4.6+ extended error code when `code` stores a V4.5-compatible fallback
    /// (`stale_ref`) so rolling back to V4.5 never marks `operation-ledger.json` corrupt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub v2_code: Option<ErrorCode>,
    pub evidence: Option<Evidence>,
    pub next: Option<NextHint>,
    pub message: Option<String>,
    pub execution_attempts: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confirmation: Option<ConfirmationPrompt>,
    /// True when the daemon explicitly finished this batch in `Submitted / Unverified`
    /// (clean submission without target proof) rather than crashing mid-flight.
    #[serde(default)]
    pub submitted_stopped: bool,
    pub updated_at_utc: String,
}

impl StoredOperation {
    pub fn effective_code(&self) -> Option<ErrorCode> {
        self.v2_code.or(self.code)
    }

    pub fn to_result(&self) -> ActBatchResult {
        ActBatchResult {
            ok: self.phase == ActionPhase::Succeeded && self.effect == ActionEffect::Confirmed,
            operation_id: self.operation_id.clone(),
            phase: self.phase,
            effect: self.effect,
            completed: self.completed,
            stopped_at: self.stopped_at,
            code: self.effective_code(),
            evidence: self.evidence.clone(),
            next: self.next,
            message: self.message.clone(),
            owner: None,
            execution_attempts: Some(self.execution_attempts),
            confirmation: self.confirmation.clone(),
            post_observe: None,
        }
    }

    pub fn is_unresolved(&self) -> bool {
        if self.effective_code() == Some(ErrorCode::ConfirmationRequired) || self.submitted_stopped {
            return false;
        }
        matches!(
            self.phase,
            ActionPhase::Prepared | ActionPhase::Submitted | ActionPhase::Unknown
        )
    }
}

/// Splits an error code into `(v45_compatible_code, optional_v46_exact_code)` for on-disk ledger
/// storage so downgrading back to V4.5 never fails JSON deserialization on new enum variants.
fn split_persisted_code(code: Option<ErrorCode>) -> (Option<ErrorCode>, Option<ErrorCode>) {
    match code {
        Some(
            c @ (ErrorCode::SessionPaused
            | ErrorCode::UserDeclined
            | ErrorCode::ApprovalUnavailable),
        ) => (Some(ErrorCode::StaleRef), Some(c)),
        other => (other, None),
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct PersistedLedgerFile {
    version: u32,
    records: HashMap<String, StoredOperation>,
}

/// Outcome when inspecting or beginning an operation_id before executing any desktop mutation.
#[derive(Debug, Clone)]
pub enum BeginOperationOutcome {
    /// New operation recorded atomically with `Submitted` intent; caller may execute exactly once.
    ProceedNew,
    /// Identical `(caller, operation_id, fingerprint)` already finished; return cached receipt without re-executing.
    ReplayTerminal(ActBatchResult),
    /// Identical `(caller, operation_id, fingerprint)` is still in flight or unknown; never re-execute.
    InFlightOrUnknown(ActBatchResult),
    /// Same `(caller, operation_id)` arrived with a different payload fingerprint.
    Conflict(ActBatchResult),
}

/// Persistent idempotent operation ledger isolated per caller contact card.
#[derive(Debug)]
pub struct OperationLedger {
    path: PathBuf,
    records: HashMap<String, StoredOperation>,
    /// Set when existing ledger on disk could not be read or parsed; refuses blind writes as empty ledger.
    load_error: Option<String>,
}

impl OperationLedger {
    /// Collision-free composite key encoding `(host, client_id, operation_id)` via JSON array.
    fn composite_key(caller: &CallerCard, operation_id: &str) -> String {
        serde_json::to_string(&(caller.host.trim(), caller.client_id.trim(), operation_id))
            .unwrap_or_else(|_| format!("{}::{}", caller.identity_key(), operation_id))
    }

    /// Loads existing ledger from disk, normalizing any interrupted `Submitted` records
    /// into honest `Unknown / Unverified` outcomes so restarts never replay interrupted writes.
    /// Corrupt JSON files are quarantined to `.corrupt.<ts>` instead of being silently erased.
    pub fn load_or_new(path: impl AsRef<Path>) -> Self {
        let path = path.as_ref().to_path_buf();
        let mut records = HashMap::new();
        let mut needs_flush = false;
        let mut load_error = None;

        if path.exists() {
            match fs::read_to_string(&path) {
                Ok(raw) => match serde_json::from_str::<PersistedLedgerFile>(&raw) {
                    Ok(parsed) => {
                        for (k, mut rec) in parsed.records {
                            if (rec.phase == ActionPhase::Submitted && !rec.submitted_stopped)
                                || (rec.phase == ActionPhase::Prepared
                                    && rec.code != Some(ErrorCode::ConfirmationRequired))
                            {
                                rec.phase = ActionPhase::Unknown;
                                rec.effect = ActionEffect::Unverified;
                                rec.stopped_at = Some(rec.completed + 1);
                                rec.code = Some(ErrorCode::OutcomeUnknown);
                                rec.v2_code = None;
                                rec.next = Some(NextHint::InspectTarget);
                                rec.message = Some(
                                    "Operation was interrupted before completion could be verified; inspect target before retrying."
                                        .into(),
                                );
                                rec.updated_at_utc = Utc::now().to_rfc3339();
                                needs_flush = true;
                            }
                            records.insert(k, rec);
                        }
                    }
                    Err(err) => {
                        let backup = path.with_extension(format!(
                            "json.corrupt.{}",
                            Utc::now().timestamp()
                        ));
                        let _ = fs::copy(&path, &backup);
                        let msg = format!(
                            "corrupt ledger JSON ({err}); preserved original and backed up to {}",
                            backup.display()
                        );
                        eprintln!("[aerodesk ledger] error: {msg}");
                        load_error = Some(msg);
                    }
                },
                Err(err) => {
                    let msg = format!("unable to read existing ledger {}: {err}", path.display());
                    eprintln!("[aerodesk ledger] error: {msg}");
                    load_error = Some(msg);
                }
            }
        }

        let ledger = Self {
            path,
            records,
            load_error,
        };
        if needs_flush && ledger.load_error.is_none() {
            let _ = ledger.flush();
        }
        ledger
    }

    pub fn load_error(&self) -> Option<&str> {
        self.load_error.as_deref()
    }

    /// Pure read-only lookup checking whether `(caller, operation_id)` already exists,
    /// without mutating ledger or acquiring desktop ownership.
    pub fn peek_existing(
        &self,
        caller: &CallerCard,
        operation_id: &str,
        request_fingerprint: &str,
    ) -> Option<BeginOperationOutcome> {
        let key = Self::composite_key(caller, operation_id);
        let existing = self.records.get(&key)?;

        if existing.request_fingerprint != request_fingerprint {
            return Some(BeginOperationOutcome::Conflict(ActBatchResult {
                ok: false,
                operation_id: operation_id.to_string(),
                phase: ActionPhase::Failed,
                effect: ActionEffect::None,
                completed: 0,
                stopped_at: Some(1),
                code: Some(ErrorCode::OperationConflict),
                evidence: None,
                next: Some(NextHint::CheckOperationDiff),
                message: Some(
                    "Same operation_id received with different parameters; refusing to execute."
                        .into(),
                ),
                owner: None,
                execution_attempts: Some(existing.execution_attempts),
                confirmation: None,
                post_observe: None,
            }));
        }

        if existing.is_unresolved() {
            let mut res = existing.to_result();
            res.ok = false;
            res.phase = ActionPhase::Unknown;
            res.effect = ActionEffect::Unverified;
            res.code = Some(ErrorCode::OutcomeUnknown);
            res.next = Some(NextHint::InspectTarget);
            res.stopped_at = Some(existing.completed + 1);
            return Some(BeginOperationOutcome::InFlightOrUnknown(res));
        }

        Some(BeginOperationOutcome::ReplayTerminal(existing.to_result()))
    }

    /// Atomically registers intent before any mutation happens.
    pub fn begin_operation(
        &mut self,
        caller: &CallerCard,
        operation_id: &str,
        request_fingerprint: &str,
        target_hint: Option<String>,
    ) -> Result<BeginOperationOutcome, String> {
        if let Some(err) = &self.load_error {
            return Err(format!(
                "refusing to execute against unreadable/corrupt ledger (never treated as empty): {err}"
            ));
        }
        if let Some(existing) = self.peek_existing(caller, operation_id, request_fingerprint) {
            return Ok(existing);
        }

        let caller_key = caller.identity_key();
        let key = Self::composite_key(caller, operation_id);
        let record = StoredOperation {
            caller_key,
            operation_id: operation_id.to_string(),
            request_fingerprint: request_fingerprint.to_string(),
            target_hint,
            phase: ActionPhase::Submitted,
            effect: ActionEffect::Unverified,
            completed: 0,
            stopped_at: Some(1),
            code: None,
            v2_code: None,
            evidence: None,
            next: None,
            message: None,
            execution_attempts: 1,
            confirmation: None,
            submitted_stopped: false,
            updated_at_utc: Utc::now().to_rfc3339(),
        };
        self.records.insert(key, record);
        self.evict_excess_terminal_records();
        self.flush()?;
        Ok(BeginOperationOutcome::ProceedNew)
    }

    /// Records a pre-execution confirmation stop (`execution_attempts = 0`) so callers can
    /// query the server-bound `ConfirmationPrompt` via `desktop_status(operation_id)` without
    /// consuming an execution attempt or allowing parameter tampering under the same operation_id.
    pub fn record_confirmation_stop(
        &mut self,
        caller: &CallerCard,
        operation_id: &str,
        request_fingerprint: &str,
        target_hint: Option<String>,
        result: &ActBatchResult,
    ) -> Result<(), String> {
        if let Some(err) = &self.load_error {
            return Err(format!(
                "refusing to record confirmation against unreadable/corrupt ledger: {err}"
            ));
        }
        let key = Self::composite_key(caller, operation_id);
        let (persisted_code, persisted_v2_code) = split_persisted_code(result.code);
        let record = StoredOperation {
            caller_key: caller.identity_key(),
            operation_id: operation_id.to_string(),
            request_fingerprint: request_fingerprint.to_string(),
            target_hint,
            phase: result.phase,
            effect: result.effect,
            completed: result.completed,
            stopped_at: result.stopped_at,
            code: persisted_code,
            v2_code: persisted_v2_code,
            evidence: result.evidence.clone(),
            next: result.next,
            message: result.message.clone(),
            execution_attempts: result.execution_attempts.unwrap_or(0),
            confirmation: result.confirmation.clone(),
            submitted_stopped: false,
            updated_at_utc: Utc::now().to_rfc3339(),
        };
        self.records.insert(key, record);
        self.evict_excess_terminal_records();
        self.flush()
    }

    /// Updates a previously registered operation with verified outcome and persists immediately.
    pub fn record_outcome(
        &mut self,
        caller: &CallerCard,
        result: &ActBatchResult,
    ) -> Result<(), String> {
        let key = Self::composite_key(caller, &result.operation_id);
        if let Some(rec) = self.records.get_mut(&key) {
            rec.phase = result.phase;
            rec.effect = result.effect;
            rec.completed = result.completed;
            rec.stopped_at = result.stopped_at;
            let (persisted_code, persisted_v2_code) = split_persisted_code(result.code);
            rec.code = persisted_code;
            rec.v2_code = persisted_v2_code;
            rec.evidence = result.evidence.clone();
            rec.next = result.next;
            rec.message = result.message.clone();
            rec.confirmation = result.confirmation.clone();
            rec.submitted_stopped =
                result.phase == ActionPhase::Submitted && result.effect == ActionEffect::Unverified;
            rec.updated_at_utc = Utc::now().to_rfc3339();
            self.flush()?;
        }
        Ok(())
    }

    /// Queries an operation strictly belonging to `caller` (never exposes other callers' records).
    pub fn get_for_caller(
        &self,
        caller: &CallerCard,
        operation_id: &str,
    ) -> Option<ActBatchResult> {
        let key = Self::composite_key(caller, operation_id);
        self.records.get(&key).map(|rec| {
            if rec.is_unresolved() {
                let mut res = rec.to_result();
                res.ok = false;
                res.phase = ActionPhase::Unknown;
                res.effect = ActionEffect::Unverified;
                res.code = Some(ErrorCode::OutcomeUnknown);
                res.next = Some(NextHint::InspectTarget);
                res.stopped_at = Some(rec.completed + 1);
                res
            } else {
                rec.to_result()
            }
        })
    }

    /// Lists unresolved operations belonging solely to `caller`.
    pub fn list_pending_for_caller(&self, caller: &CallerCard) -> Vec<OperationRecordSummary> {
        let caller_key = caller.identity_key();
        let mut items: Vec<OperationRecordSummary> = self
            .records
            .values()
            .filter(|r| r.caller_key == caller_key && r.is_unresolved())
            .map(|r| OperationRecordSummary {
                operation_id: r.operation_id.clone(),
                phase: ActionPhase::Unknown,
                effect: ActionEffect::Unverified,
                updated_at_utc: r.updated_at_utc.clone(),
            })
            .collect();
        items.sort_by(|a, b| a.operation_id.cmp(&b.operation_id));
        items
    }

    fn evict_excess_terminal_records(&mut self) {
        let mut terminal: Vec<(String, String)> = self
            .records
            .iter()
            .filter(|(_, r)| !r.is_unresolved())
            .map(|(k, r)| (k.clone(), r.updated_at_utc.clone()))
            .collect();
        if terminal.len() <= MAX_TERMINAL_RECORDS {
            return;
        }
        terminal.sort_by(|a, b| a.1.cmp(&b.1));
        let drop_count = terminal.len() - MAX_TERMINAL_RECORDS;
        for (k, _) in terminal.into_iter().take(drop_count) {
            self.records.remove(&k);
        }
    }

    fn flush(&self) -> Result<(), String> {
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("failed to create ledger directory: {e}"))?;
        }
        let payload = PersistedLedgerFile {
            version: 1,
            records: self.records.clone(),
        };
        let bytes = serde_json::to_vec_pretty(&payload)
            .map_err(|e| format!("failed to serialize ledger: {e}"))?;
        atomic_write_file(&self.path, &bytes)
    }
}

/// Crash-safe atomic file replacement without ever deleting the destination first.
pub(crate) fn atomic_write_file(dest: &Path, bytes: &[u8]) -> Result<(), String> {
    let unique_name = format!(
        "{}.{}.{}.tmp",
        dest.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("state"),
        std::process::id(),
        uuid::Uuid::new_v4()
    );
    let tmp = dest.with_file_name(unique_name);

    {
        let mut file =
            File::create(&tmp).map_err(|e| format!("failed to create temp file: {e}"))?;
        file.write_all(bytes)
            .map_err(|e| format!("failed to write temp file: {e}"))?;
        file.sync_all()
            .map_err(|e| format!("failed to sync temp file: {e}"))?;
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
    fs::rename(src, dst).map_err(|e| format!("failed to rename temp file: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_ledger_path(tag: &str) -> PathBuf {
        std::env::temp_dir()
            .join("aerodesk_tests")
            .join(format!("ledger_{tag}_{}.json", uuid::Uuid::new_v4()))
    }

    #[test]
    fn prevents_duplicate_execution_isolates_callers_and_avoids_delimiter_collision() {
        let path = temp_ledger_path("dedup");
        let mut ledger = OperationLedger::load_or_new(&path);
        let caller_a = CallerCard::new("a:b", "c", Some("A".into()), true);
        let caller_colon_trap = CallerCard::new("a", "b:c", Some("Trap".into()), true);

        assert!(matches!(
            ledger.begin_operation(&caller_a, "draft-17", "fp-1", Some("@s8:e2".into())).unwrap(),
            BeginOperationOutcome::ProceedNew
        ));

        // Delimiter-collision caller MUST NOT see caller_a's operation
        assert!(ledger.get_for_caller(&caller_colon_trap, "draft-17").is_none());

        let done = ActBatchResult {
            ok: true,
            operation_id: "draft-17".into(),
            phase: ActionPhase::Succeeded,
            effect: ActionEffect::Confirmed,
            completed: 1,
            stopped_at: None,
            code: None,
            evidence: Some(Evidence {
                check: Some("value_equals".into()),
                matched: Some(true),
                ..Default::default()
            }),
            next: None,
            message: None,
            owner: None,
            execution_attempts: Some(1),
            confirmation: None,
            post_observe: None,
        };
        ledger.record_outcome(&caller_a, &done).unwrap();

        match ledger
            .peek_existing(&caller_a, "draft-17", "fp-1")
            .expect("existing")
        {
            BeginOperationOutcome::ReplayTerminal(r) => {
                assert!(r.ok);
                assert_eq!(r.execution_attempts, Some(1));
            }
            other => panic!("expected replay terminal, got {other:?}"),
        }

        assert!(matches!(
            ledger.peek_existing(&caller_a, "draft-17", "fp-2"),
            Some(BeginOperationOutcome::Conflict(r)) if r.code == Some(ErrorCode::OperationConflict)
        ));

        let _ = fs::remove_file(&path);
    }

    #[test]
    fn restart_normalizes_interrupted_write_to_unknown_and_backups_corrupt_json() {
        let path = temp_ledger_path("restart");
        let caller = CallerCard::new("antigravity", "conv-a", None, true);

        {
            let mut ledger = OperationLedger::load_or_new(&path);
            ledger
                .begin_operation(&caller, "op-done", "fp-done", None)
                .unwrap();
            ledger
                .record_outcome(
                    &caller,
                    &ActBatchResult {
                        ok: true,
                        operation_id: "op-done".into(),
                        phase: ActionPhase::Succeeded,
                        effect: ActionEffect::Confirmed,
                        completed: 1,
                        stopped_at: None,
                        code: None,
                        evidence: None,
                        next: None,
                        message: None,
                        owner: None,
                        execution_attempts: Some(1),
                        confirmation: None,
                        post_observe: None,
                    },
                )
                .unwrap();

            ledger
                .begin_operation(&caller, "op-mid", "fp-mid", None)
                .unwrap();
        }

        let reloaded = OperationLedger::load_or_new(&path);
        let done_res = reloaded.get_for_caller(&caller, "op-done").unwrap();
        assert_eq!(done_res.phase, ActionPhase::Succeeded);
        assert_eq!(done_res.effect, ActionEffect::Confirmed);

        let mid_res = reloaded.get_for_caller(&caller, "op-mid").unwrap();
        assert_eq!(mid_res.phase, ActionPhase::Unknown);
        assert_eq!(mid_res.effect, ActionEffect::Unverified);
        assert_eq!(mid_res.code, Some(ErrorCode::OutcomeUnknown));
        assert_eq!(mid_res.next, Some(NextHint::InspectTarget));

        // Corrupt JSON is backed up AND refuses blind execution as empty ledger
        fs::write(&path, "{not valid json").unwrap();
        let mut corrupt_load = OperationLedger::load_or_new(&path);
        assert!(corrupt_load.load_error().is_some());
        assert!(
            corrupt_load
                .begin_operation(&caller, "op-new", "fp-new", None)
                .is_err(),
            "corrupt ledger must refuse blind new writes"
        );
        let parent = path.parent().unwrap();
        let stem = path.file_stem().unwrap().to_str().unwrap();
        let has_backup = fs::read_dir(parent)
            .unwrap()
            .filter_map(Result::ok)
            .any(|e| {
                let name = e.file_name().to_string_lossy().to_string();
                name.starts_with(stem) && name.contains(".corrupt.")
            });
        assert!(has_backup, "expected corrupt ledger backup file");

        for entry in fs::read_dir(parent).unwrap().filter_map(Result::ok) {
            if entry.file_name().to_string_lossy().starts_with(stem) {
                let _ = fs::remove_file(entry.path());
            }
        }
    }

    #[test]
    fn v46_extended_codes_persist_v45_compatible_code_and_roundtrip_precisely() {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
        #[serde(rename_all = "snake_case")]
        enum LegacyV45ErrorCode {
            Busy,
            UserControl,
            StaleRef,
            ValueMismatch,
            AmbiguousTarget,
            OutcomeUnknown,
            OperationConflict,
            HardForbidden,
            ScopeDenied,
            ConfirmationRequired,
            DaemonOffline,
            MutexUnavailable,
            ProtocolError,
            InvalidParams,
            NotOwner,
            InternalError,
        }

        #[derive(Debug, Deserialize)]
        struct LegacyV45StoredOp {
            operation_id: String,
            code: Option<LegacyV45ErrorCode>,
        }

        #[derive(Debug, Deserialize)]
        struct LegacyV45LedgerFile {
            records: HashMap<String, LegacyV45StoredOp>,
        }

        let path = temp_ledger_path("v45_rollback_compat");
        let caller = CallerCard::new("antigravity", "conv-compat", Some("AGY".into()), true);
        let cases = [
            ("op-paused", ActionPhase::Failed, ErrorCode::SessionPaused),
            ("op-declined", ActionPhase::Failed, ErrorCode::UserDeclined),
            ("op-unavail", ActionPhase::Failed, ErrorCode::ApprovalUnavailable),
            ("op-takeover", ActionPhase::Cancelled, ErrorCode::UserControl),
            ("op-unknown", ActionPhase::Unknown, ErrorCode::OutcomeUnknown),
        ];

        {
            let mut ledger = OperationLedger::load_or_new(&path);
            for (op_id, phase, code) in cases {
                ledger
                    .begin_operation(&caller, op_id, &format!("fp-{op_id}"), None)
                    .unwrap();
                ledger
                    .record_outcome(
                        &caller,
                        &ActBatchResult {
                            ok: false,
                            operation_id: op_id.into(),
                            phase,
                            effect: ActionEffect::None,
                            completed: 0,
                            stopped_at: Some(1),
                            code: Some(code),
                            evidence: None,
                            next: Some(NextHint::Reobserve),
                            message: Some(format!("msg-{op_id}")),
                            owner: None,
                            execution_attempts: Some(1),
                            confirmation: None,
                            post_observe: None,
                        },
                    )
                    .unwrap();
            }
        }

        // 1. Strict V4.5 deserializer (WITHOUT new enum variants) MUST load the entire ledger cleanly!
        let raw = fs::read_to_string(&path).unwrap();
        let legacy: LegacyV45LedgerFile = serde_json::from_str(&raw)
            .expect("V4.5 rollback MUST deserialize ledger cleanly without marking corrupt");
        assert_eq!(legacy.records.len(), cases.len());
        for rec in legacy.records.values() {
            match rec.operation_id.as_str() {
                "op-paused" | "op-declined" | "op-unavail" => {
                    assert_eq!(
                        rec.code,
                        Some(LegacyV45ErrorCode::StaleRef),
                        "extended V4.6 code must persist non-UserControl V4.5-safe fallback for {}",
                        rec.operation_id
                    );
                }
                "op-takeover" => assert_eq!(rec.code, Some(LegacyV45ErrorCode::UserControl)),
                "op-unknown" => assert_eq!(rec.code, Some(LegacyV45ErrorCode::OutcomeUnknown)),
                other => panic!("unexpected op {other}"),
            }
        }

        // 2. V4.6 reloads exact extended codes losslessly without touching legacy records!
        let reloaded = OperationLedger::load_or_new(&path);
        assert!(reloaded.load_error().is_none());
        for (op_id, _, expected_code) in cases {
            let res = reloaded.get_for_caller(&caller, op_id).unwrap();
            assert_eq!(res.code, Some(expected_code), "roundtrip mismatch for {op_id}");
        }

        let _ = fs::remove_file(&path);
    }
}
