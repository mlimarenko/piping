//! Portal search application layer: provider port and orchestration.

pub mod provider;
pub mod service;

pub use provider::{SearchProvider, SearchProviderPage};
pub use service::search;
