// Review-only protocol increment. No runtime registration, network,
// store, UI route or positive native owner constructor.
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use rand::{rngs::OsRng, RngCore};
use sha2::{Digest, Sha256};
use std::time::{Duration, Instant};
use zeroize::Zeroizing;

#[derive(Debug, PartialEq, Eq)]
pub enum Refused {
  Unavailable,
}

fn secret() -> Result<Zeroizing<String>, Refused> {
  let mut value = Zeroizing::new([0u8; 48]);
  OsRng
    .try_fill_bytes(value.as_mut())
    .map_err(|_| Refused::Unavailable)?;
  Ok(Zeroizing::new(URL_SAFE_NO_PAD.encode(value.as_slice())))
}

fn is_secret(v: &str) -> bool {
  v.len() == 64
    && v
      .bytes()
      .all(|v| v.is_ascii_alphanumeric() || v == b'-' || v == b'_')
}

fn challenge(secret: &str) -> String {
  URL_SAFE_NO_PAD.encode(Sha256::digest(secret.as_bytes()))
}

/// Passed only to native trusted broker pairing setup. The verifier is not here.
pub struct PublicSetup<'a> {
  pub state: &'a str,
  pub challenge: &'a str,
}

/// Native process only. No Debug/Serialize or script-visible getter.
pub struct Pending<Stamp> {
  stamp: Stamp,
  state: Zeroizing<String>,
  verifier: Zeroizing<String>,
  challenge: String,
  deadline: Instant,
}

impl<Stamp> Pending<Stamp> {
  pub fn begin(stamp: Stamp, now: Instant) -> Result<Self, Refused> {
    let state = secret()?;
    let verifier = secret()?;
    let challenge = challenge(&verifier);
    Ok(Self {
      stamp,
      state,
      verifier,
      challenge,
      deadline: now
        .checked_add(Duration::from_secs(120))
        .ok_or(Refused::Unavailable)?,
    })
  }
  pub fn public_setup(&self) -> PublicSetup<'_> {
    PublicSetup {
      state: &self.state,
      challenge: &self.challenge,
    }
  }

  /// Consume the native-only proof after matching the browser callback state
  /// and checking the same still-current native transition stamp. This only
  /// supplies the transport exchange inputs, never constructs a verified owner.
  /// A production transport must be fixed-origin/credential-safe, and must
  /// recheck the original stamp and authenticated receipt AFTER exchange.
  pub(crate) fn matched(
    self,
    state: &str,
    code: String,
    now: Instant,
    still_current: impl FnOnce(&Stamp) -> bool,
  ) -> Result<Matched<Stamp>, Refused> {
    let code = Zeroizing::new(code);
    if self.state.as_str() != state
      || !is_secret(&code)
      || now >= self.deadline
      || !still_current(&self.stamp)
    {
      return Err(Refused::Unavailable);
    }
    Ok(Matched {
      stamp: self.stamp,
      code,
      verifier: self.verifier,
    })
  }
}

/// Internal exchange input. No Debug/Serialize; released only to native transport.
pub(crate) struct Matched<Stamp> {
  pub(crate) stamp: Stamp,
  pub(crate) code: Zeroizing<String>,
  pub(crate) verifier: Zeroizing<String>,
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn exact_python_compatible_s256_and_state_do_not_expose_verifier() {
    let expected =
      std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/fixture-s256.txt")).unwrap();
    assert_eq!(challenge(&"a".repeat(64)), expected.trim());
    let now = Instant::now();
    let p = Pending::begin(42, now).unwrap();
    let setup = p.public_setup();
    assert_eq!(setup.challenge.len(), 43);
    let state = setup.state.to_owned();
    let challenge_value = setup.challenge.to_owned();
    let code = "b".repeat(64);
    let used = p
      .matched(&state, code.clone(), now, |stamp| *stamp == 42)
      .unwrap();
    assert_eq!(used.code.as_str(), code);
    assert_eq!(used.stamp, 42);
    assert_ne!(used.verifier.as_str(), state);
    assert_eq!(challenge(&used.verifier), challenge_value);
  }

  #[test]
  fn invalid_state_code_or_lifecycle_never_releases_verifier() {
    for variant in ["state", "code", "expired", "stale"] {
      let now = Instant::now();
      let p = Pending::begin(17, now).unwrap();
      let state = p.public_setup().state.to_owned();
      let code = if variant == "code" {
        "!".repeat(64)
      } else {
        "b".repeat(64)
      };
      let t = if variant == "expired" {
        now + Duration::from_secs(120)
      } else {
        now
      };
      assert!(p
        .matched(
          if variant == "state" { "wrong" } else { &state },
          code,
          t,
          |_| variant != "stale"
        )
        .is_err());
    }
  }
}
