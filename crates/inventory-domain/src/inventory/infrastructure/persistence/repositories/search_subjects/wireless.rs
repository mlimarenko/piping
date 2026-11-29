//! Wireless search subjects.
//!
//! The three wireless records share one list repository
//! (`apps/api/src/contexts/inventory/infrastructure/persistence/repositories/wireless.rs:260`),
//! which searches only the record's own label column: `t.name` for a wireless LAN
//! group, `t.ssid` for a wireless LAN and a wireless link. The list route's only
//! authorization is the coarse collection gate
//! (`apps/api/src/api/rest/routes/inventory/wireless.rs:191`), so `facets` stays
//! empty.
//!
//! `auth_psk` on a wireless LAN and on a wireless link is key material and is
//! never a search source; the list owner does not search it either.

use crate::custom_fields::domain::ApplicabilitySqlSubject;

use super::{SearchBuiltin, SearchSubjectDef, SearchSubjectExclusion, SubjectProjection, columns};

pub(super) const SUBJECTS: &[SearchSubjectDef] = &[
    SearchSubjectDef {
        token: "wireless.wirelesslangroup",
        table: "wireless_wirelesslangroup",
        applicability: ApplicabilitySqlSubject::Other,
        facets: &[],
        columns: columns(
            "'wireless.wirelesslangroup'",
            "NULL::uuid",
            "NULL::uuid",
            "NULL::text",
        ),
        builtins: &[SearchBuiltin::text("name", "t.name", None)],
        projection: SubjectProjection::Plain,
    },
    SearchSubjectDef {
        token: "wireless.wirelesslan",
        table: "wireless_wirelesslan",
        applicability: ApplicabilitySqlSubject::Other,
        facets: &[],
        columns: columns(
            "'wireless.wirelesslan'",
            "t.tenant_id",
            "NULL::uuid",
            "t.status",
        ),
        builtins: &[SearchBuiltin::text("ssid", "t.ssid", Some("SSID"))],
        projection: SubjectProjection::Plain,
    },
    SearchSubjectDef {
        token: "wireless.wirelesslink",
        table: "wireless_wirelesslink",
        applicability: ApplicabilitySqlSubject::Other,
        facets: &[],
        columns: columns(
            "'wireless.wirelesslink'",
            "t.tenant_id",
            "NULL::uuid",
            "t.status",
        ),
        builtins: &[SearchBuiltin::text("ssid", "t.ssid", Some("SSID"))],
        projection: SubjectProjection::Plain,
    },
];

pub(super) const EXCLUSIONS: &[SearchSubjectExclusion] = &[];
