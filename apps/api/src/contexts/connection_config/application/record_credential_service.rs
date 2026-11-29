//! The single writer of a connection-config record's stored credentials.
//!
//! [`ConnConfRecordCredentialService`] owns the transaction boundary, the
//! `connection_config:record` consumer identity and the owner scope derived from
//! the record. It plans the caller's parameter tree with the domain projection,
//! hands every literal to the canonical secret-field intent service, and
//! persists the tree with the references materialization returned. The REST
//! record routes and the startup migration
//! ([`ConnConfRecordCredentialService::migrate_plaintext_params`]) both call this
//! owner, so no route or bootstrap path holds its own copy of the projection.
//!
//! The projection and its vocabulary live in
//! [`crate::contexts::connection_config::domain::credential_params`].
//!
//! # Lock order
//!
//! A record write holds no native row lock when it starts. It resolves the
//! record's owner scope, then takes the canonical secret-field order — the field
//! catalog share lock, the sorted owner advisory, and for a personal record the
//! owner's identity row — and only then locks or inserts the `connconf_record`
//! row, verifies the owner is still the one it locked for, and applies intents in
//! the same transaction. The intent service and the ownership cascades take the
//! same catalog → owner advisory → identity → consumer row order, so a record
//! write and a generic field-secret write queue on the advisory instead of
//! deadlocking row against advisory, and against identity.
//!
//! The locks are taken through
//! [`SecretFieldIntentService::lock_field_owners_in_transaction`] and
//! [`SecretFieldIntentService::lock_identity_owner_in_transaction`], so the
//! advisory and identity statements keep one owner.

use std::collections::HashMap;

use serde_json::Value;
use sqlx::{PgPool, Postgres, Transaction};
use uuid::Uuid;

use crate::contexts::connection_config::domain::credential_params::{
    CredentialLeaf, is_credential_field, retained_bound_credential_fields,
};
use crate::contexts::connection_config::domain::{
    ConnConfRecord, NewConnConfRecord, UpdateConnConfRecord, carry_over_stored_credentials,
    finalize_credential_params, plan_credential_params,
};
use crate::contexts::connection_config::{ConnConfRecordRepository, SqlxConnConfRecordRepository};
use piping_inventory_domain::errors::AppError;
use piping_inventory_domain::secrets::application::{
    ApplySecretFieldIntentInput, CONNECTION_CONFIG_RECORD_CONSUMER_TYPE, SecretFieldIntent,
    SecretFieldIntentService,
};
use piping_inventory_domain::secrets::domain::SecretUsageBinding;
use piping_inventory_domain::secrets::infrastructure::{SecretRepository, SqlxSecretRepository};

/// `(field_key, secret_id)` pairs of one record's credential bindings — the
/// shape the credential projection plans against.
pub fn credential_references(bindings: &[SecretUsageBinding]) -> Vec<(String, Uuid)> {
    bindings
        .iter()
        .map(|binding| (binding.field_key.clone(), binding.secret_id))
        .collect()
}

/// Counts of one startup credential migration. Values, parameter trees and
/// secret identifiers never leave the migration, so this is what an operator
/// sees in the bootstrap log.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RecordCredentialMigration {
    /// Records read from `connconf_record`.
    pub records_scanned: u64,
    /// Records whose saved plaintext was moved into encrypted storage.
    pub records_migrated: u64,
    /// Credential leaves materialized across those records.
    pub fields_migrated: u64,
}

/// The consumer identity one materialization writes under: the record, the owner
/// scope its bindings live under and the bindings it already has.
struct CredentialTarget<'a> {
    record_id: Uuid,
    owner: (&'static str, Uuid),
    bound: &'a [(String, Uuid)],
}

/// The owner scope a record's credential bindings live under: a personal
/// record's secrets belong to its owner, a shared record's to the record itself —
/// exactly what the record delete path detaches.
fn credential_owner(record_id: Uuid, owner_user_id: Option<Uuid>) -> (&'static str, Uuid) {
    owner_user_id.map_or(("connection_config", record_id), |owner| ("user", owner))
}

/// Writers of `connconf_record.params` and its stored credentials.
///
/// Every dependency is borrowed from the caller (the application state or the
/// startup composition root); nothing here reaches for global state.
pub struct ConnConfRecordCredentialService<'a> {
    pool: &'a PgPool,
    records: &'a SqlxConnConfRecordRepository,
    secrets: &'a SqlxSecretRepository,
    intents: &'a SecretFieldIntentService<SqlxSecretRepository>,
}

impl<'a> ConnConfRecordCredentialService<'a> {
    pub fn new(
        pool: &'a PgPool,
        records: &'a SqlxConnConfRecordRepository,
        secrets: &'a SqlxSecretRepository,
        intents: &'a SecretFieldIntentService<SqlxSecretRepository>,
    ) -> Self {
        Self {
            pool,
            records,
            secrets,
            intents,
        }
    }

    /// The record's `connection_config:record` secret bindings — the single
    /// authority for "this credential leaf references a stored secret".
    pub async fn bindings(&self, record_id: Uuid) -> Result<Vec<SecretUsageBinding>, AppError> {
        self.secrets
            .list_usage_bindings_for_consumer(CONNECTION_CONFIG_RECORD_CONSUMER_TYPE, record_id)
            .await
    }

    /// The same bindings for a page of records in one query.
    pub async fn bindings_by_record(
        &self,
        record_ids: &[Uuid],
    ) -> Result<HashMap<Uuid, Vec<SecretUsageBinding>>, AppError> {
        if record_ids.is_empty() {
            return Ok(HashMap::new());
        }
        let mut by_record: HashMap<Uuid, Vec<SecretUsageBinding>> = HashMap::new();
        for binding in self
            .secrets
            .list_usage_bindings_for_consumers(CONNECTION_CONFIG_RECORD_CONSUMER_TYPE, record_ids)
            .await?
        {
            by_record
                .entry(binding.consumer_id)
                .or_default()
                .push(binding);
        }
        Ok(by_record)
    }

    /// Create a record and store its literal credential values as encrypted
    /// secrets bound to it, in one transaction.
    ///
    /// The record row is written without the literals, the intents bind the
    /// values to the fresh record id, and the tree is rewritten with the
    /// references before the commit. A failure leaves no record at all.
    ///
    /// The owner scope comes from the caller, so the catalog, the owner advisory
    /// and — for a personal record — the owner's identity row are locked before
    /// the insert: the same order the field write and the ownership cascades
    /// take. The insert then takes no lock this write has not already taken.
    pub async fn create_record(
        &self,
        input: &NewConnConfRecord,
    ) -> Result<ConnConfRecord, AppError> {
        let original = input
            .params
            .clone()
            .unwrap_or_else(|| Value::Object(serde_json::Map::new()));
        let planned = plan_credential_params(&original, &[])?;
        // A shared record's advisory owner scope is its own fresh id, which no
        // other transaction can hold yet; only the catalog lock applies there.
        let owner_scopes: Vec<(&str, Uuid)> = input
            .owner_user_id
            .map(|owner| ("user", owner))
            .into_iter()
            .collect();
        let mut transaction = self.pool.begin().await?;
        self.intents
            .lock_field_owners_in_transaction(&mut transaction, &owner_scopes)
            .await?;
        if let Some(owner_user_id) = input.owner_user_id {
            self.intents
                .lock_identity_owner_in_transaction(&mut transaction, owner_user_id)
                .await?;
        }
        let created = self
            .records
            .create_in_transaction(
                &mut transaction,
                &NewConnConfRecord {
                    params: Some(planned.params),
                    ..input.clone()
                },
            )
            .await?;
        if created.owner_user_id != input.owner_user_id {
            return Err(AppError::Conflict(
                "Connection record ownership changed during creation".into(),
            ));
        }
        let record = if planned.literals.is_empty() {
            created
        } else {
            let params = self
                .materialize(
                    &mut transaction,
                    &CredentialTarget {
                        record_id: created.id,
                        owner: credential_owner(created.id, created.owner_user_id),
                        bound: &[],
                    },
                    &original,
                    &planned.literals,
                )
                .await?;
            self.records
                .update_in_transaction(
                    &mut transaction,
                    created.id,
                    &UpdateConnConfRecord {
                        params: Some(params),
                        ..UpdateConnConfRecord::default()
                    },
                )
                .await?
                .ok_or_else(|| AppError::NotFound("connconf_record not found".into()))?
        };
        transaction.commit().await?;
        Ok(record)
    }

    /// Write one record update, materializing the credential literals it carries.
    ///
    /// The owner scope decides the lock order, so it is read with an unlocked
    /// snapshot and the canonical catalog, owner and identity locks are taken
    /// before the record row. The owner is verified again under the row lock, and
    /// a change is rejected instead of writing secrets under a scope the row no
    /// longer has. A plaintext leaf the caller cannot see is carried over rather
    /// than dropped, and the resulting tree is persisted only after every literal
    /// has a matching encrypted binding.
    pub async fn update_record(
        &self,
        id: Uuid,
        input: &UpdateConnConfRecord,
    ) -> Result<Option<ConnConfRecord>, AppError> {
        self.write_record(id, input, false)
            .await
            .map(|updated| updated.map(|(record, _)| record))
    }

    async fn write_record(
        &self,
        id: Uuid,
        input: &UpdateConnConfRecord,
        migration_only: bool,
    ) -> Result<Option<(ConnConfRecord, usize)>, AppError> {
        let Some(snapshot) = self.records.find(id).await? else {
            return Ok(None);
        };
        // The owner advisory is a function of the record's ownership alone, not
        // of the intents this write happens to produce: a concurrent writer can
        // add a credential field between this snapshot and the locked re-read,
        // and the lock it takes then must already be held here.
        let owner = credential_owner(id, snapshot.owner_user_id);
        let mut transaction = self.pool.begin().await?;
        let owner_scopes: [(&str, Uuid); 1] = [owner];
        self.intents
            .lock_field_owners_in_transaction(&mut transaction, &owner_scopes)
            .await?;
        // A personal record's identity row comes between the owner advisory and
        // the record row, the same order the field write and the ownership
        // cascades take; the write below would otherwise take it after its row.
        if let Some(owner_user_id) = snapshot.owner_user_id {
            self.intents
                .lock_identity_owner_in_transaction(&mut transaction, owner_user_id)
                .await?;
        }
        let Some(existing) = self.records.find_for_update(&mut transaction, id).await? else {
            return Ok(None);
        };
        if existing.owner_user_id != snapshot.owner_user_id {
            return Err(AppError::Conflict(
                "Connection record ownership changed during the write".into(),
            ));
        }
        let bindings = self
            .secrets
            .list_usage_bindings_for_consumer_in_transaction(
                &mut transaction,
                CONNECTION_CONFIG_RECORD_CONSUMER_TYPE,
                id,
            )
            .await?;
        let bound = credential_references(&bindings);
        let original = carry_over_stored_credentials(
            input.params.as_ref().unwrap_or(&existing.params),
            &existing.params,
            &bound,
        );
        let planned = plan_credential_params(&original, &bound)?;
        if migration_only && planned.literals.is_empty() {
            return Ok(None);
        }
        let literal_count = planned.literals.len();
        let params = self
            .materialize(
                &mut transaction,
                &CredentialTarget {
                    record_id: id,
                    owner,
                    bound: &bound,
                },
                &original,
                &planned.literals,
            )
            .await?;
        let updated = self
            .records
            .update_in_transaction(
                &mut transaction,
                id,
                &UpdateConnConfRecord {
                    params: Some(params),
                    ..input.clone()
                },
            )
            .await?;
        let Some(record) = updated else {
            return Ok(None);
        };
        transaction.commit().await?;
        Ok(Some((record, literal_count)))
    }

    /// Move every saved plaintext credential leaf into the encrypted field-secret
    /// store, one record per transaction.
    ///
    /// The startup composition root runs this before the HTTP listener binds: a
    /// record that cannot be migrated aborts the pass and fails startup instead
    /// of being served with a literal still at rest. Records without a saved
    /// literal are not written, so a repeated pass creates no secret, rotates
    /// nothing and leaves every `updated_at` alone.
    pub async fn migrate_plaintext_params(&self) -> Result<RecordCredentialMigration, AppError> {
        let records = self.records.list_all().await?;
        let record_ids: Vec<Uuid> = records.iter().map(|record| record.id).collect();
        let bindings = self.bindings_by_record(&record_ids).await?;
        let mut migration = RecordCredentialMigration {
            records_scanned: records.len() as u64,
            ..RecordCredentialMigration::default()
        };
        for record in records {
            let bound = match bindings.get(&record.id) {
                Some(bindings) => credential_references(bindings),
                None => Vec::new(),
            };
            if matches!(
                plan_credential_params(&record.params, &bound),
                Ok(plan) if plan.literals.is_empty()
            ) {
                continue;
            }
            // The scan is only a candidate list. Re-read params after the row
            // lock rather than replaying a tree another writer may have changed.
            let update = UpdateConnConfRecord::default();
            match self.write_record(record.id, &update, true).await {
                Ok(Some((_, fields))) => {
                    migration.records_migrated += 1;
                    migration.fields_migrated += fields as u64;
                }
                // Another migration or deletion won the lock.
                Ok(None) => {}
                Err(error) => {
                    return Err(AppError::Internal(format!(
                        "connection-config record {} could not migrate its saved credential: {error}",
                        record.id
                    )));
                }
            }
        }
        Ok(migration)
    }

    /// Store the caller's literal credential values as encrypted secrets bound to
    /// the record, and rebuild the parameter tree with their references.
    ///
    /// The canonical owner of a stored field secret is the secret-field intent
    /// service: it writes the ciphertext and the `connection_config:record` usage
    /// binding that the connect path, the effective resolver fence and the reveal
    /// endpoint already read. Nothing else stores a credential. An empty batch
    /// only drops the leaves that must not be persisted.
    async fn materialize(
        &self,
        transaction: &mut Transaction<'_, Postgres>,
        target: &CredentialTarget<'_>,
        original: &Value,
        literals: &[CredentialLeaf],
    ) -> Result<Value, AppError> {
        let record_id = target.record_id;
        let (owner_scope_type, owner_scope_id) = target.owner;
        let scope =
            |field_key: String, intent, value: Option<String>| ApplySecretFieldIntentInput {
                consumer_type: CONNECTION_CONFIG_RECORD_CONSUMER_TYPE.to_string(),
                consumer_id: record_id,
                owner_scope_type: owner_scope_type.to_string(),
                owner_scope_id,
                field_key,
                intent,
                value,
                secret_id: None,
            };
        let mut inputs: Vec<ApplySecretFieldIntentInput> = literals
            .iter()
            .map(|literal| {
                scope(
                    literal.field_key.clone(),
                    SecretFieldIntent::Set,
                    Some(literal.value.clone()),
                )
            })
            .collect();
        let retained = retained_bound_credential_fields(original, target.bound);
        for (field_key, _) in target.bound {
            if !field_key
                .rsplit('.')
                .next()
                .is_some_and(is_credential_field)
            {
                continue;
            }
            if !retained.contains(field_key)
                && !literals.iter().any(|leaf| &leaf.field_key == field_key)
            {
                inputs.push(scope(field_key.clone(), SecretFieldIntent::Clear, None));
            }
        }
        if inputs.is_empty() {
            return finalize_credential_params(original, &[], target.bound);
        }
        let states = self
            .intents
            .apply_intents_in_transaction(transaction, inputs)
            .await?;
        let references: Vec<(String, Uuid)> = states
            .into_iter()
            .filter_map(|field| field.secret_id.map(|id| (field.field_key, id)))
            .collect();
        if literals
            .iter()
            .any(|leaf| !references.iter().any(|(field, _)| field == &leaf.field_key))
        {
            return Err(AppError::Internal(
                "secret field intent returned no id".into(),
            ));
        }
        finalize_credential_params(original, &references, target.bound)
    }
}
