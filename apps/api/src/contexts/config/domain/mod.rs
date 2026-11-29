//! Configuration domain models for instance branding and monitoring service-discovery labels.
pub mod instance_branding;
pub mod monitoring_sd_label_settings;

pub use instance_branding::{InstanceBranding, InstanceBrandingUpdate};
pub use monitoring_sd_label_settings::{
    MonitoringSdLabelGroups, SD_CUSTOM_FIELD_ALLOWED_TYPES, SD_CUSTOM_FIELD_MAX_COUNT,
    SdCustomFieldDescriptor, is_sd_custom_field_eligible, normalize_sd_custom_field_label,
    project_sd_custom_field_labels, validate_sd_custom_field_allowlist,
};
