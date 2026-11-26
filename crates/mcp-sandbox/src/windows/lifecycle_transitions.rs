//! Semantic lifecycle-transition validation (M8.3 design, Layer 4 of
//! the five-layer integrity model). A hash-valid chain is necessary but
//! NOT sufficient: this module independently checks that every event
//! in a chain is one a real grant/removal lifecycle could actually
//! produce, rejecting impossible-but-correctly-hashed sequences (e.g.
//! `Genesis -> GrantRemoved`) that M8.3b §9 specifically calls out as a
//! gap Layer 2 alone cannot close.
//!
//! Pure function, no I/O, no mutation — takes exactly the state needed
//! (the current semantic state plus the next event to validate) and
//! returns either the resulting state or a typed violation.

use crate::windows::journal::{AclJournalEvent, ScopeIdentitySnapshot};

/// The semantic lifecycle state a registration+scope pair can be in,
/// independent of hash-chain position.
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
    ScopeIdentityMismatch,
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

fn scopes_match(a: &ScopeIdentitySnapshot, b: &ScopeIdentitySnapshot) -> bool {
    a.canonical_path == b.canonical_path && a.volume_serial_number == b.volume_serial_number && a.file_index_high == b.file_index_high && a.file_index_low == b.file_index_low
}

/// Validates one transition: `from` is the state BEFORE `event`;
/// `prior_scope` is the scope snapshot of the immediately preceding
/// record (`None` only at genesis, before any record exists). Returns
/// the new state on success.
pub(crate) fn validate_transition(from: LifecycleState, event: &AclJournalEvent, prior_scope: Option<&ScopeIdentitySnapshot>) -> Result<LifecycleState, LifecycleSemanticViolation> {
    // Scope-identity binding: every transition except the very first
    // (Genesis -> IntentRecorded, where there is no prior scope to
    // compare against) must reference the same scope the preceding
    // record established. A correctly-hashed record naming a DIFFERENT
    // scope mid-sequence is rejected here even though Layers 1-3 would
    // have accepted it.
    if let Some(prior) = prior_scope {
        if !scopes_match(prior, event.scope()) {
            return Err(LifecycleSemanticViolation::ScopeIdentityMismatch);
        }
    }

    let kind = event_kind_name(event);
    match (from, event) {
        (LifecycleState::Genesis, AclJournalEvent::GrantIntentRecorded { .. }) => Ok(LifecycleState::IntentRecorded),
        (LifecycleState::IntentRecorded, AclJournalEvent::GrantApplied { .. }) => Ok(LifecycleState::Applied),
        (LifecycleState::IntentRecorded, AclJournalEvent::FilesystemScopeRealizationIncomplete { .. }) => Ok(LifecycleState::RealizationIncomplete),
        (LifecycleState::RealizationIncomplete, AclJournalEvent::GrantIntentRecorded { .. }) => Ok(LifecycleState::IntentRecorded),
        (LifecycleState::Applied, AclJournalEvent::RemovalIntentRecorded { .. }) => Ok(LifecycleState::RemovalIntentRecorded),
        (LifecycleState::RemovalIntentRecorded, AclJournalEvent::GrantRemoved { .. }) => Ok(LifecycleState::Removed),
        (LifecycleState::Removed, AclJournalEvent::GrantIntentRecorded { .. }) => Ok(LifecycleState::IntentRecorded),
        (from, _) => Err(LifecycleSemanticViolation::IllegalTransition { from, event_kind: kind }),
    }
}

/// Walks a full sequence of events (already Layer-1/2 verified by the
/// caller) from `LifecycleState::Genesis`, validating every transition.
/// Returns the final state on full success, or the violation and the
/// index of the first offending event.
pub(crate) fn validate_sequence(events: &[AclJournalEvent]) -> Result<LifecycleState, (usize, LifecycleSemanticViolation)> {
    let mut state = LifecycleState::Genesis;
    let mut prior_scope: Option<&ScopeIdentitySnapshot> = None;
    for (i, event) in events.iter().enumerate() {
        match validate_transition(state, event, prior_scope) {
            Ok(next) => {
                state = next;
                prior_scope = Some(event.scope());
            }
            Err(violation) => return Err((i, violation)),
        }
    }
    Ok(state)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::windows::journal::ExcludedDescendant;

    fn scope(path: &str) -> ScopeIdentitySnapshot {
        ScopeIdentitySnapshot { canonical_path: path.to_string(), volume_serial_number: 1, file_index_high: 0, file_index_low: 1, access_mode: crate::FilesystemAccessMode::ReadOnly }
    }

    fn other_scope() -> ScopeIdentitySnapshot {
        ScopeIdentitySnapshot { canonical_path: r"\\?\C:\other".to_string(), volume_serial_number: 99, file_index_high: 9, file_index_low: 9, access_mode: crate::FilesystemAccessMode::ReadWrite }
    }

    #[test]
    fn genesis_to_intent_to_applied_is_legal() {
        let events = vec![
            AclJournalEvent::GrantIntentRecorded { registration_identity_hash: "id".to_string(), scope: scope("x") },
            AclJournalEvent::GrantApplied { registration_identity_hash: "id".to_string(), scope: scope("x") },
        ];
        let result = validate_sequence(&events);
        assert_eq!(result, Ok(LifecycleState::Applied));
    }

    #[test]
    fn applied_to_removal_intent_to_removed_is_legal() {
        let events = vec![
            AclJournalEvent::GrantIntentRecorded { registration_identity_hash: "id".to_string(), scope: scope("x") },
            AclJournalEvent::GrantApplied { registration_identity_hash: "id".to_string(), scope: scope("x") },
            AclJournalEvent::RemovalIntentRecorded { registration_identity_hash: "id".to_string(), scope: scope("x") },
            AclJournalEvent::GrantRemoved { registration_identity_hash: "id".to_string(), scope: scope("x") },
        ];
        assert_eq!(validate_sequence(&events), Ok(LifecycleState::Removed));
    }

    #[test]
    fn removed_to_fresh_intent_cycle_is_legal() {
        let events = vec![
            AclJournalEvent::GrantIntentRecorded { registration_identity_hash: "id".to_string(), scope: scope("x") },
            AclJournalEvent::GrantApplied { registration_identity_hash: "id".to_string(), scope: scope("x") },
            AclJournalEvent::RemovalIntentRecorded { registration_identity_hash: "id".to_string(), scope: scope("x") },
            AclJournalEvent::GrantRemoved { registration_identity_hash: "id".to_string(), scope: scope("x") },
            AclJournalEvent::GrantIntentRecorded { registration_identity_hash: "id".to_string(), scope: scope("x") },
        ];
        assert_eq!(validate_sequence(&events), Ok(LifecycleState::IntentRecorded));
    }

    #[test]
    fn realization_incomplete_then_fresh_retry_is_legal() {
        let events = vec![
            AclJournalEvent::GrantIntentRecorded { registration_identity_hash: "id".to_string(), scope: scope("x") },
            AclJournalEvent::FilesystemScopeRealizationIncomplete {
                registration_identity_hash: "id".to_string(),
                scope: scope("x"),
                excluded: vec![ExcludedDescendant { canonical_path: "y".to_string(), reason: crate::windows::journal::ExclusionReason::ReparsePoint, raw_win32_code: None }],
            },
            AclJournalEvent::GrantIntentRecorded { registration_identity_hash: "id".to_string(), scope: scope("x") },
        ];
        assert_eq!(validate_sequence(&events), Ok(LifecycleState::IntentRecorded));
    }

    #[test]
    fn genesis_to_grant_removed_is_illegal() {
        let events = vec![AclJournalEvent::GrantRemoved { registration_identity_hash: "id".to_string(), scope: scope("x") }];
        let result = validate_sequence(&events);
        assert!(matches!(result, Err((0, LifecycleSemanticViolation::IllegalTransition { from: LifecycleState::Genesis, .. }))));
    }

    #[test]
    fn genesis_to_grant_applied_is_illegal() {
        let events = vec![AclJournalEvent::GrantApplied { registration_identity_hash: "id".to_string(), scope: scope("x") }];
        let result = validate_sequence(&events);
        assert!(result.is_err());
    }

    #[test]
    fn applied_to_applied_is_illegal() {
        let events = vec![
            AclJournalEvent::GrantIntentRecorded { registration_identity_hash: "id".to_string(), scope: scope("x") },
            AclJournalEvent::GrantApplied { registration_identity_hash: "id".to_string(), scope: scope("x") },
            AclJournalEvent::GrantApplied { registration_identity_hash: "id".to_string(), scope: scope("x") },
        ];
        let result = validate_sequence(&events);
        assert!(matches!(result, Err((2, LifecycleSemanticViolation::IllegalTransition { from: LifecycleState::Applied, .. }))));
    }

    #[test]
    fn removed_to_applied_directly_is_illegal() {
        let events = vec![
            AclJournalEvent::GrantIntentRecorded { registration_identity_hash: "id".to_string(), scope: scope("x") },
            AclJournalEvent::GrantApplied { registration_identity_hash: "id".to_string(), scope: scope("x") },
            AclJournalEvent::RemovalIntentRecorded { registration_identity_hash: "id".to_string(), scope: scope("x") },
            AclJournalEvent::GrantRemoved { registration_identity_hash: "id".to_string(), scope: scope("x") },
            AclJournalEvent::GrantApplied { registration_identity_hash: "id".to_string(), scope: scope("x") },
        ];
        let result = validate_sequence(&events);
        assert!(matches!(result, Err((4, LifecycleSemanticViolation::IllegalTransition { from: LifecycleState::Removed, .. }))));
    }

    #[test]
    fn removal_intent_to_grant_applied_is_illegal() {
        let events = vec![
            AclJournalEvent::GrantIntentRecorded { registration_identity_hash: "id".to_string(), scope: scope("x") },
            AclJournalEvent::GrantApplied { registration_identity_hash: "id".to_string(), scope: scope("x") },
            AclJournalEvent::RemovalIntentRecorded { registration_identity_hash: "id".to_string(), scope: scope("x") },
            AclJournalEvent::GrantApplied { registration_identity_hash: "id".to_string(), scope: scope("x") },
        ];
        let result = validate_sequence(&events);
        assert!(matches!(result, Err((3, LifecycleSemanticViolation::IllegalTransition { from: LifecycleState::RemovalIntentRecorded, .. }))));
    }

    #[test]
    fn a_hash_valid_but_scope_identity_mismatched_transition_is_rejected() {
        // Simulates a correctly-hashed record that swapped in a
        // different scope mid-sequence -- Layer 4 catches this
        // independent of Layers 1-3.
        let events = vec![
            AclJournalEvent::GrantIntentRecorded { registration_identity_hash: "id".to_string(), scope: scope("x") },
            AclJournalEvent::GrantApplied { registration_identity_hash: "id".to_string(), scope: other_scope() },
        ];
        let result = validate_sequence(&events);
        assert!(matches!(result, Err((1, LifecycleSemanticViolation::ScopeIdentityMismatch))));
    }
}
