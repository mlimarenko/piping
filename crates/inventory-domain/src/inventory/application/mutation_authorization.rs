//! Object-level authorization port for public Inventory mutations.
//!
//! A native writer passes the object decision to this port on the connection
//! that already owns the transaction's graph and row
//! locks. The port carries no policy engine, matcher or cached decision: the
//! request adapter resolves the caller's current policies, roles, groups and API
//! token state through that same connection, so an authority change committed
//! while the writer waited on a lock is observed before any domain write.
//!
//! [`InventoryMutationAuthorizer::authorize`] receives:
//!
//! - the canonical `inventory:<id>` object identity (built by the adapter);
//! - the action being performed on it;
//! - the object's `object_type` discriminator and the row-projection attribute
//!   values the canonical content-type registry declares for that type.
//!
//! Attributes MUST come from the persisted row (preimage or referenced row) or,
//! for a create, from the effective parsed candidate that is about to be
//! written. A caller-supplied attribute would be an authorization bypass.

use futures_util::future::BoxFuture;
use serde_json::{Map, Value};
use sqlx::{PgConnection, Postgres, QueryBuilder};
use uuid::Uuid;

use crate::access_control::domain::Action;
use crate::errors::{AppError, classify_sqlx_error_owned};
use crate::inventory::domain::content_type;
use crate::inventory::domain::native::dataflow::DataflowEndpoint;

/// Authorize one object-level Inventory mutation on the caller's locked
/// transaction.
///
/// Public request adapters evaluate current policies and credential scopes on
/// the transaction holding the graph/row locks. Using another connection would
/// restore the stale preflight this port replaces. An importer's reference-only
/// adapter may delegate `Read` to its commit authorizer, but must refuse mutation
/// actions rather than grant them through that reference check.
pub trait InventoryMutationAuthorizer: Send {
    fn authorize<'a>(
        &'a mut self,
        connection: &'a mut PgConnection,
        action: Action,
        id: Uuid,
        attributes: Value,
    ) -> BoxFuture<'a, Result<(), AppError>>;

    /// Authorize `Read` of one persisted connection target on the caller's
    /// locked transaction, including the `Read × CONNECTION_TARGET` ceiling the
    /// host label projection applies.
    ///
    /// The caller states the typed host it actually attached — a Device or a
    /// VirtualMachine, the two kinds the connection-target read model exposes —
    /// rather than an id whose kind the adapter would have to guess. A writer uses
    /// this only where its reference decision is bound to the same host boundary
    /// as the read label. The adapter resolves that host's own persisted facets
    /// through the writer connection; caller-supplied facets would be an
    /// authorization bypass.
    ///
    /// The default refuses. An authorizer that cannot resolve current
    /// connection-target authority (for example an importer's reference-only
    /// adapter) must never grant it.
    fn authorize_connection_target<'a>(
        &'a mut self,
        connection: &'a mut PgConnection,
        action: Action,
        host: DataflowEndpoint,
    ) -> BoxFuture<'a, Result<(), AppError>> {
        Box::pin(async move {
            let _ = (connection, action, host);
            Err(AppError::Internal(
                "this authorizer has no connection-target authority".into(),
            ))
        })
    }
}

/// The closed registered-type projection of one persisted reference row.
///
/// `inventory_type_attribute_keys` returns the declared keys of an Inventory
/// policy class. `users.owner` and `users.ownergroup` are registered admin-owned
/// label models with no per-type Inventory policy, so their projection carries the
/// discriminator only and the existing coarse Inventory `Read` decision on the
/// reference id is preserved unchanged. Folding that case into a "no policy"
/// error would turn every populated owner attachment into a 500. The raw row is
/// kept separately by the caller for business checks; only this closed map
/// reaches the evaluator.
pub fn closed_reference_projection(token: &str, row: &Value) -> Result<Value, AppError> {
    content_type::by_token(token)
        .ok_or_else(|| AppError::Validation(format!("unregistered reference type: {token}")))?;
    let mut attributes = Map::new();
    attributes.insert("object_type".to_string(), serde_json::json!(token));
    for key in content_type::inventory_type_attribute_keys(token).unwrap_or_default() {
        let value = row.get(*key).ok_or_else(|| {
            AppError::Internal(format!("reference projection omits declared key {key}"))
        })?;
        attributes.insert((*key).to_string(), value.clone());
    }
    Ok(Value::Object(attributes))
}

/// The CURRENT `Read` decision of one persisted reference row on the writer's own
/// connection, for a mutation reply whose label must not be rendered from a
/// preflight predicate.
///
/// A missing row is an absent label rather than a write blocker; only a refusal
/// withholds the label, and every other failure propagates. The raw row is
/// returned so the caller can read the label and the business fields it needs.
pub async fn current_reference_read(
    connection: &mut PgConnection,
    authorize: &mut dyn InventoryMutationAuthorizer,
    token: &str,
    id: Uuid,
) -> Result<Option<Value>, AppError> {
    let definition = content_type::by_token(token)
        .ok_or_else(|| AppError::Internal(format!("unregistered reference type: {token}")))?;
    let mut query = QueryBuilder::<Postgres>::new("SELECT to_jsonb(t) FROM ");
    query
        .push(definition.table)
        .push(" t WHERE id=")
        .push_bind(id);
    let row: Option<Value> = query
        .build_query_scalar()
        .fetch_optional(&mut *connection)
        .await
        .map_err(classify_sqlx_error_owned)?;
    let Some(row) = row else {
        return Ok(None);
    };
    match authorize
        .authorize(
            &mut *connection,
            Action::Read,
            id,
            closed_reference_projection(token, &row)?,
        )
        .await
    {
        Ok(()) => Ok(Some(row)),
        Err(AppError::Forbidden(_)) => Ok(None),
        Err(error) => Err(error),
    }
}
