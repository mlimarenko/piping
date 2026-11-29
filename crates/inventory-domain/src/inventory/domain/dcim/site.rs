use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::errors::AppError;

/// Inclusive WGS-84 bounds every Site coordinate writer shares with the map UI.
const LATITUDE_MIN: f64 = -90.0;
const LATITUDE_MAX: f64 = 90.0;
const LONGITUDE_MIN: f64 = -180.0;
const LONGITUDE_MAX: f64 = 180.0;

#[derive(Debug, Clone, Serialize, Deserialize, sqlx::FromRow, utoipa::ToSchema)]
pub struct SiteType {
    pub id: Uuid,
    pub name: String,
    pub slug: String,
    pub description: String,
    pub custom_fields: serde_json::Value,
}

/// Site domain model — full NetBox 1:1 surface.
#[derive(Debug, Clone, Default, Serialize, Deserialize, utoipa::ToSchema)]
pub struct Site {
    pub id: Uuid,
    /// Numeric NetBox id, set when the record is pulled from NetBox.
    pub external_id: Option<i64>,
    pub name: String,
    pub slug: Option<String>,
    pub status: Option<String>,
    pub tenant_id: Option<Uuid>,
    pub region_id: Option<Uuid>,
    pub site_group_id: Option<Uuid>,
    pub site_type_id: Option<Uuid>,
    pub site_type_name: Option<String>,
    pub facility: Option<String>,
    pub time_zone: Option<String>,
    pub description: Option<String>,
    pub physical_address: Option<String>,
    pub shipping_address: Option<String>,
    pub latitude: Option<f64>,
    pub longitude: Option<f64>,
    pub comments: Option<String>,
    /// Canonical ASN UUIDs linked via `dcim_site_asns` (`PIP-444`).
    pub asn_ids: Vec<Uuid>,
    /// Flat tag list mirroring NetBox's `tags` polymorphic projection.
    pub tags: Vec<String>,
    /// NetBox `custom_fields`.
    pub custom_fields: Option<serde_json::Value>,
    /// Last successful sync watermark from the piping sync engine.
    pub piping_synced_at: Option<DateTime<Utc>>,
}

/// Hydrated list row — includes tenant/region/site-group names via LEFT JOIN.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SiteListView {
    pub id: Uuid,
    pub name: String,
    pub slug: Option<String>,
    pub status: Option<String>,
    pub tenant_id: Option<Uuid>,
    pub tenant_name: Option<String>,
    pub region_id: Option<Uuid>,
    pub region_name: Option<String>,
    pub site_group_id: Option<Uuid>,
    pub site_group_name: Option<String>,
    pub site_type_id: Option<Uuid>,
    pub site_type_name: Option<String>,
    pub facility: Option<String>,
    pub time_zone: Option<String>,
    pub description: Option<String>,
    pub physical_address: Option<String>,
    pub shipping_address: Option<String>,
    pub latitude: Option<f64>,
    pub longitude: Option<f64>,
    pub custom_fields: Option<serde_json::Value>,
}

/// Reject a present coordinate outside the inclusive WGS-84 bounds.
///
/// Coordinates are optional and independent: `None` clears one and is valid, so
/// this never requires latitude and longitude as a pair. Present values must
/// stay inside `[-90, 90]` and `[-180, 180]`, the same bounds the inventory map
/// applies when it decides whether a Site can be placed. Call it before
/// persisting a Site mutation so an invalid value never reaches a row.
pub fn validate_coordinates(latitude: Option<f64>, longitude: Option<f64>) -> Result<(), AppError> {
    if let Some(latitude) = out_of_range(latitude, LATITUDE_MIN, LATITUDE_MAX) {
        return Err(AppError::Validation(format!(
            "latitude must be between {LATITUDE_MIN} and {LATITUDE_MAX}, got {latitude}"
        )));
    }
    if let Some(longitude) = out_of_range(longitude, LONGITUDE_MIN, LONGITUDE_MAX) {
        return Err(AppError::Validation(format!(
            "longitude must be between {LONGITUDE_MIN} and {LONGITUDE_MAX}, got {longitude}"
        )));
    }
    Ok(())
}

fn out_of_range(value: Option<f64>, min: f64, max: f64) -> Option<f64> {
    value.filter(|value| !(min..=max).contains(value))
}
