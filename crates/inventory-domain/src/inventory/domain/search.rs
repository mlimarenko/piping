//! Request and response types for inventory search.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use super::object_ref::ObjectRef;
use crate::access_control::domain::{Facet, VisibilityPredicate};
use crate::config::constants::{
    DEFAULT_PAGINATION_LIMIT, MAX_INVENTORY_SEARCH_FILTER_BYTES, MAX_INVENTORY_SEARCH_FILTERS,
    MAX_INVENTORY_SEARCH_LIMIT, MAX_INVENTORY_SEARCH_OFFSET, MAX_INVENTORY_SEARCH_QUERY_CHARS,
    MAX_INVENTORY_SEARCH_TERMS,
};
use crate::errors::AppError;
use crate::shared::list_query::ListValueType;

const INVALID_SEARCH: &str = "Invalid inventory search";

/// Canonical searchable scalar columns on a Site. SQL expressions are trusted
/// literals bound to the Site alias used by the inventory search repository.
pub const SITE_SCALAR_FIELDS: &[(&str, &str, ListValueType)] = &[
    ("name", "r.name", ListValueType::Text),
    ("slug", "r.slug", ListValueType::Text),
    ("description", "r.description", ListValueType::Text),
    ("status", "r.status", ListValueType::Text),
    ("facility", "r.facility", ListValueType::Text),
    ("latitude", "r.latitude", ListValueType::Decimal),
    ("longitude", "r.longitude", ListValueType::Decimal),
];

#[derive(Debug, Deserialize, utoipa::IntoParams)]
#[serde(deny_unknown_fields)]
#[into_params(parameter_in = Query)]
pub struct InventorySearchQuery {
    pub q: Option<String>,
    pub types: Option<String>,
    pub filters: Option<String>,
    pub limit: Option<u32>,
    pub offset: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchObjectType {
    Device,
    VirtualMachine,
    Site,
    IpAddress,
    Prefix,
    Tenant,
}

impl SearchObjectType {
    pub const ALL: [Self; 6] = [
        Self::Device,
        Self::VirtualMachine,
        Self::Site,
        Self::IpAddress,
        Self::Prefix,
        Self::Tenant,
    ];

    pub const fn token(self) -> &'static str {
        match self {
            Self::Device => "dcim.device",
            Self::VirtualMachine => "virtualization.virtualmachine",
            Self::Site => "dcim.site",
            Self::IpAddress => "ipam.ipaddress",
            Self::Prefix => "ipam.prefix",
            Self::Tenant => "tenancy.tenant",
        }
    }

    pub const fn facets(self) -> &'static [Facet] {
        match self {
            Self::Device | Self::VirtualMachine => {
                &[Facet::SiteId, Facet::RoleId, Facet::TenantId, Facet::Status]
            }
            Self::Site | Self::IpAddress | Self::Prefix => &[Facet::TenantId, Facet::Status],
            Self::Tenant => &[],
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum SearchFilterOperator {
    Eq,
    Neq,
    Lt,
    Lte,
    Gt,
    Gte,
    Contains,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InventorySearchFilter {
    pub field: String,
    pub op: SearchFilterOperator,
    pub value: Value,
}

#[derive(Debug, Clone)]
pub struct ValidatedInventorySearch {
    pub query: String,
    pub terms: Vec<SearchTerm>,
    /// Requested `app_label.model` tokens, deduplicated and shape-checked. The
    /// registry resolution happens in the inventory search execution entry, so
    /// the request type keeps no infrastructure dependency.
    pub types: Vec<String>,
    pub filters: Vec<InventorySearchFilter>,
    pub limit: u32,
    pub offset: u32,
}

#[derive(Debug, Clone)]
pub struct SearchText {
    pub query: String,
    pub terms: Vec<SearchTerm>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum SearchTerm {
    Text(String),
    Number(String),
}

impl SearchTerm {
    pub fn text(&self) -> &str {
        match self {
            Self::Text(value) | Self::Number(value) => value,
        }
    }

    pub const fn is_number(&self) -> bool {
        matches!(self, Self::Number(_))
    }
}

fn unsigned_literal(value: &str) -> &str {
    value
        .strip_prefix('-')
        .or_else(|| value.strip_prefix('+'))
        .unwrap_or(value)
}

fn is_numeric_literal(value: &str) -> bool {
    let unsigned = unsigned_literal(value);
    let (mantissa, exponent) = unsigned
        .split_once('e')
        .map_or((unsigned, None), |(mantissa, exponent)| {
            (mantissa, Some(exponent))
        });
    if exponent.is_some_and(|exponent| {
        let digits = unsigned_literal(exponent);
        digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit())
    }) {
        return false;
    }
    let (integer, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    !(integer.is_empty() && fraction.is_empty())
        && integer
            .bytes()
            .chain(fraction.bytes())
            .all(|byte| byte.is_ascii_digit())
}

impl SearchText {
    pub fn parse(raw: &str) -> Result<Self, AppError> {
        if raw.chars().count() > MAX_INVENTORY_SEARCH_QUERY_CHARS {
            return Err(AppError::Validation(INVALID_SEARCH.to_owned()));
        }
        let query = normalize_search_text(raw);
        let mut seen = HashSet::new();
        let mut terms = Vec::new();
        for atom in query.split_whitespace() {
            // Only a complete atom is numeric; IPs, hostnames and serials retain text terms.
            let atom_terms = if is_numeric_literal(atom) {
                vec![SearchTerm::Number(atom.to_owned())]
            } else {
                atom.split(|c: char| !c.is_alphanumeric())
                    .filter(|part| !part.is_empty())
                    .map(|part| SearchTerm::Text(part.to_owned()))
                    .collect()
            };
            for term in atom_terms {
                if seen.insert(term.clone()) {
                    terms.push(term);
                }
            }
        }
        if terms.len() > MAX_INVENTORY_SEARCH_TERMS {
            return Err(AppError::Validation(INVALID_SEARCH.to_owned()));
        }
        Ok(Self { query, terms })
    }
}

/// Predicates compiled for the current caller. Missing inventory types deny access.
#[derive(Debug, Clone)]
pub struct InventorySearchAccess {
    pub inventory: HashMap<String, VisibilityPredicate>,
    pub connection_targets: VisibilityPredicate,
}

#[derive(Debug, Clone, Deserialize, Serialize, utoipa::ToSchema)]
pub struct InventoryFieldOrigin {
    pub relation: String,
    pub object_type: String,
    pub field: String,
}

#[derive(Debug, Clone, Deserialize, Serialize, utoipa::ToSchema)]
pub struct InventorySearchField {
    pub field: String,
    pub label_key: String,
    pub label: Option<String>,
    pub value_type: ListValueType,
    pub searchable: bool,
    pub filter_operators: Vec<SearchFilterOperator>,
    #[serde(default)]
    pub origin: Option<InventoryFieldOrigin>,
}

/// Normalize whitespace and case without changing numeric literal boundaries.
pub fn normalize_search_text(value: &str) -> String {
    value
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

fn is_identifier_segment(segment: &str) -> bool {
    !segment.is_empty()
        && segment
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_')
}

/// Whether `token` has the canonical `app_label.model` shape. Registry membership
/// is checked by the inventory search execution entry, which owns the subject
/// registry; this only rejects malformed input with the route's own validation
/// error.
fn is_content_type_token(token: &str) -> bool {
    matches!(
        token.split_once('.'),
        Some((app_label, model))
            if is_identifier_segment(app_label) && is_identifier_segment(model)
    )
}

impl InventorySearchQuery {
    /// Validates request bounds and shape. Field permissions and typed operators
    /// must additionally be checked against the caller's field capabilities.
    pub fn validate(self) -> Result<ValidatedInventorySearch, AppError> {
        let invalid = || AppError::Validation(INVALID_SEARCH.to_owned());
        let SearchText { query, terms } = SearchText::parse(&self.q.unwrap_or_default())?;
        let types = match self.types {
            None => Vec::new(),
            Some(raw) => {
                let mut result = Vec::new();
                for token in raw.split(',') {
                    if !is_content_type_token(token) {
                        return Err(invalid());
                    }
                    if !result.iter().any(|known| known == token) {
                        result.push(token.to_owned());
                    }
                }
                result
            }
        };
        let filters: Vec<InventorySearchFilter> = match self.filters {
            None => Vec::new(),
            Some(raw) if raw.len() <= MAX_INVENTORY_SEARCH_FILTER_BYTES => {
                serde_json::from_str(&raw).map_err(|_| invalid())?
            }
            Some(_) => return Err(invalid()),
        };
        if filters.len() > MAX_INVENTORY_SEARCH_FILTERS
            || filters.iter().any(|filter| {
                filter.field.is_empty()
                    || filter.field.len() > 128
                    || !matches!(
                        filter.value,
                        Value::String(_) | Value::Number(_) | Value::Bool(_)
                    )
            })
        {
            return Err(invalid());
        }
        let limit = self.limit.unwrap_or(DEFAULT_PAGINATION_LIMIT);
        let offset = self.offset.unwrap_or(0);
        if !(1..=MAX_INVENTORY_SEARCH_LIMIT).contains(&limit)
            || offset > MAX_INVENTORY_SEARCH_OFFSET
        {
            return Err(invalid());
        }
        Ok(ValidatedInventorySearch {
            query,
            terms,
            types,
            filters,
            limit,
            offset,
        })
    }
}

#[derive(Debug, Deserialize, Serialize, utoipa::ToSchema)]
pub struct InventorySearchResponse {
    pub items: Vec<InventorySearchHit>,
    pub total: i64,
    pub limit: u32,
    pub offset: u32,
}

#[derive(Debug, Clone, Deserialize, Serialize, utoipa::ToSchema)]
pub struct InventorySearchHit {
    pub object: ObjectRef,
    pub matches: Vec<InventorySearchMatch>,
    pub path: Vec<ObjectRef>,
    pub connection_target_id: Option<Uuid>,
}

#[derive(Debug, Clone, Deserialize, Serialize, utoipa::ToSchema)]
pub struct InventorySearchMatch {
    pub field: String,
    pub label_key: String,
    pub label: Option<String>,
    pub value: SearchScalar,
    pub match_kind: SearchMatchKind,
    pub source: SearchMatchSource,
    pub observed_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub related_object: Option<ObjectRef>,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(untagged)]
pub enum SearchScalar {
    Text(String),
    Integer(i64),
    Number(f64),
    Boolean(bool),
}

impl<'de> Deserialize<'de> for SearchScalar {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        // serde's untagged buffer loses arbitrary-precision JSON number tokens.
        match Value::deserialize(deserializer)? {
            Value::String(value) => Ok(Self::Text(value)),
            Value::Bool(value) => Ok(Self::Boolean(value)),
            Value::Number(value) => value
                .as_i64()
                .map(Self::Integer)
                .or_else(|| {
                    value
                        .as_f64()
                        .filter(|value| value.is_finite())
                        .map(Self::Number)
                })
                .ok_or_else(|| serde::de::Error::custom("expected a finite search scalar")),
            _ => Err(serde::de::Error::custom("expected a search scalar")),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum SearchMatchKind {
    WholeField,
    ExactToken,
    Prefix,
    Substring,
    Filter,
}

#[derive(Debug, Clone, Deserialize, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum SearchMatchSource {
    Builtin,
    CustomField,
    Monitoring,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn related_field_origin_and_match_round_trip() {
        let field: InventorySearchField = serde_json::from_value(serde_json::json!({
            "field": "site.cf_number",
            "label_key": "",
            "label": "Number",
            "value_type": "integer",
            "searchable": true,
            "filter_operators": [],
            "origin": {"relation": "site", "object_type": "dcim.site", "field": "cf_number"}
        }))
        .unwrap();
        let origin = field.origin.unwrap();
        assert_eq!(origin.relation, "site");
        assert_eq!(origin.object_type, "dcim.site");
        assert_eq!(origin.field, "cf_number");

        let local_field: InventorySearchField = serde_json::from_value(serde_json::json!({
            "field": "name", "label_key": "name", "label": null, "value_type": "text",
            "searchable": true, "filter_operators": []
        }))
        .unwrap();
        assert!(local_field.origin.is_none());

        let site = uuid::Uuid::now_v7();
        let matched: InventorySearchMatch = serde_json::from_value(serde_json::json!({
            "field": "site.cf_number", "label_key": "", "label": "Number", "value": 123,
            "match_kind": "whole_field", "source": "custom_field", "observed_at": null,
            "related_object": {"object_type": "dcim.site", "object_id": site, "label": "Site"}
        }))
        .unwrap();
        assert_eq!(matched.related_object.unwrap().object_id, site);
    }

    fn query(q: &str) -> InventorySearchQuery {
        InventorySearchQuery {
            q: Some(q.into()),
            types: None,
            filters: None,
            limit: None,
            offset: None,
        }
    }

    #[test]
    fn normalization_and_unique_unicode_terms() {
        let validated = query("  Сервер\tWEB  сервер ").validate().unwrap();
        assert_eq!(validated.query, "сервер web сервер");
        assert_eq!(
            validated.terms,
            [
                SearchTerm::Text("сервер".into()),
                SearchTerm::Text("web".into())
            ]
        );
    }

    #[test]
    fn numeric_literals_remain_atomic_in_compound_queries() {
        for literal in [
            "37",
            "37.00",
            "+00037.5000",
            "-0.50",
            ".5",
            "37.",
            "3.75e1",
            "-3.75e+1",
        ] {
            let parsed = SearchText::parse(&format!("{literal} alpha 78673")).unwrap();
            assert_eq!(
                parsed.terms,
                [
                    SearchTerm::Number(literal.into()),
                    SearchTerm::Text("alpha".into()),
                    SearchTerm::Number("78673".into()),
                ]
            );
        }
        assert_eq!(
            SearchText::parse("37.00 37.00").unwrap().terms,
            [SearchTerm::Number("37.00".into())]
        );
    }

    #[test]
    fn punctuation_in_network_names_and_serials_does_not_create_numbers() {
        for (query, expected) in [
            ("123.4.5.6", vec!["123", "4", "5", "6"]),
            ("2001:db8::37/128", vec!["2001", "db8", "37", "128"]),
            (
                "node-37.example.test",
                vec!["node", "37", "example", "test"],
            ),
            ("asset-37.5-rack", vec!["asset", "37", "5", "rack"]),
            ("NaN infinity 3.7.5", vec!["nan", "infinity", "3", "7", "5"]),
        ] {
            assert_eq!(
                SearchText::parse(query).unwrap().terms,
                expected
                    .into_iter()
                    .map(|term| SearchTerm::Text(term.into()))
                    .collect::<Vec<_>>()
            );
        }
        assert_eq!(
            SearchText::parse("node-37 37").unwrap().terms,
            [
                SearchTerm::Text("node".into()),
                SearchTerm::Text("37".into()),
                SearchTerm::Number("37".into()),
            ]
        );
    }

    #[test]
    fn search_scalars_decode_decimal_json_without_untagged_buffering() {
        for (encoded, expected) in [
            ("37.00", 37.0),
            ("37.50", 37.5),
            ("-37.5000", -37.5),
            ("3.75e1", 37.5),
        ] {
            let value: Value = serde_json::from_str(encoded).unwrap();
            for scalar in [
                serde_json::from_str::<SearchScalar>(encoded).unwrap(),
                serde_json::from_value::<SearchScalar>(value).unwrap(),
            ] {
                assert!(matches!(scalar, SearchScalar::Number(number) if number == expected));
                assert_eq!(
                    serde_json::to_value(scalar).unwrap().as_f64(),
                    Some(expected)
                );
            }
        }
        assert!(matches!(
            serde_json::from_str::<SearchScalar>("42").unwrap(),
            SearchScalar::Integer(42)
        ));
        assert!(matches!(
            serde_json::from_str::<SearchScalar>("true").unwrap(),
            SearchScalar::Boolean(true)
        ));
        assert!(
            matches!(serde_json::from_str::<SearchScalar>("\"37.5\"").unwrap(), SearchScalar::Text(value) if value == "37.5")
        );
        for invalid in ["null", "[]", "{}", "1e400", "-1e400"] {
            assert!(
                serde_json::from_str::<SearchScalar>(invalid).is_err(),
                "{invalid}"
            );
        }
    }

    #[test]
    fn rejects_unbounded_or_non_scalar_inputs() {
        assert!(query(&"я".repeat(257)).validate().is_err());
        assert!(
            query("a b c d e f g h i j k l m n o p q")
                .validate()
                .is_err()
        );
        let mut input = query("");
        input.filters = Some(r#"[{"field":"name","op":"eq","value":{}}]"#.into());
        assert!(input.validate().is_err());
        for malformed in [
            "dcim.device,unknown".to_owned(),
            "device".to_owned(),
            "dcim.device,,ipam.prefix".to_owned(),
            "dcim.device.".to_owned(),
            "DCIM.device".to_owned(),
            "dcim.device extra".to_owned(),
        ] {
            let mut input = query("");
            input.types = Some(malformed.clone());
            assert!(input.validate().is_err(), "accepted {malformed:?}");
        }
    }

    #[test]
    fn accepts_canonical_token_shape_and_deduplicates() {
        // Registry membership is enforced by the inventory search execution
        // entry, which owns the subject registry; this layer checks the canonical
        // wire shape only.
        let mut input = query("server");
        input.types = Some(
            "dcim.device,virtualization.virtualmachine,dcim.site,ipam.ipaddress,ipam.prefix,tenancy.tenant,dcim.device"
                .into(),
        );
        let types = input.validate().unwrap().types;
        assert_eq!(types.len(), 6);
        assert_eq!(types[0], "dcim.device");
    }
}
