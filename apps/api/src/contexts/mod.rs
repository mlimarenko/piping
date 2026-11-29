//! Bounded-context modules of the API: assistant, config, connection config, connections, device management, licensing, monitoring, playbooks, setup and sync. The inventory cluster, access control, secrets, custom fields, audit and search live in the `piping-inventory-domain` library.
pub mod assistant;
pub mod config;
pub mod connection_config;
pub mod connections;
pub mod device_management;
pub mod event_rules;
pub mod licensing;
pub mod playbooks;
pub mod setup;
pub mod sync;
