use std::future::Future;
use std::sync::{Arc, OnceLock};

use uuid::Uuid;

use crate::access_control::application::{PolicyEvaluationService, UserApiTokenService};
use crate::access_control::infrastructure::persistence::{
    SqlxPolicyRepository, SqlxRoleRepository, SqlxUserRepository,
};
use crate::errors::AppError;
use crate::shared::request_context::RequestContext;

type TagPolicyEvaluator =
    PolicyEvaluationService<SqlxUserRepository, SqlxRoleRepository, SqlxPolicyRepository>;

tokio::task_local! {
    static INVENTORY_MUTATION_CONTEXT: Arc<InventoryMutationContext>;
}

/// Trusted internal work is identified by the durable operation that owns it.
#[derive(Debug, Clone, Copy)]
pub enum InternalMutationOrigin {
    InboundEvent(Uuid),
    SnapshotRun(Uuid),
    TransferJob(Uuid),
    ResolutionCommand(Uuid),
    RestoreRun(Uuid),
}

impl InternalMutationOrigin {
    pub(crate) fn parts(self) -> (&'static str, Uuid) {
        match self {
            Self::InboundEvent(id) => ("inbound_event", id),
            Self::SnapshotRun(id) => ("snapshot_run", id),
            Self::TransferJob(id) => ("transfer_job", id),
            Self::ResolutionCommand(id) => ("resolution_command", id),
            Self::RestoreRun(id) => ("restore_run", id),
        }
    }
}

pub(crate) struct NativeRequestAuthority {
    pub(crate) policy_evaluation: Arc<TagPolicyEvaluator>,
    pub(crate) user_api_tokens: Arc<UserApiTokenService>,
    pub(crate) request: RequestContext,
    pub(crate) supplied_tags: OnceLock<Vec<Uuid>>,
}

/// Task-scoped provenance; absence of this scope is not a native request.
pub struct InventoryMutationContext {
    pub(crate) native: Option<NativeRequestAuthority>,
    pub(crate) internal: Option<InternalMutationOrigin>,
}

impl InventoryMutationContext {
    pub fn native_request(
        policy_evaluation: Arc<TagPolicyEvaluator>,
        user_api_tokens: Arc<UserApiTokenService>,
        request: RequestContext,
    ) -> Self {
        Self {
            native: Some(NativeRequestAuthority {
                policy_evaluation,
                user_api_tokens,
                request,
                supplied_tags: OnceLock::new(),
            }),
            internal: None,
        }
    }

    /// Construct provenance in trusted application code, never from request payloads.
    pub fn internal(origin: InternalMutationOrigin) -> Result<Self, AppError> {
        if origin.parts().1.is_nil() {
            return Err(AppError::Validation(
                "Inventory operation identity must not be nil".into(),
            ));
        }
        Ok(Self {
            native: None,
            internal: Some(origin),
        })
    }

    pub async fn scope<F: Future>(self, dispatch: F) -> F::Output {
        INVENTORY_MUTATION_CONTEXT
            .scope(Arc::new(self), dispatch)
            .await
    }
}

pub(crate) fn current() -> Option<Arc<InventoryMutationContext>> {
    INVENTORY_MUTATION_CONTEXT.try_with(Arc::clone).ok()
}
