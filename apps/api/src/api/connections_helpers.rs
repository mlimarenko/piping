use std::sync::Arc;

use crate::app::AppState;
use crate::contexts::connections::application::ConnectionService;
use crate::contexts::connections::infrastructure::persistence::SqlxConnectionRepository;
use crate::integrations::proxy::HttpProxyClient;
use piping_inventory_domain::audit::application::AuditService;
use piping_inventory_domain::audit::infrastructure::persistence::SqlxAuditRepository;
use piping_inventory_domain::errors::AppError;
use piping_inventory_domain::inventory::application::MaterializationService;
use piping_inventory_domain::inventory::infrastructure::persistence::SqlxConfigContextRepository;
use piping_inventory_domain::secrets::infrastructure::persistence::{
    DbSecretStore, SqlxSecretRepository,
};

pub(crate) type ConnectionServiceType = ConnectionService<
    SqlxConnectionRepository,
    HttpProxyClient,
    AuditService<SqlxAuditRepository>,
    MaterializationService<SqlxConfigContextRepository>,
    SqlxSecretRepository,
    DbSecretStore,
>;

pub fn build_connection_service(state: &AppState) -> Result<Arc<ConnectionServiceType>, AppError> {
    Ok(state.services.connection.clone())
}
