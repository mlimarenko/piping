//! Portal-wide search contract: categories, typed identities, destinations and
//! the grouped response envelope.
//!
//! Identity is tagged. Inventory records keep the inventory `ObjectRef`, row
//! path and connection-target metadata they already had; every other domain
//! carries its own typed record identity and never reuses `ObjectRef`, whose
//! `object_type` is an inventory content-type token.
//!
//! `destination` is a semantic descriptor. The frontend route builders own the
//! URLs, so the server never returns an arbitrary link, credentials or a raw
//! provider payload.

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::inventory::domain::object_ref::ObjectRef;

/// Match metadata is owned by the inventory search dataset: Connections and the
/// inventory adapter already serialize this exact shape, so the portal contract
/// references it instead of forking a second match vocabulary.
pub type SearchMatch = crate::inventory::domain::search::InventorySearchMatch;

/// Portal domains that can contribute search results.
///
/// `Navigation` is reserved for the client-side provider built from the
/// canonical navigation and settings registries; the server never emits it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum SearchCategory {
    Inventory,
    Access,
    Integrations,
    Automation,
    Monitoring,
    Navigation,
}

impl SearchCategory {
    pub const ALL: [Self; 6] = [
        Self::Inventory,
        Self::Access,
        Self::Integrations,
        Self::Automation,
        Self::Monitoring,
        Self::Navigation,
    ];

    pub const fn token(self) -> &'static str {
        match self {
            Self::Inventory => "inventory",
            Self::Access => "access",
            Self::Integrations => "integrations",
            Self::Automation => "automation",
            Self::Monitoring => "monitoring",
            Self::Navigation => "navigation",
        }
    }

    /// Parses the canonical category token used in `GET /api/v1/search?categories=`.
    pub fn from_token(token: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|category| category.token() == token)
    }
}

/// Per-category outcome. `Unavailable` states a provider could not answer for
/// an authorized category; it never stands in for an empty successful search.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum SearchCategoryStatus {
    Ok,
    Unavailable,
}

/// Where the client should open one result.
///
/// `section` is a stable semantic key owned by a frontend route builder, never a
/// URL. `focus` is an optional within-destination filter term for list-only
/// records. `entity` is the canonical inventory content-type token for
/// [`SearchDestinationKind::InventoryResource`]; the record id stays in the
/// result identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum SearchDestinationKind {
    InventoryResource,
    Section,
    Page,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, utoipa::ToSchema)]
pub struct SearchDestination {
    pub kind: SearchDestinationKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entity: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub section: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub focus: Option<String>,
}

impl SearchDestination {
    pub fn inventory_resource(entity: impl Into<String>) -> Self {
        Self {
            kind: SearchDestinationKind::InventoryResource,
            entity: Some(entity.into()),
            section: None,
            focus: None,
        }
    }

    pub fn section(section: impl Into<String>, focus: Option<String>) -> Self {
        Self {
            kind: SearchDestinationKind::Section,
            entity: None,
            section: Some(section.into()),
            focus,
        }
    }

    pub fn page(page: impl Into<String>, focus: Option<String>) -> Self {
        Self {
            kind: SearchDestinationKind::Page,
            entity: None,
            section: Some(page.into()),
            focus,
        }
    }
}

/// Typed portal identity of one result.
///
/// `Record` is the non-inventory identity: `record_type` is a canonical
/// `domain.record` token owned by that domain (for example `access.user`), and
/// `record_id` is its stable opaque id. It is deliberately not an `ObjectRef`.
#[derive(Debug, Clone, Deserialize, Serialize, utoipa::ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SearchIdentity {
    Inventory {
        object: ObjectRef,
        path: Vec<ObjectRef>,
        connection_target_id: Option<Uuid>,
    },
    Record {
        record_type: String,
        record_id: String,
        label: String,
    },
}

#[derive(Debug, Clone, Deserialize, Serialize, utoipa::ToSchema)]
pub struct SearchResult {
    pub category: SearchCategory,
    pub identity: SearchIdentity,
    pub destination: SearchDestination,
    pub matches: Vec<SearchMatch>,
}

/// One category of the grouped envelope. `total` counts the provider's rows
/// after its permission filter; it is per category because each provider owns
/// its own ordered dataset and page.
#[derive(Debug, Clone, Deserialize, Serialize, utoipa::ToSchema)]
pub struct SearchCategoryResult {
    pub category: SearchCategory,
    pub status: SearchCategoryStatus,
    pub items: Vec<SearchResult>,
    pub total: i64,
}

impl SearchCategoryResult {
    pub fn ok(category: SearchCategory, items: Vec<SearchResult>, total: i64) -> Self {
        Self {
            category,
            status: SearchCategoryStatus::Ok,
            items,
            total,
        }
    }

    /// An explicit failed-provider state: no rows and no fabricated total.
    pub fn unavailable(category: SearchCategory) -> Self {
        Self {
            category,
            status: SearchCategoryStatus::Unavailable,
            items: Vec::new(),
            total: 0,
        }
    }
}

/// `GET /api/v1/search` response. Only categories this caller may read are
/// present; denied providers are omitted rather than reported as empty.
#[derive(Debug, Clone, Deserialize, Serialize, utoipa::ToSchema)]
pub struct SearchResponse {
    pub categories: Vec<SearchCategoryResult>,
    pub limit: u32,
    pub offset: u32,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn inventory_result() -> SearchResult {
        SearchResult {
            category: SearchCategory::Inventory,
            identity: SearchIdentity::Inventory {
                object: ObjectRef {
                    object_type: "dcim.device".into(),
                    object_id: Uuid::now_v7(),
                    label: Some("host01".into()),
                },
                path: vec![ObjectRef {
                    object_type: "dcim.site".into(),
                    object_id: Uuid::now_v7(),
                    label: Some("site-a".into()),
                }],
                connection_target_id: Some(Uuid::now_v7()),
            },
            destination: SearchDestination::inventory_resource("dcim.device"),
            matches: Vec::new(),
        }
    }

    #[test]
    fn envelope_freezes_the_tagged_identity_and_category_status_wire_shape() {
        let response = SearchResponse {
            categories: vec![
                SearchCategoryResult::ok(SearchCategory::Inventory, vec![inventory_result()], 1),
                SearchCategoryResult::unavailable(SearchCategory::Access),
            ],
            limit: 25,
            offset: 5,
        };
        let value = serde_json::to_value(&response).unwrap();
        assert_eq!(value["limit"], 25);
        assert_eq!(value["offset"], 5);
        let inventory = &value["categories"][0];
        assert_eq!(inventory["category"], "inventory");
        assert_eq!(inventory["status"], "ok");
        assert_eq!(inventory["total"], 1);
        let identity = &inventory["items"][0]["identity"];
        assert_eq!(identity["kind"], "inventory");
        assert_eq!(identity["object"]["object_type"], "dcim.device");
        assert!(
            identity["path"]
                .as_array()
                .is_some_and(|path| path.len() == 1)
        );
        assert!(identity["connection_target_id"].is_string());
        assert_eq!(
            inventory["items"][0]["destination"],
            serde_json::json!({"kind": "inventory_resource", "entity": "dcim.device"})
        );
        let unavailable = &value["categories"][1];
        assert_eq!(unavailable["category"], "access");
        assert_eq!(unavailable["status"], "unavailable");
        assert_eq!(unavailable["total"], 0);
        assert_eq!(unavailable["items"], serde_json::json!([]));
    }

    #[test]
    fn non_inventory_identity_is_a_record_and_never_an_inventory_object_ref() {
        let result = SearchResult {
            category: SearchCategory::Access,
            identity: SearchIdentity::Record {
                record_type: "access.user".into(),
                record_id: Uuid::now_v7().to_string(),
                label: "operator".into(),
            },
            destination: SearchDestination::section("access-control", Some("operator".into())),
            matches: Vec::new(),
        };
        let value = serde_json::to_value(result).unwrap();
        assert_eq!(value["identity"]["kind"], "record");
        assert_eq!(value["identity"]["record_type"], "access.user");
        assert_eq!(value["identity"]["label"], "operator");
        assert!(value["identity"].get("object").is_none());
        assert!(value["identity"].get("path").is_none());
        assert_eq!(value["destination"]["kind"], "section");
        assert_eq!(value["destination"]["section"], "access-control");
        assert_eq!(value["destination"]["focus"], "operator");
    }
}
