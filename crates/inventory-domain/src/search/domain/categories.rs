//! One metadata owner for the read resource types each search category needs.
//!
//! The MCP surface derives three things from this table and nothing else:
//! whether a token may reach `search.query` at all (any-of), the same gate at
//! call time, and the advertised `delegated_categories` authority. Providers do
//! not read it: each category still authorizes its own records from the caller's
//! principal and token scope, and this table never grants a provider permission.
//!
//! Adding a record type to a provider therefore means adding its resource type
//! here, in one place, instead of editing a second scope array.

use super::result::SearchCategory;

/// One category with the read resource types that can reach it.
pub struct CategoryReadScopes {
    pub category: SearchCategory,
    pub read_resource_types: &'static [&'static str],
}

/// Canonical envelope order; `Navigation` is client-side and names no scope.
pub const CATEGORY_READ_SCOPES: &[CategoryReadScopes] = &[
    CategoryReadScopes {
        category: SearchCategory::Inventory,
        read_resource_types: &["inventory"],
    },
    CategoryReadScopes {
        category: SearchCategory::Access,
        read_resource_types: &["user", "group", "role", "policy"],
    },
    CategoryReadScopes {
        category: SearchCategory::Integrations,
        read_resource_types: &["webhook", "proxy_node", "inventory", "config_context"],
    },
    CategoryReadScopes {
        category: SearchCategory::Automation,
        read_resource_types: &[
            "playbook_project",
            "playbook_job_template",
            "playbook_schedule",
            "playbook_execution_environment",
            "playbook_target_set",
            "playbook_assignment",
            "service_principal",
            "playbook_run_group",
            "playbook_run",
            "secret_variable",
        ],
    },
    CategoryReadScopes {
        category: SearchCategory::Monitoring,
        read_resource_types: &["monitoring"],
    },
];

/// Read resource types of one category; empty for a category no server provider
/// serves.
pub fn category_read_scopes(category: SearchCategory) -> &'static [&'static str] {
    CATEGORY_READ_SCOPES
        .iter()
        .find(|entry| entry.category == category)
        .map_or(&[], |entry| entry.read_resource_types)
}

/// True when the token may read at least one resource any category serves.
pub fn any_category_scope(allows: impl Fn(&'static str) -> bool) -> bool {
    CATEGORY_READ_SCOPES
        .iter()
        .flat_map(|entry| entry.read_resource_types.iter())
        .copied()
        .any(allows)
}
