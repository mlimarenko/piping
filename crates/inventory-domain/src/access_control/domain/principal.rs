use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::errors::AppError;

/// A subject the access-control core evaluates policies for.
#[derive(Debug, Clone)]
pub enum Principal {
    User { id: Uuid },
    ServicePrincipal(ServicePrincipalId),
}

/// Opaque identity minted by the validated service-principal loader.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ServicePrincipalId(Uuid);

impl ServicePrincipalId {
    pub fn get(self) -> Uuid {
        self.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ServicePrincipalStatus {
    Active,
    Disabled,
    Revoked,
}

impl ServicePrincipalStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Disabled => "disabled",
            Self::Revoked => "revoked",
        }
    }
}

impl std::str::FromStr for ServicePrincipalStatus {
    type Err = AppError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.trim().to_ascii_lowercase().as_str() {
            "active" => Ok(Self::Active),
            "disabled" => Ok(Self::Disabled),
            "revoked" => Ok(Self::Revoked),
            other => Err(AppError::Database(format!(
                "Unknown service principal status: {other}"
            ))),
        }
    }
}

/// The scope an authority boundary expects the persisted identity to own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServicePrincipalScope {
    Playbook,
    InventorySource { domain_id: Uuid },
}

impl ServicePrincipalScope {
    pub fn owns_identity(self, identity: &ServicePrincipalIdentity) -> bool {
        match self {
            Self::Playbook => identity.kind == "playbook",
            Self::InventorySource { domain_id } => {
                identity.kind == "inventory_source" && identity.owner_domain_id == Some(domain_id)
            }
        }
    }
}

/// Projection returned by the service-principal identity repository.
#[derive(Debug, Clone)]
pub struct ServicePrincipalIdentity {
    pub id: Uuid,
    pub status: String,
    pub revoked: bool,
    pub kind: String,
    pub owner_domain_id: Option<Uuid>,
}

#[async_trait]
pub trait ServicePrincipalRepository: Send + Sync {
    async fn get_service_principal(
        &self,
        id: Uuid,
    ) -> Result<Option<ServicePrincipalIdentity>, AppError>;
}

/// Load and validate the current persisted identity for one authority boundary.
pub async fn load_service_principal<R: ServicePrincipalRepository + ?Sized>(
    repo: &R,
    id: Uuid,
    expected: ServicePrincipalScope,
) -> Result<Principal, AppError> {
    let identity = repo
        .get_service_principal(id)
        .await?
        .ok_or_else(|| AppError::NotFound("Service principal not found".to_string()))?;
    validate_identity(id, expected, identity)
}

pub(crate) fn validate_identity(
    id: Uuid,
    expected: ServicePrincipalScope,
    identity: ServicePrincipalIdentity,
) -> Result<Principal, AppError> {
    if identity.id != id
        || identity.status != ServicePrincipalStatus::Active.as_str()
        || identity.revoked
        || !expected.owns_identity(&identity)
    {
        return Err(AppError::Forbidden(
            "Service principal is inactive or has the wrong scope".to_string(),
        ));
    }
    Ok(Principal::ServicePrincipal(ServicePrincipalId(identity.id)))
}

impl Principal {
    pub fn user(id: Uuid) -> Self {
        Self::User { id }
    }

    #[cfg(test)]
    pub(crate) fn service_principal(id: Uuid) -> Self {
        Self::ServicePrincipal(ServicePrincipalId(id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[test]
    fn parse_service_principal_status_accepts_lifecycle_values() {
        for (value, expected) in [
            ("active", ServicePrincipalStatus::Active),
            ("DISABLED", ServicePrincipalStatus::Disabled),
            ("revoked", ServicePrincipalStatus::Revoked),
        ] {
            assert_eq!(value.parse::<ServicePrincipalStatus>().unwrap(), expected);
        }
        assert!("expired".parse::<ServicePrincipalStatus>().is_err());
    }

    struct Repository(Mutex<Option<ServicePrincipalIdentity>>);

    #[async_trait]
    impl ServicePrincipalRepository for Repository {
        async fn get_service_principal(
            &self,
            _: Uuid,
        ) -> Result<Option<ServicePrincipalIdentity>, AppError> {
            Ok(self.0.lock().unwrap().clone())
        }
    }

    fn identity(id: Uuid) -> ServicePrincipalIdentity {
        ServicePrincipalIdentity {
            id,
            status: "active".into(),
            revoked: false,
            kind: "playbook".into(),
            owner_domain_id: None,
        }
    }

    fn check(
        row: ServicePrincipalIdentity,
        scope: ServicePrincipalScope,
    ) -> Result<Principal, AppError> {
        validate_identity(row.id, scope, row)
    }

    #[test]
    fn validates_status_kind_and_domain() {
        let id = Uuid::now_v7();
        let domain = Uuid::now_v7();
        let mut row = identity(id);
        assert!(check(row.clone(), ServicePrincipalScope::Playbook).is_ok());
        row.status = "disabled".into();
        assert!(check(row.clone(), ServicePrincipalScope::Playbook).is_err());
        row.status = "revoked".into();
        assert!(check(row.clone(), ServicePrincipalScope::Playbook).is_err());
        row.status = "active".into();
        row.revoked = true;
        assert!(check(row.clone(), ServicePrincipalScope::Playbook).is_err());
        row.revoked = false;
        row.kind = "inventory_source".into();
        row.owner_domain_id = Some(domain);
        assert!(check(row.clone(), ServicePrincipalScope::Playbook).is_err());
        assert!(
            check(
                row.clone(),
                ServicePrincipalScope::InventorySource { domain_id: domain }
            )
            .is_ok()
        );
        assert!(
            check(
                row,
                ServicePrincipalScope::InventorySource {
                    domain_id: Uuid::now_v7()
                }
            )
            .is_err()
        );
    }

    #[tokio::test]
    async fn loader_reloads_and_refuses_missing_or_disabled_identity() {
        let id = Uuid::now_v7();
        let repo = Repository(Mutex::new(Some(identity(id))));
        assert!(
            load_service_principal(&repo, id, ServicePrincipalScope::Playbook)
                .await
                .is_ok()
        );
        repo.0.lock().unwrap().as_mut().unwrap().status = "disabled".into();
        assert!(
            load_service_principal(&repo, id, ServicePrincipalScope::Playbook)
                .await
                .is_err()
        );
        *repo.0.lock().unwrap() = None;
        assert!(
            load_service_principal(&repo, id, ServicePrincipalScope::Playbook)
                .await
                .is_err()
        );
    }
}
