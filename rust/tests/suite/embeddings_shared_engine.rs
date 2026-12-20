//! Invariant: `try_shared_engine` must never trigger a model load.
//!
//! This can only be asserted in a FRESH process. The shared engine slot is
//! process-wide state; inside the unit-test suite any sibling test that
//! legitimately loads the engine (or the #551 background activation thread)
//! may initialize it first, making the assertion order-dependent — that was
//! the CI flake of 2026-06-11. Integration-test binaries run in their own
//! process, so the slot here is guaranteed untouched. Keep this file
//! single-test for that reason.
#![cfg(feature = "embeddings")]

#[test]
fn try_shared_engine_returns_none_when_not_initialized() {
    assert!(
        lean_ctx::core::embeddings::try_shared_engine().is_none(),
        "try_shared_engine must return None without triggering a load"
    );
    // PR-A: no load has been attempted in this fresh process, so there must
    // be no cached failure either. (A failed load IS recorded — with a retry
    // cooldown — but only after an actual attempt.)
    assert!(
        lean_ctx::core::embeddings::shared_engine_failure().is_none(),
        "shared_engine_failure must be None before any load attempt"
    );
}
