//! Transaction-local inventory mutation provenance and membership authorization.
use sqlx::{Connection, PgConnection, PgPool, Postgres, Transaction};

use crate::errors::{AppError, classify_sqlx_error_owned};
use crate::inventory::application::{mutation_context, tag_authorization};

/// Initialize an already-owned transaction on its connection before inventory writes.
/// The caller must pass a connection inside an active transaction.
pub async fn initialize(connection: &mut PgConnection) -> Result<(), AppError> {
    if !connection.is_in_transaction() {
        return Err(AppError::Internal(
            "Inventory write requires an active transaction".into(),
        ));
    }
    let context = mutation_context::current();
    let (origin, identity, actor, correlation) = match context.as_deref() {
        Some(context) if context.native.is_some() => {
            let native = context.native.as_ref().ok_or_else(|| {
                AppError::Internal("Inventory request authority is missing".into())
            })?;
            (
                "native",
                String::new(),
                native
                    .request
                    .user_id
                    .map(|id| id.to_string())
                    .unwrap_or_default(),
                native.request.correlation_id.clone(),
            )
        }
        Some(context) => {
            let (kind, id) = context
                .internal
                .ok_or_else(|| AppError::Internal("Inventory origin is missing".into()))?
                .parts();
            (kind, id.to_string(), String::new(), String::new())
        }
        None => ("missing", String::new(), String::new(), String::new()),
    };
    let established: Option<(String, String, String, String)> = sqlx::query_as(
        "SELECT COALESCE(current_setting('piping.inventory_origin',true),''), \
         COALESCE(current_setting('piping.inventory_origin_id',true),''), \
         COALESCE(current_setting('piping.inventory_actor',true),''), \
         COALESCE(current_setting('piping.inventory_correlation',true),'') \
         WHERE current_setting('piping.inventory_origin_txid',true)=pg_current_xact_id()::text",
    )
    .fetch_optional(&mut *connection)
    .await?;
    if let Some((previous_origin, previous_identity, previous_actor, previous_correlation)) =
        established
        && (previous_origin != origin
            || previous_identity != identity
            || previous_actor != actor
            || previous_correlation != correlation)
    {
        return Err(AppError::Internal(
            "Inventory transaction cannot change mutation provenance".into(),
        ));
    }
    sqlx::query("SELECT set_config('piping.inventory_origin',$1,true), set_config('piping.inventory_origin_id',$2,true), set_config('piping.inventory_actor',$3,true), set_config('piping.inventory_correlation',$4,true), set_config('piping.inventory_origin_txid',pg_current_xact_id()::text,true)")
        .bind(origin).bind(identity).bind(actor).bind(correlation)
        .execute(&mut *connection).await.map_err(classify_sqlx_error_owned)?;
    tag_authorization::authorize_native_memberships(connection).await
}

/// Start a write transaction and initialize it on the same connection.
pub async fn begin(pool: &PgPool) -> Result<Transaction<'static, Postgres>, AppError> {
    let mut transaction = pool.begin().await.map_err(classify_sqlx_error_owned)?;
    initialize(&mut transaction).await?;
    Ok(transaction)
}
