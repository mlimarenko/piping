//! Access-control adapter of the portal search provider port.
//!
//! It searches five access identities — users, groups, roles, role assignments
//! and policies — through the access-control repositories that already own the
//! SQL of their list surfaces. Authorization is the same canonical Read gate
//! each access list route uses, resolved once per request from the caller's
//! principal and token scope, so a denied source is dropped before it is queried
//! instead of being filtered afterwards. There is no admin bypass.
//!
//! Ranking, match classification and the merge are the shared record helpers;
//! this file owns only the five source reads, their identity fields and their
//! list-only destinations. Every destination names the access section the
//! frontend already owns, never a URL: users, groups, roles, grants and
//! policies are list surfaces, so a hit opens the matching list with the record
//! as its filter term.

use async_trait::async_trait;

use crate::api::permission_helpers::ensure_access;
use crate::app::AppState;
use piping_inventory_domain::access_control::domain::{Action, ResourceType};
use piping_inventory_domain::errors::AppError;
use piping_inventory_domain::search::application::{SearchProvider, SearchProviderPage};
use piping_inventory_domain::search::domain::{
    RecordField, RecordSourcePage, SearchCategory, SearchDestination, ValidatedSearchQuery,
    merge_record_page, record_matches, record_result,
};
use piping_inventory_domain::shared::request_context::RequestContext;

const USER_RECORD_TYPE: &str = "access.user";
const GROUP_RECORD_TYPE: &str = "access.group";
const ROLE_RECORD_TYPE: &str = "access.role";
const ROLE_ASSIGNMENT_RECORD_TYPE: &str = "access.role_assignment";
const POLICY_RECORD_TYPE: &str = "access.policy";

const USERS_SECTION: &str = "access.users";
const GROUPS_SECTION: &str = "access.groups";
const ROLES_SECTION: &str = "access.roles";
const GRANTS_SECTION: &str = "access.grants";
const POLICIES_SECTION: &str = "access.policies";

/// Which access sources this caller may read.
///
/// Users, groups and roles gate on their own Read capability; role assignments
/// gate on Role Read, and policies on Policy Read. `roles` therefore also
/// authorizes the assignment source, exactly like the assignment list route.
#[derive(Debug, Clone, Copy, Default)]
struct AccessGates {
    users: bool,
    groups: bool,
    roles: bool,
    policies: bool,
}

impl AccessGates {
    fn any(self) -> bool {
        self.users || self.groups || self.roles || self.policies
    }
}

pub(super) struct AccessSearchProvider<'a> {
    state: &'a AppState,
    request_context: &'a RequestContext,
    /// Resolved once per request: `is_available` and `search` share it, so the
    /// caller's policies and token scope are evaluated a single time.
    gates: tokio::sync::OnceCell<AccessGates>,
}

impl<'a> AccessSearchProvider<'a> {
    pub(super) fn new(state: &'a AppState, request_context: &'a RequestContext) -> Self {
        Self {
            state,
            request_context,
            gates: tokio::sync::OnceCell::new(),
        }
    }

    async fn gates(&self) -> Result<&AccessGates, AppError> {
        self.gates
            .get_or_try_init(|| async {
                Ok(AccessGates {
                    users: permitted(self.state, self.request_context, ResourceType::User).await?,
                    groups: permitted(self.state, self.request_context, ResourceType::Group)
                        .await?,
                    roles: permitted(self.state, self.request_context, ResourceType::Role).await?,
                    policies: permitted(self.state, self.request_context, ResourceType::Policy)
                        .await?,
                })
            })
            .await
    }
}

/// Resolve one canonical capability gate into a boolean.
///
/// Only a denial means "this source is not available to the caller". An
/// authentication failure or an evaluation error is the request's own outcome
/// and propagates, so it can never turn into a silently empty category. The
/// gate runs the same token-scope ceiling as the list route, so an API token or
/// a playbook job token cannot read past its own scope through search.
async fn permitted(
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
impl SearchProvider for AccessSearchProvider<'_> {
    fn category(&self) -> SearchCategory {
        SearchCategory::Access
    }

    async fn is_available(&self) -> Result<bool, AppError> {
        Ok(self.gates().await?.any())
    }

    async fn search(&self, request: &ValidatedSearchQuery) -> Result<SearchProviderPage, AppError> {
        // A blank query has no terms. Return no rows instead of listing five
        // access tables, before any source query runs.
        if !request.has_terms() {
            return Ok(SearchProviderPage {
                items: Vec::new(),
                total: 0,
            });
        }

        let term_text = request
            .terms()
            .iter()
            .map(|term| term.text())
            .collect::<Vec<_>>();
        // Each source returns the caller's whole window in the shared rank
        // order; `merge_record_page` applies the category offset after ranking,
        // so a source bounded to `limit` could hide a higher-ranked row.
        let row_bound = request.offset().saturating_add(request.limit());
        let gates = self.gates().await?;

        let mut sources = Vec::new();
        if gates.users {
            sources.push(user_source(self.state, request, &term_text, row_bound).await?);
        }
        if gates.groups {
            sources.push(group_source(self.state, request, &term_text, row_bound).await?);
        }
        if gates.roles {
            sources.push(role_source(self.state, request, &term_text, row_bound).await?);
            sources.push(assignment_source(self.state, request, &term_text, row_bound).await?);
        }
        if gates.policies {
            sources.push(policy_source(self.state, request, &term_text, row_bound).await?);
        }

        let (items, total) = merge_record_page(
            sources,
            request.query_text(),
            request.limit(),
            request.offset(),
        );
        Ok(SearchProviderPage { items, total })
    }
}

async fn user_source(
    state: &AppState,
    request: &ValidatedSearchQuery,
    term_text: &[&str],
    row_bound: u32,
) -> Result<RecordSourcePage, AppError> {
    let page = state
        .repositories
        .users
        .search_identities(term_text, request.query_text(), row_bound)
        .await?;
    let items = page
        .items
        .into_iter()
        .map(|user| {
            let label = user.username.clone();
            let fields = [
                RecordField::labelled(
                    "username",
                    "accessControl.users.username",
                    "Username",
                    user.username.as_str(),
                ),
                RecordField::labelled(
                    "email",
                    "accessControl.users.email",
                    "Email",
                    user.email.as_str(),
                ),
            ];
            record_result(
                SearchCategory::Access,
                USER_RECORD_TYPE,
                user.id.to_string(),
                label.clone(),
                SearchDestination::section(USERS_SECTION, Some(label)),
                record_matches(&fields, request.query_text(), request.terms()),
            )
        })
        .collect();
    Ok(RecordSourcePage {
        items,
        total: page.total,
    })
}

async fn group_source(
    state: &AppState,
    request: &ValidatedSearchQuery,
    term_text: &[&str],
    row_bound: u32,
) -> Result<RecordSourcePage, AppError> {
    let page = state
        .repositories
        .groups
        .search_identities(term_text, request.query_text(), row_bound)
        .await?;
    let items = page
        .items
        .into_iter()
        .map(|group| {
            let label = group.name.clone();
            let fields = [RecordField::labelled(
                "name",
                "accessControl.groups.groupName",
                "Name",
                group.name.as_str(),
            )];
            record_result(
                SearchCategory::Access,
                GROUP_RECORD_TYPE,
                group.id.to_string(),
                label.clone(),
                SearchDestination::section(GROUPS_SECTION, Some(label)),
                record_matches(&fields, request.query_text(), request.terms()),
            )
        })
        .collect();
    Ok(RecordSourcePage {
        items,
        total: page.total,
    })
}

async fn role_source(
    state: &AppState,
    request: &ValidatedSearchQuery,
    term_text: &[&str],
    row_bound: u32,
) -> Result<RecordSourcePage, AppError> {
    let page = state
        .repositories
        .roles
        .search_identities(term_text, request.query_text(), row_bound)
        .await?;
    let items = page
        .items
        .into_iter()
        .map(|role| {
            let label = role.name.clone();
            let fields = [RecordField::labelled(
                "name",
                "accessControl.roles.roleName",
                "Name",
                role.name.as_str(),
            )];
            record_result(
                SearchCategory::Access,
                ROLE_RECORD_TYPE,
                role.id.to_string(),
                label.clone(),
                SearchDestination::section(ROLES_SECTION, Some(label)),
                record_matches(&fields, request.query_text(), request.terms()),
            )
        })
        .collect();
    Ok(RecordSourcePage {
        items,
        total: page.total,
    })
}

async fn assignment_source(
    state: &AppState,
    request: &ValidatedSearchQuery,
    term_text: &[&str],
    row_bound: u32,
) -> Result<RecordSourcePage, AppError> {
    let page = state
        .repositories
        .role_assignments
        .search_identities(term_text, request.query_text(), row_bound)
        .await?;
    let items = page
        .items
        .into_iter()
        .map(|assignment| {
            // The grants list filters on one subject or role term and never on
            // the joined label, so the seed is the subject: the opened list is
            // guaranteed to contain this assignment instead of being empty.
            let focus = assignment.subject_name.clone();
            let fields = [
                RecordField::labelled(
                    "role",
                    "accessControl.grants.role",
                    "Role",
                    assignment.role_name.as_str(),
                ),
                RecordField::labelled(
                    "subject",
                    "accessControl.grants.subject",
                    "Subject",
                    assignment.subject_name.as_str(),
                ),
            ];
            record_result(
                SearchCategory::Access,
                ROLE_ASSIGNMENT_RECORD_TYPE,
                assignment.id.to_string(),
                assignment.label,
                SearchDestination::section(GRANTS_SECTION, Some(focus)),
                record_matches(&fields, request.query_text(), request.terms()),
            )
        })
        .collect();
    Ok(RecordSourcePage {
        items,
        total: page.total,
    })
}

async fn policy_source(
    state: &AppState,
    request: &ValidatedSearchQuery,
    term_text: &[&str],
    row_bound: u32,
) -> Result<RecordSourcePage, AppError> {
    let page = state
        .repositories
        .policies
        .search_identities(term_text, request.query_text(), row_bound)
        .await?;
    let items = page
        .items
        .into_iter()
        .map(|policy| {
            let label = policy.name.clone();
            let fields = [RecordField::labelled(
                "name",
                "",
                "Name",
                policy.name.as_str(),
            )];
            record_result(
                SearchCategory::Access,
                POLICY_RECORD_TYPE,
                policy.id.to_string(),
                label.clone(),
                SearchDestination::section(POLICIES_SECTION, Some(label)),
                record_matches(&fields, request.query_text(), request.terms()),
            )
        })
        .collect();
    Ok(RecordSourcePage {
        items,
        total: page.total,
    })
}
