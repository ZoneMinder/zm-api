//! ONVIF client subsystem.
//!
//! A reusable, client-only ONVIF library: SOAP-over-HTTP transport,
//! WS-Security or HTTP Digest login, and the WSDL service
//! clients (Device, Media and Media2, PTZ, Events, WS-Discovery). See
//! `docs/ONVIF_TASKS.md` for the architecture and phased plan.
//!
//! This module is the Phase 1 foundation: `error`, `types`, `transport`,
//! and `security` are implemented; the service submodules are stubs filled
//! in by later phases.

pub mod error;
pub mod security;
pub mod transport;
pub mod types;
pub(crate) mod xml;

#[cfg(feature = "onvif-media2")]
pub mod camera_media;
#[cfg(feature = "onvif-device")]
pub mod device;
#[cfg(feature = "onvif-discovery")]
pub mod discovery;
#[cfg(feature = "onvif-events")]
pub mod event_words;
#[cfg(feature = "onvif-events")]
pub mod events;
#[cfg(feature = "onvif-media")]
pub mod media;
#[cfg(feature = "onvif-media2")]
pub mod media2;
#[cfg(feature = "onvif-ptz")]
pub mod ptz;
#[cfg(feature = "onvif-media")]
mod xml_tree;

pub use error::{OnvifError, OnvifResult};
pub use security::{password_digest, wsse_username_token};
pub use transport::OnvifTransport;
pub use types::{Credentials, ServiceUrls};
