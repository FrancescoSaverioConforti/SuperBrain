//! Append-only, hash-chained ACL lifecycle journal (M8.3 design, Layers
//! 1-2 of the five-layer integrity model in §H). Record format and
//! genesis convention reuse the already-proven pattern in this
//! codebase (`audit-chain-core::chain`/`vault-security::deletion_log`'s
//! own `record_hash = sha256(prev_record_hash || sequence ||
//! content_bytes)` formula, genesis = 64 ASCII '0' characters) —
//! reimplemented locally here (never imported from those crates:
//! `mcp-sandbox` must never depend on `storage`/`audit-chain-core`).
//!
//! **What this module alone proves**: Layer 1 (each record's own hash
//! is internally consistent) and Layer 2 (the full chain from genesis
//! is contiguous and unbroken). It does NOT prove Layer 3 (this is
//! really the current, non-replayed tail — that is `trusted_head`'s
//! job) or Layer 4 (every transition in the chain is one a real
//! lifecycle could produce — that is `lifecycle_transitions`'s job).

use std::io::{BufRead, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::path::Path;

use sha2::{Digest, Sha256};
use windows::Win32::Foundation::HANDLE;
use windows::Win32::Storage::FileSystem::FlushFileBuffers;

use crate::SandboxError;

pub(crate) const GENESIS_HASH: &str = "0000000000000000000000000000000000000000000000000000000000000000";

fn journal_failed(reason: String) -> SandboxError {
    SandboxError::Io(format!("ACL journal error: {reason}"))
}

/// A bounded, closed set of reasons a descendant may be excluded from
/// scope propagation, or a realization attempt may fail — M8.3a §7's
/// explicit instruction: no arbitrary/unconstrained error strings in
/// durable security state. Raw Win32 numeric codes are permitted as
/// diagnostic metadata only (never the sole identifying field).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum ExclusionReason {
    ReparsePoint,
    MultipleHardLinks,
    OpenFailed,
    AclMutationFailed,
    VanishedDuringWalk,
}

/// Bounded scope-identity snapshot persisted in journal events — never
/// arbitrary filesystem content, per M8.3a §7.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct ScopeIdentitySnapshot {
    pub(crate) canonical_path: String,
    pub(crate) volume_serial_number: u32,
    pub(crate) file_index_high: u32,
    pub(crate) file_index_low: u32,
    pub(crate) access_mode: crate::FilesystemAccessMode,
}

/// One descendant that could not be included in a scope's realization —
/// bounded fields only (path + closed reason enum + optional raw Win32
/// code), never free-form error text.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ExcludedDescendant {
    pub canonical_path: String,
    pub reason: ExclusionReason,
    pub raw_win32_code: Option<u32>,
}

/// The closed, bounded event set for one per-registration ACL journal.
/// Every variant's payload is itself bounded (no `String` field holds
/// arbitrary caller/child-supplied content — see M8.3a §7).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) enum AclJournalEvent {
    GrantIntentRecorded { registration_identity_hash: String, scope: ScopeIdentitySnapshot },
    GrantApplied { registration_identity_hash: String, scope: ScopeIdentitySnapshot },
    FilesystemScopeRealizationIncomplete { registration_identity_hash: String, scope: ScopeIdentitySnapshot, excluded: Vec<ExcludedDescendant> },
    RemovalIntentRecorded { registration_identity_hash: String, scope: ScopeIdentitySnapshot },
    GrantRemoved { registration_identity_hash: String, scope: ScopeIdentitySnapshot },
}

impl AclJournalEvent {
    pub(crate) fn scope(&self) -> &ScopeIdentitySnapshot {
        match self {
            AclJournalEvent::GrantIntentRecorded { scope, .. } => scope,
            AclJournalEvent::GrantApplied { scope, .. } => scope,
            AclJournalEvent::FilesystemScopeRealizationIncomplete { scope, .. } => scope,
            AclJournalEvent::RemovalIntentRecorded { scope, .. } => scope,
            AclJournalEvent::GrantRemoved { scope, .. } => scope,
        }
    }
}

/// One complete, hash-chained journal record.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct AclJournalRecord {
    pub(crate) sequence: u64,
    pub(crate) previous_record_hash: String,
    pub(crate) record_hash: String,
    pub(crate) event: AclJournalEvent,
}

fn compute_record_hash(previous_record_hash: &str, sequence: u64, event_bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(previous_record_hash.as_bytes());
    hasher.update(sequence.to_string().as_bytes());
    hasher.update(event_bytes);
    let digest = hasher.finalize();
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

/// Builds the next record given the chain's current tail
/// `(sequence, record_hash)` and the new event to append.
fn build_next_record(previous_sequence_and_hash: Option<(u64, &str)>, event: AclJournalEvent) -> Result<AclJournalRecord, SandboxError> {
    let (sequence, previous_record_hash) = match previous_sequence_and_hash {
        None => (0u64, GENESIS_HASH.to_string()),
        Some((prev_seq, prev_hash)) => (prev_seq + 1, prev_hash.to_string()),
    };
    let event_bytes = serde_json::to_vec(&event).map_err(|e| journal_failed(format!("event serialization failed: {e}")))?;
    let record_hash = compute_record_hash(&previous_record_hash, sequence, &event_bytes);
    Ok(AclJournalRecord { sequence, previous_record_hash, record_hash, event })
}

/// Why a record failed to extend the chain from its predecessor —
/// distinguished precisely (matching `audit-chain-core::chain::ChainLinkError`'s
/// own precedent, reimplemented locally).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ChainLinkError {
    BrokenPrevHash,
    BrokenRecordHash,
    UnexpectedSequence { expected: u64, found: u64 },
}

fn verify_record_hash(record: &AclJournalRecord) -> Result<(), ChainLinkError> {
    let event_bytes = serde_json::to_vec(&record.event).unwrap_or_default();
    let expected = compute_record_hash(&record.previous_record_hash, record.sequence, &event_bytes);
    if expected != record.record_hash {
        return Err(ChainLinkError::BrokenRecordHash);
    }
    Ok(())
}

/// Walks `records` (already parsed, in file order) from genesis,
/// verifying Layer 1 (per-record hash) and Layer 2 (chain contiguity)
/// together. Returns the verified prefix's own final `(sequence,
/// record_hash)`, and how many records verified before any break (a
/// break truncates verification at that point — never silently skips
/// forward past it).
pub(crate) fn verify_chain(records: &[AclJournalRecord]) -> (usize, Option<(u64, String)>, Option<ChainLinkError>) {
    let mut expected_prev_hash = GENESIS_HASH.to_string();
    let mut last_good: Option<(u64, String)> = None;

    for (verified_count, record) in records.iter().enumerate() {
        let expected_sequence = verified_count as u64;
        if record.sequence != expected_sequence {
            return (verified_count, last_good, Some(ChainLinkError::UnexpectedSequence { expected: expected_sequence, found: record.sequence }));
        }
        if record.previous_record_hash != expected_prev_hash {
            return (verified_count, last_good, Some(ChainLinkError::BrokenPrevHash));
        }
        if let Err(e) = verify_record_hash(record) {
            return (verified_count, last_good, Some(e));
        }
        expected_prev_hash = record.record_hash.clone();
        last_good = Some((record.sequence, record.record_hash.clone()));
    }
    (records.len(), last_good, None)
}

/// Reads every line of `path` as one JSON-serialized [`AclJournalRecord`],
/// stopping (without error) at the first line that fails to parse —
/// matching this module's own "a bad record ends the verified journal
/// at that point, never panics, never skips forward" discipline. A
/// missing file returns an empty list (not an error) — callers (`acl_lifecycle`)
/// distinguish "no journal" from "corrupted journal" using this result's
/// own length and the chain-verification outcome together, not this
/// function's return type alone.
pub(crate) fn read_all_records(path: &Path) -> Result<Vec<AclJournalRecord>, SandboxError> {
    if !path.exists() {
        return Ok(Vec::new());
    }
    let file = std::fs::File::open(path).map_err(|e| journal_failed(format!("failed to open journal {path:?}: {e}")))?;
    let reader = std::io::BufReader::new(file);
    let mut out = Vec::new();
    for line in reader.lines() {
        let line = match line {
            Ok(l) => l,
            Err(_) => break,
        };
        if line.trim().is_empty() {
            continue;
        }
        match serde_json::from_str::<AclJournalRecord>(&line) {
            Ok(record) => out.push(record),
            Err(_) => break, // malformed/partial line -- treat as the journal's real end, never skip past it
        }
    }
    Ok(out)
}

/// Appends `event` to the journal at `path`, extending the chain from
/// `previous_sequence_and_hash` (the caller's own last-known-good tail —
/// `acl_lifecycle` is responsible for having verified this against the
/// trusted head BEFORE calling this). Durable write ordering (M8.3b §F):
/// serialize complete record -> single `write_all` append -> userspace
/// flush -> `FlushFileBuffers`. Returns the newly-appended record (its
/// own `(sequence, record_hash)` becomes the caller's new tail to seal
/// into the trusted head).
pub(crate) fn append_record(path: &Path, previous_sequence_and_hash: Option<(u64, &str)>, event: AclJournalEvent) -> Result<AclJournalRecord, SandboxError> {
    let record = build_next_record(previous_sequence_and_hash, event)?;
    let line = serde_json::to_string(&record).map_err(|e| journal_failed(format!("record serialization failed: {e}")))?;

    let mut opts = std::fs::OpenOptions::new();
    opts.create(true);
    opts.append(true);
    opts.custom_flags(0);
    let mut file = opts.open(path).map_err(|e| journal_failed(format!("failed to open/create journal {path:?}: {e}")))?;

    let mut full_line = line;
    full_line.push('\n');
    file.write_all(full_line.as_bytes()).map_err(|e| journal_failed(format!("journal append write failed: {e}")))?;
    file.flush().map_err(|e| journal_failed(format!("journal userspace flush failed: {e}")))?;

    let raw_handle = HANDLE(std::os::windows::io::AsRawHandle::as_raw_handle(&file));
    // SAFETY: `raw_handle` is valid and owned by `file` for the duration
    // of this call -- the durable-to-disk flush, not merely the
    // userspace buffer flush above.
    unsafe { FlushFileBuffers(raw_handle) }.map_err(|e| journal_failed(format!("FlushFileBuffers failed: {e}")))?;

    Ok(record)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unique_test_path() -> std::path::PathBuf {
        std::env::temp_dir().join(format!("mcp-sandbox-journal-test-{}.jsonl", uuid::Uuid::new_v4()))
    }

    fn dummy_scope(path: &str) -> ScopeIdentitySnapshot {
        ScopeIdentitySnapshot { canonical_path: path.to_string(), volume_serial_number: 1, file_index_high: 0, file_index_low: 42, access_mode: crate::FilesystemAccessMode::ReadOnly }
    }

    #[test]
    fn append_then_read_all_round_trips_one_record() {
        let path = unique_test_path();
        let event = AclJournalEvent::GrantIntentRecorded { registration_identity_hash: "abc".to_string(), scope: dummy_scope(r"\\?\C:\x") };
        let record = append_record(&path, None, event.clone()).unwrap();
        assert_eq!(record.sequence, 0);
        assert_eq!(record.previous_record_hash, GENESIS_HASH);

        let records = read_all_records(&path).unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].event, event);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn appending_multiple_records_extends_the_chain_correctly() {
        let path = unique_test_path();
        let scope = dummy_scope(r"\\?\C:\x");
        let r1 = append_record(&path, None, AclJournalEvent::GrantIntentRecorded { registration_identity_hash: "id".to_string(), scope: scope.clone() }).unwrap();
        let r2 = append_record(&path, Some((r1.sequence, &r1.record_hash)), AclJournalEvent::GrantApplied { registration_identity_hash: "id".to_string(), scope: scope.clone() }).unwrap();
        assert_eq!(r2.sequence, 1);
        assert_eq!(r2.previous_record_hash, r1.record_hash);

        let records = read_all_records(&path).unwrap();
        let (verified_count, last_good, err) = verify_chain(&records);
        assert_eq!(verified_count, 2);
        assert!(err.is_none());
        assert_eq!(last_good, Some((1, r2.record_hash)));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn missing_journal_file_reads_as_empty_not_an_error() {
        let path = unique_test_path();
        let records = read_all_records(&path).unwrap();
        assert!(records.is_empty());
    }

    #[test]
    fn tampering_with_a_records_event_breaks_hash_verification() {
        let path = unique_test_path();
        let scope = dummy_scope(r"\\?\C:\x");
        append_record(&path, None, AclJournalEvent::GrantIntentRecorded { registration_identity_hash: "id".to_string(), scope: scope.clone() }).unwrap();

        let mut records = read_all_records(&path).unwrap();
        // Tamper: change the scope's canonical path after the fact,
        // without recomputing record_hash -- simulating a modified
        // record on disk.
        if let AclJournalEvent::GrantIntentRecorded { scope: s, .. } = &mut records[0].event {
            s.canonical_path = r"\\?\C:\attacker-controlled".to_string();
        }
        let (verified_count, _, err) = verify_chain(&records);
        assert_eq!(verified_count, 0);
        assert_eq!(err, Some(ChainLinkError::BrokenRecordHash));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn broken_previous_hash_link_is_detected() {
        let scope = dummy_scope(r"\\?\C:\x");
        let r1 = build_next_record(None, AclJournalEvent::GrantIntentRecorded { registration_identity_hash: "id".to_string(), scope: scope.clone() }).unwrap();
        let mut r2 = build_next_record(Some((r1.sequence, &r1.record_hash)), AclJournalEvent::GrantApplied { registration_identity_hash: "id".to_string(), scope: scope.clone() }).unwrap();
        r2.previous_record_hash = "deadbeef".repeat(8);
        let (verified_count, last_good, err) = verify_chain(&[r1, r2]);
        assert_eq!(verified_count, 1);
        assert!(last_good.is_some());
        assert_eq!(err, Some(ChainLinkError::BrokenPrevHash));
    }

    #[test]
    fn unexpected_sequence_gap_is_detected() {
        let scope = dummy_scope(r"\\?\C:\x");
        let r1 = build_next_record(None, AclJournalEvent::GrantIntentRecorded { registration_identity_hash: "id".to_string(), scope: scope.clone() }).unwrap();
        let mut r2 = build_next_record(Some((r1.sequence, &r1.record_hash)), AclJournalEvent::GrantApplied { registration_identity_hash: "id".to_string(), scope: scope.clone() }).unwrap();
        r2.sequence = 5; // gap
        let (verified_count, _, err) = verify_chain(&[r1, r2]);
        assert_eq!(verified_count, 1);
        assert_eq!(err, Some(ChainLinkError::UnexpectedSequence { expected: 1, found: 5 }));
    }

    #[test]
    fn a_truncated_middle_record_deletion_is_detected_as_a_chain_break() {
        // Build a 3-record chain, then simulate "middle record deleted"
        // by verifying only [r1, r3] (skipping r2) -- r3's
        // previous_record_hash still points at r2's hash, which is now
        // absent from the sequence, so this must be detected as a break.
        let scope = dummy_scope(r"\\?\C:\x");
        let r1 = build_next_record(None, AclJournalEvent::GrantIntentRecorded { registration_identity_hash: "id".to_string(), scope: scope.clone() }).unwrap();
        let r2 = build_next_record(Some((r1.sequence, &r1.record_hash)), AclJournalEvent::GrantApplied { registration_identity_hash: "id".to_string(), scope: scope.clone() }).unwrap();
        let r3 = build_next_record(Some((r2.sequence, &r2.record_hash)), AclJournalEvent::RemovalIntentRecorded { registration_identity_hash: "id".to_string(), scope: scope.clone() }).unwrap();

        let (verified_count, last_good, err) = verify_chain(&[r1, r3]);
        assert_eq!(verified_count, 1);
        assert!(last_good.is_some());
        assert!(err.is_some(), "skipping a middle record must be detected, not silently accepted");
    }
}
