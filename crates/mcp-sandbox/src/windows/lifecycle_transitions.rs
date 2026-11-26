//! Semantic lifecycle-transition validation (M8.3 design, Layer 4 of
//! the five-layer integrity model; M8.3.1 multi-scope correction). A
//! hash-valid chain is necessary but NOT sufficient: this module
//! independently checks that every event in a chain is one a real
//! grant/removal lifecycle could actually produce, rejecting
//! impossible-but-correctly-hashed sequences (e.g. `Genesis ->
//! GrantRemoved`) that M8.3b §9 specifically calls out as a gap Layer 2
//! alone cannot close.
//!
//! **M8.3.1 correction**: a registration journal is not one flat
//! lifecycle — it is a set of INDEPENDENT per-filesystem-object
//! sub-lifecycles, keyed by [`ScopeKey`] (object identity ONLY: volume
//! serial + file index — never access mode, never canonical path text,
//! which remain diagnostic/consistency evidence, not identity
//! authority). [`validate_sequence_multiscope`] reconstructs every
//! object's own sub-sequence from one registration-wide event list and
//! validates each independently against the SAME, unchanged five-state
//! transition table [`validate_transition`] always used — the fix is
//! entirely in WHICH state gets looked up and compared, never in the
//! transition rules themselves. A registration where object A reaches
//! `Applied` while object B is independently `Applied`/`RealizationIncomplete`/
//! mid-removal is a perfectly legal multi-scope history; the exact
//! historical bug this correction fixes (M8.4r3 recon, 2026-11-26):
//! `apply_grant` returning `Ok(Applied)` twice for two different scopes
//! under one identity, which the OLD flat single-state validator then
//! rejected on the NEXT touch of that identity, with no public recovery
//! path. Under this corrected model that exact sequence is legal and
//! resolves to both objects independently `Applied` — no migration, no
//! journal rewriting, no recovery bypass needed.
//!
//! **Global, never partial, failure**: [`validate_sequence_multiscope`]
//! either succeeds for the WHOLE registration journal or fails globally
//! — there is no partial map returned on failure. Per-object isolation
//! is a property of an ALREADY-VALID map's own contents (object A may
//! be `Applied` while object B is independently `RealizationIncomplete`
//! — both legitimate end-states of their own legal sub-sequences), never
//! a tolerance for one object's broken sub-sequence while trusting
//! another's. A genuinely impossible per-object sequence anywhere in
//! the journal fails Layer 4 for every object in that registration, not
//! just the broken one — this is intentional and freezes M8.3's own
//! fail-closed discipline rather than weakening it.
//!
//! Pure functions, no I/O, no mutation.

use crate::windows::journal::{AclJournalEvent, ScopeIdentitySnapshot};
use std::collections::BTreeMap;

/// The semantic lifecycle state one filesystem object (identified by
/// [`ScopeKey`]) can be in, independent of hash-chain position and
/// independent of every other object in the same registration journal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LifecycleState {
    Genesis,
    IntentRecorded,
    Applied,
    RealizationIncomplete,
    RemovalIntentRecorded,
    Removed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LifecycleSemanticViolation {
    IllegalTransition { from: LifecycleState, event_kind: &'static str },
    /// An event's own carried [`ScopeIdentitySnapshot`] (access mode
    /// and/or canonical path) does not match the active snapshot the
    /// current lifecycle attempt for this object was reached with —
    /// e.g. an `Applied(ReadOnly)` object receiving a
    /// `RemovalIntentRecorded` that itself claims `ReadWrite`, or a
    /// completion event whose snapshot drifted from its own intent.
    /// M8.3.1 §2/§3: a mode CHANGE on the same object is only ever
    /// legal via a fresh `Genesis`/`Removed` -> `GrantIntentRecorded`
    /// cycle (a new lifecycle attempt, which starts its own new active
    /// snapshot) — never as an in-place jump from one applied/pending
    /// mode to a different one.
    ScopeSnapshotMismatch,
}

/// Stable identity key for ONE filesystem object within a registration
/// journal — the object's own identity ONLY (volume serial + file
/// index). Deliberately excludes `access_mode` (M8.3.1 §1: `ReadOnly`
/// and `ReadWrite` on the same object are NOT independent scopes — they
/// are two different authorities over one lifecycle slot, and Layer 5's
/// own `dacl_has_exact_grant_ace` already treats them as mutually
/// exclusive exact-mask states, never "at least") and `canonical_path`
/// (diagnostic/revalidation evidence only, never identity authority —
/// matching `windows::identity`'s own established precedent that a
/// handle's real identity, not caller-supplied path text, is the
/// authority).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct ScopeKey {
    volume_serial_number: u32,
    file_index_high: u32,
    file_index_low: u32,
}

impl ScopeKey {
    pub(crate) fn from_snapshot(s: &ScopeIdentitySnapshot) -> Self {
        Self { volume_serial_number: s.volume_serial_number, file_index_high: s.file_index_high, file_index_low: s.file_index_low }
    }
}

/// The resolved state of one object's own sub-lifecycle: the enum state
/// PLUS the snapshot (including access mode) of the current/active
/// lifecycle attempt — needed to validate mode/path continuity for the
/// NEXT event (M8.3.1 §3/§8). `active_snapshot` is `None` only
/// logically at `Genesis` before any event for this key exists; once an
/// object has any event at all, this is always `Some`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ScopeLifecycleState {
    pub(crate) state: LifecycleState,
    pub(crate) active_snapshot: Option<ScopeIdentitySnapshot>,
}

impl ScopeLifecycleState {
    fn genesis() -> Self {
        Self { state: LifecycleState::Genesis, active_snapshot: None }
    }
}

fn event_kind_name(event: &AclJournalEvent) -> &'static str {
    match event {
        AclJournalEvent::GrantIntentRecorded { .. } => "GrantIntentRecorded",
        AclJournalEvent::GrantApplied { .. } => "GrantApplied",
        AclJournalEvent::FilesystemScopeRealizationIncomplete { .. } => "FilesystemScopeRealizationIncomplete",
        AclJournalEvent::RemovalIntentRecorded { .. } => "RemovalIntentRecorded",
        AclJournalEvent::GrantRemoved { .. } => "GrantRemoved",
    }
}

/// Snapshot consistency check (M8.3.1 §2/§3): does `event`'s own
/// carried scope snapshot match `active`'s access mode and canonical
/// path exactly? Only meaningful once an object has an active snapshot
/// at all (`active_snapshot.is_some()`) — at `Genesis` (no prior event
/// for this object), any snapshot starts a fresh lifecycle attempt
/// legitimately, so there is nothing to compare against yet.
fn snapshot_consistent(active: &ScopeIdentitySnapshot, event_scope: &ScopeIdentitySnapshot) -> bool {
    active.access_mode == event_scope.access_mode && active.canonical_path == event_scope.canonical_path
}

/// Validates one object's own transition: `current` is that object's
/// resolved [`ScopeLifecycleState`] BEFORE `event` (its own enum state
/// plus its active snapshot, if any). Returns the object's new
/// [`ScopeLifecycleState`] on success. The underlying five-state
/// transition table is UNCHANGED from M8.3's original design — the
/// M8.3.1 correction is entirely in what `current` represents (one
/// object's own state, never a whole-journal flat state) and in the new
/// snapshot-consistency check layered on top of it.
pub(crate) fn validate_transition(current: &ScopeLifecycleState, event: &AclJournalEvent) -> Result<ScopeLifecycleState, LifecycleSemanticViolation> {
    let event_scope = event.scope();

    // Snapshot continuity: within one ACTIVE lifecycle attempt (any
    // state other than Genesis/Removed -- both of which are states a
    // fresh GrantIntentRecorded may legitimately follow with a BRAND
    // NEW active snapshot, including a different access mode, per
    // M8.3.1 §2's required revoke-then-regrant sequence), every event
    // naming this object must match the current active snapshot's own
    // access mode and canonical path exactly -- a mode or path drift
    // mid-ATTEMPT is never silently accepted (M8.3.1 §2/§3). At
    // Genesis/Removed there is no CURRENT attempt to be consistent
    // with, so this check does not apply there.
    if !matches!(current.state, LifecycleState::Genesis | LifecycleState::Removed) {
        if let Some(active) = &current.active_snapshot {
            if !snapshot_consistent(active, event_scope) {
                return Err(LifecycleSemanticViolation::ScopeSnapshotMismatch);
            }
        }
    }

    let kind = event_kind_name(event);
    let next_state = match (current.state, event) {
        (LifecycleState::Genesis, AclJournalEvent::GrantIntentRecorded { .. }) => LifecycleState::IntentRecorded,
        (LifecycleState::IntentRecorded, AclJournalEvent::GrantApplied { .. }) => LifecycleState::Applied,
        (LifecycleState::IntentRecorded, AclJournalEvent::FilesystemScopeRealizationIncomplete { .. }) => LifecycleState::RealizationIncomplete,
        (LifecycleState::RealizationIncomplete, AclJournalEvent::GrantIntentRecorded { .. }) => LifecycleState::IntentRecorded,
        (LifecycleState::Applied, AclJournalEvent::RemovalIntentRecorded { .. }) => LifecycleState::RemovalIntentRecorded,
        (LifecycleState::RemovalIntentRecorded, AclJournalEvent::GrantRemoved { .. }) => LifecycleState::Removed,
        (LifecycleState::Removed, AclJournalEvent::GrantIntentRecorded { .. }) => LifecycleState::IntentRecorded,
        (from, _) => return Err(LifecycleSemanticViolation::IllegalTransition { from, event_kind: kind }),
    };

    Ok(ScopeLifecycleState { state: next_state, active_snapshot: Some(event_scope.clone()) })
}

/// Reconstructs every filesystem object's own independent sub-lifecycle
/// from one registration-wide event list, validating each event against
/// ONLY its own object's current state (M8.3.1's central correction).
/// Returns the fully-resolved map of every object ever seen on success,
/// or the index of the first offending event and why — GLOBALLY, for
/// the whole registration, never a partial map for the objects that
/// happened to validate before the break (M8.3.1 §4/§6: no partial
/// trusted map on validation failure).
pub(crate) fn validate_sequence_multiscope(events: &[AclJournalEvent]) -> Result<BTreeMap<ScopeKey, ScopeLifecycleState>, (usize, LifecycleSemanticViolation)> {
    let mut states: BTreeMap<ScopeKey, ScopeLifecycleState> = BTreeMap::new();
    for (i, event) in events.iter().enumerate() {
        let key = ScopeKey::from_snapshot(event.scope());
        let current = states.get(&key).cloned().unwrap_or_else(ScopeLifecycleState::genesis);
        match validate_transition(&current, event) {
            Ok(next) => {
                states.insert(key, next);
            }
            Err(violation) => return Err((i, violation)),
        }
    }
    Ok(states)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::windows::journal::ExcludedDescendant;

    fn scope(path: &str) -> ScopeIdentitySnapshot {
        ScopeIdentitySnapshot { canonical_path: path.to_string(), volume_serial_number: 1, file_index_high: 0, file_index_low: 1, access_mode: crate::FilesystemAccessMode::ReadOnly }
    }

    fn scope_rw(path: &str) -> ScopeIdentitySnapshot {
        ScopeIdentitySnapshot { canonical_path: path.to_string(), volume_serial_number: 1, file_index_high: 0, file_index_low: 1, access_mode: crate::FilesystemAccessMode::ReadWrite }
    }

    fn other_object_scope() -> ScopeIdentitySnapshot {
        ScopeIdentitySnapshot { canonical_path: r"\\?\C:\other".to_string(), volume_serial_number: 99, file_index_high: 9, file_index_low: 9, access_mode: crate::FilesystemAccessMode::ReadWrite }
    }

    fn intent(scope: ScopeIdentitySnapshot) -> AclJournalEvent {
        AclJournalEvent::GrantIntentRecorded { registration_identity_hash: "id".to_string(), scope }
    }
    fn applied(scope: ScopeIdentitySnapshot) -> AclJournalEvent {
        AclJournalEvent::GrantApplied { registration_identity_hash: "id".to_string(), scope }
    }
    fn removal_intent(scope: ScopeIdentitySnapshot) -> AclJournalEvent {
        AclJournalEvent::RemovalIntentRecorded { registration_identity_hash: "id".to_string(), scope }
    }
    fn removed(scope: ScopeIdentitySnapshot) -> AclJournalEvent {
        AclJournalEvent::GrantRemoved { registration_identity_hash: "id".to_string(), scope }
    }
    fn incomplete(scope: ScopeIdentitySnapshot) -> AclJournalEvent {
        AclJournalEvent::FilesystemScopeRealizationIncomplete {
            registration_identity_hash: "id".to_string(),
            scope,
            excluded: vec![ExcludedDescendant { canonical_path: "y".to_string(), reason: crate::windows::journal::ExclusionReason::ReparsePoint, raw_win32_code: None }],
        }
    }

    // --- single-object behavior, unchanged from the original M8.3 table ---

    #[test]
    fn genesis_to_intent_to_applied_is_legal() {
        let events = vec![intent(scope("x")), applied(scope("x"))];
        let states = validate_sequence_multiscope(&events).unwrap();
        assert_eq!(states.get(&ScopeKey::from_snapshot(&scope("x"))).unwrap().state, LifecycleState::Applied);
    }

    #[test]
    fn applied_to_removal_intent_to_removed_is_legal() {
        let events = vec![intent(scope("x")), applied(scope("x")), removal_intent(scope("x")), removed(scope("x"))];
        let states = validate_sequence_multiscope(&events).unwrap();
        assert_eq!(states.get(&ScopeKey::from_snapshot(&scope("x"))).unwrap().state, LifecycleState::Removed);
    }

    #[test]
    fn removed_to_fresh_intent_cycle_is_legal() {
        let events = vec![intent(scope("x")), applied(scope("x")), removal_intent(scope("x")), removed(scope("x")), intent(scope("x"))];
        let states = validate_sequence_multiscope(&events).unwrap();
        assert_eq!(states.get(&ScopeKey::from_snapshot(&scope("x"))).unwrap().state, LifecycleState::IntentRecorded);
    }

    #[test]
    fn realization_incomplete_then_fresh_retry_is_legal() {
        let events = vec![intent(scope("x")), incomplete(scope("x")), intent(scope("x"))];
        let states = validate_sequence_multiscope(&events).unwrap();
        assert_eq!(states.get(&ScopeKey::from_snapshot(&scope("x"))).unwrap().state, LifecycleState::IntentRecorded);
    }

    #[test]
    fn genesis_to_grant_removed_is_illegal() {
        let events = vec![removed(scope("x"))];
        let result = validate_sequence_multiscope(&events);
        assert!(matches!(result, Err((0, LifecycleSemanticViolation::IllegalTransition { from: LifecycleState::Genesis, .. }))));
    }

    #[test]
    fn genesis_to_grant_applied_is_illegal() {
        let events = vec![applied(scope("x"))];
        assert!(validate_sequence_multiscope(&events).is_err());
    }

    #[test]
    fn applied_to_applied_is_illegal() {
        let events = vec![intent(scope("x")), applied(scope("x")), applied(scope("x"))];
        let result = validate_sequence_multiscope(&events);
        assert!(matches!(result, Err((2, LifecycleSemanticViolation::IllegalTransition { from: LifecycleState::Applied, .. }))));
    }

    #[test]
    fn removed_to_applied_directly_is_illegal() {
        let events = vec![intent(scope("x")), applied(scope("x")), removal_intent(scope("x")), removed(scope("x")), applied(scope("x"))];
        let result = validate_sequence_multiscope(&events);
        assert!(matches!(result, Err((4, LifecycleSemanticViolation::IllegalTransition { from: LifecycleState::Removed, .. }))));
    }

    #[test]
    fn removal_intent_to_grant_applied_is_illegal() {
        let events = vec![intent(scope("x")), applied(scope("x")), removal_intent(scope("x")), applied(scope("x"))];
        let result = validate_sequence_multiscope(&events);
        assert!(matches!(result, Err((3, LifecycleSemanticViolation::IllegalTransition { from: LifecycleState::RemovalIntentRecorded, .. }))));
    }

    // --- M8.3.1: multi-object independence ---

    #[test]
    fn two_different_objects_interleaved_both_resolve_applied() {
        // The exact historical bug shape (M8.4r3 recon): Intent(A),
        // Applied(A), Intent(B), Applied(B) -- A and B are different
        // objects (different volume_serial/file_index), so this is a
        // legal interleaving of two independent sub-lifecycles, not a
        // single-object illegal transition.
        let a = scope("a");
        let b = other_object_scope();
        let events = vec![intent(a.clone()), applied(a.clone()), intent(b.clone()), applied(b.clone())];
        let states = validate_sequence_multiscope(&events).unwrap();
        assert_eq!(states.get(&ScopeKey::from_snapshot(&a)).unwrap().state, LifecycleState::Applied);
        assert_eq!(states.get(&ScopeKey::from_snapshot(&b)).unwrap().state, LifecycleState::Applied);
    }

    #[test]
    fn one_object_realization_incomplete_does_not_affect_another_objects_applied_state() {
        let a = scope("a");
        let b = other_object_scope();
        let events = vec![intent(a.clone()), applied(a.clone()), intent(b.clone()), incomplete(b.clone())];
        let states = validate_sequence_multiscope(&events).unwrap();
        assert_eq!(states.get(&ScopeKey::from_snapshot(&a)).unwrap().state, LifecycleState::Applied);
        assert_eq!(states.get(&ScopeKey::from_snapshot(&b)).unwrap().state, LifecycleState::RealizationIncomplete);
    }

    #[test]
    fn a_semantically_impossible_sequence_for_one_object_fails_the_whole_validation_globally() {
        // Object A has a perfectly legal sub-sequence; object B's own
        // sub-sequence is impossible (Applied with no prior Intent).
        // The WHOLE validation must fail -- no partial map returned,
        // per M8.3.1 §4/§6's frozen global-failure rule.
        let a = scope("a");
        let b = other_object_scope();
        let events = vec![intent(a.clone()), applied(a.clone()), applied(b.clone())];
        let result = validate_sequence_multiscope(&events);
        assert!(matches!(result, Err((2, LifecycleSemanticViolation::IllegalTransition { from: LifecycleState::Genesis, .. }))), "got {result:?}");
    }

    // --- M8.3.1: access-mode / snapshot continuity ---

    #[test]
    fn same_object_applied_readonly_then_removal_intent_claiming_readwrite_is_rejected() {
        let ro = scope("x");
        let mismatched_removal = removal_intent(scope_rw("x")); // same object, wrong mode in the removal-intent's own snapshot
        let events = vec![intent(ro.clone()), applied(ro), mismatched_removal];
        let result = validate_sequence_multiscope(&events);
        assert!(matches!(result, Err((2, LifecycleSemanticViolation::ScopeSnapshotMismatch))), "got {result:?}");
    }

    #[test]
    fn same_object_applied_readonly_then_fresh_intent_readwrite_without_removal_is_rejected() {
        // Applied(RO) -> Intent(RW) directly: illegal both because (Applied,
        // GrantIntentRecorded) has no transition-table arm AND because
        // even if it did, the snapshot mismatch would independently reject it.
        let ro = scope("x");
        let events = vec![intent(ro.clone()), applied(ro), intent(scope_rw("x"))];
        let result = validate_sequence_multiscope(&events);
        assert!(result.is_err());
    }

    #[test]
    fn same_object_full_revoke_then_regrant_with_different_mode_is_legal() {
        // The REQUIRED sequence for a mode change (M8.3.1 §2): full
        // revoke to Removed, then a fresh Intent/Applied cycle with the
        // new mode is legal, because Removed -> GrantIntentRecorded
        // starts a brand new active snapshot.
        let ro = scope("x");
        let events = vec![intent(ro.clone()), applied(ro.clone()), removal_intent(ro.clone()), removed(ro), intent(scope_rw("x")), applied(scope_rw("x"))];
        let states = validate_sequence_multiscope(&events).unwrap();
        let final_state = states.get(&ScopeKey::from_snapshot(&scope_rw("x"))).unwrap();
        assert_eq!(final_state.state, LifecycleState::Applied);
        assert_eq!(final_state.active_snapshot.as_ref().unwrap().access_mode, crate::FilesystemAccessMode::ReadWrite);
    }

    #[test]
    fn canonical_path_drift_within_one_active_lifecycle_is_rejected() {
        let a = scope("a-original-path");
        let mut a_renamed = scope("a");
        a_renamed.canonical_path = "a-different-path-but-same-object-identity".to_string();
        let events = vec![intent(a.clone()), applied(a_renamed)];
        let result = validate_sequence_multiscope(&events);
        assert!(matches!(result, Err((1, LifecycleSemanticViolation::ScopeSnapshotMismatch))), "got {result:?}");
    }
}
