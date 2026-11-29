//! Inventory-owned context cluster plus the shared process services it compiles
//! with.
//!
//! This library is the compilation boundary for the inventory domain: inventory
//! resource persistence and application services, access control, secrets,
//! custom fields, audit, search, the shared request vocabulary, the
//! process-wide configuration, observability, cache and OIDC client those
//! contexts compile with, and the application error vocabulary.
//!
//! The backend keeps the HTTP layer, playbooks, sync, monitoring, connections
//! and the remaining bounded contexts and depends on this library in one
//! direction; this library never imports the backend.
#![doc(hidden)]

pub mod access_control;
pub mod audit;
pub mod cache;
pub mod config;
pub mod connection_params_schema;
pub mod custom_fields;
pub mod device_family;
pub mod errors;
pub mod inventory;
pub mod observability;
pub mod oidc;
pub mod search;
pub mod secrets;
pub mod shared;
pub mod version;

/// Backend product version, validated at build time.
pub const PRODUCT_VERSION: &str = env!("PIPING_PRODUCT_VERSION");
