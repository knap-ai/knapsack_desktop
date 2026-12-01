use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use actix_web::delete;
use actix_web::get;
use actix_web::web;
use actix_web::web::Data;
use actix_web::HttpRequest;
use actix_web::HttpResponse;

use actix_web::Responder;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::Mutex;

use crate::connections::utils::get_knapsack_api_connection;
use crate::db::models::user::User;
use crate::db::models::user_connection::UserConnection;
use crate::memory::semantic::SemanticService;

#[derive(Debug, Deserialize, Serialize)]
pub struct SuccessResponse {
  success: bool,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UserConnectionResponse {
  #[serde(flatten)]
  user_connection: UserConnection,
  synced_since: Option<u64>,
  owner_email: String,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct GetConnectionsResponse {
  success: bool,
  connections: Option<Vec<UserConnectionResponse>>,
  message: Option<String>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct GetConnectionsParams {
  email: String,
  all_users: Option<bool>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct GetUserEmailResponse {
  success: bool,
  email: Option<String>,
  message: Option<String>,
}

#[derive(Hash, Clone, PartialEq, Eq, Debug, Deserialize, Serialize)]
pub enum ConnectionsEnum {
  GoogleCalendar,
  GoogleGmail,
  GoogleDrive,
  LocalFiles,
  MicrosoftCalendar,
  MicrosoftOutlook,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ConnectionsData {
  is_syncing: HashMap<ConnectionsEnum, bool>,
  /// In-flight Google syncs are scoped to the connected account. This keeps a
  /// second Google account from being mistaken for a duplicate of the first
  /// while still suppressing duplicate jobs for the same service/account.
  #[serde(skip, default)]
  syncing_accounts: HashSet<(ConnectionsEnum, String)>,
}

impl ConnectionsData {
  pub fn new() -> ConnectionsData {
    ConnectionsData {
      is_syncing: HashMap::from([]),
      syncing_accounts: HashSet::new(),
    }
  }

  pub fn reset(&mut self) {
    let connections_clone = self.is_syncing.clone();
    let keys = connections_clone.keys();
    for key in keys {
      self.is_syncing.insert(key.clone(), false);
    }
    self.syncing_accounts.clear();
  }

  pub fn get_connection_is_syncing(&self, connection: ConnectionsEnum) -> bool {
    *self.is_syncing.get(&connection).unwrap_or(&false)
  }

  pub fn set_connection_is_syncing(&mut self, connection: ConnectionsEnum, is_syncing: bool) {
    self.is_syncing.insert(connection, is_syncing);
  }

  pub async fn lock_and_get_connection_is_syncing(
    connections_data: Arc<Mutex<ConnectionsData>>,
    connection: ConnectionsEnum,
  ) -> bool {
    let connections_data_locked = connections_data.lock().await;
    return connections_data_locked.get_connection_is_syncing(connection);
  }

  pub async fn lock_and_set_connection_is_syncing(
    connection_data: Arc<Mutex<ConnectionsData>>,
    connection: ConnectionsEnum,
    is_syncing: bool,
  ) {
    let mut connections_data_locked = connection_data.lock().await;
    connections_data_locked.set_connection_is_syncing(connection, is_syncing)
  }

  pub async fn lock_and_try_begin_account_sync(
    connections_data: Arc<Mutex<ConnectionsData>>,
    connection: ConnectionsEnum,
    account_email: &str,
  ) -> bool {
    let mut data = connections_data.lock().await;
    let key = (
      connection.clone(),
      account_email.trim().to_ascii_lowercase(),
    );
    if !data.syncing_accounts.insert(key) {
      return false;
    }
    data.set_connection_is_syncing(connection, true);
    true
  }

  pub async fn lock_and_finish_account_sync(
    connections_data: Arc<Mutex<ConnectionsData>>,
    connection: ConnectionsEnum,
    account_email: &str,
  ) {
    let mut data = connections_data.lock().await;
    let key = (
      connection.clone(),
      account_email.trim().to_ascii_lowercase(),
    );
    data.syncing_accounts.remove(&key);
    let still_syncing = data
      .syncing_accounts
      .iter()
      .any(|(active_connection, _)| active_connection == &connection);
    data.set_connection_is_syncing(connection, still_syncing);
  }
}

#[cfg(test)]
mod connections_data_tests {
  use super::*;

  #[tokio::test]
  async fn account_syncs_are_independent_but_duplicates_are_suppressed() {
    let data = Arc::new(Mutex::new(ConnectionsData::new()));

    assert!(
      ConnectionsData::lock_and_try_begin_account_sync(
        data.clone(),
        ConnectionsEnum::GoogleGmail,
        "first@example.com",
      )
      .await
    );
    assert!(
      ConnectionsData::lock_and_try_begin_account_sync(
        data.clone(),
        ConnectionsEnum::GoogleGmail,
        "second@example.com",
      )
      .await
    );
    assert!(
      !ConnectionsData::lock_and_try_begin_account_sync(
        data.clone(),
        ConnectionsEnum::GoogleGmail,
        "FIRST@example.com",
      )
      .await
    );

    ConnectionsData::lock_and_finish_account_sync(
      data.clone(),
      ConnectionsEnum::GoogleGmail,
      "first@example.com",
    )
    .await;
    assert!(
      ConnectionsData::lock_and_get_connection_is_syncing(
        data.clone(),
        ConnectionsEnum::GoogleGmail,
      )
      .await
    );

    ConnectionsData::lock_and_finish_account_sync(
      data.clone(),
      ConnectionsEnum::GoogleGmail,
      "second@example.com",
    )
    .await;
    assert!(
      !ConnectionsData::lock_and_get_connection_is_syncing(data, ConnectionsEnum::GoogleGmail,)
        .await
    );
  }
}

#[derive(Debug, Deserialize, Serialize)]
pub struct GetConnectionsDataResponse {
  success: bool,
  data: ConnectionsData,
}

#[get("/api/knapsack/connections/is_syncing")]
async fn get_is_connections_syncing(
  _req: HttpRequest,
  connections_data: Data<Arc<Mutex<ConnectionsData>>>,
) -> impl Responder {
  let is_syncing = connections_data.lock().await;
  let response = GetConnectionsDataResponse {
    data: is_syncing.clone(),
    success: true,
  };
  HttpResponse::Ok().json(response)
}

#[get("/api/knapsack/connections/signout")]
async fn signout(
  _req: HttpRequest,
  semantic_service: Data<Arc<Mutex<Option<SemanticService>>>>,
  connections_data: Data<Arc<Mutex<ConnectionsData>>>,
) -> impl Responder {
  let _people_transition = super::people_session_fence::begin_transition();
  if let Some(service) = &*semantic_service.lock().await {
    service.clear_queue().await;
  }

  let mut data = connections_data.lock().await;
  data.reset();

  HttpResponse::Ok().json(SuccessResponse { success: true })
}

#[get("/api/knapsack/get_user_email")]
async fn get_user_email() -> impl Responder {
  match User::find_first_with_email() {
    Ok(user) => HttpResponse::Ok().json(GetUserEmailResponse {
      success: true,
      email: Some(user.email),
      message: None,
    }),
    Err(_) => HttpResponse::NotFound().json(GetUserEmailResponse {
      success: false,
      email: None,
      message: Some("No user email found".to_string()),
    }),
  }
}

#[get("/api/knapsack/connections")]
async fn get_connections(req: HttpRequest) -> impl Responder {
  let params = match actix_web::web::Query::<GetConnectionsParams>::from_query(req.query_string()) {
    Ok(params) => params,
    Err(_) => {
      return HttpResponse::BadRequest()
        .json(json!({"success": false, "message": "Invalid connection query"}));
    }
  };
  let synced_since = match UserConnection::get_synced_since() {
    Ok(s) => Some(s),
    Err(_) => None,
  };
  let include_all_users = params.all_users.unwrap_or(false);
  let owner_emails = if include_all_users {
    match User::find_all_with_email() {
      Ok(users) => users.into_iter().map(|user| user.email).collect::<Vec<_>>(),
      Err(error) => {
        log::warn!("Failed retrieving local users: {:?}", error);
        return HttpResponse::InternalServerError()
          .json(json!({"success": false, "message": "Could not retrieve local profiles"}));
      }
    }
  } else {
    vec![params.email.clone()]
  };

  let mut connection_responses = Vec::new();
  for owner_email in owner_emails {
    match UserConnection::find_by_user_email(owner_email.clone()) {
      Ok(connections) => {
        for connection in connections {
          let mut connection_synced_since = None;
          if let Some(sync_dates) = &synced_since {
            if let Some(conn) = &connection.connection {
              connection_synced_since = match conn.scope.as_str() {
                "google_gmail_modify" => sync_dates.emails_synced_since,
                "google_drive_read" => None,
                "google_calendar_read" => None,
                "google_profile_read" => None,
                _ => None,
              };
            }
          }

          connection_responses.push(UserConnectionResponse {
            user_connection: connection,
            synced_since: connection_synced_since,
            owner_email: owner_email.clone(),
          });
        }
      }
      Err(error) => {
        log::warn!(
          "Failed retrieving user connections for {}: {:?}",
          owner_email,
          error
        );
        return HttpResponse::InternalServerError()
          .json(json!({"success": false, "message": "Could not retrieve connections"}));
      }
    }
  }

  HttpResponse::Ok().json(connection_inventory_response(connection_responses))
}

fn connection_inventory_response(connections: Vec<UserConnectionResponse>) -> GetConnectionsResponse {
  GetConnectionsResponse {
    success: true,
    connections: Some(connections),
    message: None,
  }
}

#[cfg(test)]
mod inventory_tests {
  use super::*;
  #[test]
  fn empty_inventory_is_authoritative_success() {
    let response = serde_json::to_value(connection_inventory_response(Vec::new())).unwrap();
    assert_eq!(response["success"], true);
    assert_eq!(response["connections"], json!([]));
    assert!(response["message"].is_null());
  }
}

#[delete("/api/knapsack/connections/{connection_id}")]
async fn delete_connection(path: web::Path<String>) -> impl Responder {
  match path.into_inner().parse() {
    Ok(connection_id) => match UserConnection::find_by_id(connection_id) {
      Ok(connections) => match connections.delete() {
        Ok(_) => HttpResponse::Ok().json(json!({"success": true})),
        Err(error) => {
          log::error!("Failed to delete connection: {:?}", error);
          HttpResponse::BadRequest().json(json!({"success": false}))
        }
      },
      Err(error) => {
        log::error!("Failed to retrieve connection {:?}", error);
        HttpResponse::BadRequest().json(json!({"success": false}))
      }
    },
    Err(error) => {
      log::error!("Path param parsing failed {:?}", error);
      HttpResponse::BadRequest().json(json!({"success": false}))
    }
  }
}

#[get("/api/knapsack/connections/refresh_token_api/{user_email}")]
async fn refresh_knapsack_api_token(path: web::Path<String>) -> impl Responder {
  let user_email = path.into_inner();
  let requested_email = user_email.trim().to_lowercase();

  let token_env = std::env::var("KNAPSACK_USER_EMAIL")
    .ok()
    .map(|v| v.trim().to_lowercase());
  if let (Some(email), Ok(access_token)) =
    (token_env.as_deref(), std::env::var("KNAPSACK_ACCESS_TOKEN"))
  {
    if email == requested_email && !access_token.trim().is_empty() {
      return HttpResponse::Ok().json(json!({
        "success": true,
        "token": access_token
      }));
    }
  }
  if let (Some(email), Ok(refresh_token)) = (
    token_env.as_deref(),
    std::env::var("KNAPSACK_REFRESH_TOKEN"),
  ) {
    if email == requested_email && !refresh_token.trim().is_empty() {
      return HttpResponse::Ok().json(json!({
        "success": true,
        "token": refresh_token
      }));
    }
  }

  match get_knapsack_api_connection(user_email) {
    Ok(user_connection) => match user_connection.refresh_token {
      Some(token) => HttpResponse::Ok().json(json!({
          "success": true,
          "token": token
      })),
      None => HttpResponse::BadRequest().json(json!({
          "success": false,
          "message": "Refresh token not found for the user"
      })),
    },
    Err(_) => {
      log::error!("Failed to get Knapsack API connection");
      HttpResponse::BadRequest().json(json!({
          "success": false,
          "message": "Failed to retrieve Knapsack API connection"
      }))
    }
  }
}
