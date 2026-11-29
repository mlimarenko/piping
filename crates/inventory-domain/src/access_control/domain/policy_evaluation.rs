use serde_json::Value;
use uuid::Uuid;

use crate::access_control::domain::{
    Action, Policy, PolicyEffect, ResourceType,
    conditions::{evaluate_constraints, parse_constraints},
    matches_resource_pattern,
};

/// Policy evaluation decision result.
///
/// Policies are evaluated using deny-override semantics:
/// - If any policy denies, the decision is Deny
/// - Otherwise, if any policy allows, the decision is Allow
/// - If no policies match, the decision is Deny (default deny)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PolicyDecision {
    /// Access is allowed
    Allow,
    /// Access is denied
    Deny,
}

/// Detailed metadata about policy evaluation result.
///
/// Contains information about which policies matched and why,
/// useful for debugging and audit logging.
#[derive(Debug, Clone)]
pub struct PolicyDecisionMetadata {
    /// Final decision (Allow or Deny)
    pub decision: PolicyDecision,
    /// IDs of policies that matched with Allow effect
    pub matched_allow: Vec<Uuid>,
    /// IDs of policies that matched with Deny effect
    pub matched_deny: Vec<Uuid>,
    /// Human-readable reasons for the decision
    pub reasons: Vec<String>,
}

/// Evaluates policies and returns a simple Allow/Deny decision.
///
/// This is a convenience wrapper around `evaluate_policies_with_metadata`
/// that discards metadata and only returns the decision.
pub fn evaluate_policies(
    policies: &[Policy],
    action: Action,
    resource_type: ResourceType,
    resource_id: Option<&str>,
) -> PolicyDecision {
    evaluate_policies_with_metadata(policies, action, resource_type, resource_id, &Value::Null)
        .decision
}

/// Evaluates policies against an action and resource type with context.
///
/// Evaluation process:
/// 1. Filters policies that match the action and resource type
/// 2. Applies resource id matching for the evaluation scope
/// 3. Evaluates policy constraints against the provided context (if any)
/// 4. Collects matching policies by effect (Allow or Deny)
/// 5. Applies deny-override semantics: Deny takes precedence over Allow
/// 6. Returns decision with metadata about matched policies
///
/// Decision logic:
/// - If any policy denies → Deny
/// - Else if any policy allows → Allow
/// - Else (no policies match) → Deny (default deny)
///
/// `resource_id` selects the resource scope:
/// - `Some(id)` is a concrete object check; a policy applies when one of its
///   resource patterns matches that id (or when it names no resources).
/// - `None` is a collection-wide check that names no object. Only a policy
///   whose pattern covers the whole resource type (`*`, `<type>:*`, or no
///   resources at all) can grant it. An object-scoped Allow is a capability on
///   that object, not authority over the collection, so it is skipped. An
///   object-scoped Deny keeps its veto, because no id was supplied that could
///   prove the operation is outside the deny's scope.
///
/// Use [`evaluate_policies_for_any_object`] for capability/introspection
/// questions ("may this principal do X to at least one object?"). It must not
/// be used to authorize a request.
///
/// The context parameter allows policies to evaluate dynamic conditions
/// (e.g., user attributes, resource properties, time-based rules).
pub fn evaluate_policies_with_metadata(
    policies: &[Policy],
    action: Action,
    resource_type: ResourceType,
    resource_id: Option<&str>,
    context: &Value,
) -> PolicyDecisionMetadata {
    let scope = match resource_id {
        Some(resource_id) => ResourceScope::Object(resource_id),
        None => ResourceScope::Collection,
    };
    evaluate_in_scope(policies, action, resource_type, scope, context)
}

/// Evaluates whether the principal holds `action` on at least one object of
/// `resource_type`.
///
/// This is the capability/introspection question used to decide what controls a
/// client may show. Any resource-scoped Allow satisfies it, which is exactly
/// what [`evaluate_policies_with_metadata`] deliberately refuses for a
/// collection-wide request: a grant on one object must not authorize the
/// collection, and a capability answer must not authorize a request.
pub fn evaluate_policies_for_any_object(
    policies: &[Policy],
    action: Action,
    resource_type: ResourceType,
    context: &Value,
) -> PolicyDecisionMetadata {
    evaluate_in_scope(
        policies,
        action,
        resource_type,
        ResourceScope::AnyObject,
        context,
    )
}

/// How an evaluation relates to a concrete resource object.
#[derive(Debug, Clone, Copy)]
enum ResourceScope<'a> {
    /// One resolved object id.
    Object(&'a str),
    /// The whole resource type; the caller named no object.
    Collection,
    /// At least one object; capability/introspection only.
    AnyObject,
}

fn evaluate_in_scope(
    policies: &[Policy],
    action: Action,
    resource_type: ResourceType,
    scope: ResourceScope<'_>,
    context: &Value,
) -> PolicyDecisionMetadata {
    if !super::is_valid_permission_pair(&action, &resource_type) {
        return PolicyDecisionMetadata {
            decision: PolicyDecision::Deny,
            matched_allow: Vec::new(),
            matched_deny: Vec::new(),
            reasons: vec!["invalid action/resource permission pair".to_string()],
        };
    }

    let mut matched_allow = Vec::new();
    let mut matched_deny = Vec::new();
    let mut reasons = Vec::new();

    // Evaluate each policy
    for policy in policies {
        // Skip policies that don't match the action or resource type
        if !policy.actions.contains(&action) || !policy.resource_types.contains(&resource_type) {
            continue;
        }

        // Skip policies that don't cover the evaluated resource scope
        if !policy_resources_match(&policy.resources, scope, policy.effect, &resource_type) {
            continue;
        }

        // Evaluate constraints if present (e.g., user attributes, time windows)
        // Constraints are JSON expressions that must evaluate to true for the policy to match
        if let Some(constraints) = &policy.constraints {
            let expression = parse_constraints(constraints);
            if !evaluate_constraints(&expression, context) {
                continue; // Constraints not satisfied, skip this policy
            }
        }

        // Policy matches: record it based on effect
        match policy.effect {
            PolicyEffect::Deny => {
                matched_deny.push(policy.id);
                reasons.push(format!("policy {} matched deny", policy.id));
            }
            PolicyEffect::Allow => {
                matched_allow.push(policy.id);
                reasons.push(format!("policy {} matched allow", policy.id));
            }
        }
    }

    // Apply deny-override semantics: Deny takes precedence
    let decision = if !matched_deny.is_empty() {
        PolicyDecision::Deny
    } else if !matched_allow.is_empty() {
        PolicyDecision::Allow
    } else {
        // No policies matched: default deny
        PolicyDecision::Deny
    };

    PolicyDecisionMetadata {
        decision,
        matched_allow,
        matched_deny,
        reasons,
    }
}

/// Decides whether a policy's resource patterns apply to the evaluated scope.
///
/// An empty pattern list is an unscoped policy and participates in every scope.
/// For a concrete object, any matching pattern applies. For a collection-wide
/// check, only a pattern that covers the whole resource type can grant it; an
/// object-scoped Deny still applies so denying one object is never weakened
/// into "no deny" for a request that names no object.
fn policy_resources_match(
    resources: &[String],
    scope: ResourceScope<'_>,
    effect: PolicyEffect,
    resource_type: &ResourceType,
) -> bool {
    if resources.is_empty() {
        return true;
    }

    match scope {
        ResourceScope::Object(resource_id) => resources
            .iter()
            .any(|pattern| matches_resource_pattern(pattern, resource_id)),
        ResourceScope::AnyObject => true,
        ResourceScope::Collection => {
            if resources
                .iter()
                .any(|pattern| pattern_covers_whole_type(pattern, resource_type))
            {
                return true;
            }
            effect == PolicyEffect::Deny
        }
    }
}

/// Whether `pattern` matches every object id of `resource_type`.
///
/// A pattern made only of `*` covers every type. A `<type>:<wildcards>` pattern
/// covers the whole named type when the prefix is that type (or `*`) and the id
/// part is non-empty and made only of `*` globs. An exact id, a partial glob
/// such as `inventory:ab*`, a `?` glob, and any `re:` pattern are object-scoped:
/// they cannot prove collection authority, so a collection-wide Allow refuses
/// them.
fn pattern_covers_whole_type(pattern: &str, resource_type: &ResourceType) -> bool {
    let wildcards_only = |value: &str| !value.is_empty() && value.bytes().all(|b| b == b'*');
    match pattern.split_once(':') {
        None => wildcards_only(pattern),
        Some((prefix, object_id)) => {
            (prefix == "*" || prefix == resource_type.as_str()) && wildcards_only(object_id)
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use uuid::Uuid;

    use super::*;

    fn policy_with_resources(effect: PolicyEffect, resources: Vec<String>) -> Policy {
        Policy {
            id: Uuid::now_v7(),
            name: "policy".to_string(),
            description: None,
            effect,
            actions: vec![Action::Read],
            resource_types: vec![ResourceType::ConnectionTarget],
            constraints: Some(json!({"attributes": {"env": "prod"}})),
            subjects: Vec::new(),
            resources,
            enabled: true,
        }
    }

    #[test]
    fn evaluates_resource_scoped_policies() {
        let policy =
            policy_with_resources(PolicyEffect::Allow, vec!["connection_target:*".to_string()]);
        let context = json!({"attributes": {"env": "prod"}});
        let decision = evaluate_policies_with_metadata(
            &[policy],
            Action::Read,
            ResourceType::ConnectionTarget,
            Some("connection_target:abc"),
            &context,
        )
        .decision;
        assert_eq!(decision, PolicyDecision::Allow);
    }

    #[test]
    fn skips_policy_when_resource_mismatch() {
        let policy = policy_with_resources(
            PolicyEffect::Allow,
            vec!["connection_target:abc".to_string()],
        );
        let context = json!({"attributes": {"env": "prod"}});
        let decision = evaluate_policies_with_metadata(
            &[policy],
            Action::Read,
            ResourceType::ConnectionTarget,
            Some("connection_target:def"),
            &context,
        )
        .decision;
        assert_eq!(decision, PolicyDecision::Deny);
    }

    fn read_policy(effect: PolicyEffect, resources: Vec<String>) -> Policy {
        Policy {
            id: Uuid::now_v7(),
            name: "policy".to_string(),
            description: None,
            effect,
            actions: vec![Action::Read],
            resource_types: vec![ResourceType::ConnectionTarget],
            constraints: None,
            subjects: Vec::new(),
            resources,
            enabled: true,
        }
    }

    fn decide(policies: &[Policy], resource_id: Option<&str>) -> PolicyDecision {
        evaluate_policies(
            policies,
            Action::Read,
            ResourceType::ConnectionTarget,
            resource_id,
        )
    }

    #[test]
    fn object_scoped_allow_grants_only_its_own_object_and_never_the_collection() {
        let policies = [read_policy(
            PolicyEffect::Allow,
            vec!["connection_target:abc".to_string()],
        )];

        assert_eq!(
            decide(&policies, Some("connection_target:abc")),
            PolicyDecision::Allow
        );
        assert_eq!(
            decide(&policies, Some("connection_target:def")),
            PolicyDecision::Deny
        );
        assert_eq!(
            decide(&policies, None),
            PolicyDecision::Deny,
            "a grant on one object must not authorize a collection-wide check"
        );
    }

    #[test]
    fn collection_wide_allow_patterns_grant_collection_access() {
        for resources in [
            Vec::new(),
            vec!["*".to_string()],
            vec!["**".to_string()],
            vec!["*:*".to_string()],
            vec!["connection_target:*".to_string()],
        ] {
            let policies = [read_policy(PolicyEffect::Allow, resources.clone())];
            assert_eq!(
                decide(&policies, None),
                PolicyDecision::Allow,
                "{resources:?} must keep collection-wide authority"
            );
        }
    }

    #[test]
    fn collection_wide_check_refuses_object_scoped_allow_patterns() {
        for pattern in [
            "connection_target:abc",
            "connection_target:abc*",
            "connection_target:?",
            "re:connection_target:.*",
            "abc",
            "inventory:*",
        ] {
            let policies = [read_policy(PolicyEffect::Allow, vec![pattern.to_string()])];
            assert_eq!(
                decide(&policies, None),
                PolicyDecision::Deny,
                "{pattern} is object-scoped or names another type"
            );
        }
    }

    #[test]
    fn object_scoped_deny_keeps_its_veto_on_a_collection_wide_check() {
        let allow = read_policy(PolicyEffect::Allow, vec!["*".to_string()]);
        let deny = read_policy(
            PolicyEffect::Deny,
            vec!["connection_target:abc".to_string()],
        );
        assert_eq!(
            decide(&[allow.clone()], None),
            PolicyDecision::Allow,
            "the global allow alone permits the collection"
        );
        assert_eq!(
            decide(&[allow.clone(), deny.clone()], None),
            PolicyDecision::Deny,
            "an object-scoped deny must not be dropped when no object is named"
        );
        assert_eq!(
            decide(
                &[allow.clone(), deny.clone()],
                Some("connection_target:def")
            ),
            PolicyDecision::Allow,
            "the deny only covers its own object"
        );
        assert_eq!(
            decide(&[allow, deny], Some("connection_target:abc")),
            PolicyDecision::Deny
        );
    }

    #[test]
    fn any_object_capability_keeps_object_scoped_allow_for_introspection() {
        let context = json!({});
        let policies = [read_policy(
            PolicyEffect::Allow,
            vec!["connection_target:abc".to_string()],
        )];

        assert_eq!(
            evaluate_policies_for_any_object(
                &policies,
                Action::Read,
                ResourceType::ConnectionTarget,
                &context,
            )
            .decision,
            PolicyDecision::Allow,
            "the principal can read at least one object"
        );
        assert_eq!(
            evaluate_policies_for_any_object(
                &[],
                Action::Read,
                ResourceType::ConnectionTarget,
                &context,
            )
            .decision,
            PolicyDecision::Deny
        );
    }
}
