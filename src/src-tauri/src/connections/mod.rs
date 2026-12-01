pub mod api;
pub mod data_source;
pub mod google;
pub mod local;
pub mod microsoft;
pub mod utils;
pub(crate) mod people_session_fence;

#[cfg(feature = "people-device-candidate")]
pub(crate) mod people_browser_proof;
#[cfg(feature = "people-device-candidate")]
pub(crate) mod people_broker_completion;
#[cfg(feature = "people-device-candidate")]
pub(crate) mod people_broker_entry;
#[cfg(feature = "people-device-candidate")]
#[path = "google/people_calendar_ingestion.rs"]
pub(crate) mod people_calendar_ingestion;
