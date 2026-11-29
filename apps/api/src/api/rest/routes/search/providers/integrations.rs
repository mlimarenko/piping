//! Integrations adapter of the portal search provider port.
//!
//! Covers the configuration surfaces that own a record identity: webhook
//! subscriptions, sync providers, pull schedules, mapping configurations, proxy
//! nodes and named connection-config profiles. Each source keeps its own
//! capability gate and its own row scope, and only approved metadata is matched,
//! ranked or quoted:
//!
//! - A webhook is matched by its name and subscribed event types. The delivery
//!   URL, the signing secret, the conditions document and the last provider
//!   error are never read, so the list search's `target_url`/`last_error`
//!   predicate cannot leak into global results.
//! - A sync provider is matched by its name and type and opens the provider
//!   list. A pull schedule opens its own read-only detail by id, and a mapping
//!   configuration opens the exact version that matched, so neither hit is sent
//!   to a provider list that cannot contain it. The provider `config`, the
//!   principal identity and the mapping document stay out of search.
//! - A proxy node reuses the proxy-node list search parameter (`name`, `slug`)
//!   and never touches its connection URL.
//! - A connection-config profile is matched by its own `name`, `description` and
//!   `protocol` behind `Read ConfigContext`. Its `params` (host, port, URL,
//!   credential references), custom-field JSON, credential bindings and base
//!   profile stay out of the query, so search cannot admit or quote them.
//! - The two Custom Fields catalogs — definitions and choice sets — are the
//!   named inventory schema settings. Their gate is the catalog list's own
//!   collection-wide `READ INVENTORY` check, and the host-context definitions a
//!   scoped reader cannot see are masked with the list route's exclusion before
//!   the query. Only the identity each list displays is matched: definitions by
//!   `name`, `label` and `group_name`, choice sets by `name` and `description`.
//!   A definition's own description, default value and validation pattern, every
//!   choice value and every per-entity custom-field value stay out.
//!
//! The category is one envelope group with several sources, so the provider
//! merges them through the canonical record merge: each source returns its own
//! post-authorization count and selects `offset + limit` rows in the shared
//! label rank order, and the page offset is applied only after that merge.

use async_trait::async_trait;

use crate::api::permission_helpers::ensure_access;
use crate::api::rest::routes::custom_fields::inaccessible_host_definitions;
use crate::app::AppState;
use piping_inventory_domain::access_control::domain::{Action, ResourceType};
use crate::contexts::connection_config::SqlxConnConfRecordRepository;
use crate::contexts::connections::infrastructure::persistence::repositories::sqlx_connection_repository::SqlxConnectionRepository;
use piping_inventory_domain::custom_fields::infrastructure::persistence::repositories::custom_field_identity_search::{
    search_choice_set_identity, search_definition_identity,
};
use piping_inventory_domain::inventory::domain::search::SearchTerm;
use piping_inventory_domain::search::application::{SearchProvider, SearchProviderPage};
use piping_inventory_domain::search::domain::{
    RecordField, RecordSourcePage, SearchCategory, SearchDestination, SearchResult,
    ValidatedSearchQuery, merge_record_page, record_matches, record_result,
};
use piping_inventory_domain::shared::request_context::RequestContext;
use crate::contexts::sync::domain::MappingRef;
use crate::contexts::sync::infrastructure::persistence::repositories::mapping_configuration_repository::SqlxMappingConfigurationRepository;
use crate::contexts::sync::infrastructure::persistence::repositories::provider_repository::SqlxProviderRepository;
use crate::contexts::sync::infrastructure::persistence::repositories::sync_pull_schedule_repository::SqlxPullScheduleRepository;
use crate::contexts::sync::infrastructure::persistence::repositories::webhook_subscription_repository::SqlxWebhookSubscriptionRepository;
use piping_inventory_domain::errors::AppError;

const WEBHOOK_RECORD_TYPE: &str = "integrations.webhook";
const SYNC_PROVIDER_RECORD_TYPE: &str = "integrations.sync_provider";
const PULL_SCHEDULE_RECORD_TYPE: &str = "integrations.pull_schedule";
const MAPPING_CONFIG_RECORD_TYPE: &str = "integrations.mapping_config";
const PROXY_NODE_RECORD_TYPE: &str = "integrations.proxy_node";
const CONNECTION_CONFIG_RECORD_TYPE: &str = "integrations.connection_config";
const CUSTOM_FIELD_RECORD_TYPE: &str = "integrations.custom_field";
const CUSTOM_FIELD_CHOICE_SET_RECORD_TYPE: &str = "integrations.custom_field_choice_set";

const WEBHOOK_SECTION: &str = "integrations.webhooks";
const SYNC_SECTION: &str = "integrations.sync";
const MAPPING_SECTION: &str = "integrations.mappings";
const PULL_SCHEDULE_SECTION: &str = "integrations.pull-schedules";
const PROXY_SECTION: &str = "integrations.proxies";
const CONNECTION_CONFIG_SECTION: &str = "integrations.connection-configs";
const CUSTOM_FIELD_SECTION: &str = "integrations.custom-fields";
const CUSTOM_FIELD_CHOICE_SET_SECTION: &str = "integrations.custom-field-choice-sets";

pub(super) struct IntegrationsSearchProvider<'a> {
    state: &'a AppState,
    request_context: &'a RequestContext,
    /// Capability gates resolved once per request: `is_available` and `search`
    /// share them, so the caller's policies are evaluated a single time.
    access: tokio::sync::OnceCell<IntegrationsAccess>,
}

/// Which integration surfaces this caller may read.
///
/// The category is available when at least one gate allows it; an allowed
/// source contributes rows and its own count, and a denied source is skipped
/// entirely rather than searched and filtered afterwards.
#[derive(Debug, Clone, Copy, Default)]
struct IntegrationsAccess {
    webhooks: bool,
    sync: bool,
    proxy_nodes: bool,
    config_context: bool,
    custom_fields: bool,
}

impl IntegrationsAccess {
    fn any(self) -> bool {
        self.webhooks || self.sync || self.proxy_nodes || self.config_context || self.custom_fields
    }
}

impl<'a> IntegrationsSearchProvider<'a> {
    pub(super) fn new(state: &'a AppState, request_context: &'a RequestContext) -> Self {
        Self {
            state,
            request_context,
            access: tokio::sync::OnceCell::new(),
        }
    }

    async fn access(&self) -> Result<&IntegrationsAccess, AppError> {
        self.access
            .get_or_try_init(|| async {
                // The Custom Fields catalogs are gated by the same capability as
                // the sync surfaces: the collection-wide `READ INVENTORY` check
                // the catalog list routes apply. It is evaluated once and passed
                // to both; neither shares a row-scoped grant.
                let inventory_metadata =
                    read_access(self.state, self.request_context, ResourceType::Inventory).await?;
                Ok(IntegrationsAccess {
                    webhooks: read_access(self.state, self.request_context, ResourceType::Webhook)
                        .await?,
                    sync: inventory_metadata,
                    proxy_nodes: read_access(
                        self.state,
                        self.request_context,
                        ResourceType::ProxyNode,
                    )
                    .await?,
                    config_context: read_access(
                        self.state,
                        self.request_context,
                        ResourceType::ConfigContext,
                    )
                    .await?,
                    custom_fields: inventory_metadata,
                })
            })
            .await
    }
}

/// Resolves one collection-wide read capability.
///
/// A denial is "not available for this caller", not a failed provider: the
/// category is omitted or the source is skipped. Any other error stays an error
/// so a broken policy engine is never reported as an empty success.
async fn read_access(
    state: &AppState,
    request_context: &RequestContext,
    resource_type: ResourceType,
) -> Result<bool, AppError> {
    match ensure_access(state, request_context, Action::Read, resource_type).await {
        Ok(()) => Ok(true),
        Err(AppError::Forbidden(_)) => Ok(false),
        Err(error) => Err(error),
    }
}

#[async_trait]
impl SearchProvider for IntegrationsSearchProvider<'_> {
    fn category(&self) -> SearchCategory {
        SearchCategory::Integrations
    }

    async fn is_available(&self) -> Result<bool, AppError> {
        Ok(self.access().await?.any())
    }

    async fn search(&self, request: &ValidatedSearchQuery) -> Result<SearchProviderPage, AppError> {
        let access = *self.access().await?;
        if !request.has_terms() || !access.any() {
            return Ok(SearchProviderPage {
                items: Vec::new(),
                total: 0,
            });
        }

        let whole_query = request.query_text();
        let terms = request.terms();
        let search_terms = terms
            .iter()
            .map(|term| term.text().to_owned())
            .collect::<Vec<_>>();
        // Every source selects `offset + limit` rows so the merge cannot lose a
        // higher-ranked record that a smaller per-source bound kept out of sight.
        let bound = i64::from(request.limit()).saturating_add(i64::from(request.offset()));

        let mut sources = Vec::new();
        if access.webhooks {
            sources
                .push(webhook_source(self.state, whole_query, &search_terms, terms, bound).await?);
        }
        if access.sync {
            sources.push(
                sync_provider_source(self.state, whole_query, &search_terms, terms, bound).await?,
            );
            sources.push(
                pull_schedule_source(self.state, whole_query, &search_terms, terms, bound).await?,
            );
            sources.push(
                mapping_config_source(self.state, whole_query, &search_terms, terms, bound).await?,
            );
        }
        if access.proxy_nodes {
            sources.push(
                proxy_node_source(self.state, whole_query, &search_terms, terms, bound).await?,
            );
        }
        if access.config_context {
            sources.push(
                connection_config_source(self.state, whole_query, &search_terms, terms, bound)
                    .await?,
            );
        }
        if access.custom_fields {
            sources.push(
                custom_field_definition_source(
                    self.state,
                    self.request_context,
                    whole_query,
                    &search_terms,
                    terms,
                    bound,
                )
                .await?,
            );
            sources.push(
                custom_field_choice_set_source(
                    self.state,
                    whole_query,
                    &search_terms,
                    terms,
                    bound,
                )
                .await?,
            );
        }

        let (items, total) =
            merge_record_page(sources, whole_query, request.limit(), request.offset());
        Ok(SearchProviderPage { items, total })
    }
}

async fn webhook_source(
    state: &AppState,
    whole_query: &str,
    search_terms: &[String],
    terms: &[SearchTerm],
    bound: i64,
) -> Result<RecordSourcePage, AppError> {
    let repository = SqlxWebhookSubscriptionRepository::new(state.db_pool.clone());
    let (records, total) = repository
        .search_identity(whole_query, search_terms, bound)
        .await?;
    let items = records
        .into_iter()
        .map(|record| {
            let event_types = record.event_types.join(", ");
            let fields = [
                RecordField::labelled("name", "webhooks.fields.name", "Name", &record.name),
                RecordField::labelled(
                    "event_types",
                    "webhooks.fields.eventTypes",
                    "Event types",
                    &event_types,
                ),
            ];
            let matches = record_matches(&fields, whole_query, terms);
            let label = record.name;
            record_result(
                SearchCategory::Integrations,
                WEBHOOK_RECORD_TYPE,
                record.id.to_string(),
                label.clone(),
                SearchDestination::section(WEBHOOK_SECTION, Some(label)),
                matches,
            )
        })
        .collect::<Vec<SearchResult>>();
    Ok(RecordSourcePage { items, total })
}

async fn sync_provider_source(
    state: &AppState,
    whole_query: &str,
    search_terms: &[String],
    terms: &[SearchTerm],
    bound: i64,
) -> Result<RecordSourcePage, AppError> {
    let repository: &SqlxProviderRepository = &state.repositories.sync_providers;
    let (records, total) = repository
        .search_identity(whole_query, search_terms, bound)
        .await?;
    let items = records
        .into_iter()
        .map(|record| {
            let fields = [
                RecordField::labelled("name", "sources.columns.name", "Name", &record.name),
                RecordField::labelled(
                    "provider_type",
                    "sources.columns.providerType",
                    "Provider type",
                    &record.provider_type,
                ),
            ];
            let matches = record_matches(&fields, whole_query, terms);
            let label = record.name;
            record_result(
                SearchCategory::Integrations,
                SYNC_PROVIDER_RECORD_TYPE,
                record.id.to_string(),
                label.clone(),
                SearchDestination::section(SYNC_SECTION, Some(label)),
                matches,
            )
        })
        .collect::<Vec<SearchResult>>();
    Ok(RecordSourcePage { items, total })
}

async fn pull_schedule_source(
    state: &AppState,
    whole_query: &str,
    search_terms: &[String],
    terms: &[SearchTerm],
    bound: i64,
) -> Result<RecordSourcePage, AppError> {
    let repository = SqlxPullScheduleRepository::new(state.db_pool.clone());
    let (records, total) = repository
        .search_identity(whole_query, search_terms, bound)
        .await?;
    let items = records
        .into_iter()
        .map(|record| {
            let fields = [RecordField::labelled(
                "provider",
                "sources.columns.name",
                "Source",
                &record.provider_name,
            )];
            let matches = record_matches(&fields, whole_query, terms);
            // The schedule has no name column: its display identity is the
            // source it pulls from plus its schedule expression, which is the
            // same concatenation the repository ranks and orders by.
            let label = format!("{} {}", record.provider_name, record.cron_expression);
            record_result(
                SearchCategory::Integrations,
                PULL_SCHEDULE_RECORD_TYPE,
                record.id.to_string(),
                label.clone(),
                SearchDestination::section(PULL_SCHEDULE_SECTION, Some(record.id.to_string())),
                matches,
            )
        })
        .collect::<Vec<SearchResult>>();
    Ok(RecordSourcePage { items, total })
}

async fn mapping_config_source(
    state: &AppState,
    whole_query: &str,
    search_terms: &[String],
    terms: &[SearchTerm],
    bound: i64,
) -> Result<RecordSourcePage, AppError> {
    let repository: &SqlxMappingConfigurationRepository =
        &state.repositories.sync_mapping_configurations;
    let (records, total) = repository
        .search_identity(whole_query, search_terms, bound)
        .await?;
    let items = records
        .into_iter()
        .map(|record| {
            let fields = [RecordField::labelled(
                "name",
                "sync.mapping.nameColumn",
                "Name",
                &record.name,
            )];
            let matches = record_matches(&fields, whole_query, terms);
            let label = record.name;
            record_result(
                SearchCategory::Integrations,
                MAPPING_CONFIG_RECORD_TYPE,
                record.logical_id.to_string(),
                label.clone(),
                // The version that matched is the one the read-only route opens;
                // the logical id alone would point at an unrelated newest version.
                SearchDestination::section(
                    MAPPING_SECTION,
                    Some(MappingRef::new(record.logical_id, record.version_id).to_wire()),
                ),
                matches,
            )
        })
        .collect::<Vec<SearchResult>>();
    Ok(RecordSourcePage { items, total })
}

async fn proxy_node_source(
    state: &AppState,
    whole_query: &str,
    search_terms: &[String],
    terms: &[SearchTerm],
    bound: i64,
) -> Result<RecordSourcePage, AppError> {
    let repository: &SqlxConnectionRepository = &state.repositories.connections;
    let (records, total) = repository
        .search_proxy_nodes(whole_query, search_terms, bound)
        .await?;
    let items = records
        .into_iter()
        .map(|record| {
            let fields = [
                RecordField::labelled(
                    "name",
                    "connections.proxyNodes.columns.name",
                    "Name",
                    &record.name,
                ),
                RecordField::labelled(
                    "slug",
                    "connections.proxyNodes.columns.slug",
                    "Slug",
                    &record.slug,
                ),
            ];
            let matches = record_matches(&fields, whole_query, terms);
            let label = record.name;
            record_result(
                SearchCategory::Integrations,
                PROXY_NODE_RECORD_TYPE,
                record.id.to_string(),
                label.clone(),
                SearchDestination::section(PROXY_SECTION, Some(label)),
                matches,
            )
        })
        .collect::<Vec<SearchResult>>();
    Ok(RecordSourcePage { items, total })
}

/// Named connection-config profiles.
///
/// The records are found by their own `name`, `description` and `protocol`; the
/// record id is the destination focus, which the client resolves through its
/// existing connection-config detail route. `params`, custom-field JSON,
/// credential references and the base profile are never read here.
async fn connection_config_source(
    state: &AppState,
    whole_query: &str,
    search_terms: &[String],
    terms: &[SearchTerm],
    bound: i64,
) -> Result<RecordSourcePage, AppError> {
    let repository: &SqlxConnConfRecordRepository = &state.repositories.connconf_records;
    let (records, total) = repository
        .search_identity(whole_query, search_terms, bound)
        .await?;
    let items = records
        .into_iter()
        .map(|record| {
            let id = record.id.to_string();
            let fields = [
                RecordField::labelled(
                    "name",
                    "connectionConfig.records.columns.name",
                    "Name",
                    &record.name,
                ),
                RecordField::labelled(
                    "description",
                    "connectionConfig.records.columns.description",
                    "Description",
                    &record.description,
                ),
                RecordField::labelled(
                    "protocol",
                    "connectionConfig.records.columns.protocol",
                    "Protocol",
                    &record.protocol,
                ),
            ];
            let matches = record_matches(&fields, whole_query, terms);
            let label = record.name;
            record_result(
                SearchCategory::Integrations,
                CONNECTION_CONFIG_RECORD_TYPE,
                id.clone(),
                label,
                SearchDestination::section(CONNECTION_CONFIG_SECTION, Some(id)),
                matches,
            )
        })
        .collect::<Vec<SearchResult>>();
    Ok(RecordSourcePage { items, total })
}

/// Custom-field definitions: the named inventory schema catalog.
///
/// The caller's collection-wide `READ INVENTORY` capability is this catalog
/// list's own gate. Host-context definitions the caller cannot see are masked
/// with the list route's `inaccessible_host_definitions` helper *before* the
/// query, so a row-scoped Inventory grant can never become a catalog read. The
/// record is found by `name`, `label` and `group_name` — the columns the list
/// displays — and the destination seeds that list with the definition label.
/// The definition's own description, default value, validation pattern and
/// related-object filter are never selected, matched or quoted.
async fn custom_field_definition_source(
    state: &AppState,
    request_context: &RequestContext,
    whole_query: &str,
    search_terms: &[String],
    terms: &[SearchTerm],
    bound: i64,
) -> Result<RecordSourcePage, AppError> {
    let excluded = inaccessible_host_definitions(state, request_context, &[]).await?;
    let (records, total) =
        search_definition_identity(&state.db_pool, whole_query, search_terms, &excluded, bound)
            .await?;
    let items = records
        .into_iter()
        .map(|record| {
            let fields = [
                RecordField::labelled("name", "name", "Name", &record.name),
                RecordField::labelled(
                    "label",
                    "customFields.columns.field",
                    "Field",
                    &record.label,
                ),
                RecordField::labelled(
                    "group_name",
                    "customFields.columns.group",
                    "Group",
                    &record.group_name,
                ),
            ];
            let matches = record_matches(&fields, whole_query, terms);
            let label = record.label;
            record_result(
                SearchCategory::Integrations,
                CUSTOM_FIELD_RECORD_TYPE,
                record.id.to_string(),
                label.clone(),
                SearchDestination::section(CUSTOM_FIELD_SECTION, Some(label)),
                matches,
            )
        })
        .collect::<Vec<SearchResult>>();
    Ok(RecordSourcePage { items, total })
}

/// Custom-field choice sets: the named option catalogs behind select fields.
///
/// The read owner is the same collection-wide `READ INVENTORY` gate the
/// choice-set list applies; the catalog has no row-scoped visibility column. The
/// record is found by `name` and `description` — what the list displays — and
/// the destination seeds that list with the choice-set name. The choice values
/// (`extra_choices`) and the choice colors stay out of the query, so a term that
/// only occurs in a value cannot admit or quote the set.
async fn custom_field_choice_set_source(
    state: &AppState,
    whole_query: &str,
    search_terms: &[String],
    terms: &[SearchTerm],
    bound: i64,
) -> Result<RecordSourcePage, AppError> {
    let (records, total) =
        search_choice_set_identity(&state.db_pool, whole_query, search_terms, bound).await?;
    let items = records
        .into_iter()
        .map(|record| {
            let fields = [
                RecordField::labelled("name", "name", "Name", &record.name),
                RecordField::labelled(
                    "description",
                    "description",
                    "Description",
                    &record.description,
                ),
            ];
            let matches = record_matches(&fields, whole_query, terms);
            let label = record.name;
            record_result(
                SearchCategory::Integrations,
                CUSTOM_FIELD_CHOICE_SET_RECORD_TYPE,
                record.id.to_string(),
                label.clone(),
                SearchDestination::section(CUSTOM_FIELD_CHOICE_SET_SECTION, Some(label)),
                matches,
            )
        })
        .collect::<Vec<SearchResult>>();
    Ok(RecordSourcePage { items, total })
}
