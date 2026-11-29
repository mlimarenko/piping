use serde_json::{Map, Value};
use uuid::Uuid;

use crate::access_control::domain::conditions::SYNC_DOMAIN_CONDITION_KEY;
use crate::access_control::domain::{Action, Policy, PolicyEffect, ResourceType};

/// A grant for one source and domain, not for the user who created it.
#[must_use]
pub fn inventory_source_default_policy(service_principal_id: Uuid, domain_id: Uuid) -> Policy {
    Policy {
        id: Uuid::now_v7(),
        name: format!("inventory-source-default:{domain_id}"),
        description: None,
        effect: PolicyEffect::Allow,
        actions: vec![
            Action::Read,
            Action::Create,
            Action::Update,
            Action::Delete,
            Action::Execute,
        ],
        resource_types: vec![ResourceType::Inventory],
        constraints: Some(inventory_source_preset_constraints(domain_id)),
        subjects: vec![format!("service_principal:{service_principal_id}")],
        resources: vec!["inventory:*".to_owned()],
        enabled: true,
    }
}

// Domain scope must not require the Inventory attribute discriminator `object_type`.
fn inventory_source_preset_constraints(domain_id: Uuid) -> Value {
    let mut constraints = Map::new();
    constraints.insert(
        SYNC_DOMAIN_CONDITION_KEY.to_string(),
        Value::String(domain_id.to_string()),
    );
    Value::Object(constraints)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::access_control::domain::vocabulary::{
        inventory_attribute_constraints_are_discriminated, inventory_typed_attribute_is_supported,
    };
    use crate::access_control::domain::{
        PolicyDecision, constraint_attribute_keys_used, evaluate_policies_with_metadata,
        validate_constraints,
    };

    const DOMAIN: Uuid = Uuid::from_u128(0x0190_0000_0000_7000_8000_0000_0000_0001);
    const OTHER_DOMAIN: Uuid = Uuid::from_u128(0x0190_0000_0000_7000_8000_0000_0000_0002);
    const SOURCE: Uuid = Uuid::from_u128(0x0190_0000_0000_7000_8000_0000_0000_0003);
    const ROW: &str = "inventory:01900000-0000-7000-8000-0000000000aa";

    fn preset_policy() -> Policy {
        inventory_source_default_policy(SOURCE, DOMAIN)
    }

    /// The attribute encoding is refused by the real write-path rules, so it
    /// cannot express a domain scope: with `object_type` it is narrowed to one
    /// class and rejected (no content type declares `sync_domain_id`), without
    /// it the Inventory discriminator rule rejects it.
    #[test]
    fn sync_domain_cannot_be_an_inventory_attribute() {
        let bare = json!({"attributes": {"sync_domain_id": DOMAIN.to_string()}});
        assert!(
            !inventory_attribute_constraints_are_discriminated(&constraint_attribute_keys_used(
                &bare
            )),
            "a domain-only attribute constraint lacks the object_type discriminator"
        );

        let discriminated = json!({
            "attributes": {
                "object_type": "dcim.device",
                "sync_domain_id": DOMAIN.to_string(),
            }
        });
        assert!(
            inventory_attribute_constraints_are_discriminated(&constraint_attribute_keys_used(
                &discriminated
            )),
            "the discriminator is present"
        );
        assert!(
            !inventory_typed_attribute_is_supported("dcim.device", "sync_domain_id"),
            "no content type declares sync_domain_id, so the typed-key rule rejects it"
        );
    }

    /// The canonical preset is accepted at write time and grants every Inventory
    /// class inside its domain, for object and collection checks alike.
    #[test]
    fn preset_grants_every_row_of_its_domain() {
        let constraints = inventory_source_preset_constraints(DOMAIN);
        validate_constraints(&constraints).expect("the preset is a known condition shape");
        assert!(
            constraint_attribute_keys_used(&constraints).is_empty(),
            "a domain condition is not an attribute key, so the attribute rules do not apply"
        );

        let policy = preset_policy();
        for class in [
            "dcim.device",
            "dcim.devicetype",
            "dcim.rack",
            "ipam.fhrpgroup",
            "extras.tag",
        ] {
            let context = json!({
                "attributes": {
                    "object_type": class,
                    "sync_domain_id": DOMAIN.to_string(),
                }
            });
            for action in [Action::Read, Action::Create, Action::Update, Action::Delete] {
                assert_eq!(
                    evaluate_policies_with_metadata(
                        std::slice::from_ref(&policy),
                        action.clone(),
                        ResourceType::Inventory,
                        Some(ROW),
                        &context,
                    )
                    .decision,
                    PolicyDecision::Allow,
                    "{action:?} must be granted on {class} inside the domain"
                );
                assert_eq!(
                    evaluate_policies_with_metadata(
                        std::slice::from_ref(&policy),
                        action,
                        ResourceType::Inventory,
                        None,
                        &context,
                    )
                    .decision,
                    PolicyDecision::Allow,
                    "the collection check is covered too"
                );
            }
        }
    }

    /// The grant never crosses the domain, never reaches another resource type,
    /// and never fires without a domain (the native path).
    #[test]
    fn preset_fails_closed_outside_its_domain() {
        let policy = preset_policy();
        let deny = |context: &serde_json::Value, row: &str, action: Action| {
            assert_eq!(
                evaluate_policies_with_metadata(
                    std::slice::from_ref(&policy),
                    action.clone(),
                    ResourceType::Inventory,
                    Some(row),
                    context,
                )
                .decision,
                PolicyDecision::Deny,
                "{action:?} on {row} must not be granted"
            );
        };

        let other_domain = json!({
            "attributes": {
                "object_type": "dcim.device",
                "sync_domain_id": OTHER_DOMAIN.to_string(),
            }
        });
        deny(&other_domain, ROW, Action::Read);

        // A native write carries no sync domain: the conditional allow is inert.
        let native = json!({"attributes": {"object_type": "dcim.device"}});
        deny(&native, ROW, Action::Read);

        // The preset names the Inventory type, not every type.
        let in_domain = json!({
            "attributes": {
                "object_type": "dcim.device",
                "sync_domain_id": DOMAIN.to_string(),
            }
        });
        assert_eq!(
            evaluate_policies_with_metadata(
                std::slice::from_ref(&policy),
                Action::Read,
                ResourceType::ConnectionTarget,
                Some("connection_target:01900000-0000-7000-8000-0000000000bb"),
                &in_domain,
            )
            .decision,
            PolicyDecision::Deny,
            "inventory:* must not cover another resource type"
        );
    }
}
