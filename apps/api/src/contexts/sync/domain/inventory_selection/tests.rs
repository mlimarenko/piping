use std::collections::{BTreeMap, BTreeSet};

use chrono::Utc;
use serde_json::{Value, json};
use uuid::Uuid;

use super::*;
use crate::contexts::sync::domain::entity_mapping::EntityMapping;
use crate::contexts::sync::domain::inventory_sync::{
    MappingConfigDocument, MappingRef, MappingTarget, SourceEntity, SourceIdentity, SourceRecord,
};
use crate::contexts::sync::domain::mapping_configuration::{
    ConflictMode, MappingConfigurationStatus, MappingDirection,
};
use crate::contexts::sync::domain::source_catalogue::{
    RelationCardinality, ScalarType, SourceCatalogue, SourceCoverage, SourceFieldConstraints,
    SourceFieldSchema, SourceOperation, SourceResourceSchema, SourceValueSchema,
};
use piping_inventory_domain::errors::AppError;

fn entity(raw: &str) -> SourceEntity {
    SourceEntity::new(raw).expect("canonical entity")
}

fn field(name: &str, value: SourceValueSchema) -> SourceFieldSchema {
    SourceFieldSchema {
        name: name.to_string(),
        value,
        required: false,
        nullable: true,
        read_only: true,
        constraints: SourceFieldConstraints::default(),
        unit: None,
        description: String::new(),
    }
}

fn text() -> SourceValueSchema {
    SourceValueSchema::Scalar {
        scalar: ScalarType::Text,
    }
}

fn relation(target: &str, cardinality: RelationCardinality) -> SourceValueSchema {
    SourceValueSchema::Relation {
        target: entity(target),
        cardinality,
    }
}

fn resource(name: &str, fields: Vec<SourceFieldSchema>) -> SourceResourceSchema {
    SourceResourceSchema {
        entity: entity(name),
        operations: BTreeSet::from([SourceOperation::ReadPage]),
        unmapped_operations: BTreeSet::new(),
        fields,
        event_model: None,
    }
}

fn catalogue(resources: Vec<SourceResourceSchema>) -> SourceCatalogue {
    SourceCatalogue {
        resources,
        coverage: SourceCoverage::Complete,
    }
}

fn predicate_equals(field: &str, value: Value) -> FieldPredicate {
    FieldPredicate {
        field: field.to_string(),
        equals: Some(value),
        contains: None,
    }
}

fn predicate_contains(field: &str, value: Value) -> FieldPredicate {
    FieldPredicate {
        field: field.to_string(),
        equals: None,
        contains: Some(value),
    }
}

fn document(
    source_domain_id: Uuid,
    direction: MappingDirection,
    enabled: &[(&str, bool)],
    selection: Option<PullSelection>,
) -> MappingConfigDocument {
    let logical_id = Uuid::now_v7();
    MappingConfigDocument {
        reference: MappingRef::new(logical_id, 1),
        name: "pull".to_string(),
        description: None,
        source_provider_id: source_domain_id,
        source_domain_id,
        target: MappingTarget::LocalInventory,
        status: MappingConfigurationStatus::Active,
        direction,
        conflict_mode: ConflictMode::SourceWins,
        absence_policy: Default::default(),
        created_by: None,
        created_at: Utc::now(),
        retired_at: None,
        entity_mappings: enabled
            .iter()
            .map(|(source_entity, enabled)| EntityMapping {
                id: Uuid::now_v7(),
                mapping_config_logical_id: logical_id,
                mapping_config_version_id: 1,
                source_entity: (*source_entity).to_string(),
                target_entity: "piping.inventory.device".to_string(),
                enabled: *enabled,
                created_at: Utc::now(),
            })
            .collect(),
        field_mappings: Vec::new(),
        selection,
    }
}

fn compile(
    source_domain_id: Uuid,
    catalogue: &SourceCatalogue,
    enabled: &[(&str, bool)],
    direction: MappingDirection,
    selection: Option<PullSelection>,
) -> Result<CompiledPullSelection, AppError> {
    CompiledPullSelection::compile(
        &document(source_domain_id, direction, enabled, selection),
        catalogue,
    )
}

fn record(domain: Uuid, name: &str, id: &str, fields: Value) -> SourceRecord {
    SourceRecord::new(
        SourceIdentity::new(domain, entity(name), id).expect("identity"),
        fields.as_object().expect("record fields object").clone(),
    )
}

fn assert_decision(
    decision: SelectionDecision,
    outcome: SelectionOutcome,
    reason: SelectionReason,
) {
    assert_eq!(decision.outcome, outcome, "decision: {decision:?}");
    assert_eq!(decision.reason, reason, "decision: {decision:?}");
}

fn assert_rejected(
    catalogue: &SourceCatalogue,
    enabled: &[(&str, bool)],
    direction: MappingDirection,
    selection: PullSelection,
    expected_prefix: &str,
) {
    let error = compile(
        Uuid::now_v7(),
        catalogue,
        enabled,
        direction,
        Some(selection),
    )
    .expect_err("selection must be rejected");
    let message = match error {
        AppError::Validation(message) => message,
        other => panic!("unexpected error variant: {other:?}"),
    };
    assert!(message.starts_with(expected_prefix), "message: {message}");
}

const QEMU: &str = "pve.qemu-vms";
const LXC: &str = "pve.lxc-containers";
const NB: &str = "virtualization.virtual-machines";

fn rules(entity_key: &str, selection: ObjectSelection) -> PullSelection {
    PullSelection {
        filters: BTreeMap::from([(entity(entity_key), selection)]),
    }
}

fn pve_catalogue() -> SourceCatalogue {
    let vm_fields = || {
        vec![
            field("pool", text()),
            field(
                "tags",
                SourceValueSchema::Array {
                    items: Some(Box::new(text())),
                },
            ),
        ]
    };
    catalogue(vec![
        resource(QEMU, vm_fields()),
        resource(LXC, vm_fields()),
    ])
}

#[test]
fn pve_selection_is_limited_to_the_configured_cluster_qemu_pool_and_tags() {
    use SelectionOutcome::*;
    use SelectionReason::*;

    let cluster = Uuid::now_v7();
    let selection = rules(
        QEMU,
        ObjectSelection {
            include_ids: ["100", "101", "102", "103", "104", "105", "106"]
                .into_iter()
                .map(str::to_owned)
                .collect(),
            exclude_ids: BTreeSet::from(["105".to_owned()]),
            include: vec![predicate_equals("pool", json!("prod"))],
            exclude: vec![predicate_contains("tags", json!("test"))],
        },
    );
    let selection = serde_json::from_value(serde_json::to_value(selection).unwrap()).unwrap();
    let evaluator = compile(
        cluster,
        &pve_catalogue(),
        &[(QEMU, true), (LXC, false)],
        MappingDirection::Pull,
        Some(selection),
    )
    .unwrap();

    for (domain, kind, id, fields, outcome, reason) in [
        (
            cluster,
            QEMU,
            "100",
            json!({"pool":"prod","tags":["ops"]}),
            Included,
            Matched,
        ),
        (
            cluster,
            QEMU,
            "100",
            json!({"pool":"prod","tags":[]}),
            Included,
            Matched,
        ),
        (
            Uuid::now_v7(),
            QEMU,
            "100",
            json!({"pool":"prod","tags":[]}),
            Excluded,
            SourceDomainMismatch,
        ),
        (
            cluster,
            LXC,
            "100",
            json!({"pool":"prod","tags":[]}),
            Excluded,
            EntityNotAdmitted,
        ),
        (
            cluster,
            QEMU,
            "101",
            json!({"pool":"prod","tags":["test"]}),
            Excluded,
            ExcludeMatched {
                field: "tags".into(),
            },
        ),
        (
            cluster,
            QEMU,
            "102",
            json!({"pool":"stage","tags":[]}),
            Excluded,
            IncludeNotMatched {
                field: "pool".into(),
            },
        ),
        (
            cluster,
            QEMU,
            "103",
            json!({"pool":"prod"}),
            Unknown,
            ExcludeUnknown {
                field: "tags".into(),
            },
        ),
        (
            cluster,
            QEMU,
            "104",
            json!({"pool":"prod","tags":null}),
            Unknown,
            ExcludeUnknown {
                field: "tags".into(),
            },
        ),
        (
            cluster,
            QEMU,
            "104",
            json!({"pool":"prod","tags":"test"}),
            Unknown,
            ExcludeUnknown {
                field: "tags".into(),
            },
        ),
        (cluster, QEMU, "105", json!({}), Excluded, ObjectIdExcluded),
        (
            cluster,
            QEMU,
            "106",
            json!({"tags":["test"]}),
            Excluded,
            ExcludeMatched {
                field: "tags".into(),
            },
        ),
        (
            cluster,
            QEMU,
            "106",
            json!({"tags":[]}),
            Unknown,
            IncludeUnknown {
                field: "pool".into(),
            },
        ),
        (
            cluster,
            QEMU,
            "107",
            json!({"pool":"prod","tags":[]}),
            Excluded,
            ObjectIdNotIncluded,
        ),
    ] {
        assert_decision(
            evaluator.evaluate(&record(domain, kind, id, fields)),
            outcome,
            reason,
        );
    }
}

fn netbox_catalogue() -> SourceCatalogue {
    catalogue(vec![resource(
        NB,
        vec![
            field("name", text()),
            field(
                "cluster",
                relation("virtualization.clusters", RelationCardinality::One),
            ),
            field("tags", relation("extras.tags", RelationCardinality::Many)),
        ],
    )])
}

#[test]
fn netbox_predicates_use_typed_relation_ids_and_preserve_unknown() {
    use SelectionOutcome::*;
    use SelectionReason::*;

    let domain = Uuid::now_v7();
    let selection = rules(
        NB,
        ObjectSelection {
            include: vec![
                predicate_equals("cluster", json!(12)),
                predicate_contains("tags", json!(7)),
            ],
            exclude: vec![predicate_contains("tags", json!(9))],
            ..ObjectSelection::default()
        },
    );
    let evaluator = compile(
        domain,
        &netbox_catalogue(),
        &[(NB, true)],
        MappingDirection::Pull,
        Some(selection),
    )
    .unwrap();

    for (fields, outcome, reason) in [
        (
            json!({"cluster":{"id":12},"tags":[{"id":7}]}),
            Included,
            Matched,
        ),
        (json!({"cluster":12,"tags":[7]}), Included, Matched),
        (
            json!({"cluster":{"id":"12"},"tags":[7]}),
            Unknown,
            IncludeUnknown {
                field: "cluster".into(),
            },
        ),
        (
            json!({"cluster":null,"tags":[7]}),
            Unknown,
            IncludeUnknown {
                field: "cluster".into(),
            },
        ),
        (
            json!({"cluster":12,"tags":[]}),
            Excluded,
            IncludeNotMatched {
                field: "tags".into(),
            },
        ),
        (
            json!({"cluster":12,"tags":[{"metadata":"no known identity"}]}),
            Unknown,
            IncludeUnknown {
                field: "tags".into(),
            },
        ),
        (
            json!({"cluster":12,"tags":[7,{"metadata":"possibly excluded"}]}),
            Unknown,
            ExcludeUnknown {
                field: "tags".into(),
            },
        ),
        (
            json!({"cluster":12,"tags":[7,9]}),
            Excluded,
            ExcludeMatched {
                field: "tags".into(),
            },
        ),
    ] {
        assert_decision(
            evaluator.evaluate(&record(domain, NB, "1", fields)),
            outcome,
            reason,
        );
    }
}

#[test]
fn rejects_undeclared_or_wrongly_typed_predicates_before_evaluation() {
    for (predicate, code) in [
        (
            predicate_equals("undeclared", json!(true)),
            "pull_selection:unknown_field",
        ),
        (
            predicate_contains("name", json!("vm")),
            "pull_selection:invalid_predicate",
        ),
        (
            predicate_equals("tags", json!(7)),
            "pull_selection:invalid_predicate",
        ),
        (
            predicate_equals("cluster", json!(1.5)),
            "pull_selection:invalid_predicate",
        ),
        (
            FieldPredicate {
                field: "name".into(),
                equals: Some(json!("vm")),
                contains: Some(json!("vm")),
            },
            "pull_selection:invalid_predicate",
        ),
    ] {
        assert_rejected(
            &netbox_catalogue(),
            &[(NB, true)],
            MappingDirection::Pull,
            rules(
                NB,
                ObjectSelection {
                    include: vec![predicate],
                    ..ObjectSelection::default()
                },
            ),
            code,
        );
    }
    assert_rejected(
        &netbox_catalogue(),
        &[(NB, false)],
        MappingDirection::Pull,
        rules(NB, ObjectSelection::default()),
        "pull_selection:entity_not_enabled",
    );
    assert_rejected(
        &netbox_catalogue(),
        &[(NB, true)],
        MappingDirection::Push,
        rules(NB, ObjectSelection::default()),
        "pull_selection:direction_not_pull",
    );
    for invalid in [String::new(), " 7".to_owned(), "x".repeat(257)] {
        assert_rejected(
            &netbox_catalogue(),
            &[(NB, true)],
            MappingDirection::Pull,
            rules(
                NB,
                ObjectSelection {
                    include_ids: BTreeSet::from([invalid]),
                    ..ObjectSelection::default()
                },
            ),
            "pull_selection:invalid_object_id",
        );
    }
}

#[test]
fn source_catalogue_keys_are_exact_and_numeric_equality_does_not_round() {
    use SelectionOutcome::*;
    use SelectionReason::*;

    let domain = Uuid::now_v7();
    let field_schema = SourceValueSchema::Scalar {
        scalar: ScalarType::Number,
    };
    let catalogue = catalogue(vec![
        resource("proxmox.qemu", vec![field("value", field_schema.clone())]),
        resource("proxmox.qemus", vec![field("value", field_schema)]),
    ]);
    let selection = rules(
        "proxmox.qemu",
        ObjectSelection {
            include: vec![predicate_equals("value", json!(9007199254740993_i64))],
            ..ObjectSelection::default()
        },
    );
    let evaluator = compile(
        domain,
        &catalogue,
        &[("proxmox.qemu", true)],
        MappingDirection::Pull,
        Some(selection),
    )
    .unwrap();

    for (kind, value, outcome, reason) in [
        (
            "proxmox.qemu",
            json!(9007199254740993_i64),
            Included,
            Matched,
        ),
        (
            "proxmox.qemu",
            json!(9007199254740992_i64),
            Excluded,
            IncludeNotMatched {
                field: "value".into(),
            },
        ),
        (
            "proxmox.qemu",
            json!("9007199254740993"),
            Unknown,
            IncludeUnknown {
                field: "value".into(),
            },
        ),
        (
            "proxmox.qemus",
            json!(9007199254740993_i64),
            Excluded,
            EntityNotAdmitted,
        ),
    ] {
        assert_decision(
            evaluator.evaluate(&record(domain, kind, "1", json!({"value": value}))),
            outcome,
            reason,
        );
    }
}
