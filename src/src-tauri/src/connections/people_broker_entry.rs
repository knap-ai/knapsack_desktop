//! Typed native callback entry. Intentionally unregistered; not the legacy
//! /api/auth/knapsack-callback and not callable from WebView IPC.
use super::people_broker_completion::{Binding, Bridge, Pin, RawResponse, Unavailable, VerifiedReceipt};
use super::people_browser_proof::{Matched, PublicSetup};
use super::people_session_fence::{pending_is_current, pending_stamp, with_current, PendingVerification};
use std::time::Instant;

pub(crate) struct NativeCallback(Bridge<PendingVerification>);

impl NativeCallback {
    pub(crate) fn prepare(pin: Option<Pin>, binding: Binding, now: Instant) -> Result<Self, Unavailable> {
        Ok(Self(Bridge::begin(pin,binding,pending_stamp().ok_or(Unavailable)?,now)?))
    }
    pub(crate) fn browser_parameters(&self) -> PublicSetup<'_> {
        self.0.browser_parameters()
    }
    pub(crate) async fn complete<S, F>(
        self, state: &str, code: String, now: Instant, clock: impl Fn() -> u64, send: S,
    ) -> Result<VerifiedReceipt<PendingVerification>, Unavailable>
    where S: FnOnce(String, Matched<PendingVerification>) -> F,
          F: std::future::Future<Output=Result<(RawResponse, PendingVerification), Unavailable>>
    {
        self.0.redeem(state,code,now,pending_is_current,clock,send).await
    }
}

// Acceptance here is a current short-lived lookup only. Production People
// persistence must hold the external grant and native transaction fences.
pub(crate) fn current_owner(receipt: &VerifiedReceipt<PendingVerification>, now: u64)
    -> Result<(uuid::Uuid,u64), Unavailable>
{
    receipt.checked(now,pending_is_current)
}


pub(crate) fn with_current_receipt<T>(receipt: &VerifiedReceipt<PendingVerification>, now: u64,
    operation: impl FnOnce(uuid::Uuid, u64) -> T) -> Result<T, Unavailable>
{
    receipt.at_validity(now, |stamp, owner, epoch| {
        with_current(stamp, || operation(owner, epoch)).ok_or(Unavailable)
    })?
}
