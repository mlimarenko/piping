use serde_json::{Map, Value, json};

fn choice(values: Value) -> Value {
    json!({"type":"object","properties":{"value":{"type":"string","enum":values},"label":{"type":"string"}}})
}

pub(super) fn serializer(collection: &str) -> Value {
    let relation = json!({"nullable":true,"allOf":[{"type":"object"}]});
    let array = json!({"type":"array","items":{"type":"object"}});
    let timestamp = json!({"type":"string","format":"date-time","nullable":true,"readOnly":true});
    let mut fields = Map::new();
    for (key, value) in [
        ("id", json!({"type":"integer","readOnly":true})),
        ("url", json!({"type":"string","readOnly":true})),
        ("display", json!({"type":"string","readOnly":true})),
        (
            "name",
            json!({"type":"string","maxLength":if collection == "dataflows" {200} else {100}}),
        ),
        (
            "description",
            json!({"type":"string","maxLength":if collection == "dataflows" {500} else {200}}),
        ),
        ("comments", json!({"type":"string"})),
        ("tags", array.clone()),
        ("owner", relation.clone()),
    ] {
        fields.insert(key.into(), value);
    }
    if collection != "objectalias" {
        fields.insert("custom_fields".into(), json!({"type":"object"}));
        fields.insert("created".into(), timestamp.clone());
        fields.insert("last_updated".into(), timestamp);
    }
    match collection {
        "application-roles" => {
            fields.insert("slug".into(), json!({"type":"string","maxLength":100}));
            fields.insert(
                "application_count".into(),
                json!({"type":"integer","readOnly":true}),
            );
        }
        "applications" => {
            fields.insert("role".into(), relation.clone());
            fields.insert("tenant".into(), relation.clone());
            fields.insert(
                "dataflow_count".into(),
                json!({"type":"integer","readOnly":true}),
            );
        }
        "dataflow-groups" | "dataflows" => {
            for name in ["tenant", "application"] {
                fields.insert(name.into(), relation.clone());
            }
            fields.insert("status".into(), choice(json!(["enabled", "disabled"])));
            fields.insert(
                "inherited_status".into(),
                choice(json!(["enabled", "disabled", "disabled-parent"])),
            );
            fields.insert(
                "inherited_tags".into(),
                json!({"type":"array","readOnly":true}),
            );
            if collection == "dataflow-groups" {
                fields.insert("slug".into(), json!({"type":"string","maxLength":100}));
                fields.insert("parent".into(), relation.clone());
                fields.insert("_depth".into(), json!({"type":"integer","readOnly":true}));
            } else {
                fields.insert("group".into(), relation.clone());
                fields.insert(
                    "protocol".into(),
                    choice(json!([
                        "any", "icmp", "icmpv6", "tcp", "udp", "tcp+udp", "sctp"
                    ])),
                );
                for name in ["source_ports", "destination_ports"] {
                    fields.insert(
                        name.into(),
                        json!({"type":"array","nullable":true,"items":{"type":"integer"}}),
                    );
                }
                for name in ["sources", "destinations"] {
                    fields.insert(name.into(), array.clone());
                }
            }
        }
        "objectalias" => {
            for name in [
                "prefixes",
                "ip_ranges",
                "ip_addresses",
                "device_tags",
                "virtual_machine_tags",
            ] {
                fields.insert(name.into(), array.clone());
            }
            fields.insert("tag_matching_rule".into(), json!({"type":"object","properties":{"value":{"type":"string"},"label":{"type":"string"}}}));
        }
        _ => panic!("unknown dataflow collection"),
    }
    Value::Object(fields)
}
