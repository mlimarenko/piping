//! Atomic category replacement for the three native category owners.
use sqlx::{Postgres, Transaction};
use uuid::Uuid;

use crate::access_control::domain::Action;
use crate::errors::{AppError, classify_sqlx_error_owned};
use crate::inventory::application::InventoryMutationAuthorizer;
use crate::inventory::application::mutation_authorization::closed_reference_projection;

/// The canonical content type of one category member.
const MODULE_BAY_TYPE_CONTENT_TYPE: &str = "dcim.modulebaytype";

pub enum ModuleBayCategoryOwner {
    Bay,
    ModuleType,
    Template,
}

impl ModuleBayCategoryOwner {
    fn statements(&self) -> (&'static str, &'static str) {
        match self {
            Self::Bay => (
                "DELETE FROM dcim_modulebay_module_bay_types WHERE modulebay_id=$1",
                "INSERT INTO dcim_modulebay_module_bay_types (modulebay_id,modulebaytype_id) SELECT $1,unnest($2::uuid[])",
            ),
            Self::ModuleType => (
                "DELETE FROM dcim_moduletype_module_bay_types WHERE moduletype_id=$1",
                "INSERT INTO dcim_moduletype_module_bay_types (moduletype_id,modulebaytype_id) SELECT $1,unnest($2::uuid[])",
            ),
            Self::Template => (
                "DELETE FROM dcim_modulebaytemplate_module_bay_types WHERE modulebaytemplate_id=$1",
                "INSERT INTO dcim_modulebaytemplate_module_bay_types (modulebaytemplate_id,modulebaytype_id) SELECT $1,unnest($2::uuid[])",
            ),
        }
    }
}

/// The categories one replacement newly attaches. The writer retains this exact
/// set so the same decisions can be replayed after a later lock wait, without
/// recomputing against the rows it has already written.
pub struct NewModuleBayTypes {
    ids: Vec<Uuid>,
}

impl NewModuleBayTypes {
    /// Re-authorize exactly the references the replacement added. Unchanged and
    /// removed categories are never read; a removal-only replacement retains an
    /// empty set.
    pub async fn replay(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError> {
        for bay_type_id in &self.ids {
            authorize_module_bay_type(tx, authorize, *bay_type_id).await?;
        }
        Ok(())
    }
}

/// Read `FOR SHARE` and authorize one newly attached category on its persisted
/// identity, so the decision uses the row the edge will actually reference.
async fn authorize_module_bay_type(
    tx: &mut Transaction<'_, Postgres>,
    authorize: &mut dyn InventoryMutationAuthorizer,
    bay_type_id: Uuid,
) -> Result<(), AppError> {
    let row: Option<serde_json::Value> =
        sqlx::query_scalar("SELECT to_jsonb(t) FROM dcim_modulebaytype t WHERE t.id=$1 FOR SHARE")
            .bind(bay_type_id)
            .fetch_optional(&mut **tx)
            .await
            .map_err(classify_sqlx_error_owned)?;
    let row = row.ok_or_else(|| {
        AppError::Validation("module_bay_types contains an unknown module bay type".into())
    })?;
    authorize
        .authorize(
            tx.as_mut(),
            Action::Read,
            bay_type_id,
            closed_reference_projection(MODULE_BAY_TYPE_CONTENT_TYPE, &row)?,
        )
        .await
}

/// Caller must hold the owner lock before reading or changing its scalar state.
/// `None` preserves edges; a present empty array clears them; null is invalid.
///
/// `stored` is the locked preimage membership. Only the ids the supplied array
/// adds to it are read `FOR SHARE` and authorized; a retained or removed id is
/// not a new reference and is not read. The returned plan retains that exact
/// added set for the caller's pre-commit replay.
pub async fn replace(
    tx: &mut Transaction<'_, Postgres>,
    owner: ModuleBayCategoryOwner,
    id: Uuid,
    stored: &[Uuid],
    patch: Option<&Option<Vec<Uuid>>>,
    authorize: &mut dyn InventoryMutationAuthorizer,
) -> Result<Option<NewModuleBayTypes>, AppError> {
    let Some(patch) = patch else {
        return Ok(None);
    };
    let ids = patch.as_ref().ok_or_else(|| {
        AppError::Validation("module_bay_types must be an array, not null".into())
    })?;
    let unique: std::collections::BTreeSet<_> = ids.iter().copied().collect();
    if unique.len() != ids.len() {
        return Err(AppError::Validation(
            "module_bay_types must not contain duplicates".into(),
        ));
    }
    let stored: std::collections::BTreeSet<_> = stored.iter().copied().collect();
    let added: Vec<Uuid> = unique.difference(&stored).copied().collect();
    for bay_type_id in &added {
        authorize_module_bay_type(tx, authorize, *bay_type_id).await?;
    }
    let (delete, insert) = owner.statements();
    // Identifiers are from the closed owner enum, never request input.
    sqlx::query(delete)
        .bind(id)
        .execute(&mut **tx)
        .await
        .map_err(classify_sqlx_error_owned)?;
    sqlx::query(insert)
        .bind(id)
        .bind(ids)
        .execute(&mut **tx)
        .await
        .map_err(classify_sqlx_error_owned)?;
    Ok(Some(NewModuleBayTypes { ids: added }))
}
