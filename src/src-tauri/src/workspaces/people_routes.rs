//! Unregistered owner-scoped native route seam. Default backend is unavailable.
//! No production positive factory until provider/native-session lineage is proven.
use super::{
  google_meeting_people::{self, GoogleReads},
  people_service::{BackendSession, Occurrence},
};
use actix_web::{get, post, web, HttpResponse};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use std::path::PathBuf;
use crate::connections::{
  people_broker_completion::VerifiedReceipt, people_broker_entry,
  people_session_fence::PendingVerification,
};
#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Scope {
  provider: String,
  owner_uuid: String,
  owner_email: String,
  thread_id: u64,
  feed_id: u64,
  event_id: u64,
  start: i64,
  connection_id: u64,
  calendar_account: String,
}
#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Locator { thread_id: u64, feed_id: u64, event_id: u64, start: i64 }

const SCOPE_HEADER: &str = "x-knapsack-people-scope";
struct NativeScope(Scope);
impl actix_web::FromRequest for NativeScope {
  type Error = actix_web::Error;
  type Future = std::future::Ready<Result<Self, Self::Error>>;
  fn from_request(
    request: &actix_web::HttpRequest,
    _: &mut actix_web::dev::Payload,
  ) -> Self::Future {
    let parsed = (|| {
      if request.uri().query().is_some() {
        return Err(());
      }
      let value = request
        .headers()
        .get(SCOPE_HEADER)
        .and_then(|h| h.to_str().ok())
        .ok_or(())?;
      if value.len() > 4096 {
        return Err(());
      }
      serde_json::from_str::<Scope>(value)
        .map(Self)
        .map_err(|_| ())
    })();
    std::future::ready(
      parsed.map_err(|_| actix_web::error::ErrorBadRequest("Scoped People context required")),
    )
  }
}
#[derive(Clone)]
enum Action {
  Card,
  List,
  Save(String),
  Detail(String),
  Timeline(String),
}
#[derive(Debug)]
enum Failure {
  Denied,
  Unavailable,
  NotFound,
  EvidenceUnavailable,
}
#[derive(Clone)]
pub(crate) struct Backend {
  perform: Arc<dyn Fn(&Scope, Action) -> Result<Value, Failure> + Send + Sync>,
  locate: Option<Arc<dyn Fn(&Locator) -> Result<Scope, Failure> + Send + Sync>>,
  scope_secret: Option<uuid::Uuid>,
}
impl Default for Backend {
  fn default() -> Self {
    Self {
      perform: Arc::new(|_, _| Err(Failure::Unavailable)),
      locate: None, scope_secret: None,
    }
  }
}
/// Granted by a separately verified store, never a renderer input. The
/// implementing service must bind owner, occurrence/provider scope, epoch
/// and revocation generation and hold its current grant through `operation`.
pub(crate) trait ExternalSaveFence: Send + Sync + 'static {
  fn during<T>(
    &self, owner: uuid::Uuid, epoch: u64, scope: &Scope,
    operation: impl FnOnce() -> Result<T, String>,
  ) -> Result<T, String>;
}

type Receipt = VerifiedReceipt<PendingVerification>;
pub(crate) fn candidate_backend<Reads: GoogleReads + Send + Sync + 'static>(
  c: Arc<Mutex<Connection>>,
  home: PathBuf,
  receipt: Receipt,
  reads: Reads,
  external: impl ExternalSaveFence,
  clock: impl Fn() -> u64 + Send + Sync + 'static,
) -> Backend {
  let locate_db = c.clone();
  let locate_home = home.clone();
  let locate = Arc::new(move |locator: &Locator| {
    let c = locate_db.lock().map_err(|_| Failure::Unavailable)?;
    let session = BackendSession::from_home(&locate_home, &c).map_err(|_| Failure::Denied)?;
    let candidates = c.prepare("SELECT uc.id,lower(trim(ce.calendar_account_email)) FROM user_connections uc
      JOIN connections co ON co.id=uc.connection_id JOIN calendar_events ce ON ce.id=?1 AND ce.start=?2
      WHERE uc.user_id=?3 AND lower(trim(uc.calendar_account_email))=lower(trim(ce.calendar_account_email))
        AND co.provider='google' AND co.scope='google_calendar_read' LIMIT 2")
      .map_err(|_| Failure::Unavailable)?
      .query_map(rusqlite::params![locator.event_id,locator.start,session.owner.id],
        |row| Ok((row.get::<_,u64>(0)?,row.get::<_,String>(1)?)))
      .map_err(|_| Failure::Unavailable)?.collect::<Result<Vec<_>,_>>().map_err(|_| Failure::Denied)?;
    if candidates.len()!=1 { return Err(Failure::Denied); }
    Ok(Scope { provider:"google".into(), owner_uuid:session.owner.uuid, owner_email:session.owner.email,
      thread_id:locator.thread_id, feed_id:locator.feed_id, event_id:locator.event_id, start:locator.start,
      connection_id:candidates[0].0, calendar_account:candidates[0].1.clone() })
  });
  Backend { locate:Some(locate),scope_secret:Some(uuid::Uuid::new_v4()),perform: Arc::new(move |scope, action| {
    let (owner, epoch) = people_broker_entry::current_owner(&receipt, clock()).map_err(|_| Failure::Denied)?;
    let c = c.lock().map_err(|_| Failure::Unavailable)?;
    let session = BackendSession::from_home(&home, &c).map_err(|_| Failure::Denied)?;
    if session.owner.uuid != owner.to_string() { return Err(Failure::Denied); }
    let mut protected = |operation: &mut dyn FnMut() -> Result<google_meeting_people::CardSave, String>| {
      external.during(owner, epoch, scope, || {
        people_broker_entry::with_current_receipt(&receipt, clock(), |active, revision| {
          if (active,revision)==(owner,epoch) { operation() } else { Err("People scope refused".into()) }
        }).map_err(|_| "People receipt changed".to_string())?
      })
    };
    let is_save = matches!(&action, Action::Save(_));
    let result = execute_with(&c, &session, scope, action, &reads, &mut protected)?;
    people_broker_entry::current_owner(&receipt,clock()).map_err(|_| Failure::Denied)?;
    if is_save { Ok(result) } else {
      // Do not publish a preview if the independent grant was revoked
      // during provider I/O. The short native entry performs no network I/O.
      external.during(owner,epoch,scope,|| {
        people_broker_entry::with_current_receipt(&receipt, clock(), |_,_| result)
          .map_err(|_| "People receipt changed".to_string())
      }).map_err(|_| Failure::Denied)
    }
  }) }
}

#[cfg(test)]
fn execute(
  c: &Connection, session: &BackendSession, scope: &Scope, action: Action, reads: &impl GoogleReads,
) -> Result<Value, Failure> {
  execute_with(c, session, scope, action, reads, |operation| operation())
}
fn execute_with(
  c: &Connection,
  session: &BackendSession,
  scope: &Scope,
  action: Action,
  reads: &impl GoogleReads,
  protected: impl FnOnce(&mut dyn FnMut() -> Result<google_meeting_people::CardSave, String>)
    -> Result<google_meeting_people::CardSave, String>,
) -> Result<Value, Failure> {
  if scope.provider != "google"
    || scope.owner_uuid != session.owner.uuid
    || scope.owner_email != session.owner.email
  {
    return Err(Failure::Denied);
  }
  let key = Occurrence {
    thread_id: scope.thread_id,
    feed_id: scope.feed_id,
    event_id: scope.event_id,
    start: scope.start,
    connection_id: scope.connection_id,
  };
  let account =
    super::people_service::occurrence_account(c, session, &key).map_err(|_| Failure::Denied)?;
  if account != scope.calendar_account {
    return Err(Failure::Denied);
  }
  if let Action::Save(email) = action {
    return serde_json::to_value(
      google_meeting_people::save_card_with(c, session, &key, &email, reads, protected)
        .map_err(|_| Failure::Denied)?,
    )
    .map_err(|_| Failure::Unavailable);
  }
  let card = serde_json::to_value(
    google_meeting_people::card(c, session, &key, reads).map_err(|_| Failure::Denied)?,
  )
  .map_err(|_| Failure::Unavailable)?;
  let people: Vec<Value> = card["participants"]
    .as_array()
    .ok_or(Failure::Unavailable)?
    .iter()
    .filter_map(|p| (!p["person"].is_null()).then(|| p["person"].clone()))
    .collect();
  let timeline = matches!(&action, Action::Timeline(_));
  match action {
    Action::Card => Ok(card),
    Action::List => Ok(json!({"scopeKey":card["scopeKey"],"people":people})),
    Action::Detail(uuid) | Action::Timeline(uuid) => {
      let workspace = people
        .into_iter()
        .find(|p| p["uuid"].as_str() == Some(&uuid))
        .ok_or(Failure::NotFound)?;
      if timeline {
        return Err(Failure::EvidenceUnavailable);
      }
      Ok(json!({"scopeKey":card["scopeKey"],"workspace":workspace}))
    }
    Action::Save(_) => unreachable!(),
  }
}
fn response(data: Option<web::Data<Backend>>, scope: &Scope, action: Action) -> HttpResponse {
  let backend = data.map(|v| v.get_ref().clone()).unwrap_or_default();
  match (backend.perform)(scope, action) {
    Ok(value) => HttpResponse::Ok()
      .insert_header(("Cache-Control", "no-store"))
      .json(json!({"success":true,"data":value})),
    Err(e) => {
      let (status, code) = match e {
        Failure::Denied => (403, "scope_unverified"),
        Failure::Unavailable => (503, "people_unavailable"),
        Failure::NotFound => (404, "person_unavailable"),
        Failure::EvidenceUnavailable => (503, "owned_note_evidence_unavailable"),
      };
      HttpResponse::build(actix_web::http::StatusCode::from_u16(status).unwrap())
        .insert_header(("Cache-Control", "no-store"))
        .json(json!({"success":false,"code":code}))
    }
  }
}
#[get("/api/knapsack/owned-people/meeting")]
async fn owned_card_route(scope: NativeScope, data: Option<web::Data<Backend>>) -> HttpResponse {
  response(data, &scope.0, Action::Card)
}
#[get("/api/knapsack/owned-people/list")]
async fn owned_list_route(scope: NativeScope, data: Option<web::Data<Backend>>) -> HttpResponse {
  response(data, &scope.0, Action::List)
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Save {
  scope: Scope,
  email: String,
}
#[post("/api/knapsack/owned-people/save")]
async fn owned_save_route(body: web::Json<Save>, data: Option<web::Data<Backend>>) -> HttpResponse {
  response(data, &body.scope, Action::Save(body.email.clone()))
}
#[get("/api/knapsack/owned-people/{uuid}/detail")]
async fn owned_detail_route(
  uuid: web::Path<String>,
  scope: NativeScope,
  data: Option<web::Data<Backend>>,
) -> HttpResponse {
  response(data, &scope.0, Action::Detail(uuid.into_inner()))
}
#[get("/api/knapsack/owned-people/{uuid}/timeline")]
async fn owned_timeline_route(
  uuid: web::Path<String>,
  scope: NativeScope,
  data: Option<web::Data<Backend>>,
) -> HttpResponse {
  response(data, &scope.0, Action::Timeline(uuid.into_inner()))
}
fn renderer_request(
  data: Option<web::Data<Backend>>, location: &Locator, save: Option<(&str,&str)>,
) -> Result<Value, Failure> {
  if location.thread_id==0 || location.feed_id==0 || location.event_id==0 || location.start<=0 {
    return Err(Failure::Denied);
  }
  let backend=data.as_ref().ok_or(Failure::Unavailable)?;
  let locate=backend.locate.as_ref().ok_or(Failure::Unavailable)?;
  let scope=locate(location)?;
  let nonce=backend.scope_secret.ok_or(Failure::Unavailable)?;
  let encoded=serde_json::to_vec(&scope).map_err(|_| Failure::Unavailable)?;
  let signing_key=ring::hmac::Key::new(ring::hmac::HMAC_SHA256,nonce.as_bytes());
  let signed: String=ring::hmac::sign(&signing_key,&encoded).as_ref().iter().map(|b| format!("{b:02x}")).collect();
  match save {
    None => {
      let result=(backend.perform)(&scope,Action::Card)?;
      let people=result["participants"].as_array().ok_or(Failure::Unavailable)?;
      let rows:Vec<_>=people.iter().map(|p| json!({
        "email":p["email"],"saved":!p["person"].is_null(),
      })).collect();
      Ok(json!({"scopeKey":signed,"ownerEmail":scope.owner_email,"participants":rows}))
    },
    Some((key,email)) => {
      if key.len()!=64 || email.is_empty() || email.len()>254 || !email.is_ascii() {
        return Err(Failure::Denied);
      }
      // This token binds preview to the current Backend instance and exact scope;
      // it never replaces a fresh signed owner/calendar/occurrence check.
      let tag = (0..64).step_by(2).map(|i|
        key.get(i..i+2).and_then(|hex| u8::from_str_radix(hex, 16).ok())
      ).collect::<Option<Vec<_>>>().ok_or(Failure::Denied)?;
      ring::hmac::verify(&signing_key,&encoded,&tag).map_err(|_| Failure::Denied)?;
      (backend.perform)(&scope,Action::Save(email.to_string()))?;
      Ok(json!({"scopeKey":signed,"email":email,"saved":true}))
    },
  }
}
fn scoped_renderer_response(value: Result<Value, Failure>) -> HttpResponse {
  match value {
    Ok(x)=>HttpResponse::Ok().insert_header(("Cache-Control","no-store")).json(json!({"success":true,"data":x})),
    Err(Failure::Unavailable)=>HttpResponse::ServiceUnavailable().insert_header(("Cache-Control","no-store")).finish(),
    Err(_)=>HttpResponse::Forbidden().insert_header(("Cache-Control","no-store")).finish(),
  }
}
#[post("/api/knapsack/owned-people/meeting-action-preview")]
async fn renderer_preview(location:web::Json<Locator>, data:Option<web::Data<Backend>>) -> HttpResponse {
  let work=web::block(move || renderer_request(data,&location,None)).await;
  scoped_renderer_response(work.unwrap_or(Err(Failure::Unavailable)))
}
#[derive(Deserialize)]
#[serde(rename_all="camelCase",deny_unknown_fields)]
struct RendererSave { location: Locator, scope_key: String, email: String }
#[post("/api/knapsack/owned-people/meeting-action-save")]
async fn renderer_save(body:web::Json<RendererSave>, data:Option<web::Data<Backend>>) -> HttpResponse {
  let work=web::block(move || renderer_request(data,&body.location,Some((&body.scope_key,&body.email)))).await;
  scoped_renderer_response(work.unwrap_or(Err(Failure::Unavailable)))
}
pub(crate) fn configure(cfg: &mut web::ServiceConfig) {
  cfg
    .service(owned_card_route)
    .service(owned_list_route)
    .service(owned_save_route)
    .service(owned_detail_route)
    .service(owned_timeline_route)
    .service(renderer_preview)
    .service(renderer_save);
}
#[cfg(test)]
mod tests {
  use super::super::{
    google_meeting_people::tests::fixture,
    google_people_http::{tests::Sender, FirstPartyGoogle},
  };
  use super::*;
  use crate::server::auth::ApiAuth;
  use actix_web::{test as http, App};
  use std::sync::Mutex;
  const QUERY:&str="provider=google&ownerUuid=A&ownerEmail=a%40example.invalid&threadId=10&feedId=20&eventId=30&start=1000&connectionId=2&calendarAccount=calendar%40example.invalid";
  fn header(q: &str) -> String {
    serde_json::to_string(&web::Query::<Scope>::from_query(q).unwrap().into_inner()).unwrap()
  }

  fn backend(mode: &'static str) -> (super::super::google_meeting_people::tests::Fixture, Backend) {
    // Fixture home must outlive all handlers. DB moves to the route worker mutex.
    let mut f = fixture();
    let modify = match mode {
      "legacy-no-receipt" => Some("DROP TABLE people_occurrence_receipts"),
      "missing-receipt" => Some("DELETE FROM people_occurrence_receipts"),
      "stale-receipt" => {
        Some("UPDATE people_occurrence_receipts SET grant_generation=grant_generation+1")
      }
      "foreign-receipt" => Some("UPDATE people_occurrence_receipts SET owner_uuid='B'"),
      "partial-receipt" => Some("UPDATE people_occurrence_receipts SET complete=0"),
      "bad-roster-receipt" => Some("UPDATE people_occurrence_receipts SET roster_hash='wrong'"),
      _ => None,
    };
    if let Some(sql) = modify {
      f.c.execute_batch(sql).unwrap();
    }
    let c = std::mem::replace(&mut f.c, Connection::open_in_memory().unwrap());
    let c = Arc::new(Mutex::new(c));
    let home = f.home.path().to_owned();
    let sender = Sender {
      mode,
      owner_switch_home: Some(home.clone()),
      ..Default::default()
    };
    let backend = Backend {
      locate: None, scope_secret: None,
      perform: Arc::new(move |scope, action| {
        let c = c.lock().unwrap();
        let session = BackendSession::from_home(&home, &c).map_err(|_| Failure::Denied)?;
        execute(
          &c,
          &session,
          scope,
          action,
          &FirstPartyGoogle::with_sender(sender.clone()),
        )
      }),
    };
    (f, backend)
  }
  fn scope() -> Value {
    json!({"provider":"google","ownerUuid":"A","ownerEmail":"a@example.invalid","threadId":10,"feedId":20,"eventId":30,"start":1000,"connectionId":2,"calendarAccount":"calendar@example.invalid"})
  }
  #[actix_web::test]
  async fn real_authenticated_handlers_save_list_detail_and_truthful_timeline() {
    let (_f, b) = backend("ok");
    let app = http::init_service(
      App::new()
        .wrap(ApiAuth::desktop("synthetic-desktop".into()))
        .app_data(web::Data::new(b))
        .configure(configure),
    )
    .await;
    let unauth = http::call_service(
      &app,
      http::TestRequest::get()
        .insert_header((SCOPE_HEADER, header(QUERY)))
        .uri(&format!("/api/knapsack/owned-people/meeting"))
        .to_request(),
    )
    .await;
    assert_eq!(unauth.status(), 401);
    let wrong_surface = http::call_service(
      &app,
      http::TestRequest::get()
        .uri("/api/knapsack/owned-people/meeting")
        .insert_header((SCOPE_HEADER, header(QUERY)))
        .insert_header(("x-knapsack-mobile-token", "synthetic-desktop"))
        .to_request(),
    )
    .await;
    assert_eq!(wrong_surface.status(), 401);
    let bad_scope = http::call_service(
      &app,
      http::TestRequest::get()
        .uri("/api/knapsack/owned-people/meeting?ownerUuid=A")
        .insert_header(("x-knapsack-api-token", "synthetic-desktop"))
        .to_request(),
    )
    .await;
    assert_eq!(bad_scope.status(), 400);
    let body = json!({"scope":scope(),"email":"p@example.invalid"});
    let saved: Value = http::call_and_read_body_json(
      &app,
      http::TestRequest::post()
        .uri("/api/knapsack/owned-people/save")
        .insert_header(("x-knapsack-api-token", "synthetic-desktop"))
        .set_json(&body)
        .to_request(),
    )
    .await;
    assert_eq!(saved["success"], true);
    let uuid = saved["data"]["person"]["uuid"].as_str().unwrap();
    let listed: Value = http::call_and_read_body_json(
      &app,
      http::TestRequest::get()
        .insert_header((SCOPE_HEADER, header(QUERY)))
        .uri(&format!("/api/knapsack/owned-people/list"))
        .insert_header(("x-knapsack-api-token", "synthetic-desktop"))
        .to_request(),
    )
    .await;
    assert_eq!(listed["data"]["people"].as_array().unwrap().len(), 1);
    let detail: Value = http::call_and_read_body_json(
      &app,
      http::TestRequest::get()
        .insert_header((SCOPE_HEADER, header(QUERY)))
        .uri(&format!("/api/knapsack/owned-people/{uuid}/detail"))
        .insert_header(("x-knapsack-api-token", "synthetic-desktop"))
        .to_request(),
    )
    .await;
    assert_eq!(
      detail["data"]["workspace"]["entityKey"],
      "p@example.invalid"
    );
    assert_eq!(detail["data"]["scopeKey"], saved["data"]["scopeKey"]);
    let timeline = http::call_service(
      &app,
      http::TestRequest::get()
        .insert_header((SCOPE_HEADER, header(QUERY)))
        .uri(&format!("/api/knapsack/owned-people/{uuid}/timeline"))
        .insert_header(("x-knapsack-api-token", "synthetic-desktop"))
        .to_request(),
    )
    .await;
    assert_eq!(timeline.status(), 503);
    let body: Value = http::read_body_json(timeline).await;
    assert_eq!(body["code"], "owned_note_evidence_unavailable");
    let unknown = http::call_service(
      &app,
      http::TestRequest::get()
        .insert_header((SCOPE_HEADER, header(QUERY)))
        .uri(&format!("/api/knapsack/owned-people/foreign/detail"))
        .insert_header(("x-knapsack-api-token", "synthetic-desktop"))
        .to_request(),
    )
    .await;
    assert_eq!(unknown.status(), 404);
  }
  #[actix_web::test]
  async fn add_and_list_route_refuse_unstamped_or_moved_occurrence_and_incomplete_roster() {
    for mode in [
      "legacy-no-receipt",
      "missing-receipt",
      "stale-receipt",
      "foreign-receipt",
      "partial-receipt",
      "bad-roster-receipt",
      "wrong-original",
      "wrong-series",
      "missing-original",
      "subsecond-original",
      "additional-guests",
      "recurrence-template",
    ] {
      let (_f, b) = backend(mode);
      let app = http::init_service(
        App::new()
          .wrap(ApiAuth::desktop("synthetic-desktop".into()))
          .app_data(web::Data::new(b))
          .configure(configure),
      )
      .await;
      let saved = http::call_service(
        &app,
        http::TestRequest::post()
          .uri("/api/knapsack/owned-people/save")
          .insert_header(("x-knapsack-api-token", "synthetic-desktop"))
          .set_json(json!({"scope":scope(),"email":"p@example.invalid"}))
          .to_request(),
      )
      .await;
      assert_eq!(saved.status(), 403, "{mode}");
      let saved: Value = http::read_body_json(saved).await;
      assert_eq!(saved["success"], false, "{mode}");
      assert!(saved["data"].is_null());
      let listed = http::call_service(
        &app,
        http::TestRequest::get()
          .uri("/api/knapsack/owned-people/list")
          .insert_header((SCOPE_HEADER, header(QUERY)))
          .insert_header(("x-knapsack-api-token", "synthetic-desktop"))
          .to_request(),
      )
      .await;
      assert_eq!(listed.status(), 403, "{mode}");
    }
  }
  #[actix_web::test]
  async fn wrong_owner_occurrence_microsoft_and_revoked_authority_refuse() {
    for mode in ["ok", "revoked"] {
      let (_f, b) = backend(mode);
      let app = http::init_service(
        App::new()
          .wrap(ApiAuth::desktop("synthetic-desktop".into()))
          .app_data(web::Data::new(b))
          .configure(configure),
      )
      .await;
      for query in [
        QUERY.replace("ownerUuid=A", "ownerUuid=B"),
        QUERY.replace("eventId=30", "eventId=31"),
        QUERY.replace("provider=google", "provider=microsoft"),
      ] {
        let r = http::call_service(
          &app,
          http::TestRequest::get()
            .insert_header((SCOPE_HEADER, header(&query)))
            .uri(&format!("/api/knapsack/owned-people/meeting"))
            .insert_header(("x-knapsack-api-token", "synthetic-desktop"))
            .to_request(),
        )
        .await;
        assert_eq!(r.status(), 403);
      }
      if mode == "revoked" {
        let r = http::call_service(
          &app,
          http::TestRequest::get()
            .insert_header((SCOPE_HEADER, header(QUERY)))
            .uri(&format!("/api/knapsack/owned-people/meeting"))
            .insert_header(("x-knapsack-api-token", "synthetic-desktop"))
            .to_request(),
        )
        .await;
        assert_eq!(r.status(), 403);
      }
    }
  }
  #[actix_web::test]
  async fn absent_native_backend_never_reads_profile_or_contacts_provider() {
    let app = http::init_service(
      App::new()
        .wrap(ApiAuth::desktop("synthetic-desktop".into()))
        .configure(configure),
    )
    .await;
    let r = http::call_service(
      &app,
      http::TestRequest::get()
        .insert_header((SCOPE_HEADER, header(QUERY)))
        .uri(&format!("/api/knapsack/owned-people/meeting"))
        .insert_header(("x-knapsack-api-token", "synthetic-desktop"))
        .to_request(),
    )
    .await;
    assert_eq!(r.status(), 503);
  }
  #[actix_web::test]
  async fn owner_change_during_first_party_response_rolls_back_and_does_not_return_profile() {
    let (f, b) = backend("owner-switch");
    let app = http::init_service(
      App::new()
        .wrap(ApiAuth::desktop("synthetic-desktop".into()))
        .app_data(web::Data::new(b))
        .configure(configure),
    )
    .await;
    let r = http::call_service(
      &app,
      http::TestRequest::post()
        .uri("/api/knapsack/owned-people/save")
        .insert_header(("x-knapsack-api-token", "synthetic-desktop"))
        .set_json(json!({"scope":scope(),"email":"p@example.invalid"}))
        .to_request(),
    )
    .await;
    assert_eq!(r.status(), 403);
    std::fs::write(
      f.home.path().join(".knapsack/profile.dat"),
      br#"{"KN_PROFILE":{"uuid":"A","email":"a@example.invalid"}}"#,
    )
    .unwrap();
    let list: Value = http::call_and_read_body_json(
      &app,
      http::TestRequest::get()
        .insert_header((SCOPE_HEADER, header(QUERY)))
        .uri(&format!("/api/knapsack/owned-people/list"))
        .insert_header(("x-knapsack-api-token", "synthetic-desktop"))
        .to_request(),
    )
    .await;
    assert_eq!(list["data"]["people"].as_array().unwrap().len(), 0);
  }

  #[actix_web::test]
  async fn integrated_signed_receipt_google_occurrence_card_and_private_save() {
    use crate::connections::{people_broker_entry::NativeCallback, people_calendar_ingestion as intake};
    use std::time::Instant;
fn uid(i:u128)->uuid::Uuid { uuid::Uuid::from_u128(i) }
fn broker_fixture() -> (crate::connections::people_broker_completion::Pin,crate::connections::people_broker_completion::Binding,ring::signature::Ed25519KeyPair) {
    use ring::signature::KeyPair;
    let key=ring::signature::Ed25519KeyPair::from_seed_unchecked(&[11;32]).unwrap();
    let pin=crate::connections::people_broker_completion::Pin { origin:"https://fixture.example.invalid", key_id:"synthetic-v1",
        key:key.public_key().as_ref().try_into().unwrap() };
    let binding=crate::connections::people_broker_completion::Binding { owner:uid(1),installation:uid(2),runtime:uid(3),
        incarnation:uid(4),pairing:uid(5),expected_epoch:7 };
    (pin,binding,key)
}
fn signed_response(
    url:String, variant:&str, key:&ring::signature::Ed25519KeyPair,
) -> crate::connections::people_broker_completion::RawResponse {
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
    use crate::connections::people_broker_completion::RawResponse;
    let mut claims=json!({"issuer":"https://fixture.example.invalid","audience":"knap-desktop-people",
        "purpose":"people-native-completion","owner":uid(1),"installation":uid(2),"runtime":uid(3),
        "incarnation":uid(4),"pairing":uid(5),"epoch":8,"issued_at":1000,"expires_at":1020});
    if variant=="owner-b" { claims["owner"]=json!(uid(2)); claims["installation"]=json!(uid(12)); }
    if variant=="wrong-owner" { claims["owner"]=json!(uid(6)); }
    if variant=="wrong-purpose" { claims["purpose"]=json!("legacy-login"); }
    if variant=="expired" { claims["expires_at"]=json!(1000); }
    if variant=="stale" { claims["epoch"]=json!(7); }
    if variant=="wrong-runtime" { claims["runtime"]=json!(uid(29)); }
    let mut data=serde_json::to_vec(&claims).unwrap();
    let signed=[b"knap.people.native-receipt.v1\0".as_slice(),&data].concat();
    let sig=key.sign(&signed);
    if variant=="forged" { data.push(b' '); }
    let body=serde_json::to_vec(&json!({"kid":"synthetic-v1","payload":URL_SAFE_NO_PAD.encode(data),
        "signature":URL_SAFE_NO_PAD.encode(sig.as_ref())})).unwrap();
    RawResponse{final_url:if variant=="wrong-url" {"https://wrong.example.invalid/".into()}else{url},
       status:200, redirects:u8::from(variant=="redirect"),body}
}

    let f=fixture();
    let a=uid(1);
    let b=uid(2);
    let other=tempfile::tempdir().unwrap();
    fn profile(home:&std::path::Path, owner:uuid::Uuid, email:&str) {
      std::fs::create_dir_all(home.join(".knapsack")).unwrap();
      std::fs::write(home.join(".knapsack/profile.dat"),
         serde_json::to_vec(&json!({"KN_PROFILE":{"uuid":owner,"email":email}})).unwrap()).unwrap();
    }
    profile(f.home.path(),a,"a@example.invalid");
    profile(other.path(),b,"b@example.invalid");
    f.c.execute("UPDATE users SET uuid=?1 WHERE id=1",[a.to_string()]).unwrap();
    f.c.execute("UPDATE users SET uuid=?1 WHERE id=2",[b.to_string()]).unwrap();
    f.c.execute_batch("INSERT INTO user_connections VALUES(3,2,1,'calendar@example.invalid','synthetic-b');
      INSERT INTO threads VALUES(11,'MEETING NOTES'); INSERT INTO feed_items VALUES(21,0);
      INSERT INTO automation_runs VALUES(11,2,21,'{\"event_id\":31,\"timestamp\":1000}');
      INSERT INTO calendar_events
        SELECT 31,event_id,calendar_account_email,start,attendees_json,recurrence_id FROM calendar_events WHERE id=30;
      DELETE FROM people_occurrence_receipts;").unwrap();

    // Feed real Google SDK event through the accepted ingress module, using a
    // synthetic verified data source and a fresh private SQLite receipt.
    struct ReceiptWriter<'a>(&'a Connection);
    impl intake::AtomicObservationWriter for ReceiptWriter<'_> {
      type AttestedNativeRead = (String,u64,u64,google_calendar3::api::Event);
      fn event_in_read<'a>(&self,r:&'a Self::AttestedNativeRead)->&'a google_calendar3::api::Event { &r.3 }
      fn verify_and_commit(&self,r:&Self::AttestedNativeRead,exact:intake::Projected)->Result<(),intake::Deny> {
        let (series,original)=exact.occurrence.recurring.ok_or(intake::Deny::IncompleteEvent)?;
        let intake::Observation::Confirmed {start, participants}=exact.observation else {return Err(intake::Deny::IncompleteEvent);};
        let members:Vec<_>=participants.into_iter().map(|p|google_meeting_people::Participant {
          email:p.email,name:p.name,resource:false
        }).collect();
        let digest=google_meeting_people::roster_digest(&members).map_err(|_| intake::Deny::IncompleteEvent)?;
        let tx=rusqlite::Transaction::new_unchecked(self.0,rusqlite::TransactionBehavior::Immediate)
            .map_err(|_|intake::Deny::UnverifiedOrStale)?;
        let n=tx.execute("INSERT INTO people_occurrence_receipts SELECT ?1,?2,g.generation,?3,?4,?5,1,?6,?7,1,?8
            FROM people_grant_generations g JOIN user_connections uc ON uc.id=g.id JOIN users u ON u.id=uc.user_id
            WHERE g.id=?2 AND u.uuid=?1",
          rusqlite::params![r.0,r.1,r.2,exact.occurrence.id,start,series,original,digest])
          .map_err(|_|intake::Deny::UnverifiedOrStale)?;
        if n!=1 { return Err(intake::Deny::UnverifiedOrStale); }
        tx.commit().map_err(|_|intake::Deny::UnverifiedOrStale)
      }
    }
    for (who,grant,event) in [(a,2,30),(b,3,31)] {
      let sdk=serde_json::from_value(json!({"id":"provider-event-instance","status":"confirmed",
        "recurringEventId":"series-1","originalStartTime":{"dateTime":"1970-01-01T00:15:00Z"},
        "start":{"dateTime":"1970-01-01T00:16:40Z"},"attendees":[{"email":"p@example.invalid","displayName":"Fictional Person"}]})).unwrap();
      intake::observe(Some(&ReceiptWriter(&f.c)),&(who.to_string(),grant,event,sdk)).unwrap();
    }
    async fn receipt(who:uuid::Uuid)->Receipt {
      let (pin,mut binding,key)=broker_fixture();
      binding.owner=who;
      if who==uid(2) { binding.installation=uid(12); }
      let phase=NativeCallback::prepare(Some(pin),binding,Instant::now()).unwrap();
      let state=phase.browser_parameters().state.to_string();
      phase.complete(&state,"r".repeat(64),Instant::now(),||1000,|url,proof| async move {
        Ok((signed_response(url,if who==uid(2) {"owner-b"} else {"good"},&key),proof.stamp))
      }).await.unwrap()
    }
    #[derive(Clone)]
    struct GrantFence(Arc<Mutex<bool>>,uuid::Uuid,u64);
    impl ExternalSaveFence for GrantFence {
      fn during<T>(&self, owner:uuid::Uuid, epoch:u64, scope:&Scope, op: impl FnOnce()->Result<T,String>) -> Result<T,String> {
        let current=self.0.lock().unwrap();
        if !*current || owner!=self.1 || epoch!=8 || scope.connection_id!=self.2 {return Err("grant revoked".into());}
        op()
      }
    }
    let db=Arc::new(Mutex::new(f.c));
    let active=Arc::new(Mutex::new(true));
    let a_backend=candidate_backend(db.clone(),f.home.path().to_owned(),receipt(a).await,
      FirstPartyGoogle::with_sender(Sender{mode:"ok",..Default::default()}),GrantFence(active.clone(),a,2),||1000);
    let b_backend=candidate_backend(db,other.path().to_owned(),receipt(b).await,
      FirstPartyGoogle::with_sender(Sender{mode:"ok",..Default::default()}),GrantFence(active.clone(),b,3),||1000);
    let a_api=http::init_service(App::new().wrap(ApiAuth::desktop("synthetic-desktop".into()))
      .app_data(web::Data::new(a_backend)).configure(configure)).await;
    let b_api=http::init_service(App::new().wrap(ApiAuth::desktop("synthetic-desktop".into()))
      .app_data(web::Data::new(b_backend)).configure(configure)).await;
    let mut a_scope=scope();
    a_scope["ownerUuid"]=json!(a);
    let mut b_scope=scope();
    for (key,v) in [("ownerUuid",json!(b)),("ownerEmail",json!("b@example.invalid")),
                  ("threadId",json!(11)),("feedId",json!(21)),("eventId",json!(31)),("connectionId",json!(3))] {
      b_scope[key]=v;
    }
    fn save(s:&Value)->http::TestRequest {
      http::TestRequest::post().uri("/api/knapsack/owned-people/save")
        .insert_header(("x-knapsack-api-token","synthetic-desktop"))
        .set_json(json!({"scope":s,"email":"p@example.invalid"}))
    }
    fn card(s:&Value)->http::TestRequest {
      http::TestRequest::get().uri("/api/knapsack/owned-people/meeting")
        .insert_header(("x-knapsack-api-token","synthetic-desktop"))
        .insert_header((SCOPE_HEADER,s.to_string()))
    }
    fn loc(scope:&Value)->Value {
      json!({"threadId":scope["threadId"],"feedId":scope["feedId"],"eventId":scope["eventId"],"start":scope["start"]})
    }
    fn webview(action:&str, body:Value)->http::TestRequest {
      http::TestRequest::post().uri(&format!("/api/knapsack/owned-people/meeting-action-{action}"))
       .insert_header(("x-knapsack-api-token","synthetic-desktop")).set_json(body)
    }
    let preview_a:Value=http::call_and_read_body_json(&a_api,webview("preview",loc(&a_scope)).to_request()).await;
    assert_eq!(preview_a["data"]["participants"][0],json!({"email":"p@example.invalid","saved":false}));
    let a_command=json!({"location":loc(&a_scope),"scopeKey":preview_a["data"]["scopeKey"],"email":"p@example.invalid"});
    assert_eq!(http::call_service(&b_api,webview("save",a_command.clone()).to_request()).await.status(),403);
    let b_preview:Value=http::call_and_read_body_json(&b_api,webview("preview",loc(&b_scope)).to_request()).await;
    assert_ne!(b_preview["data"]["scopeKey"],preview_a["data"]["scopeKey"]);
    let mismatched=json!({"location":loc(&b_scope),"scopeKey":preview_a["data"]["scopeKey"],"email":"p@example.invalid"});
    assert_eq!(http::call_service(&b_api,webview("save",mismatched).to_request()).await.status(),403);
    for _ in 0..2 {
      let added:Value=http::call_and_read_body_json(&a_api,webview("save",a_command.clone()).to_request()).await;
      assert_eq!(added["data"]["saved"],true);
    }
    let already_saved:Value=http::call_and_read_body_json(&a_api,webview("preview",loc(&a_scope)).to_request()).await;
    assert_eq!(already_saved["data"]["participants"][0]["saved"],true);
    let view_a:Value=http::call_and_read_body_json(&a_api,card(&a_scope).to_request()).await;
    assert_eq!(view_a["data"]["participants"][0]["email"],"p@example.invalid");
    let saved_a:Value=http::call_and_read_body_json(&a_api,save(&a_scope).to_request()).await;
    assert_eq!(saved_a["success"],true,"A save: {saved_a}");
    let again:Value=http::call_and_read_body_json(&a_api,save(&a_scope).to_request()).await;
    assert_eq!(again["data"]["person"]["uuid"],saved_a["data"]["person"]["uuid"]);
    assert_eq!(http::call_service(&b_api,card(&a_scope).to_request()).await.status(),403);
    let view_b:Value=http::call_and_read_body_json(&b_api,card(&b_scope).to_request()).await;
    assert_eq!(view_b["data"]["participants"][0]["email"],"p@example.invalid");
    assert!(view_b["data"]["participants"][0]["person"].is_null());
    let saved_b:Value=http::call_and_read_body_json(&b_api,save(&b_scope).to_request()).await;
    assert_eq!(saved_b["success"],true,"B save: {saved_b}");
    assert_ne!(saved_b["data"]["person"]["uuid"],saved_a["data"]["person"]["uuid"]);
    *active.lock().unwrap()=false;
    assert_eq!(http::call_service(&a_api,webview("preview",loc(&a_scope)).to_request()).await.status(),403);
    assert_eq!(http::call_service(&a_api,save(&a_scope).to_request()).await.status(),403);
    drop(crate::connections::people_session_fence::begin_transition().unwrap());
    assert_eq!(http::call_service(&b_api,card(&b_scope).to_request()).await.status(),403);
  }
}
