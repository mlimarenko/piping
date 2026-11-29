use async_trait::async_trait;
use chrono::{DateTime, Utc};
use sqlx::{Postgres, QueryBuilder, Transaction};
use uuid::Uuid;

pub use crate::access_control::application::ports::{
    UserApiTokenListFilter, UserApiTokenRepository,
};
use crate::access_control::domain::{
    AuthSession, CredentialExpectation, Group, OidcSettings, Policy, PolicyEffect, Role,
    RoleAssignment, SessionAuthentication, User, UserCredential,
};
use crate::errors::AppError;
use crate::shared::list_query::{ListColumn, SortSpec, WhereState};

pub const USER_COLUMNS: &[ListColumn] = &[
    ListColumn::sortable("username", "username", "access.users.username"),
    ListColumn::sortable("email", "email", "access.users.email"),
    ListColumn::enum_filter("status", "status", "status", "access.users.status"),
    ListColumn::sortable(
        "roles",
        "(SELECT COALESCE(string_agg(r.name, ',' ORDER BY r.name), '') FROM rbac_role_assignment ra JOIN rbac_role r ON r.id = ra.role_id WHERE ra.user_id = identity_user.id)",
        "access.users.roles",
    ),
    ListColumn::enum_filter(
        "auth_source",
        "auth_source",
        "auth_source",
        "access.users.auth_source",
    ),
];

pub const ROLE_COLUMNS: &[ListColumn] = &[
    ListColumn::sortable("name", "name", "access.roles.name"),
    ListColumn::sortable("description", "description", "access.roles.description"),
    ListColumn::sortable(
        "policyCount",
        "(SELECT COUNT(*) FROM rbac_policy p WHERE p.subjects ? ('role:' || rbac_role.id::text))",
        "access.roles.policy_count",
    ),
];

pub const GROUP_COLUMNS: &[ListColumn] = &[
    ListColumn::sortable("name", "name", "access.groups.name"),
    ListColumn::sortable("external_id", "external_id", "access.groups.external_id"),
    ListColumn::sortable(
        "assignments",
        "(SELECT COUNT(*) FROM rbac_role_assignment ra WHERE ra.group_id = identity_group.id)",
        "access.groups.assignments",
    ),
];

pub const ROLE_ASSIGNMENT_COLUMNS: &[ListColumn] = &[
    ListColumn::sortable("created", "ra.id", "access.assignments.created"),
    ListColumn::fk_filter(
        "role",
        "r.name",
        "role_id",
        "ra.role_id",
        "access.roles",
        "access.assignments.role",
    ),
    ListColumn::sortable(
        "subject",
        "COALESCE(u.username, g.name)",
        "access.assignments.subject",
    ),
    ListColumn::fk_filter(
        "role_id",
        "ra.role_id",
        "role_id",
        "ra.role_id",
        "access.roles",
        "access.assignments.role_id",
    ),
    ListColumn::fk_filter(
        "user_id",
        "ra.user_id",
        "user_id",
        "ra.user_id",
        "access.users",
        "access.assignments.user_id",
    ),
    ListColumn::fk_filter(
        "group_id",
        "ra.group_id",
        "group_id",
        "ra.group_id",
        "access.groups",
        "access.assignments.group_id",
    ),
    ListColumn::enum_filter_with_param(
        "type",
        "CASE WHEN ra.user_id IS NULL THEN 'group' ELSE 'user' END",
        "subject_type",
        "CASE WHEN ra.user_id IS NULL THEN 'group' ELSE 'user' END",
        "access.assignments.type",
    ),
];

pub const POLICY_COLUMNS: &[ListColumn] = &[
    ListColumn::sortable("name", "name", "access.policies.name"),
    ListColumn::enum_filter("effect", "effect", "effect", "access.policies.effect"),
    ListColumn::enum_filter("enabled", "enabled", "enabled", "access.policies.enabled"),
    ListColumn::sortable("subjects", "subjects::text", "access.policies.subjects"),
    ListColumn::sortable("policy_actions", "actions::text", "access.policies.actions"),
    ListColumn::sortable("scopes", "resources::text", "access.policies.scopes"),
];

/// Columns of one access identity that portal search may match, in display
/// order. Each list is the complete searchable projection of its record type:
/// canonical human identity only. A password hash, credential material, an
/// external provider id or an internal uuid is never listed here, so it can
/// neither widen a match nor appear in a result snippet.
pub const USER_SEARCH_COLUMNS: &[&str] = &["username", "email"];
pub const GROUP_SEARCH_COLUMNS: &[&str] = &["name"];
pub const ROLE_SEARCH_COLUMNS: &[&str] = &["name"];
pub const POLICY_SEARCH_COLUMNS: &[&str] = &["name"];
/// Role assignment identity: the assigned role and the subject's display name
/// (a user's username or a group's name). The subject's email is deliberately
/// absent: the assignment list exposes that an email matches but never its
/// value, and a caller with role-read but not user-read must not gain it.
pub const ROLE_ASSIGNMENT_SEARCH_COLUMNS: &[&str] = &["r.name", "u.username", "g.name"];

/// Ordered rows of one portal-search source and the count of the same
/// predicate. `total` is the count after the caller's authorization gate, which
/// runs before this query.
#[derive(Debug, Clone)]
pub struct AccessIdentityPage<T> {
    pub items: Vec<T>,
    pub total: i64,
}

/// Appends the bounded identity-search `WHERE` predicate of one source.
///
/// Every term must occur in at least one approved column, which is the
/// inventory dataset's "all terms match" rule, so the SQL candidate set agrees
/// with the shared record match classifier in `search::domain::record`. Terms
/// arrive already split into alphanumeric atoms by the search request owner, so
/// they carry no `LIKE` metacharacter. An empty term list emits `FALSE`: a blank
/// query can never list a table, and a caller that means "no filter" must not
/// call this helper.
pub fn push_identity_terms(
    builder: &mut QueryBuilder<Postgres>,
    where_state: &mut WhereState,
    columns: &[&'static str],
    terms: &[&str],
) {
    where_state.and(builder);
    if terms.is_empty() || columns.is_empty() {
        builder.push("FALSE");
        return;
    }
    builder.push("(");
    for (term_index, term) in terms.iter().enumerate() {
        if term_index > 0 {
            builder.push(" AND ");
        }
        builder.push("(");
        for (column_index, column) in columns.iter().enumerate() {
            if column_index > 0 {
                builder.push(" OR ");
            }
            builder.push(*column);
            builder.push(" ILIKE ");
            builder.push_bind(format!("%{term}%"));
        }
        builder.push(")");
    }
    builder.push(")");
}

/// List parameters for users: free-text search, multi-value `status` /
/// `auth_source` IN filters, and an allowlisted sort directive.
#[derive(Debug, Clone, Default)]
pub struct UserListFilter {
    /// Pre-trimmed ILIKE pattern over username/email; empty means "no filter".
    pub search: Option<String>,
    /// Multi-value `status` IN filter (matches any).
    pub status: Vec<String>,
    /// Multi-value `auth_source` IN filter (matches any).
    pub auth_source: Vec<String>,
    pub sort: Option<SortSpec>,
}

/// List parameters shared by groups and roles: free-text search plus an
/// allowlisted sort directive.
#[derive(Debug, Clone, Default)]
pub struct NamedListFilter {
    /// Pre-trimmed ILIKE pattern over the primary name column; empty means "no filter".
    pub search: Option<String>,
    pub sort: Option<SortSpec>,
}

#[derive(Debug, Clone, Default)]
pub struct PolicyFilter {
    pub name: Option<String>,
    /// Multi-value `effect` IN filter (matches any).
    pub effect: Vec<PolicyEffect>,
    /// Multi-value `enabled` IN filter (matches any).
    pub enabled: Vec<bool>,
    pub sort: Option<SortSpec>,
}

#[derive(Debug, Clone, Default)]
pub struct RoleAssignmentFilter {
    /// Multi-value `role_id` IN filter (matches any).
    pub role_id: Vec<Uuid>,
    /// Multi-value `user_id` IN filter (matches any).
    pub user_id: Vec<Uuid>,
    /// Multi-value `group_id` IN filter (matches any).
    pub group_id: Vec<Uuid>,
    /// Multi-value subject type filter: user, group.
    pub subject_type: Vec<String>,
    /// Free-text ILIKE filter over role name + subject (user username/email,
    /// group name). Pre-trimmed; empty means "no filter".
    pub search: Option<String>,
    pub sort: Option<SortSpec>,
}

use crate::audit::domain::AuditEvent;
use crate::shared::pagination::PageResult;

#[async_trait]
pub trait UserRepository: Send + Sync {
    async fn get_by_id(&self, user_id: Uuid) -> Result<Option<User>, AppError>;
    async fn get_by_username_or_email(&self, identifier: &str) -> Result<Option<User>, AppError>;
    async fn get_by_external_id(&self, external_id: &str) -> Result<Option<User>, AppError>;
    async fn list_users(&self) -> Result<Vec<User>, AppError>;
    async fn list_users_page(
        &self,
        filter: UserListFilter,
        limit: u32,
        offset: u32,
    ) -> Result<PageResult<User>, AppError>;
    async fn create_user(&self, user: User) -> Result<User, AppError>;
    async fn update_user(&self, user: User) -> Result<User, AppError>;
    async fn delete_user(&self, user_id: Uuid) -> Result<bool, AppError>;
    /// Resolve the `identity_group` rows whose `external_id` matches any of the
    /// supplied (already-normalized) OIDC claim values. Used by the canonical
    /// subject resolver to classify current-session OIDC claims as mapped or
    /// unmapped. Authorization grants do not come directly from claims; durable
    /// group membership is the RBAC source of truth.
    async fn list_groups_by_external_ids(
        &self,
        external_ids: &[String],
    ) -> Result<Vec<Group>, AppError>;
    /// List groups the user is a persisted member of.
    ///
    /// This is the authorization source of truth for group-derived RBAC grants.
    /// OIDC claims update these rows at login time; request-time authorization
    /// reads the durable membership so browser sessions and personal API tokens
    /// resolve the same user permissions.
    async fn list_groups_for_user(&self, user_id: Uuid) -> Result<Vec<Group>, AppError>;
    /// Replace the OIDC-managed persisted memberships for this user with the
    /// groups mapped from the current OIDC claims. Manual memberships are left
    /// untouched.
    async fn sync_oidc_group_memberships(
        &self,
        user_id: Uuid,
        oidc_group_ids: &[String],
    ) -> Result<(), AppError>;
}

#[async_trait]
pub trait GroupRepository: Send + Sync {
    async fn get_by_id(&self, group_id: Uuid) -> Result<Option<Group>, AppError>;
    async fn list_groups(&self) -> Result<Vec<Group>, AppError>;
    async fn list_groups_page(
        &self,
        filter: NamedListFilter,
        limit: u32,
        offset: u32,
    ) -> Result<PageResult<Group>, AppError>;
    async fn create_group(&self, group: Group) -> Result<Group, AppError>;
    async fn update_group(&self, group: Group) -> Result<Group, AppError>;
    async fn delete_group(&self, group_id: Uuid) -> Result<bool, AppError>;
}

#[async_trait]
pub trait UserCredentialRepository: Send + Sync {
    async fn get_by_user_id(&self, user_id: Uuid) -> Result<Option<UserCredential>, AppError>;
    /// Stores a new local password hash and retires every session opened under
    /// the previous password, inside the caller's transaction.
    ///
    /// The credential row is locked before the guard runs and stays locked until
    /// the caller commits, so a concurrent session issuance and this replacement
    /// cannot both succeed: the later of the two sees the other's committed row.
    /// `password_changed_at` is read from the clock after that lock, so it orders
    /// after every session that was already being issued.
    async fn replace_local_password_in_transaction(
        &self,
        transaction: &mut Transaction<'_, Postgres>,
        user_id: Uuid,
        password_hash: &str,
        expectation: CredentialExpectation<'_>,
    ) -> Result<UserCredential, AppError>;
}

#[async_trait]
pub trait AuthSessionRepository: Send + Sync {
    /// Inserts the session row and its mandatory audit event in one transaction.
    ///
    /// A local account's issuance is additionally bound to `authentication`: the
    /// stored credential is locked and compared with the receipt the password
    /// check produced. A replacement that committed first makes this fail
    /// without a session or success audit row; one that commits later sees and
    /// revokes the row this transaction inserted.
    async fn create_session(
        &self,
        session: AuthSession,
        audit_event: AuditEvent,
        authentication: SessionAuthentication,
    ) -> Result<AuthSession, AppError>;
    async fn get_session(&self, session_id: Uuid) -> Result<Option<AuthSession>, AppError>;
    /// Extends an active session and returns the row the database actually
    /// stores. `None` means the guarded update matched no active row: the
    /// session was revoked or expired between the read and the write, so the
    /// caller must not report a refresh.
    async fn extend_session(
        &self,
        session_id: Uuid,
        new_expires_at: DateTime<Utc>,
    ) -> Result<Option<AuthSession>, AppError>;
    async fn revoke_session(
        &self,
        session_id: Uuid,
        revoked_at: DateTime<Utc>,
    ) -> Result<(), AppError>;
}

#[async_trait]
pub trait RoleRepository: Send + Sync {
    async fn list_roles_for_user(&self, user_id: Uuid) -> Result<Vec<Role>, AppError>;
    async fn get_by_id(&self, role_id: Uuid) -> Result<Option<Role>, AppError>;
    async fn list_roles(&self) -> Result<Vec<Role>, AppError>;
    async fn list_roles_page(
        &self,
        filter: NamedListFilter,
        limit: u32,
        offset: u32,
    ) -> Result<PageResult<Role>, AppError>;
    async fn create_role(&self, role: Role) -> Result<Role, AppError>;
    async fn update_role(&self, role: Role) -> Result<Role, AppError>;
    async fn delete_role(&self, role_id: Uuid) -> Result<bool, AppError>;
}

#[async_trait]
pub trait RoleAssignmentRepository: Send + Sync {
    async fn list_assignments(&self) -> Result<Vec<RoleAssignment>, AppError>;
    async fn list_assignments_filtered(
        &self,
        filter: RoleAssignmentFilter,
    ) -> Result<Vec<RoleAssignment>, AppError>;
    async fn list_assignments_page(
        &self,
        filter: RoleAssignmentFilter,
        limit: u32,
        offset: u32,
    ) -> Result<PageResult<RoleAssignment>, AppError>;
    async fn create_assignment(
        &self,
        assignment: RoleAssignment,
    ) -> Result<RoleAssignment, AppError>;
    async fn delete_assignment(&self, assignment_id: Uuid) -> Result<bool, AppError>;
}

#[async_trait]
pub trait PolicyRepository: Send + Sync {
    async fn list_policies(&self, filter: PolicyFilter) -> Result<Vec<Policy>, AppError>;
    async fn list_policies_page(
        &self,
        filter: PolicyFilter,
        limit: u32,
        offset: u32,
    ) -> Result<PageResult<Policy>, AppError>;
    async fn get_policy(&self, policy_id: Uuid) -> Result<Option<Policy>, AppError>;
    async fn create_policy(&self, policy: Policy) -> Result<Policy, AppError>;
    async fn update_policy(&self, policy: Policy) -> Result<Policy, AppError>;
    async fn delete_policy(&self, policy_id: Uuid) -> Result<(), AppError>;
    async fn set_policy_enabled(&self, policy_id: Uuid, enabled: bool) -> Result<Policy, AppError>;
    async fn list_for_subjects(&self, subjects: &[String]) -> Result<Vec<Policy>, AppError>;
}

#[async_trait]
pub trait OidcSettingsRepository: Send + Sync {
    async fn get_settings(&self) -> Result<Option<OidcSettings>, AppError>;
    async fn upsert_settings(&self, settings: OidcSettings) -> Result<OidcSettings, AppError>;
}
