//! HTTP API layer: authorization and visibility helpers, MCP, middleware, OpenAPI and REST modules.
pub mod access_control_helpers;
pub mod client_ip;
pub mod connection_authz_attributes;
pub mod connection_target_visibility;
pub mod connections_helpers;
pub mod event_object_visibility;
pub mod mcp;
pub mod middleware;
#[cfg(feature = "openapi-codegen")]
pub mod openapi;
pub mod permission_helpers;
pub mod rest;
pub mod sync_helpers;
pub mod ui_capabilities;
