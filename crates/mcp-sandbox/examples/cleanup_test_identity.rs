//! M8.6b.2: deregisters ONE test identity's AppContainer profile
//! through `mcp-sandbox`'s own real, tested public API
//! (`retire_registration`, which internally calls
//! `DeleteAppContainerProfile` via `delete_profile_if_authority_resolved`)
//! -- never a hand-rolled PowerShell P-Invoke reimplementation of the
//! same Win32 calls, which would be an untested duplicate of logic
//! this crate already has real adversarial test coverage for.
//!
//! Every one of the 23 adversarial tests already revokes its own
//! filesystem-scope grants and retires its own identity as the LAST
//! lines of its own test body on the success path -- this binary is
//! the safety net for an INTERRUPTED/panicked run that never reached
//! those lines, not the primary cleanup mechanism. Because
//! `retire_registration` refuses (by design, M8.3b's own fail-closed
//! rule) while any grant for that identity has not yet reached durable
//! `Removed` authority, this binary does NOT attempt to force-revoke
//! scopes it was never told about -- it reports the refusal verbatim,
//! which is the honest, correct outcome for a leftover grant this
//! script has no way to safely identify and remove on its own.
//!
//! Usage: `cargo run -p mcp-sandbox --example cleanup_test_identity -- <identity>`
//! Exit 0: the identity's AppContainer profile is now deregistered (or
//! was already gone -- never an error, a cleanup run may legitimately
//! find nothing to do). Exit 1: `retire_registration` refused or
//! failed; the reason is printed verbatim, including the case where
//! leftover grants remain and must be inspected manually.

fn main() {
    let identity = std::env::args().nth(1).unwrap_or_else(|| {
        eprintln!("usage: cleanup_test_identity <registration_identity>");
        std::process::exit(2);
    });

    match mcp_sandbox::retire_registration(&identity) {
        Ok(()) => {
            println!("retire_registration({identity:?}): Ok -- AppContainer profile deregistered (or was already absent).");
        }
        Err(e) => {
            eprintln!("retire_registration({identity:?}): Err({e:?}) -- this identity may still have unremoved filesystem-scope grants, or was never registered. Manual inspection required; this binary will not force a revocation it cannot safely scope.");
            std::process::exit(1);
        }
    }
}
