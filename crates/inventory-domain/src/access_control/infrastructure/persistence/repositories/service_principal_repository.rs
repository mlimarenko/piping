use sqlx::{Executor, Postgres};
use uuid::Uuid;

use crate::access_control::domain::principal::{
    Principal, ServicePrincipalIdentity, ServicePrincipalScope, validate_identity,
};
use crate::errors::{AppError, classify_sqlx_error_owned};

pub async fn get_service_principal_identity<'e>(
    executor: impl Executor<'e, Database = Postgres>,
    id: Uuid,
) -> Result<Option<ServicePrincipalIdentity>, AppError> {
    let row = sqlx::query_as::<_, (Uuid, String, bool, String, Option<Uuid>)>(
        "SELECT id, status, revoked_at IS NOT NULL, kind, owner_domain_id \
         FROM service_principal WHERE id = $1",
    )
    .bind(id)
    .fetch_optional(executor)
    .await
    .map_err(classify_sqlx_error_owned)?;
    Ok(row.map(
        |(id, status, revoked, kind, owner_domain_id)| ServicePrincipalIdentity {
            id,
            status,
            revoked,
            kind,
            owner_domain_id,
        },
    ))
}

pub async fn load_service_principal_on_connection(
    connection: &mut sqlx::PgConnection,
    id: Uuid,
    expected: ServicePrincipalScope,
) -> Result<Principal, AppError> {
    let identity = get_service_principal_identity(connection, id)
        .await?
        .ok_or_else(|| AppError::NotFound("Service principal not found".to_string()))?;
    validate_identity(id, expected, identity)
}
