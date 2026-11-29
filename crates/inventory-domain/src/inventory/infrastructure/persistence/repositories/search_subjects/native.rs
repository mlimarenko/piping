//! Native admin models that are nevertheless public inventory records.
//!
//! `users.owner` and `users.ownergroup` are registered in `CONTENT_TYPES`
//! (`domain/content_type.rs:135-137`) for label resolution, but their list
//! handlers serve real records with the coarse Inventory collection gate
//! (`api/rest/routes/inventory/native/owners.rs:203`,
//! `owner_groups.rs:113`). They carry no `InventoryTypePolicy`, so the typed
//! compiler has no row predicate for them
//! (`contexts/access_control/domain/visibility.rs:597-599`). Their access mode is
//! therefore `InventoryCollectionRead`: the search dataset queries them only
//! after the same canonical collection gate succeeds for the current
//! principal/token, and a rejection contributes no rows and no count.
//!
//! Neither owner list exposes a free-text `search` parameter; the subjects carry
//! the two columns both lists display (`OWNER_COLUMNS`,
//! `native/owner_repository.rs:9-22`; `OWNER_GROUP_COLUMNS`,
//! `native/owner_group_repository.rs:9-16`), with `name` as the identity.

use super::{SearchBuiltin, SearchSubjectDef, SearchSubjectExclusion, SubjectProjection, columns};
use crate::custom_fields::domain::ApplicabilitySqlSubject;

pub(super) const SUBJECTS: &[SearchSubjectDef] = &[
    SearchSubjectDef {
        token: "users.owner",
        table: "users_owner",
        applicability: ApplicabilitySqlSubject::Other,
        facets: &[],
        columns: columns("'users.owner'", "NULL::uuid", "NULL::uuid", "NULL::text"),
        builtins: &[
            SearchBuiltin::text("name", "t.name", None),
            SearchBuiltin::text("description", "t.description", None),
        ],
        projection: SubjectProjection::Plain,
    },
    SearchSubjectDef {
        token: "users.ownergroup",
        table: "users_ownergroup",
        applicability: ApplicabilitySqlSubject::Other,
        facets: &[],
        columns: columns(
            "'users.ownergroup'",
            "NULL::uuid",
            "NULL::uuid",
            "NULL::text",
        ),
        builtins: &[
            SearchBuiltin::text("name", "t.name", None),
            SearchBuiltin::text("description", "t.description", None),
        ],
        projection: SubjectProjection::Plain,
    },
];

pub(super) const EXCLUSIONS: &[SearchSubjectExclusion] = &[];
