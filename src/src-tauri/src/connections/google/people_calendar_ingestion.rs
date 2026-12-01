//! Dormant projection for Google Calendar People observations. Never call it
//! from a legacy email/token-only list. No module registration, store or UI route.
use google_calendar3::api::{Event, EventDateTime};

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Deny {
  Disabled,
  UnverifiedOrStale,
  IncompleteEvent,
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Occurrence {
  pub(crate) id: String,
  pub(crate) recurring: Option<(String, i64)>,
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Participant {
  pub(crate) email: String,
  pub(crate) name: Option<String>,
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) enum Observation {
  Confirmed { start: i64, participants: Vec<Participant> },
  Cancelled,
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Projected {
  pub(crate) occurrence: Occurrence,
  pub(crate) observation: Observation,
}

fn id(s: &str) -> bool {
  (1..=1024).contains(&s.len())
    && s.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-')
}

fn timed(x: Option<&EventDateTime>) -> Result<i64, Deny> {
  let x = x.ok_or(Deny::IncompleteEvent)?;
  let dt = x.date_time.as_ref().filter(|_| x.date.is_none()).ok_or(Deny::IncompleteEvent)?;
  // Exactly the i64-second representation in the prior occurrence reader.
  if dt.timestamp_subsec_nanos() != 0 {
    return Err(Deny::IncompleteEvent);
  }
  Ok(dt.timestamp())
}

fn participant_email(x: &str) -> Option<String> {
  let normalized = x.trim().to_ascii_lowercase();
  let (local, domain) = normalized.split_once('@')?;
  if normalized.len() > 254 || !normalized.is_ascii()
    || normalized.bytes().any(|c| c.is_ascii_whitespace() || c.is_ascii_control())
    || local.is_empty() || domain.is_empty() || domain.contains('@') {
    return None;
  }
  Some(normalized)
}

/// Translate the real Google SDK response before the flattened CalendarEvent
/// writer discards original occurrence and roster-completeness metadata.
fn project(event: &Event) -> Result<Projected, Deny> {
  let event_id = event.id.as_deref().filter(|s| id(s)).ok_or(Deny::IncompleteEvent)?;
  if event.recurrence.as_ref().is_some_and(|r| !r.is_empty()) {
    return Err(Deny::IncompleteEvent); // never act on a series master
  }
  let recurring = match (&event.recurring_event_id, &event.original_start_time) {
    (None, None) => None,
    (Some(series), Some(original)) if id(series) && series != event_id => {
      Some((series.clone(), timed(Some(original))?))
    }
    _ => return Err(Deny::IncompleteEvent),
  };
  let occurrence = Occurrence { id: event_id.into(), recurring };
  let observation = match event.status.as_deref() {
    Some("cancelled") => Observation::Cancelled, // no roster or actual start required
    Some("confirmed") => {
      if event.attendees_omitted == Some(true) || event.guests_can_see_other_guests == Some(false) {
        return Err(Deny::IncompleteEvent);
      }
      let start = timed(event.start.as_ref())?;
      let roster = event.attendees.as_ref().filter(|r| !r.is_empty() && r.len() <= 1000)
        .ok_or(Deny::IncompleteEvent)?;
      let mut participants = Vec::with_capacity(roster.len());
      let mut seen = std::collections::BTreeSet::new();
      for p in roster {
        if p.resource == Some(true) || p.additional_guests.unwrap_or_default() != 0 {
          return Err(Deny::IncompleteEvent);
        }
        let email = p.email.as_deref().and_then(participant_email).ok_or(Deny::IncompleteEvent)?;
        if !seen.insert(email.clone()) {
          return Err(Deny::IncompleteEvent);
        }
        participants.push(Participant {
          email,
          name: p.display_name.as_ref().filter(|s| s.len() <= 512).cloned(),
        });
      }
      Observation::Confirmed { start, participants }
    }
    _ => return Err(Deny::IncompleteEvent),
  };
  Ok(Projected { occurrence, observation })
}

/// Native-only bridge. The implementations must validate issuer-bound owner,
/// installation/epoch, stable Google subject/client and scope, exact calendar
/// identity and local request ordering. The external grant fence must be held
/// through this local receipt commit; separately checking before it is unsafe.
/// No production implementations exist in #762.
pub(crate) trait AtomicObservationWriter {
  type AttestedNativeRead;
  // The Event must come from inside the opaque native read. This prevents a
  // caller from pairing one valid witness with another response payload.
  fn event_in_read<'a>(&self, read: &'a Self::AttestedNativeRead) -> &'a Event;
  fn verify_and_commit(
    &self,
    read: &Self::AttestedNativeRead,
    exact: Projected,
  ) -> Result<(), Deny>;
}

/// Only pass a broker-authenticated read recorded for the exact Google
/// response. No API DTO, renderer event, local connection-row ID, generic
/// refresh token or cached UserInfo can construct that witness.
pub(crate) fn observe<W: AtomicObservationWriter>(
  writer: Option<&W>,
  attested_read: &W::AttestedNativeRead,
) -> Result<(), Deny> {
  let writer = writer.ok_or(Deny::Disabled)?;
  writer.verify_and_commit(attested_read, project(writer.event_in_read(attested_read))?)
}
