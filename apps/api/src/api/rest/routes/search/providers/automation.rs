//! Automation adapter of the portal search provider port.
//!
//! Covers the playbook configuration surfaces that own a record identity:
//! projects, job templates, schedules, execution environments, target sets,
//! named assignments, service principals and secret variable names, plus the
//! stable identifier of a run group or run. Each source keeps its own read gate
//! and asks its own list owner for a bounded, ranked window:
//!
//! - The playbook owners match the record's display name only. Project files,
//!   job templates' payloads, schedule overrides, console output, events and
//!   artifacts are never read, matched or quoted.
//! - A service principal is matched by its name and its operator description;
//!   tokens, client secrets and credential material are never searchable.
//! - A run group or a run is matched by its stable identifier only and labelled
//!   with the project it belongs to, so searching a project or a status does not
//!   pull run history into the page.
//! - A secret variable contributes its key alone. The value, the `has_value`
//!   flag, the store row and the usage bindings stay out of search.
//! - An unnamed assignment has no identity to display, so the owner excludes it
//!   rather than inventing a label from its scope.
//!
//! The category is one envelope group with several sources, so the provider
//! merges them through the canonical record merge: each source returns its own
//! post-authorization count and selects `offset + limit` rows in the shared
//! label rank order, and the page offset is applied only after that merge.

use async_trait::async_trait;

use crate::api::permission_helpers::ensure_access;
use crate::app::AppState;
use crate::contexts::playbooks::infrastructure::persistence::{
    PlaybookIdentitySearch, PlaybookIdentitySearchItem,
};
use piping_inventory_domain::access_control::domain::{Action, ResourceType};
use piping_inventory_domain::errors::AppError;
use piping_inventory_domain::inventory::domain::search::SearchTerm;
use piping_inventory_domain::search::application::{SearchProvider, SearchProviderPage};
use piping_inventory_domain::search::domain::{
    RecordField, RecordSourcePage, SearchCategory, SearchDestination, SearchResult,
    ValidatedSearchQuery, merge_record_page, record_matches, record_result,
};
use piping_inventory_domain::secrets::infrastructure::NamedSecretIdentitySearch;
use piping_inventory_domain::shared::request_context::RequestContext;

const PROJECT_RECORD_TYPE: &str = "automation.project";
const JOB_TEMPLATE_RECORD_TYPE: &str = "automation.job_template";
const SCHEDULE_RECORD_TYPE: &str = "automation.schedule";
const EXECUTION_ENVIRONMENT_RECORD_TYPE: &str = "automation.execution_environment";
const TARGET_SET_RECORD_TYPE: &str = "automation.target_set";
const ASSIGNMENT_RECORD_TYPE: &str = "automation.assignment";
const SERVICE_PRINCIPAL_RECORD_TYPE: &str = "automation.service_principal";
const RUN_GROUP_RECORD_TYPE: &str = "automation.run_group";
const RUN_RECORD_TYPE: &str = "automation.run";
const SECRET_RECORD_TYPE: &str = "automation.secret";

const PROJECT_SECTION: &str = "automation.projects";
const JOB_SECTION: &str = "automation.jobs";
const SCHEDULE_SECTION: &str = "automation.schedules";
const ENVIRONMENT_SECTION: &str = "automation.environments";
const TARGET_SECTION: &str = "automation.targets";
const ASSIGNMENT_SECTION: &str = "automation.assignments";
const SERVICE_PRINCIPAL_SECTION: &str = "automation.service-principals";
const RUN_GROUP_SECTION: &str = "automation.run-groups";
const RUN_SECTION: &str = "automation.runs";
const SECRET_SECTION: &str = "automation.secrets";

pub(super) struct AutomationSearchProvider<'a> {
    state: &'a AppState,
    request_context: &'a RequestContext,
    /// Read gates resolved once per request: `is_available` and `search` share
    /// them, so the caller's policies are evaluated a single time.
    access: tokio::sync::OnceCell<AutomationAccess>,
}

/// Which automation surfaces this caller may read.
///
/// The category is available when at least one gate allows it; an allowed
/// source contributes rows and its own count, and a denied source is skipped
/// entirely rather than searched and filtered afterwards.
#[derive(Debug, Clone, Copy, Default)]
struct AutomationAccess {
    projects: bool,
    job_templates: bool,
    schedules: bool,
    execution_environments: bool,
    target_sets: bool,
    assignments: bool,
    service_principals: bool,
    run_groups: bool,
    runs: bool,
    secrets: bool,
}

impl AutomationAccess {
    fn any(self) -> bool {
        self.projects
            || self.job_templates
            || self.schedules
            || self.execution_environments
            || self.target_sets
            || self.assignments
            || self.service_principals
            || self.run_groups
            || self.runs
            || self.secrets
    }
}

impl<'a> AutomationSearchProvider<'a> {
    pub(super) fn new(state: &'a AppState, request_context: &'a RequestContext) -> Self {
        Self {
            state,
            request_context,
            access: tokio::sync::OnceCell::new(),
        }
    }

    async fn access(&self) -> Result<&AutomationAccess, AppError> {
        self.access
            .get_or_try_init(|| async {
                Ok(AutomationAccess {
                    projects: read_access(
                        self.state,
                        self.request_context,
                        ResourceType::PlaybookProject,
                    )
                    .await?,
                    job_templates: read_access(
                        self.state,
                        self.request_context,
                        ResourceType::PlaybookJobTemplate,
                    )
                    .await?,
                    schedules: read_access(
                        self.state,
                        self.request_context,
                        ResourceType::PlaybookSchedule,
                    )
                    .await?,
                    execution_environments: read_access(
                        self.state,
                        self.request_context,
                        ResourceType::PlaybookExecutionEnvironment,
                    )
                    .await?,
                    target_sets: read_access(
                        self.state,
                        self.request_context,
                        ResourceType::PlaybookTargetSet,
                    )
                    .await?,
                    assignments: read_access(
                        self.state,
                        self.request_context,
                        ResourceType::PlaybookAssignment,
                    )
                    .await?,
                    service_principals: read_access(
                        self.state,
                        self.request_context,
                        ResourceType::ServicePrincipal,
                    )
                    .await?,
                    run_groups: read_access(
                        self.state,
                        self.request_context,
                        ResourceType::PlaybookRunGroup,
                    )
                    .await?,
                    runs: read_access(self.state, self.request_context, ResourceType::PlaybookRun)
                        .await?,
                    secrets: read_access(
                        self.state,
                        self.request_context,
                        ResourceType::SecretVariable,
                    )
                    .await?,
                })
            })
            .await
    }
}

/// Resolves one collection-wide read capability.
///
/// The canonical access-control entry applies the token scope before the
/// policies, so a token cannot search a domain it may not read. A denial means
/// "not available for this caller", not a failed provider: the category is
/// omitted or the source is skipped. Any other error stays an error, so a broken
/// policy engine is never reported as an empty success.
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
impl SearchProvider for AutomationSearchProvider<'_> {
    fn category(&self) -> SearchCategory {
        SearchCategory::Automation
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
        // Every source selects `offset + limit` rows so the merge cannot lose a
        // higher-ranked record that a smaller per-source bound kept out of sight.
        let fetch = i64::from(request.limit()).saturating_add(i64::from(request.offset()));
        let search = PlaybookIdentitySearch {
            whole_query: whole_query.to_owned(),
            terms: terms
                .iter()
                .map(|term| term.text().to_owned())
                .collect::<Vec<_>>(),
            fetch,
        };
        let playbooks = &self.state.services.playbooks;

        let mut sources = Vec::new();
        if access.projects {
            let (items, total) = playbooks.search_projects(&search).await?;
            sources.push(record_page(
                items,
                total,
                PROJECT_RECORD_TYPE,
                PROJECT_SECTION,
                whole_query,
                terms,
            ));
        }
        if access.job_templates {
            let (items, total) = playbooks.search_job_templates(&search).await?;
            sources.push(record_page(
                items,
                total,
                JOB_TEMPLATE_RECORD_TYPE,
                JOB_SECTION,
                whole_query,
                terms,
            ));
        }
        if access.schedules {
            let (items, total) = playbooks.search_schedules(&search).await?;
            sources.push(record_page(
                items,
                total,
                SCHEDULE_RECORD_TYPE,
                SCHEDULE_SECTION,
                whole_query,
                terms,
            ));
        }
        if access.execution_environments {
            let (items, total) = playbooks.search_execution_environments(&search).await?;
            sources.push(record_page(
                items,
                total,
                EXECUTION_ENVIRONMENT_RECORD_TYPE,
                ENVIRONMENT_SECTION,
                whole_query,
                terms,
            ));
        }
        if access.target_sets {
            let (items, total) = playbooks.search_target_sets(&search).await?;
            sources.push(record_page(
                items,
                total,
                TARGET_SET_RECORD_TYPE,
                TARGET_SECTION,
                whole_query,
                terms,
            ));
        }
        if access.assignments {
            let (items, total) = playbooks.search_assignments(&search).await?;
            sources.push(record_page(
                items,
                total,
                ASSIGNMENT_RECORD_TYPE,
                ASSIGNMENT_SECTION,
                whole_query,
                terms,
            ));
        }
        if access.service_principals {
            let (items, total) = playbooks.search_service_principals(&search).await?;
            sources.push(record_page(
                items,
                total,
                SERVICE_PRINCIPAL_RECORD_TYPE,
                SERVICE_PRINCIPAL_SECTION,
                whole_query,
                terms,
            ));
        }
        if access.run_groups {
            let (items, total) = playbooks.search_run_groups(&search).await?;
            sources.push(identifier_page(
                items,
                total,
                RUN_GROUP_RECORD_TYPE,
                RUN_GROUP_SECTION,
                whole_query,
                terms,
                IdentifierFocus::OwnId,
            ));
        }
        if access.runs {
            let (items, total) = playbooks.search_runs(&search).await?;
            sources.push(identifier_page(
                items,
                total,
                RUN_RECORD_TYPE,
                RUN_SECTION,
                whole_query,
                terms,
                IdentifierFocus::RunGroup,
            ));
        }
        if access.secrets {
            sources.push(secret_source(self.state, whole_query, terms, fetch).await?);
        }

        let (items, total) =
            merge_record_page(sources, whole_query, request.limit(), request.offset());
        Ok(SearchProviderPage { items, total })
    }
}

/// Maps one owner page of id/label rows into search results.
fn record_page(
    items: Vec<PlaybookIdentitySearchItem>,
    total: i64,
    record_type: &str,
    section: &str,
    whole_query: &str,
    terms: &[SearchTerm],
) -> RecordSourcePage {
    let items = items
        .into_iter()
        .map(|item| {
            let label = item.label;
            let fields = [RecordField::new("name", &label)];
            // Describe the hit before the label moves into the destination.
            let matches = record_matches(&fields, whole_query, terms);
            record_result(
                SearchCategory::Automation,
                record_type,
                item.id.to_string(),
                label.clone(),
                SearchDestination::section(section, Some(label)),
                matches,
            )
        })
        .collect::<Vec<SearchResult>>();
    RecordSourcePage { items, total }
}

/// How an identifier page derives its destination focus.
#[derive(Clone, Copy)]
enum IdentifierFocus {
    /// The record's own id (a run group).
    OwnId,
    /// The run's own `run_group_id`, which is the parent the run panel opens.
    RunGroup,
}

/// Runs and run groups: the display label is the short identifier, while the
/// destination needs a real parent. A run group opens by its own id; a run opens
/// its group through the run's own `run_group_id`, never a guessed parent and
/// never project text.
fn identifier_page(
    items: Vec<PlaybookIdentitySearchItem>,
    total: i64,
    record_type: &str,
    section: &str,
    whole_query: &str,
    terms: &[SearchTerm],
    focus: IdentifierFocus,
) -> RecordSourcePage {
    let items = items
        .into_iter()
        .map(|item| {
            let label = item.label;
            let destination_focus = match focus {
                IdentifierFocus::OwnId => Some(item.id.to_string()),
                IdentifierFocus::RunGroup => item.run_group_id.map(|id| id.to_string()),
            };
            let fields = [RecordField::new("name", &label)];
            let matches = record_matches(&fields, whole_query, terms);
            record_result(
                SearchCategory::Automation,
                record_type,
                item.id.to_string(),
                label,
                SearchDestination::section(section, destination_focus),
                matches,
            )
        })
        .collect::<Vec<SearchResult>>();
    RecordSourcePage { items, total }
}

/// Secret variable names visible to the caller.
///
/// The secrets owner returns the bounded identity page: only the key is selected
/// and matched, membership and count come from its own ranked query, and the
/// value in the store, the description and the usage bindings never enter the
/// statement. The provider only describes the hit.
async fn secret_source(
    state: &AppState,
    whole_query: &str,
    terms: &[SearchTerm],
    fetch: i64,
) -> Result<RecordSourcePage, AppError> {
    let search_terms = terms
        .iter()
        .map(|term| term.text().to_owned())
        .collect::<Vec<_>>();
    let (records, total) = state
        .repositories
        .secrets
        .search_named_identities(&NamedSecretIdentitySearch {
            whole_query,
            terms: &search_terms,
            fetch,
        })
        .await?;
    let items = records
        .into_iter()
        .map(|secret| {
            let key = secret.key;
            let fields = [RecordField::new("key", &key)];
            let matches = record_matches(&fields, whole_query, terms);
            record_result(
                SearchCategory::Automation,
                SECRET_RECORD_TYPE,
                secret.id.to_string(),
                key.clone(),
                SearchDestination::section(SECRET_SECTION, Some(key)),
                matches,
            )
        })
        .collect::<Vec<SearchResult>>();
    Ok(RecordSourcePage { items, total })
}
