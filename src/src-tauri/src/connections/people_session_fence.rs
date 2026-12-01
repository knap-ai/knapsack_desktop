//! Invalidation only. No user identity, credential, durable active session,
//! approval, or grant can be created here. The People routes stay unregistered.
use std::sync::Mutex;
use uuid::Uuid;

struct State {
  incarnation: Option<Uuid>,
  revision: u64,
  in_transition: u64,
  closed: bool,
}

pub(crate) struct SessionFence {
  state: Mutex<State>,
}

pub(crate) struct Transition<'a> {
  fence: &'a SessionFence,
}

impl SessionFence {
  const fn new() -> Self {
    Self {
      state: Mutex::new(State {
        incarnation: None,
        revision: 0,
        in_transition: 0,
        closed: false,
      }),
    }
  }

  fn enter(&self) -> Option<Transition<'_>> {
    let mut state = self.state.lock().ok()?;
    if state.closed {
      return None;
    }
    let (Some(revision), Some(pending)) = (
      state.revision.checked_add(1),
      state.in_transition.checked_add(1),
    ) else {
      state.closed = true;
      return None;
    };
    state.revision = revision;
    state.in_transition = pending;
    Some(Transition { fence: self })
  }
}

impl Drop for Transition<'_> {
  fn drop(&mut self) {
    if let Ok(mut state) = self.fence.state.lock() {
      if let Some(remaining) = state.in_transition.checked_sub(1) {
        state.in_transition = remaining;
      } else {
        state.closed = true;
      }
    }
  }
}

static FENCE: SessionFence = SessionFence::new();

/// Enter only from native transitions, never a renderer supplied identity.
/// Returning None implies the fence has become permanently unavailable for
/// this process. Keep the existing product operation functional; do not enable
/// People or use the result as an assertion that any account is signed in.
#[must_use]
pub(crate) fn begin_transition() -> Option<Transition<'static>> {
  FENCE.enter()
}

// A stamp only proves that no process lifecycle transition ran since capture;
// it is NOT an owner/session witness. This reader only denies stale work.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct PendingVerification {
  incarnation: Uuid,
  revision: u64,
}

impl SessionFence {
  fn stamp(&self) -> Option<PendingVerification> {
    let mut state = self.state.lock().ok()?;
    if state.closed || state.in_transition != 0 {
      return None;
    }
    let revision = state.revision;
    let incarnation = *state.incarnation.get_or_insert_with(Uuid::new_v4);
    Some(PendingVerification {
      incarnation,
      revision,
    })
  }
  fn current(&self, prior: &PendingVerification) -> bool {
    self.stamp().as_ref() == Some(prior)
  }
}

pub(crate) fn pending_stamp() -> Option<PendingVerification> {
  FENCE.stamp()
}

pub(crate) fn pending_is_current(prior: &PendingVerification) -> bool {
  FENCE.current(prior)
}

/// Keep the process lifecycle fence held across the sole native mutation.
/// Never wait for a network operation while holding this lock.
pub(crate) fn with_current<T>(prior: &PendingVerification, operation: impl FnOnce() -> T) -> Option<T> {
  let state = FENCE.state.lock().ok()?;
  if state.closed || state.in_transition != 0 || state.revision != prior.revision
      || state.incarnation != Some(prior.incarnation) {
    return None;
  }
  Some(operation())
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn overlapping_signin_restore_and_cancel_never_readmit_old_verification() {
    let fence = SessionFence::new();
    let pending = fence.stamp().unwrap();
    let restore = fence.enter().unwrap();
    let signin = fence.enter().unwrap();
    assert!(fence.stamp().is_none());
    drop(restore);
    assert!(fence.stamp().is_none());
    drop(signin);
    assert!(fence.stamp().is_some());
    assert!(!fence.current(&pending));
  }

  #[test]
  fn process_recreation_never_restores_a_pending_verification() {
    let old = SessionFence::new();
    let prior = old.stamp().unwrap();
    let new_process = SessionFence::new();
    assert!(!new_process.current(&prior));
    assert!(old.current(&prior));
  }

  #[test]
  fn exhausted_generation_fails_closed() {
    let fence = SessionFence::new();
    let old = fence.stamp().unwrap();
    fence.state.lock().unwrap().revision = u64::MAX;
    assert!(fence.enter().is_none());
    assert!(!fence.current(&old));
    assert!(fence.stamp().is_none());
  }

  #[test]
  fn poisoned_fence_fails_closed() {
    let fence = SessionFence::new();
    let old = fence.stamp().unwrap();
    let _ = std::panic::catch_unwind(|| {
      let _lock = fence.state.lock().unwrap();
      panic!("synthetic failure");
    });
    assert!(fence.enter().is_none());
    assert!(!fence.current(&old));
  }
}
