//! Playbook launch and value-read authorization. Reading an SP secret requires
//! `Execute × SecretVariable`, live credential delegation and exact bindings.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use async_trait::async_trait;
use chrono::Utc;
use serde_json::Value;
use sqlx::{PgPool, Postgres, Transaction};
use uuid::Uuid;

use crate::contexts::connections::application::connection_service::{
    AttributedSecretReference, LaunchRouteEvidence, ServicePrincipalSecretGate,
    SshRecordDelegationAuthorizer, ensure_ssh_launch_route_unchanged,
};
use crate::contexts::connections::domain::ConnectionProtocol;
use crate::contexts::connection_config::domain::{ConnConfProtocol, ConnConfRecord};
use crate::contexts::playbooks::application::secret_gate::{
    ResolvedDeclaredSecret, require_matching_service_principal_secret_binding,
    require_service_principal_secret_binding, secret_env_authorization_snapshot, secret_use_allowed,
    secret_use_pat_allows,
};
use crate::contexts::playbooks::application::{
    LaunchAuthorizationSnapshot, PlaybookLaunchAuthorizer, principal_subject,
};
use crate::api::event_object_visibility::{EventObjectVisibility, EventSourceImages};
use crate::contexts::event_rules::{RULE_WRITE_ACTIONS, SourceEvent};
use crate::contexts::playbooks::application::playbook_service::EventRunLaunch;
use crate::contexts::playbooks::domain::{InventorySelection, LaunchSpec};
use piping_inventory_domain::access_control::application::OwnedStatusAuthority;
use piping_inventory_domain::access_control::domain::{
    Action, Policy, PolicyDecision, Principal, ResourceId, ResourceType, ServicePrincipalId,
    evaluate_policies_with_metadata,
};
use piping_inventory_domain::access_control::domain::principal::ServicePrincipalScope;
use piping_inventory_domain::access_control::infrastructure::persistence::UserRepository;
use piping_inventory_domain::access_control::application::lock_policy_inputs_on_connection;
use piping_inventory_domain::access_control::infrastructure::persistence::repositories::service_principal_repository::load_service_principal_on_connection;
use piping_inventory_domain::errors::AppError;
use piping_inventory_domain::inventory::application::{
    ConnectionTargetAuthorizationFacets, resolve_connection_target_authorization_facets,
};
use piping_inventory_domain::inventory::application::connection_target_authorization::resolve_typed_connection_target_authorization_facets;
use piping_inventory_domain::inventory::domain::native::dataflow::{DataflowEndpoint, EndpointType};
use piping_inventory_domain::secrets::application::{
    CONNECTION_CONFIG_RECORD_CONSUMER_TYPE,
    JOB_TEMPLATE_RUNTIME_ENV_CONSUMER_TYPE,
    SERVICE_PRINCIPAL_CREDENTIAL_CONSUMER_TYPE,
};
use piping_inventory_domain::secrets::domain::SecretUsageBinding;
use piping_inventory_domain::secrets::infrastructure::SecretRepository;
use piping_inventory_domain::secrets::infrastructure::persistence::DbSecretStore;
use piping_inventory_domain::shared::request_context::RequestContext;

use super::{
    AccessControlServiceType, ConnectionServiceType, SqlxSecretRepository, SqlxUserRepository,
};

async fn begin_snapshot_read(pool: &PgPool) -> Result<Transaction<'_, Postgres>, AppError> {
    let mut tx = pool.begin().await?;
    // Authority and the data it authorizes are read from the same snapshot.
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .execute(&mut *tx)
        .await?;
    Ok(tx)
}

struct RuntimeSecretAuthority<'a> {
    access: &'a AccessControlServiceType,
    principal: Principal,
    policies: Vec<Policy>,
    secret_context: Value,
    principal_bindings: Vec<SecretUsageBinding>,
}

impl<'a> RuntimeSecretAuthority<'a> {
    async fn load(
        tx: &mut Transaction<'_, Postgres>,
        access: &'a AccessControlServiceType,
        secrets: &SqlxSecretRepository,
        expected: &Principal,
    ) -> Result<Self, AppError> {
        let principal = match expected {
            Principal::User { id } => {
                let user = SqlxUserRepository::get_by_id_on_executor(&mut **tx, *id).await?;
                if !user.is_some_and(|user| user.is_active()) {
                    return Err(AppError::Forbidden("Playbook run owner is inactive".into()));
                }
                Principal::user(*id)
            }
            Principal::ServicePrincipal(id) => {
                load_service_principal_on_connection(
                    &mut **tx,
                    id.get(),
                    ServicePrincipalScope::Playbook,
                )
                .await?
            }
        };
        let policies = access
            .resolve_policies_for_principal_on_connection(&mut **tx, &principal)
            .await?;
        let secret_context = access.constraint_context_for_principal(
            &principal,
            ResourceType::SecretVariable,
            None,
        )?;
        let principal_bindings = if let Principal::ServicePrincipal(id) = &principal {
            secrets
                .list_usage_bindings_for_consumer_in_transaction(
                    tx,
                    SERVICE_PRINCIPAL_CREDENTIAL_CONSUMER_TYPE,
                    id.get(),
                )
                .await?
        } else {
            Vec::new()
        };
        Ok(Self {
            access,
            principal,
            policies,
            secret_context,
            principal_bindings,
        })
    }

    fn can_delegate_credentials(
        &self,
        resource_type: ResourceType,
        resource_id: &str,
    ) -> Result<bool, AppError> {
        let context = self.access.constraint_context_for_principal(
            &self.principal,
            resource_type.clone(),
            Some(resource_id),
        )?;
        Ok(evaluate_policies_with_metadata(
            &self.policies,
            Action::DelegateCredentials,
            resource_type,
            Some(resource_id),
            &context,
        )
        .decision
            == PolicyDecision::Allow)
    }

    async fn read_value(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        secret_id: Uuid,
        key: &str,
    ) -> Result<String, AppError> {
        if !secret_use_allowed(&self.policies, &self.secret_context, secret_id, key, |_| {
            true
        }) {
            return Err(AppError::Forbidden(
                "Playbook secret use was revoked".into(),
            ));
        }
        if let Principal::ServicePrincipal(id) = &self.principal {
            require_matching_service_principal_secret_binding(
                *id,
                &self.principal_bindings,
                secret_id,
            )?;
        }
        DbSecretStore::get_secret_on_connection(&mut **tx, secret_id).await
    }
}

pub(crate) struct ManagedSshSecretGate<'a> {
    pub(crate) pool: &'a PgPool,
    pub(crate) access: &'a AccessControlServiceType,
    pub(crate) secrets: &'a SqlxSecretRepository,
}

#[async_trait]
impl ServicePrincipalSecretGate for ManagedSshSecretGate<'_> {
    async fn read_secret_values(
        &self,
        id: ServicePrincipalId,
        target_id: Uuid,
        protocol: &ConnectionProtocol,
        route: &LaunchRouteEvidence,
        references: &[AttributedSecretReference],
    ) -> Result<HashMap<Uuid, String>, AppError> {
        if *protocol != ConnectionProtocol::Ssh {
            return Err(AppError::Forbidden(
                "Playbook credentials require SSH".into(),
            ));
        }
        let mut tx = begin_snapshot_read(self.pool).await?;
        let expected = Principal::ServicePrincipal(id);
        let authority =
            RuntimeSecretAuthority::load(&mut tx, self.access, self.secrets, &expected).await?;
        let candidates = [EndpointType::Device, EndpointType::VirtualMachine]
            .map(|object_type| DataflowEndpoint {
                object_type,
                object_id: target_id,
            })
            .into_iter()
            .collect();
        let targets =
            resolve_typed_connection_target_authorization_facets(&mut *tx, &candidates).await?;
        let facets = targets
            .values()
            .next()
            .filter(|_| targets.len() == 1)
            .ok_or_else(|| {
                AppError::Forbidden("Playbook connection target unavailable or ambiguous".into())
            })?;
        let resource_id = format!("connection_target:{target_id}");
        let context = self
            .access
            .constraint_context_for_principal_with_attributes(
                &authority.principal,
                ResourceType::ConnectionTarget,
                Some(&resource_id),
                Some(
                    crate::api::connection_authz_attributes::connection_target_authz_attributes(
                        facets,
                        Some("ssh"),
                    ),
                ),
            )?;
        for action in [Action::Connect, Action::DelegateCredentials] {
            if evaluate_policies_with_metadata(
                &authority.policies,
                action,
                ResourceType::ConnectionTarget,
                Some(&resource_id),
                &context,
            )
            .decision
                != PolicyDecision::Allow
            {
                return Err(AppError::Forbidden(
                    "Playbook SSH target grant was revoked".into(),
                ));
            }
        }

        ensure_ssh_launch_route_unchanged(&mut tx, target_id, route).await?;
        let route_records: HashMap<_, _> = route
            .records
            .iter()
            .map(|record| (record.id, record))
            .collect();
        for record_id in route_records.keys() {
            if !authority
                .can_delegate_credentials(ResourceType::ConfigContext, &record_id.to_string())?
            {
                return Err(AppError::Forbidden(
                    "Shared SSH route record is no longer delegated".into(),
                ));
            }
        }
        let mut bindings_by_record = HashMap::new();
        for reference in references {
            let record = route_records
                .get(&reference.record_id)
                .filter(|record| record.protocol == ConnConfProtocol::Ssh)
                .ok_or_else(|| {
                    AppError::Forbidden("SSH credential source is not in the route".into())
                })?;
            let pointer = format!("/{}", reference.field_key.replace('.', "/"));
            let id = record
                .params
                .pointer(&pointer)
                .and_then(Value::as_str)
                .and_then(|value| Uuid::parse_str(value.trim()).ok());
            if id != Some(reference.secret_id) {
                return Err(AppError::Forbidden(
                    "SSH credential source field changed".into(),
                ));
            }
            if let std::collections::hash_map::Entry::Vacant(entry) =
                bindings_by_record.entry(record.id)
            {
                entry.insert(
                    self.secrets
                        .list_usage_bindings_for_consumer_in_transaction(
                            &mut tx,
                            CONNECTION_CONFIG_RECORD_CONSUMER_TYPE,
                            record.id,
                        )
                        .await?,
                );
            }
            if !bindings_by_record[&record.id].iter().any(|binding| {
                binding.consumer_type == CONNECTION_CONFIG_RECORD_CONSUMER_TYPE
                    && binding.consumer_id == record.id
                    && binding.owner_scope_type == "connection_config"
                    && binding.owner_scope_id == record.id
                    && binding.secret_id == reference.secret_id
                    && binding.field_key == reference.field_key
            }) {
                return Err(AppError::Forbidden(
                    "SSH credential source binding was revoked".into(),
                ));
            }
        }

        let secret_ids: HashSet<_> = references
            .iter()
            .map(|reference| reference.secret_id)
            .collect();
        let mut values = HashMap::with_capacity(secret_ids.len());
        for id in secret_ids {
            let variable = SqlxSecretRepository::get_variable_by_id_on_connection(&mut *tx, id)
                .await?
                .ok_or_else(|| AppError::Forbidden("SSH credential is unavailable".into()))?;
            values.insert(id, authority.read_value(&mut tx, id, &variable.key).await?);
        }
        tx.commit().await?;
        Ok(values)
    }
}

/// Applies the existing live policy evaluator to the exact prepared SSH record route.
pub(crate) struct RecordSshDelegation<'a> {
    access_control: &'a AccessControlServiceType,
    principal: &'a Principal,
    request_context: Option<&'a RequestContext>,
    launch_contexts: Option<&'a [Uuid]>,
    dispatch_storage: Option<(&'a PgPool, &'a SqlxSecretRepository)>,
}

impl<'a> RecordSshDelegation<'a> {
    pub(crate) fn for_launch(
        access_control: &'a AccessControlServiceType,
        principal: &'a Principal,
        request_context: Option<&'a RequestContext>,
    ) -> Self {
        Self {
            access_control,
            principal,
            request_context,
            launch_contexts: None,
            dispatch_storage: None,
        }
    }

    pub(crate) fn for_dispatch(
        access_control: &'a AccessControlServiceType,
        principal: &'a Principal,
        launch_contexts: &'a [Uuid],
        pool: &'a PgPool,
        secrets: &'a SqlxSecretRepository,
    ) -> Self {
        Self {
            access_control,
            principal,
            request_context: None,
            launch_contexts: Some(launch_contexts),
            dispatch_storage: Some((pool, secrets)),
        }
    }
}

#[async_trait]
impl SshRecordDelegationAuthorizer for RecordSshDelegation<'_> {
    async fn authorize_records(&self, record_ids: &[Uuid]) -> Result<(), AppError> {
        if self
            .launch_contexts
            .is_some_and(|authorized| record_ids.iter().any(|id| !authorized.contains(id)))
        {
            return Err(AppError::Forbidden(
                "SSH record route exceeds the launch-time credential delegation".into(),
            ));
        }
        for id in record_ids {
            require_launch_action(
                self.access_control,
                self.principal,
                self.request_context,
                Action::DelegateCredentials,
                ResourceType::ConfigContext,
                &id.to_string(),
                None,
            )
            .await?;
        }
        Ok(())
    }

    async fn materialize_record_keys(
        &self,
        records: &HashMap<Uuid, ConnConfRecord>,
        keys: &[(Uuid, Uuid, String)],
    ) -> Result<Option<Vec<String>>, AppError> {
        if !matches!(self.principal, Principal::ServicePrincipal(_)) {
            return Ok(None);
        }
        let (pool, secrets) = self.dispatch_storage.ok_or_else(|| {
            AppError::Forbidden(
                "Service principal SSH credentials require dispatch authority".into(),
            )
        })?;
        let mut tx = begin_snapshot_read(pool).await?;
        let authority =
            RuntimeSecretAuthority::load(&mut tx, self.access_control, secrets, self.principal)
                .await?;
        for (id, record) in records {
            if record.owner_user_id.is_some()
                || self
                    .launch_contexts
                    .is_none_or(|contexts| !contexts.contains(id))
            {
                return Err(AppError::Forbidden("SSH record is not delegated".into()));
            }
            let current: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM connconf_record WHERE id = $1 AND updated_at = $2 \
                 AND protocol = $3 AND enabled = $4 AND owner_user_id IS NULL \
                 AND base_record_id IS NOT DISTINCT FROM $5 AND params = $6 AND custom_field_data = $7)",
            )
            .bind(id).bind(record.updated_at).bind(record.protocol.as_str()).bind(record.enabled)
            .bind(record.base_record_id).bind(&record.params).bind(&record.custom_field_data)
            .fetch_one(&mut *tx).await?;
            if !current
                || !authority
                    .can_delegate_credentials(ResourceType::ConfigContext, &id.to_string())?
            {
                return Err(AppError::Forbidden(
                    "SSH record delegation was revoked or changed".into(),
                ));
            }
        }
        let mut values = Vec::with_capacity(keys.len());
        for (secret_id, record_id, field_key) in keys {
            if !records.contains_key(record_id) {
                return Err(AppError::Forbidden(
                    "SSH credential source is not delegated".into(),
                ));
            }
            let bindings = secrets
                .list_usage_bindings_for_consumer_in_transaction(
                    &mut tx,
                    CONNECTION_CONFIG_RECORD_CONSUMER_TYPE,
                    *record_id,
                )
                .await?;
            if !bindings.iter().any(|binding| {
                binding.consumer_id == *record_id
                    && binding.consumer_type == CONNECTION_CONFIG_RECORD_CONSUMER_TYPE
                    && binding.owner_scope_type == "connection_config"
                    && binding.owner_scope_id == *record_id
                    && binding.field_key == *field_key
                    && binding.secret_id == *secret_id
            }) {
                return Err(AppError::Forbidden(
                    "SSH credential binding was revoked".into(),
                ));
            }
            let variable =
                SqlxSecretRepository::get_variable_by_id_on_connection(&mut *tx, *secret_id)
                    .await?
                    .ok_or_else(|| AppError::Forbidden("SSH credential no longer exists".into()))?;
            values.push(
                authority
                    .read_value(&mut tx, *secret_id, &variable.key)
                    .await?,
            );
        }
        tx.commit().await?;
        Ok(Some(values))
    }
}

pub(crate) async fn resolve_runtime_secret_env(
    pool: &PgPool,
    access_control: &AccessControlServiceType,
    secrets: &SqlxSecretRepository,
    principal: &Principal,
    spec: &LaunchSpec,
    declared: &[(&str, Uuid, &str)],
) -> Result<BTreeMap<String, String>, AppError> {
    if declared.is_empty() {
        return Ok(BTreeMap::new());
    }

    let mut tx = begin_snapshot_read(pool).await?;
    let authority =
        RuntimeSecretAuthority::load(&mut tx, access_control, secrets, principal).await?;
    let template_bindings = secrets
        .list_usage_bindings_for_consumer_in_transaction(
            &mut tx,
            JOB_TEMPLATE_RUNTIME_ENV_CONSUMER_TYPE,
            spec.template_id,
        )
        .await?;
    let mut applicable: HashSet<_> = declared.iter().map(|&(_, id, _)| id).collect();
    for target_id in spec.targets.iter().filter_map(|target| target.target_id) {
        let scoped = SqlxSecretRepository::list_scope_secrets_on_connection(
            &mut *tx,
            "connection_target",
            target_id,
        )
        .await?;
        let ids: HashSet<_> = scoped
            .variables
            .into_iter()
            .map(|variable| variable.id)
            .collect();
        applicable.retain(|id| ids.contains(id));
    }

    let mut env = BTreeMap::new();
    for &(env_name, secret_id, key) in declared {
        if !authority
            .can_delegate_credentials(ResourceType::SecretVariable, &secret_id.to_string())?
        {
            return Err(AppError::Forbidden(format!(
                "secret access revoked for the run initiator (env {env_name})"
            )));
        }
        if !template_bindings.iter().any(|binding| {
            runtime_env_binding_matches(binding, spec.template_id, env_name, secret_id)
        }) {
            return Err(AppError::Forbidden(format!(
                "runtime secret binding for env `{env_name}` was revoked or retargeted"
            )));
        }
        let variable = SqlxSecretRepository::get_variable_by_id_on_connection(&mut *tx, secret_id)
            .await?
            .ok_or_else(|| {
                AppError::Validation(format!(
                    "runtime secret for env `{env_name}` does not exist"
                ))
            })?;
        if variable.is_protected || variable.key != key || !applicable.contains(&secret_id) {
            return Err(AppError::Forbidden(format!(
                "runtime secret for env `{env_name}` is no longer eligible for this run"
            )));
        }
        let value = authority.read_value(&mut tx, secret_id, key).await?;
        env.insert(env_name.to_owned(), value);
    }
    tx.commit().await?;
    Ok(env)
}

/// Authorize the final spec with the request's PAT ceiling or the schedule
/// owner. Dispatch rechecks the stored spec against the live principal.
pub(crate) struct PlaybookLaunchGate {
    access_control: Arc<AccessControlServiceType>,
    secrets: Arc<SqlxSecretRepository>,
    users: Arc<SqlxUserRepository>,
    connection: Arc<ConnectionServiceType>,
    pool: PgPool,
}

impl PlaybookLaunchGate {
    pub(crate) fn new(
        access_control: Arc<AccessControlServiceType>,
        secrets: Arc<SqlxSecretRepository>,
        users: Arc<SqlxUserRepository>,
        connection: Arc<ConnectionServiceType>,
        pool: PgPool,
    ) -> Self {
        Self {
            access_control,
            secrets,
            users,
            connection,
            pool,
        }
    }
}

#[async_trait]
impl PlaybookLaunchAuthorizer for PlaybookLaunchGate {
    async fn authorize_owned_status_template(
        &self,
        context: &RequestContext,
        template_id: Uuid,
    ) -> Result<OwnedStatusAuthority, AppError> {
        let resource =
            crate::contexts::playbooks::domain::template_resource_id(&template_id.to_string());
        let mut tx = begin_snapshot_read(&self.pool).await?;
        let Some(authority) = self
            .access_control
            .load_owned_status_authority(&mut *tx, context)
            .await?
        else {
            return Err(AppError::Forbidden(
                "Owned status template access denied".into(),
            ));
        };
        if self
            .access_control
            .decide_owned_status_template(&authority, context, &resource)?
            != PolicyDecision::Allow
        {
            return Err(AppError::Forbidden(
                "Owned status template access denied".into(),
            ));
        }
        tx.rollback().await?;
        Ok(authority)
    }

    async fn authorize_owned_status(
        &self,
        principal: &Principal,
        context: &RequestContext,
        spec: &LaunchSpec,
        authority: &OwnedStatusAuthority,
    ) -> Result<(), AppError> {
        let target_id = spec
            .targets
            .first()
            .and_then(|target| target.target_id)
            .ok_or_else(|| AppError::Forbidden("Managed target required".into()))?;
        let facets =
            resolve_connection_target_authorization_facets(&self.pool, &[target_id]).await?;
        let target = facets.get(&target_id).ok_or_else(|| {
            AppError::NotFound("Launch connection target no longer exists".into())
        })?;
        authorize_owned_status_target(
            &self.access_control,
            authority,
            principal,
            context,
            target_id,
            target,
        )
    }

    async fn recheck_event_enqueue(
        &self,
        connection: &mut sqlx::PgConnection,
        input: &EventRunLaunch,
        source: &SourceEvent,
    ) -> Result<(), AppError> {
        let author = Principal::user(input.author_user_id);
        let execution_actor = load_service_principal_on_connection(
            connection,
            input.service_principal_id,
            ServicePrincipalScope::Playbook,
        )
        .await?;
        let source = EventSourceImages::lock(
            connection,
            &source.object_type,
            source.object_id,
            &source.action,
            source.safe_projection.as_ref(),
        )
        .await?
        .ok_or_else(|| AppError::Forbidden("Event source is not visible".into()))?;
        lock_policy_inputs_on_connection(connection).await?;
        let author_policies = self
            .access_control
            .resolve_policies_for_principal_on_connection(connection, &author)
            .await?;
        let execution_policies = self
            .access_control
            .resolve_policies_for_principal_on_connection(connection, &execution_actor)
            .await?;
        let authorized_at = Utc::now();
        let check = |actor: &Principal,
                     policies: &[Policy],
                     action: Action,
                     resource_type: ResourceType,
                     resource_id: Option<&str>|
         -> Result<(), AppError> {
            let context = self.access_control.constraint_context_for_principal_at(
                actor,
                resource_type.clone(),
                resource_id,
                authorized_at,
            )?;
            if evaluate_policies_with_metadata(
                policies,
                action,
                resource_type,
                resource_id,
                &context,
            )
            .decision
                == PolicyDecision::Allow
            {
                Ok(())
            } else {
                Err(AppError::Forbidden(
                    "Event enqueue authority was withdrawn".into(),
                ))
            }
        };
        for action in RULE_WRITE_ACTIONS {
            check(
                &author,
                &author_policies,
                action,
                ResourceType::Inventory,
                None,
            )?;
        }
        let resource = service_principal_resource(input.service_principal_id);
        check(
            &author,
            &author_policies,
            Action::Execute,
            resource.resource_type.clone(),
            Some(&resource.canonical()),
        )?;

        let template_id = input.template_id.to_string();
        for (actor, policies) in [
            (&author, &author_policies),
            (&execution_actor, &execution_policies),
        ] {
            for action in TEMPLATE_LAUNCH_ACTIONS {
                check(
                    actor,
                    policies,
                    action,
                    ResourceType::PlaybookJobTemplate,
                    Some(&template_id),
                )?;
            }
        }

        let visibility = |principal: &Principal, policies: Vec<Policy>| {
            let inventory = self.access_control.constraint_context_for_principal_at(
                principal,
                ResourceType::Inventory,
                None,
                authorized_at,
            )?;
            let host = self.access_control.constraint_context_for_principal_at(
                principal,
                ResourceType::ConnectionTarget,
                None,
                authorized_at,
            )?;
            Ok::<_, AppError>(EventObjectVisibility::for_resolved_principal(
                policies, inventory, host,
            ))
        };
        if !visibility(&author, author_policies)?.allows_locked_source(&source)?
            || !visibility(&execution_actor, execution_policies)?.allows_locked_source(&source)?
        {
            return Err(AppError::Forbidden("Event source is not visible".into()));
        }
        Ok(())
    }

    async fn authorize_service_principal_use(
        &self,
        principal: &Principal,
        request_context: Option<&RequestContext>,
        service_principal_id: Uuid,
    ) -> Result<(), AppError> {
        if !matches!(principal, Principal::User { .. }) {
            return Err(AppError::Forbidden(
                "Delegation requires a user principal".into(),
            ));
        }
        let resource = service_principal_resource(service_principal_id);
        let canonical_id = resource.canonical();
        require_launch_action(
            &self.access_control,
            principal,
            request_context,
            Action::Execute,
            resource.resource_type,
            &canonical_id,
            None,
        )
        .await
    }

    async fn authorize_template(
        &self,
        principal: &Principal,
        request_context: Option<&RequestContext>,
        template_id: Uuid,
    ) -> Result<(), AppError> {
        authorize_template_actions(
            &self.access_control,
            principal,
            request_context,
            template_id,
        )
        .await
    }

    async fn authorize_launch(
        &self,
        principal: &Principal,
        request_context: Option<&RequestContext>,
        spec: &LaunchSpec,
    ) -> Result<LaunchAuthorizationSnapshot, AppError> {
        let secret_env = authorize_prepared_launch(
            &self.pool,
            &self.access_control,
            &self.secrets,
            principal,
            request_context,
            spec,
        )
        .await?;
        let ssh_record_contexts = match &spec.inventory {
            InventorySelection::Native {
                ssh_record_id: Some(record_id),
                ..
            } => {
                let credential_user_id = match principal {
                    Principal::User { id } => Some(*id),
                    Principal::ServicePrincipal(_) => None,
                };
                self.connection
                    .authorize_ssh_record_delegation(
                        *record_id,
                        credential_user_id,
                        &RecordSshDelegation::for_launch(
                            &self.access_control,
                            principal,
                            request_context,
                        ),
                    )
                    .await?
            }
            _ => Vec::new(),
        };
        Ok(LaunchAuthorizationSnapshot {
            secret_env,
            ssh_record_contexts,
        })
    }

    async fn validate_schedule_owner(&self, user_id: Uuid) -> Result<(), AppError> {
        let user = self.users.get_by_id(user_id).await?;
        if !user.is_some_and(|user| user.id == user_id && user.is_active()) {
            return Err(AppError::Forbidden(
                "Schedule owner no longer exists or is not active".to_string(),
            ));
        }
        Ok(())
    }
}

fn service_principal_resource(id: Uuid) -> ResourceId {
    ResourceId {
        resource_type: ResourceType::ServicePrincipal,
        resource_id: id.to_string(),
    }
}

/// Authorize one prepared launch spec and return its secret snapshot.
///
/// The snapshot records `ENV -> {secret_id, key}` from the spec's UUID references,
/// never a mutable named-key alias. Delegation is explicit: every project launch
/// requires `ExecuteNative` on the job template (controller-side execution is
/// possible even with a managed inventory), managed targets additionally require
/// `Connect` and `DelegateCredentials` on each connection target, and record-backed
/// native/SCM transport requires `DelegateCredentials` on its config context.
pub(crate) async fn authorize_prepared_launch(
    pool: &PgPool,
    access_control: &AccessControlServiceType,
    secrets: &SqlxSecretRepository,
    principal: &Principal,
    request_context: Option<&RequestContext>,
    spec: &LaunchSpec,
) -> Result<Option<Value>, AppError> {
    authorize_delegation(pool, access_control, principal, request_context, spec).await?;

    let mut resolved = Vec::with_capacity(spec.options.secret_refs.len());
    for (env_name, secret_id) in &spec.options.secret_refs {
        // Execute does not authorize exporting a raw secret.
        require_launch_action(
            access_control,
            principal,
            request_context,
            Action::DelegateCredentials,
            ResourceType::SecretVariable,
            &secret_id.to_string(),
            None,
        )
        .await?;
        let binding = secrets
            .get_usage_binding(
                JOB_TEMPLATE_RUNTIME_ENV_CONSUMER_TYPE,
                spec.template_id,
                env_name,
            )
            .await?;
        let Some(binding) = binding else {
            return Err(AppError::Forbidden(format!(
                "runtime secret binding for env `{env_name}` was removed from the job template"
            )));
        };
        if !runtime_env_binding_matches(&binding, spec.template_id, env_name, *secret_id) {
            return Err(AppError::Forbidden(format!(
                "runtime secret binding for env `{env_name}` was revoked or retargeted"
            )));
        }
        require_service_principal_secret_binding(secrets, principal, *secret_id).await?;
        let entry = match secrets.get_variable_by_id(*secret_id).await {
            Ok(Some(secret)) => Ok(ResolvedDeclaredSecret {
                env_name: env_name.clone(),
                key: secret.key,
                secret_id: secret.id,
                is_protected: secret.is_protected,
            }),
            Ok(None) => Err(AppError::Validation(format!(
                "Playbook declares runtime secret (env {env_name}) that does not exist"
            ))),
            Err(error) => Err(error),
        };
        resolved.push(entry);
    }
    if resolved.is_empty() {
        return Ok(None);
    }

    let subject = principal_subject(principal);
    match request_context {
        Some(request_context) => {
            let policies = access_control
                .resolve_policies_for_request(request_context)
                .await?;
            let context = access_control.constraint_context_for_request(
                request_context,
                ResourceType::SecretVariable,
                None,
            )?;
            secret_env_authorization_snapshot(
                &policies,
                &context,
                &subject,
                resolved,
                |candidate| secret_use_pat_allows(request_context, candidate),
            )
        }
        None => {
            let policies = access_control
                .resolve_policies_for_principal(principal)
                .await?;
            let context = access_control.constraint_context_for_principal(
                principal,
                ResourceType::SecretVariable,
                None,
            )?;
            secret_env_authorization_snapshot(&policies, &context, &subject, resolved, |_| true)
        }
    }
}

async fn authorize_delegation(
    pool: &PgPool,
    access_control: &AccessControlServiceType,
    principal: &Principal,
    request_context: Option<&RequestContext>,
    spec: &LaunchSpec,
) -> Result<(), AppError> {
    authorize_template_actions(access_control, principal, request_context, spec.template_id)
        .await?;
    match &spec.inventory {
        InventorySelection::Native { ssh_record_id, .. } => {
            if matches!(principal, Principal::ServicePrincipal(_)) && !spec.targets.is_empty() {
                return Err(AppError::Forbidden(
                    "Native service-principal launches cannot carry managed run targets".into(),
                ));
            }
            if let Some(record_id) = ssh_record_id {
                // The record resolver authorizes the inherited chain separately.
                require_launch_action(
                    access_control,
                    principal,
                    request_context,
                    Action::DelegateCredentials,
                    ResourceType::ConfigContext,
                    &record_id.to_string(),
                    None,
                )
                .await?;
            }
        }
        InventorySelection::Managed { target_set_id } => {
            require_launch_action(
                access_control,
                principal,
                request_context,
                Action::Read,
                ResourceType::PlaybookTargetSet,
                &target_set_id.to_string(),
                None,
            )
            .await?;
            if spec.targets.is_empty() {
                return Err(AppError::Validation(
                    "Managed launch has no fixed targets".to_string(),
                ));
            }
        }
    }
    let target_ids = spec
        .targets
        .iter()
        .map(|target| {
            target.target_id.ok_or_else(|| {
                AppError::Validation("Launch target has no connection target".into())
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    let facets = resolve_connection_target_authorization_facets(pool, &target_ids).await?;
    for target_id in target_ids {
        let target_facets = facets.get(&target_id).ok_or_else(|| {
            AppError::NotFound("Launch connection target no longer exists".into())
        })?;
        authorize_managed_target(
            access_control,
            principal,
            request_context,
            target_id,
            target_facets,
        )
        .await?;
    }
    Ok(())
}

const TEMPLATE_LAUNCH_ACTIONS: [Action; 2] = [Action::Execute, Action::ExecuteNative];

async fn authorize_template_actions(
    access_control: &AccessControlServiceType,
    principal: &Principal,
    request_context: Option<&RequestContext>,
    template_id: Uuid,
) -> Result<(), AppError> {
    let template_id = template_id.to_string();
    for action in TEMPLATE_LAUNCH_ACTIONS {
        require_launch_action(
            access_control,
            principal,
            request_context,
            action,
            ResourceType::PlaybookJobTemplate,
            &template_id,
            None,
        )
        .await?;
    }
    Ok(())
}

/// The same target actions, attributes and PAT ceiling apply to precheck and launch.
pub(crate) async fn authorize_managed_target(
    access_control: &AccessControlServiceType,
    principal: &Principal,
    request_context: Option<&RequestContext>,
    target_id: Uuid,
    facets: &ConnectionTargetAuthorizationFacets,
) -> Result<(), AppError> {
    let resource_id = format!("connection_target:{target_id}");
    let attributes = crate::api::connection_authz_attributes::connection_target_authz_attributes(
        facets,
        Some("ssh"),
    );
    for action in [Action::Connect, Action::DelegateCredentials] {
        require_launch_action(
            access_control,
            principal,
            request_context,
            action,
            ResourceType::ConnectionTarget,
            &resource_id,
            Some(attributes.clone()),
        )
        .await?;
    }
    Ok(())
}

/// Whether a live usage binding still authorizes the stored runtime env.
///
/// The launch spec is immutable, but the template's env binding is not: a
/// removed or retargeted binding must revoke the stored reference even while the
/// old secret and the principal's grant still exist.
fn runtime_env_binding_matches(
    binding: &SecretUsageBinding,
    template_id: Uuid,
    env_name: &str,
    secret_id: Uuid,
) -> bool {
    binding.consumer_type == JOB_TEMPLATE_RUNTIME_ENV_CONSUMER_TYPE
        && binding.consumer_id == template_id
        && binding.field_key == env_name
        && binding.secret_id == secret_id
        && binding.owner_scope_type.as_str() == ResourceType::PlaybookJobTemplate.as_str()
        && binding.owner_scope_id == template_id
}

/// Whether the request's personal API token carries the required capability.
///
/// This is the canonical PAT ceiling, not a second permission model: it only
/// narrows what the authenticated user's live policies already allow.
fn request_context_action_allowed(
    request_context: &RequestContext,
    action: &Action,
    resource_type: &ResourceType,
    resource_id: &str,
) -> bool {
    AccessControlServiceType::api_token_scope_allows(
        request_context,
        action,
        resource_type,
        Some(resource_id),
    )
}

/// The status view asks one managed target the same two questions as a launch —
/// `connect` and `delegate_credentials` with the target's attributes and the
/// PAT ceiling — but both from the snapshot the template question used, at one
/// instant. One policy set and one context answer both actions, so a grant swap
/// or two disjoint time windows cannot authorize the read.
fn authorize_owned_status_target(
    access_control: &AccessControlServiceType,
    authority: &OwnedStatusAuthority,
    principal: &Principal,
    request_context: &RequestContext,
    target_id: Uuid,
    facets: &ConnectionTargetAuthorizationFacets,
) -> Result<(), AppError> {
    let Principal::User { id } = principal else {
        return Err(AppError::Forbidden(
            "request-scoped playbook launch requires the authenticated user principal".to_string(),
        ));
    };
    if request_context.user_id != Some(*id) {
        return Err(AppError::Forbidden(
            "playbook launch principal does not match the authenticated request user".to_string(),
        ));
    }
    let resource_id = format!("connection_target:{target_id}");
    let attributes = crate::api::connection_authz_attributes::connection_target_authz_attributes(
        facets,
        Some("ssh"),
    );
    let actions = [Action::Connect, Action::DelegateCredentials];
    for action in &actions {
        if !request_context_action_allowed(
            request_context,
            action,
            &ResourceType::ConnectionTarget,
            &resource_id,
        ) {
            return Err(token_ceiling_denied(
                action,
                &ResourceType::ConnectionTarget,
                &resource_id,
            ));
        }
    }
    let decisions = access_control.decide_owned_status_actions(
        authority,
        request_context,
        &actions,
        ResourceType::ConnectionTarget,
        Some(&resource_id),
        Some(attributes),
    )?;
    for (action, decision) in decisions {
        if decision != PolicyDecision::Allow {
            return Err(action_denied(
                &action,
                &ResourceType::ConnectionTarget,
                &resource_id,
            ));
        }
    }
    Ok(())
}

fn action_denied(action: &Action, resource_type: &ResourceType, resource_id: &str) -> AppError {
    AppError::Forbidden(format!(
        "playbook launch initiator lacks {} on {} {resource_id}",
        action.as_str(),
        resource_type.as_str()
    ))
}

fn token_ceiling_denied(
    action: &Action,
    resource_type: &ResourceType,
    resource_id: &str,
) -> AppError {
    AppError::Forbidden(format!(
        "playbook API token lacks {} on {} {resource_id}",
        action.as_str(),
        resource_type.as_str()
    ))
}

async fn require_launch_action(
    access_control: &AccessControlServiceType,
    principal: &Principal,
    request_context: Option<&RequestContext>,
    action: Action,
    resource_type: ResourceType,
    resource_id: &str,
    attributes: Option<HashMap<String, Value>>,
) -> Result<(), AppError> {
    match request_context {
        Some(request_context) => {
            let Principal::User { id } = principal else {
                return Err(AppError::Forbidden(
                    "request-scoped playbook launch requires the authenticated user principal"
                        .to_string(),
                ));
            };
            if request_context.user_id != Some(*id) {
                return Err(AppError::Forbidden(
                    "playbook launch principal does not match the authenticated request user"
                        .to_string(),
                ));
            }
            // `check_access_with_attributes` evaluates the user's live policies
            // but does not impose the PAT ceiling itself; both are required.
            if !request_context_action_allowed(
                request_context,
                &action,
                &resource_type,
                resource_id,
            ) {
                return Err(token_ceiling_denied(&action, &resource_type, resource_id));
            }
            let decision = access_control
                .check_access_with_attributes(
                    request_context,
                    action.clone(),
                    resource_type.clone(),
                    Some(resource_id),
                    attributes,
                )
                .await?;
            if decision != PolicyDecision::Allow {
                return Err(action_denied(&action, &resource_type, resource_id));
            }
        }
        None => {
            let metadata = access_control
                .check_access_for_principal(
                    principal,
                    action.clone(),
                    resource_type.clone(),
                    Some(resource_id),
                    attributes,
                )
                .await?;
            if metadata.decision != PolicyDecision::Allow {
                return Err(action_denied(&action, &resource_type, resource_id));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use piping_inventory_domain::shared::request_context::{ApiTokenScopeContext, RequestAuth};

    #[tokio::test]
    #[ignore = "requires disposable PostgreSQL, Redis and a test cipher key"]
    async fn runtime_secret_resolution_requires_current_policy_and_both_bindings()
    -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        use crate::contexts::connection_config::infrastructure::persistence::record_repository::{
            ConnConfRecordRepository, SqlxConnConfRecordRepository,
        };
        use crate::contexts::connection_config::{
            ConnConfAssignmentRepository, ResolveInput, SqlxConnConfAssignmentRepository,
            resolve_launch_accounts,
        };
        use crate::contexts::playbooks::domain::{LaunchOptions, ResolvedTarget};
        use piping_inventory_domain::access_control::infrastructure::persistence::{
            SqlxPolicyRepository, SqlxRoleRepository,
        };
        use piping_inventory_domain::secrets::application::SecretStore;
        use piping_inventory_domain::secrets::domain::SecretVariable;

        let uri = std::env::var("PIPING_RUNTIME_SECRET_TEST_DATABASE_URL")?;
        let url = url::Url::parse(&uri)?;
        if url.host_str() != Some("127.0.0.1") || !url.path().starts_with("/piping_secret_runtime_")
        {
            return Err("disposable loopback database required".into());
        }
        let pool = PgPool::connect(&uri).await?;
        sqlx::migrate!("./migrations").run(&pool).await?;
        let secrets = SqlxSecretRepository::new(pool.clone());
        let access = AccessControlServiceType::new(
            SqlxUserRepository::new(pool.clone()),
            SqlxRoleRepository::new(pool.clone()),
            SqlxPolicyRepository::new(pool.clone()),
        );
        let owner = Uuid::now_v7();
        let template = Uuid::now_v7();
        let secret = Uuid::now_v7();
        let policy = Uuid::now_v7();
        let key = format!("runtime-check-{secret}");
        sqlx::query(
            "INSERT INTO service_principal (id, name, slug, kind) VALUES ($1,$2,$2,'playbook')",
        )
        .bind(owner)
        .bind(format!("runtime-check-{owner}"))
        .execute(&pool)
        .await?;
        secrets
            .create_variable(SecretVariable {
                id: secret,
                key: key.clone(),
                is_masked: true,
                is_protected: false,
                kind: "named".into(),
                description: None,
                retire_with_field_usage: false,
            })
            .await?;
        let value = format!("inert-{}", Uuid::now_v7());
        DbSecretStore::new(pool.clone())
            .set_secret(secret, &value)
            .await?;
        sqlx::query("INSERT INTO rbac_policy (id,name,effect,actions,resource_types,subjects,resources,enabled) VALUES ($1,$2,'allow',$3,$4,$5,$6,true)")
            .bind(policy)
            .bind(format!("runtime-check-{policy}"))
            .bind(serde_json::json!([Action::Execute, Action::DelegateCredentials]))
            .bind(serde_json::json!([ResourceType::SecretVariable]))
            .bind(serde_json::json!([format!("service_principal:{owner}")]))
            .bind(serde_json::json!([secret.to_string()]))
            .execute(&pool)
            .await?;
        let principal = {
            let mut conn = pool.acquire().await?;
            load_service_principal_on_connection(&mut conn, owner, ServicePrincipalScope::Playbook)
                .await?
        };
        let template_binding = secrets
            .upsert_usage_binding(SecretUsageBinding {
                id: Uuid::now_v7(),
                consumer_type: JOB_TEMPLATE_RUNTIME_ENV_CONSUMER_TYPE.into(),
                consumer_id: template,
                field_key: "RUNTIME_VALUE".into(),
                owner_scope_type: ResourceType::PlaybookJobTemplate.as_str().into(),
                owner_scope_id: template,
                secret_id: secret,
            })
            .await?;
        let principal_binding = SecretUsageBinding {
            id: Uuid::now_v7(),
            consumer_type: SERVICE_PRINCIPAL_CREDENTIAL_CONSUMER_TYPE.into(),
            consumer_id: owner,
            field_key: "runtime-value".into(),
            owner_scope_type: ResourceType::ServicePrincipal.as_str().into(),
            owner_scope_id: owner,
            secret_id: secret,
        };
        let spec = LaunchSpec {
            catalog_capability: None,
            template_id: template,
            project_id: Uuid::now_v7(),
            revision_id: Uuid::now_v7(),
            tree_sha256: "0".repeat(64),
            execution_environment_id: Uuid::now_v7(),
            image: "test".into(),
            image_digest: format!("sha256:{}", "0".repeat(64)),
            workdir: ".".into(),
            playbook_paths: vec!["site.yml".into()],
            inventory: InventorySelection::Native {
                sources: vec!["inventory.yml".into()],
                ssh_record_id: None,
            },
            vars_schema: None,
            options: LaunchOptions {
                argv: Vec::new(),
                extra_vars: serde_json::json!({}),
                limit: None,
                env: BTreeMap::new(),
                secret_refs: BTreeMap::from([("RUNTIME_VALUE".into(), secret)]),
                timeout_seconds: 60,
            },
            targets: Vec::new(),
        };
        let declared = [("RUNTIME_VALUE", secret, key.as_str())];
        let resolve = |spec| {
            resolve_runtime_secret_env(&pool, &access, &secrets, &principal, spec, &declared)
        };
        assert!(matches!(resolve(&spec).await, Err(AppError::Forbidden(_))));
        secrets
            .upsert_usage_binding(principal_binding.clone())
            .await?;
        assert!(resolve(&spec).await?.get("RUNTIME_VALUE") == Some(&value));

        let record_id = Uuid::now_v7();
        sqlx::query("INSERT INTO connconf_record (id,name,description,protocol,enabled,params) VALUES ($1,$2,'','ssh',true,$3)")
            .bind(record_id)
            .bind(format!("runtime-check-{record_id}"))
            .bind(serde_json::json!({"credentials":{"username":"root","private_key":secret.to_string()}}))
            .execute(&pool).await?;
        let record = SqlxConnConfRecordRepository::new(pool.clone())
            .find(record_id)
            .await?
            .ok_or("missing record")?;
        let records = HashMap::from([(record_id, record)]);
        let keys = vec![(secret, record_id, "credentials.private_key".to_string())];
        let contexts = [record_id];
        let delegation =
            RecordSshDelegation::for_dispatch(&access, &principal, &contexts, &pool, &secrets);
        let context_policy = Uuid::now_v7();
        sqlx::query("INSERT INTO rbac_policy (id,name,effect,actions,resource_types,subjects,resources,enabled) VALUES ($1,$2,'allow',$3,$4,$5,$6,true)")
            .bind(context_policy).bind(format!("runtime-check-{context_policy}"))
            .bind(serde_json::json!([Action::DelegateCredentials]))
            .bind(serde_json::json!([ResourceType::ConfigContext]))
            .bind(serde_json::json!([format!("service_principal:{owner}")]))
            .bind(serde_json::json!([record_id.to_string()]))
            .execute(&pool).await?;
        let record_binding = SecretUsageBinding {
            id: Uuid::now_v7(),
            consumer_type: CONNECTION_CONFIG_RECORD_CONSUMER_TYPE.into(),
            consumer_id: record_id,
            field_key: "credentials.private_key".into(),
            owner_scope_type: "connection_config".into(),
            owner_scope_id: record_id,
            secret_id: secret,
        };
        assert!(
            delegation
                .materialize_record_keys(&records, &keys)
                .await
                .is_err()
        );
        secrets.upsert_usage_binding(record_binding.clone()).await?;
        let resolved = delegation.materialize_record_keys(&records, &keys).await?;
        assert!(resolved.as_deref() == Some(std::slice::from_ref(&value)));
        let mut personal = records.clone();
        personal
            .get_mut(&record_id)
            .ok_or("missing record")?
            .owner_user_id = Some(owner);
        assert!(
            delegation
                .materialize_record_keys(&personal, &keys)
                .await
                .is_err()
        );
        assert!(secrets.delete_usage_binding(principal_binding.id).await?);
        assert!(
            delegation
                .materialize_record_keys(&records, &keys)
                .await
                .is_err()
        );
        secrets.upsert_usage_binding(principal_binding).await?;
        assert!(secrets.delete_usage_binding(record_binding.id).await?);
        assert!(
            delegation
                .materialize_record_keys(&records, &keys)
                .await
                .is_err()
        );
        secrets.upsert_usage_binding(record_binding).await?;
        sqlx::query("UPDATE rbac_policy SET enabled = false WHERE id = $1")
            .bind(policy)
            .execute(&pool)
            .await?;
        assert!(
            delegation
                .materialize_record_keys(&records, &keys)
                .await
                .is_err()
        );
        sqlx::query("UPDATE rbac_policy SET enabled = true WHERE id = $1")
            .bind(policy)
            .execute(&pool)
            .await?;
        sqlx::query("UPDATE rbac_policy SET enabled = false WHERE id = $1")
            .bind(context_policy)
            .execute(&pool)
            .await?;
        assert!(
            delegation
                .materialize_record_keys(&records, &keys)
                .await
                .is_err()
        );
        sqlx::query("UPDATE rbac_policy SET enabled = true WHERE id = $1")
            .bind(context_policy)
            .execute(&pool)
            .await?;

        let Principal::ServicePrincipal(id) = &principal else {
            return Err("playbook service principal was not loaded".into());
        };
        let target = Uuid::now_v7();
        let mut tx = pool.begin().await?;
        use piping_inventory_domain::inventory::application::mutation_context::{
            InternalMutationOrigin, InventoryMutationContext,
        };
        use piping_inventory_domain::inventory::infrastructure::persistence::repositories::write_transaction;
        InventoryMutationContext::internal(InternalMutationOrigin::RestoreRun(Uuid::now_v7()))?
            .scope(write_transaction::initialize(&mut tx))
            .await?;
        sqlx::query("INSERT INTO virtualization_virtualmachine (id,custom_field_data,name,status,comments,description,interface_count,virtual_disk_count,serial,start_on_boot) VALUES ($1,'{}',$2,'active','','',0,0,'','')")
            .bind(target)
            .bind(format!("runtime-{target}"))
            .execute(&mut *tx)
            .await?;
        let interface = Uuid::now_v7();
        sqlx::query("INSERT INTO virtualization_vminterface (id,custom_field_data,virtual_machine_id,name,_name,enabled,description) VALUES ($1,'{}',$2,'eth0','eth0',true,'')")
            .bind(interface)
            .bind(target)
            .execute(&mut *tx)
            .await?;
        sqlx::query("INSERT INTO ipam_ipaddress (custom_field_data,address,status,dns_name,description,comments,assigned_object_id,assigned_object_type_id) VALUES ('{}','192.0.2.14'::inet,'active','','','',$1,(SELECT id FROM inventory_content_type WHERE app_label='virtualization' AND model='vminterface'))")
            .bind(interface)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        let target_policy = Uuid::now_v7();
        sqlx::query("INSERT INTO rbac_policy(id,name,effect,actions,resource_types,subjects,resources,enabled) VALUES ($1,$2,'allow',$3,$4,$5,$6,true)")
            .bind(target_policy)
            .bind(format!("runtime-{target_policy}"))
            .bind(serde_json::json!([Action::Connect, Action::DelegateCredentials]))
            .bind(serde_json::json!([ResourceType::ConnectionTarget]))
            .bind(serde_json::json!([format!("service_principal:{owner}")]))
            .bind(serde_json::json!([format!("connection_target:{target}")]))
            .execute(&pool)
            .await?;
        let gate = ManagedSshSecretGate {
            pool: &pool,
            access: &access,
            secrets: &secrets,
        };
        let references = [AttributedSecretReference {
            secret_id: secret,
            payload_path: "jump.0.credentials.private_key".into(),
            record_id,
            field_key: "credentials.private_key".into(),
        }];
        let hop_id = Uuid::now_v7();
        sqlx::query("INSERT INTO connconf_record (id,name,description,protocol,enabled,base_record_id,params) VALUES ($1,$2,'','ssh',true,$3,$4)")
            .bind(hop_id)
            .bind(format!("runtime-{hop_id}"))
            .bind(record_id)
            .bind(serde_json::json!({"host": "192.0.2.20"}))
            .execute(&pool)
            .await?;
        let endpoint = Uuid::now_v7();
        let default_root = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO connconf_record (id,name,protocol,base_record_id,params) \
             VALUES ($1,$2,'ssh',NULL,$3), ($4,$5,'ssh',$1,'{}')",
        )
        .bind(endpoint)
        .bind(format!("runtime-{endpoint}"))
        .bind(serde_json::json!({"host":"192.0.2.14"}))
        .bind(default_root)
        .bind(format!("runtime-{default_root}"))
        .execute(&pool)
        .await?;
        let assigned = Uuid::now_v7();
        sqlx::query("INSERT INTO connconf_record (id,name,protocol,base_record_id,params) VALUES ($1,$2,'ssh',$3,$4)")
            .bind(assigned)
            .bind(format!("runtime-{assigned}"))
            .bind(record_id)
            .bind(serde_json::json!({"jump":[{"connconf_record_id":hop_id}]}))
            .execute(&pool)
            .await?;
        sqlx::query(
            "INSERT INTO connconf_assignment(record_id,scope_type,scope_id) \
             VALUES ($1,'vm',$3),($2,'vm',$3)",
        )
        .bind(assigned)
        .bind(default_root)
        .bind(target)
        .execute(&pool)
        .await?;
        let grants = [assigned, record_id, hop_id, endpoint, default_root].map(|id| id.to_string());
        sqlx::query("UPDATE rbac_policy SET resources=$2 WHERE id=$1")
            .bind(context_policy)
            .bind(serde_json::json!(grants))
            .execute(&pool)
            .await?;
        let config = SqlxConnConfAssignmentRepository::new(pool.clone());
        let scopes = config
            .get_device_scopes(target)
            .await?
            .ok_or("managed target missing")?
            .to_scope_pairs();
        let assignments = config.list_for_scopes(&scopes).await?;
        let prepared = SqlxConnConfRecordRepository::new(pool.clone())
            .list_all()
            .await?;
        let accounts = resolve_launch_accounts(&ResolveInput {
            protocol: ConnConfProtocol::Ssh,
            device_scopes: &scopes,
            assignments: &assignments,
            records: &prepared,
        })?;
        let mut route = LaunchRouteEvidence::default();
        route.capture_account(
            accounts.first().ok_or("missing SSH launch account")?,
            &prepared,
        )?;
        route.records.push(
            prepared
                .iter()
                .find(|record| record.id == hop_id)
                .cloned()
                .ok_or("missing hop")?,
        );
        let resolve_managed =
            || gate.read_secret_values(*id, target, &ConnectionProtocol::Ssh, &route, &references);
        let resolved = resolve_managed().await?;
        assert!(resolved.get(&secret) == Some(&value));
        let mut settings = piping_inventory_domain::config::load_settings()?;
        settings.database.url = uri;
        settings.auth.local_enabled = false;
        settings.license.base_url.clear();
        let redis = redis::aio::ConnectionManager::new(redis::Client::open(std::env::var(
            "PIPING_REDIS__URL",
        )?)?)
        .await?;
        let state = super::super::AppState::build(Arc::new(settings), pool.clone(), redis).await?;
        let launch = || {
            state.services.connection.resolve_service_principal_ssh_execution_launch(
                Uuid::now_v7(),
                target,
                crate::contexts::connections::application::connection_service::ServicePrincipalLaunchAuthority {
                    principal: *id,
                    secret_gate: &gate,
                },
            )
        };
        let launched = launch().await?;
        assert_eq!(launched.endpoint_host, "192.0.2.14");
        assert_eq!(launched.proxy_payload["jump"][0]["host"], "192.0.2.20");
        assert!(
            launched
                .proxy_payload
                .pointer("/credentials/private_key")
                .and_then(Value::as_str)
                == Some(value.as_str())
        );
        assert!(
            launched
                .proxy_payload
                .pointer("/jump/0/credentials/private_key")
                .and_then(Value::as_str)
                == Some(value.as_str())
        );
        sqlx::query("UPDATE rbac_policy SET resources=$2 WHERE id=$1")
            .bind(context_policy)
            .bind(serde_json::json!([assigned, record_id, hop_id, endpoint]))
            .execute(&pool)
            .await?;
        assert!(matches!(
            resolve_managed().await,
            Err(AppError::Forbidden(message)) if message.contains("route record is no longer delegated")
        ));
        assert!(matches!(launch().await, Err(AppError::Forbidden(_))));
        sqlx::query("UPDATE rbac_policy SET resources=$2 WHERE id=$1")
            .bind(context_policy)
            .bind(serde_json::json!(grants))
            .execute(&pool)
            .await?;
        sqlx::query("UPDATE connconf_record SET enabled=false WHERE id=$1")
            .bind(hop_id)
            .execute(&pool)
            .await?;
        assert!(matches!(
            resolve_managed().await,
            Err(AppError::Forbidden(message)) if message.contains("route changed")
        ));
        sqlx::query("UPDATE connconf_record SET enabled=true WHERE id=$1")
            .bind(hop_id)
            .execute(&pool)
            .await?;
        let second_protocol: Uuid = sqlx::query_scalar(
            "INSERT INTO connconf_record (name,protocol,params) \
             VALUES ($1,'winrm','{}') RETURNING id",
        )
        .bind(format!("runtime-winrm-{target}"))
        .fetch_one(&pool)
        .await?;
        sqlx::query(
            "INSERT INTO connconf_assignment(record_id,scope_type,scope_id) VALUES ($1,'vm',$2)",
        )
        .bind(second_protocol)
        .bind(target)
        .execute(&pool)
        .await?;
        assert!(matches!(
            resolve_managed().await,
            Err(AppError::Forbidden(message)) if message.contains("route changed")
        ));
        sqlx::query(
            "UPDATE connconf_assignment SET enabled=false WHERE record_id=$1 AND scope_id=$2",
        )
        .bind(second_protocol)
        .bind(target)
        .execute(&pool)
        .await?;
        sqlx::query("UPDATE rbac_policy SET actions=$2 WHERE id=$1")
            .bind(target_policy)
            .bind(serde_json::json!([Action::Connect]))
            .execute(&pool)
            .await?;
        assert!(matches!(
            resolve_managed().await,
            Err(AppError::Forbidden(message)) if message.contains("target grant was revoked")
        ));

        let mut wrong_target = spec.clone();
        wrong_target.targets.push(ResolvedTarget {
            hostname: "missing.example.test".into(),
            target_id: Some(Uuid::now_v7()),
            source_id: None,
        });
        assert!(matches!(
            resolve(&wrong_target).await,
            Err(AppError::Forbidden(_))
        ));
        sqlx::query("UPDATE rbac_policy SET enabled = false WHERE id = $1")
            .bind(policy)
            .execute(&pool)
            .await?;
        assert!(matches!(resolve(&spec).await, Err(AppError::Forbidden(_))));
        sqlx::query("UPDATE rbac_policy SET enabled = true WHERE id = $1")
            .bind(policy)
            .execute(&pool)
            .await?;
        assert!(secrets.delete_usage_binding(template_binding.id).await?);
        assert!(matches!(resolve(&spec).await, Err(AppError::Forbidden(_))));
        secrets.upsert_usage_binding(template_binding).await?;
        sqlx::query("UPDATE service_principal SET status='revoked', revoked_at=now() WHERE id=$1")
            .bind(owner)
            .execute(&pool)
            .await?;
        assert!(
            delegation
                .materialize_record_keys(&records, &keys)
                .await
                .is_err()
        );
        assert!(matches!(resolve(&spec).await, Err(AppError::Forbidden(_))));
        Ok(())
    }

    #[test]
    fn exact_template_scopes_and_explicit_deny_follow_live_policy_evaluator() {
        use piping_inventory_domain::access_control::domain::{
            Policy, PolicyDecision, PolicyEffect, evaluate_policies_with_metadata,
        };
        let id = Uuid::new_v4();
        let resource = crate::contexts::playbooks::domain::template_resource_id(&id.to_string());
        let exact = format!("playbook_job_template:{id}");
        let mut context = pat_context(Uuid::new_v4(), "read", "playbook_job_template", &exact);
        for action in ["execute", "execute_native"] {
            context.api_token_scopes.push(ApiTokenScopeContext {
                action: action.into(),
                resource_type: "playbook_job_template".into(),
                resource_pattern: exact.clone(),
            });
        }
        let allow = Policy {
            id: Uuid::new_v4(),
            name: "allow".into(),
            description: None,
            effect: PolicyEffect::Allow,
            actions: vec![Action::Read, Action::Execute, Action::ExecuteNative],
            resource_types: vec![ResourceType::PlaybookJobTemplate],
            constraints: None,
            subjects: vec![],
            resources: vec![id.to_string()],
            enabled: true,
        };
        let evaluate = |policies: &[Policy], action: Action| {
            if !request_context_action_allowed(
                &context,
                &action,
                &ResourceType::PlaybookJobTemplate,
                &resource,
            ) {
                return PolicyDecision::Deny;
            }
            evaluate_policies_with_metadata(
                policies,
                action,
                ResourceType::PlaybookJobTemplate,
                Some(&resource),
                &serde_json::Value::Null,
            )
            .decision
        };
        for action in [Action::Read, Action::Execute, Action::ExecuteNative] {
            assert_eq!(
                evaluate(std::slice::from_ref(&allow), action),
                PolicyDecision::Allow
            );
        }
        let mut deny = allow.clone();
        deny.id = Uuid::new_v4();
        deny.effect = PolicyEffect::Deny;
        deny.actions = vec![Action::ExecuteNative];
        deny.resources = vec![exact];
        assert_eq!(
            evaluate(&[allow.clone(), deny], Action::ExecuteNative),
            PolicyDecision::Deny
        );
        assert_eq!(evaluate(&[allow], Action::Read), PolicyDecision::Allow);
    }

    fn pat_context(
        user_id: Uuid,
        action: &str,
        resource_type: &str,
        resource_pattern: &str,
    ) -> RequestContext {
        RequestContext::new(
            Some(user_id),
            "api_token".to_string(),
            None,
            Uuid::nil().to_string(),
            RequestAuth {
                api_token_scopes: vec![ApiTokenScopeContext {
                    action: action.to_string(),
                    resource_type: resource_type.to_string(),
                    resource_pattern: resource_pattern.to_string(),
                }],
                ..RequestAuth::default()
            },
        )
    }

    /// A PAT scoped only to template Execute must not inherit the owner's
    /// ExecuteNative/DelegateCredentials/Connect grants. The gate calls the
    /// canonical PAT ceiling for every action, not only for C3 secrets.
    #[test]
    fn pat_ceiling_denies_actions_outside_its_scopes() {
        let user_id = Uuid::from_u128(1);
        let template_id = Uuid::from_u128(2).to_string();
        let target_id = Uuid::from_u128(3).to_string();
        let context = pat_context(user_id, "execute", "playbook_job_template", &template_id);

        assert!(request_context_action_allowed(
            &context,
            &Action::Execute,
            &ResourceType::PlaybookJobTemplate,
            &template_id
        ));
        for (action, resource_type, resource_id) in [
            (
                Action::ExecuteNative,
                ResourceType::PlaybookJobTemplate,
                template_id.as_str(),
            ),
            (
                Action::DelegateCredentials,
                ResourceType::ConnectionTarget,
                target_id.as_str(),
            ),
            (
                Action::Connect,
                ResourceType::ConnectionTarget,
                target_id.as_str(),
            ),
            (
                Action::Read,
                ResourceType::PlaybookTargetSet,
                template_id.as_str(),
            ),
        ] {
            assert!(
                !request_context_action_allowed(&context, &action, &resource_type, resource_id),
                "PAT must not gain {action:?} on {resource_type:?} outside its scopes"
            );
        }
    }
}

#[cfg(test)]
mod binding_tests {
    use super::*;

    fn binding(template_id: Uuid, env_name: &str, secret_id: Uuid) -> SecretUsageBinding {
        SecretUsageBinding {
            id: Uuid::from_u128(9),
            consumer_type: JOB_TEMPLATE_RUNTIME_ENV_CONSUMER_TYPE.to_string(),
            consumer_id: template_id,
            field_key: env_name.to_string(),
            owner_scope_type: ResourceType::PlaybookJobTemplate.as_str().to_string(),
            owner_scope_id: template_id,
            secret_id,
        }
    }

    #[test]
    fn retargeted_or_revoked_runtime_env_binding_does_not_match() {
        let template_id = Uuid::from_u128(1);
        let env_name = "TOKEN";
        let secret_id = Uuid::from_u128(2);
        let good = binding(template_id, env_name, secret_id);
        assert!(runtime_env_binding_matches(
            &good,
            template_id,
            env_name,
            secret_id
        ));

        let mut retargeted = good.clone();
        retargeted.secret_id = Uuid::from_u128(3);
        assert!(
            !runtime_env_binding_matches(&retargeted, template_id, env_name, secret_id),
            "a binding retargeted to another secret must revoke the stored env"
        );

        let mut wrong_owner = good.clone();
        wrong_owner.owner_scope_id = Uuid::from_u128(4);
        assert!(
            !runtime_env_binding_matches(&wrong_owner, template_id, env_name, secret_id),
            "a binding owned by another template must not authorize this launch"
        );

        let mut wrong_scope = good;
        wrong_scope.owner_scope_type = "playbook_project".to_string();
        assert!(
            !runtime_env_binding_matches(&wrong_scope, template_id, env_name, secret_id),
            "a non-template owner scope must not authorize runtime env export"
        );
    }
}
