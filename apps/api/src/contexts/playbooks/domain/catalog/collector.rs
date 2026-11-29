//! Authority attached to the vetted collector, not to a mutable template or EE.

use std::collections::BTreeMap;

use piping_contracts::playbook_runner::{SnapshotContent, SnapshotEntry, snapshot_tree_sha256};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{CATALOG_API_VERSION, CatalogManifest, job_id, project_id, revision_id};
use crate::contexts::playbooks::domain::{
    InventorySelection, JobTemplate, LaunchSpec, ProjectEntry, ProjectEntryContent,
    ProjectRevision, ProjectSource, VarsSchemaSource, resolve_parameters, resolve_vars_schema,
};

/// Server-issued evidence that launch inputs were checked against the shipped
/// collector. Runtime endorsement is a separate server policy checked at ingest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum CatalogCapability {
    FullChildScanV1 { tree_sha256: String },
}

const SLUG: &str = "system-auto-update-inventory";
const SCHEMA_PATH: &str = "system/auto-update-inventory.vars-schema.json";

// Vet the entire shipped tree: an additional ansible.cfg, inventory vars or
// plugin must not change execution while retaining the collector's authority.
macro_rules! catalog_files {
    ($($path:literal),+ $(,)?) => {
        &[$(($path, include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../ansible/playbooks/", $path)).as_slice())),+]
    };
}

const VETTED_FILES: &[(&str, &[u8])] = catalog_files![
    "piping-playbooks.yaml",
    "system/auto-update-inventory.yml",
    "system/auto-update-inventory-provider.yml",
    "system/auto-update-inventory-payload.yml",
    "system/auto-update-inventory-observations.yml",
    "system/auto-update-inventory.vars-schema.json",
    "system/filter_plugins/collected_facts_projection.py",
    "system/exporter-discovery.yml",
    "system/exporter-discovery.vars-schema.json",
    "health/read-only-service-health.yml",
    "health/read-only-service-health.vars-schema.json",
    "security/x509-certificate-inspection.yml",
    "security/x509-certificate-inspection.vars-schema.json",
    "diagnostics/bounded-diagnostics-collection.yml",
    "diagnostics/bounded-diagnostics-collection.vars-schema.json",
];

fn vetted_tree(entries: &[ProjectEntry]) -> Option<String> {
    if entries.len() != VETTED_FILES.len() {
        return None;
    }
    let actual: BTreeMap<_, _> = entries
        .iter()
        .map(|entry| (entry.path.as_str(), &entry.content))
        .collect();
    if actual.len() != entries.len()
        || VETTED_FILES.iter().any(|(path, expected)| {
            !matches!(actual.get(path), Some(ProjectEntryContent::File { bytes, executable: false }) if bytes.as_slice() == *expected)
        })
    {
        return None;
    }
    let snapshot: Vec<_> = entries
        .iter()
        .map(|entry| SnapshotEntry {
            path: entry.path.clone(),
            content: match &entry.content {
                ProjectEntryContent::File { bytes, executable } => SnapshotContent::File {
                    bytes: bytes.clone(),
                    executable: *executable,
                },
                ProjectEntryContent::Symlink { target } => SnapshotContent::Symlink {
                    target: target.clone(),
                },
            },
        })
        .collect();
    snapshot_tree_sha256(&snapshot).ok()
}

fn vetted_definition() -> Option<super::CatalogTemplateDefinition> {
    let manifest: CatalogManifest = serde_yml::from_slice(VETTED_FILES[0].1).ok()?;
    manifest
        .system_entries()
        .find(|entry| entry.slug == SLUG)?
        .template_definition()
        .ok()
}

/// Issue the capability only while source and parameter provenance are known.
/// A Fixed revision may remain launchable without matching the current capability.
pub fn certify_child_scan(
    template: &JobTemplate,
    source: &ProjectSource,
    revision: &ProjectRevision,
) -> Option<CatalogCapability> {
    if template.id != job_id(SLUG)
        || template.project_id != project_id()
        || revision.project_id != project_id()
        || !matches!(source, ProjectSource::System { key } if key == CATALOG_API_VERSION)
        || template.vars_schema
            != (VarsSchemaSource::ProjectFile {
                path: SCHEMA_PATH.into(),
            })
        || !vetted_definition()?.matches_template(template, project_id())
        || !matches!(template.inventory, InventorySelection::Managed { .. })
        || !template.options.env.is_empty()
        || !template.options.secret_refs.is_empty()
    {
        return None;
    }
    let tree_sha256 = vetted_tree(&revision.entries)?;
    if revision.tree_sha256 != tree_sha256 || revision.revision_id != revision_id(&tree_sha256) {
        return None;
    }
    Some(CatalogCapability::FullChildScanV1 { tree_sha256 })
}

/// Recheck the immutable launch and its actual frozen content, never current
/// project/template/EE pointers. The marker alone is not authority.
pub fn has_certified_child_scan(launch: &LaunchSpec, entries: &[ProjectEntry]) -> bool {
    let Some(CatalogCapability::FullChildScanV1 { tree_sha256 }) = &launch.catalog_capability
    else {
        return false;
    };
    let Some(definition) = vetted_definition() else {
        return false;
    };
    let schema = resolve_vars_schema(
        &VarsSchemaSource::ProjectFile {
            path: SCHEMA_PATH.into(),
        },
        entries,
    )
    .ok()
    .flatten();
    let valid_values = resolve_parameters(
        schema.as_ref(),
        &launch.options.extra_vars,
        &json!({}),
        &BTreeMap::new(),
    )
    .is_ok_and(|resolved| resolved.effective == launch.options.extra_vars);
    launch.template_id == job_id(SLUG)
        && launch.project_id == project_id()
        && launch.tree_sha256 == *tree_sha256
        && launch.revision_id == revision_id(tree_sha256)
        && vetted_tree(entries).as_ref() == Some(tree_sha256)
        && launch.workdir == "."
        && launch.playbook_paths == definition.playbook_paths
        && launch.options.argv == definition.options.argv
        && matches!(launch.inventory, InventorySelection::Managed { .. })
        && launch.options.env.is_empty()
        && launch.options.secret_refs.is_empty()
        && schema.is_some()
        && launch.vars_schema == schema
        && valid_values
        && launch.options.extra_vars.get("piping_inventory_preview") == Some(&Value::Bool(false))
}

/// Test fixtures use the very same bytes as the runtime capability boundary.
#[cfg(test)]
pub(crate) fn vetted_revision() -> ProjectRevision {
    let entries: Vec<_> = VETTED_FILES
        .iter()
        .map(|(path, bytes)| ProjectEntry {
            path: (*path).into(),
            content: ProjectEntryContent::File {
                bytes: bytes.to_vec(),
                executable: false,
            },
        })
        .collect();
    let tree_sha256 = vetted_tree(&entries).expect("vetted catalog tree");
    ProjectRevision {
        revision_id: revision_id(&tree_sha256),
        project_id: project_id(),
        tree_sha256,
        source_commit_oid: None,
        created_by: None,
        created_at: chrono::Utc::now(),
        entries,
    }
}
