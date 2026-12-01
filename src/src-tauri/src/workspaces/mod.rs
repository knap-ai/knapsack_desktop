pub mod api;

pub mod timeline;

#[cfg(feature = "people-device-candidate")]
pub(crate) mod google_meeting_people;
#[cfg(feature = "people-device-candidate")]
pub(crate) mod google_people_http;
#[cfg(feature = "people-device-candidate")]
pub(crate) mod owned_people;
#[cfg(feature = "people-device-candidate")]
pub(crate) mod people_service;
#[cfg(feature = "people-device-candidate")]
pub(crate) mod people_routes;
#[cfg(feature = "people-device-candidate")]
pub(crate) mod google_people_grant;
