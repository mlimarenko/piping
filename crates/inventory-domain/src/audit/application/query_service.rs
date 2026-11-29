use std::sync::Arc;
use uuid::Uuid;

use crate::audit::domain::AuditEvent;
use crate::audit::infrastructure::persistence::{
    AuditEventFilter, AuditRepository, AuditTargetVisibility,
};
use crate::errors::AppError;

pub struct AuditQueryService<R>
where
    R: AuditRepository,
{
    repository: Arc<R>,
}

impl<R> AuditQueryService<R>
where
    R: AuditRepository,
{
    pub fn new(repository: Arc<R>) -> Self {
        Self { repository }
    }

    /// Read one event under the caller's target scope. A target outside
    /// `visibility` is reported as absent, never as a forbidden event, so a
    /// public read cannot distinguish a hidden event from a missing one.
    pub async fn get_event(
        &self,
        id: Uuid,
        visibility: Option<&AuditTargetVisibility>,
    ) -> Result<Option<AuditEvent>, AppError> {
        self.repository.get_event(id, visibility).await
    }

    pub async fn list_events(
        &self,
        filter: AuditEventFilter,
        limit: Option<u32>,
        offset: Option<u32>,
    ) -> Result<Vec<AuditEvent>, AppError> {
        self.repository.list_events(filter, limit, offset).await
    }

    pub async fn count_events(&self, filter: AuditEventFilter) -> Result<u64, AppError> {
        self.repository.count_events(filter).await
    }
}
