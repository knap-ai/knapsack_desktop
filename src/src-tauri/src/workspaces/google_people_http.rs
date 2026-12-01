//! Strict first-party wire contract with injected sender only. No live client.
use super::google_meeting_people::{
  CalendarIdentity, EventProof, GoogleRead, GoogleReads, GoogleResponse, Participant, UserInfo,
};
use serde::Deserialize;
const DENIED: &str = "Google meeting authority unavailable. Nothing was changed.";
pub(crate) struct GoogleRequest {
  url: String,
  authorization: actix_web::http::header::HeaderValue,
}
impl GoogleRequest {
  pub(crate) fn url(&self) -> &str {
    &self.url
  }
  pub(crate) fn method(&self) -> &str {
    "GET"
  }
  pub(crate) fn authorization(&self) -> &actix_web::http::header::HeaderValue {
    &self.authorization
  }
  pub(crate) fn body(&self) -> Option<&[u8]> {
    None
  }
  pub(crate) fn redirects_allowed(&self) -> bool {
    false
  }
}
// Deliberately no Debug/Serialize/Clone on credential-bearing request.
pub(crate) struct GoogleHttpResponse {
  pub status: u16,
  pub final_url: String,
  pub redirects: u8,
  pub body: Vec<u8>,
}
pub(crate) trait GoogleSender {
  #[cfg(test)]
  fn synthetic_calendar_access(
    &self,
    _: &super::google_meeting_people::CalendarGrantContext,
  ) -> Result<super::google_meeting_people::CalendarAccess, String> {
    Err(DENIED.into())
  }
  fn send(&self, request: &GoogleRequest) -> Result<GoogleHttpResponse, String>;
}
pub(crate) struct FirstPartyGoogle<S> {
  sender: S,
}
impl<S: GoogleSender> FirstPartyGoogle<S> {
  pub(crate) fn with_sender(sender: S) -> Self {
    Self { sender }
  }
}
fn segment(s: &str) -> Result<String, String> {
  if s.is_empty() || s.len() > 2048 || [".", ".."].contains(&s) || s.chars().any(char::is_control) {
    return Err(DENIED.into());
  }
  Ok(
    s.bytes()
      .map(|b| {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
          (b as char).to_string()
        } else {
          format!("%{b:02X}")
        }
      })
      .collect(),
  )
}
fn request(endpoint: &GoogleRead, token: &str) -> Result<GoogleRequest, String> {
  if token.is_empty() || !token.bytes().all(|b| (33..=126).contains(&b)) {
    return Err(DENIED.into());
  }
  let url = match endpoint {
    GoogleRead::UserInfo => "https://openidconnect.googleapis.com/v1/userinfo".to_string(),
    GoogleRead::PrimaryCalendar => {
      "https://www.googleapis.com/calendar/v3/users/me/calendarList/primary".to_string()
    }
    GoogleRead::Event { calendar, event } => format!(
      "https://www.googleapis.com/calendar/v3/calendars/{}/events/{}",
      segment(calendar)?,
      segment(event)?
    ),
  };
  let mut authorization =
    actix_web::http::header::HeaderValue::from_bytes(format!("Bearer {token}").as_bytes())
      .map_err(|_| DENIED)?;
  authorization.set_sensitive(true);
  Ok(GoogleRequest { url, authorization })
}
#[derive(Deserialize)]
struct WireUser {
  sub: String,
  email: String,
  email_verified: bool,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WireCalendar {
  id: String,
  primary: bool,
  access_role: String,
  #[serde(default)]
  deleted: bool,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WireStart {
  date_time: Option<String>,
  date: Option<String>,
}
fn date_time(start: WireStart) -> Result<i64, String> {
  if start.date.is_some() {
    return Err(DENIED.into());
  }
  let parsed =
    chrono::DateTime::parse_from_rfc3339(&start.date_time.ok_or(DENIED)?).map_err(|_| DENIED)?;
  if parsed.timestamp_subsec_nanos() != 0 {
    return Err(DENIED.into());
  }
  Ok(parsed.timestamp())
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WireAttendee {
  email: String,
  display_name: Option<String>,
  #[serde(default)]
  resource: bool,
  #[serde(default)]
  additional_guests: u32,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WireEvent {
  id: String,
  status: String,
  start: WireStart,
  recurring_event_id: Option<String>,
  original_start_time: Option<WireStart>,
  #[serde(default)]
  recurrence: Vec<String>,
  #[serde(default)]
  attendees_omitted: bool,
  attendees: Vec<WireAttendee>,
}
impl<S: GoogleSender> GoogleReads for FirstPartyGoogle<S> {
  #[cfg(test)]
  fn calendar_access(
    &self,
    context: &super::google_meeting_people::CalendarGrantContext,
  ) -> Result<super::google_meeting_people::CalendarAccess, String> {
    self.sender.synthetic_calendar_access(context)
  }
  fn read(&self, endpoint: GoogleRead, bearer: &str) -> Result<GoogleResponse, String> {
    let req = request(&endpoint, bearer)?;
    let response = self.sender.send(&req).map_err(|_| DENIED)?;
    if response.status != 200
      || response.redirects != 0
      || response.final_url != req.url
      || response.body.len() > 1024 * 1024
    {
      return Err(DENIED.into());
    }
    match endpoint {
      GoogleRead::UserInfo => {
        let v: WireUser = serde_json::from_slice(&response.body).map_err(|_| DENIED)?;
        if v.sub.is_empty() || v.email.is_empty() || !v.email_verified {
          return Err(DENIED.into());
        }
        Ok(GoogleResponse::User(UserInfo {
          subject: v.sub,
          email: v.email,
          verified: true,
        }))
      }
      GoogleRead::PrimaryCalendar => {
        let v: WireCalendar = serde_json::from_slice(&response.body).map_err(|_| DENIED)?;
        if v.deleted
          || !v.primary
          || !["owner", "writer", "reader"].contains(&v.access_role.as_str())
        {
          return Err(DENIED.into());
        }
        Ok(GoogleResponse::Calendar(CalendarIdentity {
          id: v.id,
          primary: true,
        }))
      }
      GoogleRead::Event { event, .. } => {
        let v: WireEvent = serde_json::from_slice(&response.body).map_err(|_| DENIED)?;
        if v.id != event
          || v.status != "confirmed"
          || v.attendees_omitted
          || !v.recurrence.is_empty()
        {
          return Err(DENIED.into());
        }
        let start = date_time(v.start)?;
        let recurring = match (v.recurring_event_id, v.original_start_time) {
          (None, None) => None,
          (Some(series), Some(original)) if !series.is_empty() && series != v.id => {
            segment(&series)?;
            Some(super::google_meeting_people::RecurringOccurrence {
              series,
              original_start: date_time(original)?,
            })
          }
          _ => return Err(DENIED.into()),
        };
        let mut participants = Vec::new();
        for p in v.attendees {
          if p.resource || p.additional_guests > 0 || p.email.trim().is_empty() {
            return Err(DENIED.into());
          }
          participants.push(Participant {
            email: p.email,
            name: p.display_name,
            resource: false,
          })
        }
        Ok(GoogleResponse::Event(EventProof {
          id: v.id,
          start,
          recurring,
          confirmed: true,
          attendees_omitted: false,
          participants,
        }))
      }
    }
  }
}
#[cfg(test)]
pub(crate) mod tests {
  use super::*;
  use std::sync::{Arc, Mutex};
  #[derive(Clone)]
  pub(crate) struct Sender {
    pub mode: &'static str,
    pub paths: Arc<Mutex<Vec<String>>>,
    pub owner_switch_home: Option<std::path::PathBuf>,
    pub(crate) switched: Arc<std::sync::atomic::AtomicBool>,
  }
  impl Default for Sender {
    fn default() -> Self {
      Self {
        mode: "ok",
        paths: Arc::new(Mutex::new(vec![])),
        owner_switch_home: None,
        switched: Arc::new(std::sync::atomic::AtomicBool::new(false)),
      }
    }
  }
  impl GoogleSender for Sender {
    fn synthetic_calendar_access(
      &self,
      context: &super::super::google_meeting_people::CalendarGrantContext,
    ) -> Result<super::super::google_meeting_people::CalendarAccess, String> {
      Ok(super::super::google_meeting_people::CalendarAccess::synthetic(context))
    }
    fn send(&self, r: &GoogleRequest) -> Result<GoogleHttpResponse, String> {
      assert_eq!(r.method(), "GET");
      assert_eq!(r.body(), None);
      assert!(!r.redirects_allowed());
      assert!(
        ["Bearer synthetic-only", "Bearer synthetic-calendar-access"]
          .contains(&r.authorization().to_str().unwrap())
      );
      assert!(r.authorization().is_sensitive());
      assert!(!format!("{:?}", r.authorization()).contains("synthetic-only"));
      assert!(!r.url().contains("synthetic-only"));
      assert!(!r.url().contains('?'));
      self.paths.lock().unwrap().push(r.url().into());
      let mut value = if r.url().contains("userinfo") {
        serde_json::json!({"sub":"synthetic-sub","email":"calendar@example.invalid","email_verified":self.mode!="unverified"})
      } else if r.url().contains("calendarList") {
        serde_json::json!({"id":"calendar@example.invalid","primary":true,"accessRole":if self.mode=="freebusy"{"freeBusyReader"}else{"reader"}})
      } else {
        serde_json::json!({"id":"provider-event-instance","status":"confirmed","start":{"dateTime":"1970-01-01T00:16:40Z"},"attendeesOmitted":self.mode=="partial","attendees":[{"email":"p@example.invalid","displayName":"Fictional Person","resource":self.mode=="resource"}]})
      };
      if r.url().contains("/events/") {
        value["recurringEventId"] = serde_json::json!(if self.mode == "wrong-series" {
          "series-2"
        } else {
          "series-1"
        });
        if self.mode != "missing-original" {
          value["originalStartTime"] = serde_json::json!({"dateTime":match self.mode {
            "wrong-original" => "1970-01-01T00:15:01Z",
            "subsecond-original" => "1970-01-01T00:15:00.9Z",
            _ => "1969-12-31T19:15:00-05:00",
          }});
        }
        if self.mode == "additional-guests" {
          value["attendees"][0]["additionalGuests"] = serde_json::json!(1);
        }
        if self.mode == "recurrence-template" {
          value["recurrence"] = serde_json::json!(["RRULE:FREQ=WEEKLY"]);
        }
      }
      if self.mode == "owner-switch"
        && r.url().contains("/events/")
        && !self
          .switched
          .swap(true, std::sync::atomic::Ordering::SeqCst)
      {
        std::fs::write(
          self
            .owner_switch_home
            .as_ref()
            .unwrap()
            .join(".knapsack/profile.dat"),
          br#"{"KN_PROFILE":{"uuid":"B","email":"b@example.invalid"}}"#,
        )
        .unwrap();
      }
      let body = if self.mode == "malformed" {
        b"not json".to_vec()
      } else if self.mode == "oversized" {
        vec![b'x'; 1024 * 1024 + 1]
      } else {
        serde_json::to_vec(&value).unwrap()
      };
      Ok(GoogleHttpResponse {
        status: if self.mode == "revoked" {
          401
        } else if self.mode == "redirect" {
          302
        } else {
          200
        },
        final_url: if self.mode == "wrong-origin" {
          "https://example.invalid".into()
        } else {
          r.url().into()
        },
        redirects: if self.mode == "followed" { 1 } else { 0 },
        body,
      })
    }
  }
  #[test]
  fn fixed_origins_header_only_and_encoded_path() {
    for endpoint in [
      GoogleRead::UserInfo,
      GoogleRead::PrimaryCalendar,
      GoogleRead::Event {
        calendar: "calendar@example.invalid".into(),
        event: "instance/?#".into(),
      },
    ] {
      let r = request(&endpoint, "synthetic-only").unwrap();
      assert!(!r.url.contains("synthetic-only"));
      assert!(!r.url.contains('?'));
      assert!(!r.url.contains('#'));
      assert!(
        ["Bearer synthetic-only", "Bearer synthetic-calendar-access"]
          .contains(&r.authorization().to_str().unwrap())
      );
      assert!(r.authorization().is_sensitive());
      assert!(!format!("{:?}", r.authorization()).contains("synthetic-only"));
      assert!(!r.redirects_allowed());
    }
    let r = request(
      &GoogleRead::Event {
        calendar: "a@b".into(),
        event: "instance/?#".into(),
      },
      "synthetic-only",
    )
    .unwrap();
    assert!(r.url.ends_with("instance%2F%3F%23"));
    assert!(request(&GoogleRead::UserInfo, "bad\r\nheader").is_err());
    assert!(segment("..").is_err());
  }
  #[test]
  fn real_wire_response_decoder_produces_normalized_same_token_proof() {
    let http = FirstPartyGoogle::with_sender(Sender::default());
    assert!(matches!(
      http.read(GoogleRead::UserInfo, "synthetic-only").unwrap(),
      GoogleResponse::User(_)
    ));
    assert!(matches!(
      http
        .read(GoogleRead::PrimaryCalendar, "synthetic-only")
        .unwrap(),
      GoogleResponse::Calendar(_)
    ));
    let GoogleResponse::Event(v) = http
      .read(
        GoogleRead::Event {
          calendar: "calendar@example.invalid".into(),
          event: "provider-event-instance".into(),
        },
        "synthetic-only",
      )
      .unwrap()
    else {
      panic!()
    };
    assert_eq!(v.start, 1000);
    let recurring = v.recurring.unwrap();
    assert_eq!(
      (recurring.series.as_str(), recurring.original_start),
      ("series-1", 900)
    );
    assert_eq!(v.participants[0].email, "p@example.invalid");
  }
  #[test]
  fn rejects_redirects_wrong_origin_revocation_and_bad_bodies() {
    for mode in [
      "redirect",
      "wrong-origin",
      "followed",
      "revoked",
      "malformed",
      "oversized",
      "unverified",
    ] {
      assert!(FirstPartyGoogle::with_sender(Sender {
        mode,
        ..Default::default()
      })
      .read(GoogleRead::UserInfo, "synthetic-only")
      .is_err());
    }
  }
  #[test]
  fn refuses_freebusy_and_incomplete_or_resource_roster() {
    assert!(FirstPartyGoogle::with_sender(Sender {
      mode: "freebusy",
      ..Default::default()
    })
    .read(GoogleRead::PrimaryCalendar, "synthetic-only")
    .is_err());
    for mode in ["partial", "resource"] {
      assert!(FirstPartyGoogle::with_sender(Sender {
        mode,
        ..Default::default()
      })
      .read(
        GoogleRead::Event {
          calendar: "calendar@example.invalid".into(),
          event: "provider-event-instance".into()
        },
        "synthetic-only"
      )
      .is_err());
    }
  }
}
