//! Stored-secret projection for `connconf_record.params`.
//!
//! A credential leaf (`credentials.password`, `credentials.private_key`,
//! `credentials.passphrase`, including SSH `jump` hops) is never a place for a
//! plaintext credential in this context. The `connection_config:record`
//! secret-usage binding is the single authority for "this leaf references a
//! stored secret" — the same rows the credential reveal endpoint, the
//! effective-config resolver fence and the connect-time secret fence read — and
//! the encrypted secret store is the only place a credential value lives.
//!
//! Consequently:
//!
//! * a write keeps a leaf only when it is the record's own bound secret id; every
//!   other value is materialized through the canonical secret-field intent
//!   service and replaced by the id it returns, so `params` stores references
//!   and never plaintext ([`plan_credential_params`],
//!   [`finalize_credential_params`]);
//! * a read drops every leaf that is not a bound reference, so a row written
//!   before this rule — or by a writer outside the REST surface — still cannot
//!   disclose a literal ([`redact_unbound_credentials`]);
//! * the repository refuses to persist a plaintext leaf at all, so a future
//!   writer that skips the normalization fails closed instead of storing a
//!   credential in the clear ([`ensure_no_plaintext_credentials`]).
//!
//! # Saved values written before this rule
//!
//! A row can still hold a plaintext credential from before this projection
//! existed. Reads redact it, so the client cannot see it and its absence from a
//! later payload cannot mean "remove it" — unlike a bound reference, which the
//! client does see. [`carry_over_stored_credentials`] therefore restores such a
//! stored literal into an update that does not address it, and the write path
//! then materializes it, so an edit never destroys a working saved credential.
//! A startup migration moves the remaining literals into the encrypted store
//! before the listener binds; [`plan_credential_params`] identifies the
//! leaves it has to take.
//!
//! `credentials.username` (and RDP `credentials.domain`) is identity, not a
//! secret, so it is not listed — the same split the connect path's
//! stored-credential fence uses.

use std::collections::HashSet;

use serde_json::{Map, Value};
use uuid::Uuid;

use super::record::is_unset_sentinel;
use piping_inventory_domain::errors::AppError;

/// Credential leaf names that always carry a stored secret.
pub const CREDENTIAL_SECRET_FIELDS: [&str; 3] = ["password", "private_key", "passphrase"];

/// One credential leaf addressed by its resolver-style dotted path, e.g.
/// `credentials.private_key` or `jump.0.credentials.password`. The path matches
/// the effective-config attribution keys, so a merged tree can be redacted
/// against the record that contributed each leaf.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CredentialLeaf {
    pub field_key: String,
    pub value: String,
}

/// A params tree ready to persist plus the literal credential values that must
/// be stored as encrypted secrets before it can be written.
#[derive(Debug, Clone, PartialEq)]
pub struct CredentialParamWrite {
    pub params: Value,
    pub literals: Vec<CredentialLeaf>,
}

/// What a credential leaf holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LeafValue<'a> {
    /// A non-empty string.
    Text(&'a str),
    /// Absent: `null`, an empty string, or whitespace only.
    Absent,
    /// Explicit removal of a value inherited from another record.
    Unset,
    /// Neither a string nor absent. Never persisted and never returned.
    Invalid,
}

/// What to do with one credential leaf while rewriting a tree.
enum LeafAction {
    Keep,
    Drop,
    Replace(String),
}

/// The projection being applied to one params tree.
enum Mode<'a> {
    /// Split a write payload into what may be stored now and what must be
    /// materialized first.
    Plan {
        bound: &'a [(String, Uuid)],
        literals: &'a mut Vec<CredentialLeaf>,
    },
    /// Rebuild the tree with the secret ids the materialization produced.
    Finalize {
        references: &'a [(String, Uuid)],
        bound: &'a [(String, Uuid)],
    },
    /// Keep only the bound references of a stored tree.
    Redact { bound: &'a [(String, Uuid)] },
    /// Refuse to persist a plaintext credential at all.
    Guard,
}

pub(crate) fn is_credential_field(key: &str) -> bool {
    let key = key.trim().to_ascii_lowercase();
    CREDENTIAL_SECRET_FIELDS.contains(&key.as_str())
}

fn join_path(path: &str, segment: &str) -> String {
    if path.is_empty() {
        segment.to_string()
    } else {
        format!("{path}.{segment}")
    }
}

fn leaf_value(value: &Value) -> LeafValue<'_> {
    match value {
        value if is_unset_sentinel(value) => LeafValue::Unset,
        Value::Null => LeafValue::Absent,
        Value::String(text) if text.trim().is_empty() => LeafValue::Absent,
        Value::String(text) => LeafValue::Text(text),
        _ => LeafValue::Invalid,
    }
}

/// Rebuild a params tree, applying `mode` to every credential leaf.
///
/// Non-credential nodes are copied through unchanged, so the caller's object and
/// array shape — and every array index used in a dotted path — survives.
fn rewrite(value: &Value, path: &str, mode: &mut Mode<'_>) -> Result<Value, AppError> {
    match value {
        Value::Object(map) => {
            let mut out = Map::with_capacity(map.len());
            for (key, child) in map {
                let child_path = join_path(path, key);
                if !is_credential_field(key) {
                    out.insert(key.clone(), rewrite(child, &child_path, mode)?);
                    continue;
                }
                match decide(mode, &child_path, leaf_value(child))? {
                    LeafAction::Keep => {
                        out.insert(key.clone(), child.clone());
                    }
                    LeafAction::Replace(replacement) => {
                        out.insert(key.clone(), Value::String(replacement));
                    }
                    LeafAction::Drop => {}
                }
            }
            Ok(Value::Object(out))
        }
        Value::Array(items) => {
            let mut out = Vec::with_capacity(items.len());
            for (index, child) in items.iter().enumerate() {
                out.push(rewrite(child, &join_path(path, &index.to_string()), mode)?);
            }
            Ok(Value::Array(out))
        }
        other => Ok(other.clone()),
    }
}

fn decide(
    mode: &mut Mode<'_>,
    field_key: &str,
    leaf: LeafValue<'_>,
) -> Result<LeafAction, AppError> {
    match mode {
        Mode::Plan { bound, literals } => {
            let bound: &[(String, Uuid)] = &**bound;
            let literals: &mut Vec<CredentialLeaf> = &mut **literals;
            match leaf {
                LeafValue::Text(value) if is_bound_reference(bound, field_key, value) => {
                    Ok(LeafAction::Keep)
                }
                LeafValue::Text(value) if secret_reference(value).is_some() => {
                    Err(unbound_reference_error(field_key))
                }
                LeafValue::Text(value) => {
                    literals.push(CredentialLeaf {
                        field_key: field_key.to_string(),
                        value: value.to_string(),
                    });
                    Ok(LeafAction::Drop)
                }
                LeafValue::Absent => Ok(LeafAction::Drop),
                LeafValue::Unset => Ok(LeafAction::Keep),
                LeafValue::Invalid => Err(not_a_string_error(field_key)),
            }
        }
        Mode::Finalize { references, bound } => {
            let references: &[(String, Uuid)] = &**references;
            let bound: &[(String, Uuid)] = &**bound;
            Ok(match (reference_for(references, field_key), leaf) {
                (_, LeafValue::Unset) => LeafAction::Keep,
                (Some(secret_id), _) => LeafAction::Replace(secret_id.to_string()),
                (None, LeafValue::Text(value)) if is_bound_reference(bound, field_key, value) => {
                    LeafAction::Keep
                }
                (None, _) => LeafAction::Drop,
            })
        }
        Mode::Redact { bound } => {
            let bound: &[(String, Uuid)] = &**bound;
            Ok(match leaf {
                LeafValue::Unset => LeafAction::Keep,
                LeafValue::Text(value) if is_bound_reference(bound, field_key, value) => {
                    LeafAction::Keep
                }
                LeafValue::Text(_) | LeafValue::Absent | LeafValue::Invalid => LeafAction::Drop,
            })
        }
        Mode::Guard => match leaf {
            LeafValue::Unset => Ok(LeafAction::Keep),
            LeafValue::Text(value) if secret_reference(value).is_some() => Ok(LeafAction::Keep),
            LeafValue::Text(_) => Err(AppError::Validation(format!(
                "params.{field_key} carries a plaintext credential; store it as a connection-config secret field"
            ))),
            LeafValue::Invalid => Err(not_a_string_error(field_key)),
            LeafValue::Absent => Ok(LeafAction::Drop),
        },
    }
}

fn unbound_reference_error(field_key: &str) -> AppError {
    AppError::Validation(format!(
        "params.{field_key} names a secret that is not bound to this connection-config record"
    ))
}

fn not_a_string_error(field_key: &str) -> AppError {
    AppError::Validation(format!("params.{field_key} must be a string"))
}

/// The canonical secret id a leaf value names, if it is a bare UUID.
fn secret_reference(value: &str) -> Option<Uuid> {
    Uuid::parse_str(value.trim()).ok()
}

fn reference_for(references: &[(String, Uuid)], field_key: &str) -> Option<Uuid> {
    references
        .iter()
        .find(|(key, _)| key == field_key)
        .map(|(_, secret_id)| *secret_id)
}

/// Whether `value` is exactly the secret `field_key` is bound to for this
/// record. The binding row — not the value's shape — decides.
pub fn is_bound_reference(bound: &[(String, Uuid)], field_key: &str, value: &str) -> bool {
    let Some(secret_id) = secret_reference(value) else {
        return false;
    };
    reference_for(bound, field_key) == Some(secret_id)
}

/// Split a params tree into what may be persisted now and the plaintext values
/// that must go through the secret store first.
///
/// A leaf that names a UUID the record does not own is refused: it would be a
/// dangling reference the connect-time fence silently ignores, and treating it
/// as a literal would store a UUID as if it were a password.
pub fn plan_credential_params(
    params: &Value,
    bound: &[(String, Uuid)],
) -> Result<CredentialParamWrite, AppError> {
    let mut literals = Vec::new();
    let params = rewrite(
        params,
        "",
        &mut Mode::Plan {
            bound,
            literals: &mut literals,
        },
    )?;
    Ok(CredentialParamWrite { params, literals })
}

/// Build the tree to persist from the caller's params and the secret ids the
/// materialization produced.
///
/// A credential leaf without a reference is dropped rather than written as a
/// literal, so an unsuccessful materialization leaves the credential absent
/// instead of in the clear; a leaf that is already the record's bound reference
/// stays, so an edit that re-sends the reference changes nothing.
pub fn finalize_credential_params(
    original: &Value,
    references: &[(String, Uuid)],
    bound: &[(String, Uuid)],
) -> Result<Value, AppError> {
    rewrite(original, "", &mut Mode::Finalize { references, bound })
}

/// Drop every credential leaf that is not a bound reference.
///
/// A bound reference stays in place: it is not a credential value, and an editor
/// must be able to save the record back unchanged.
pub fn redact_unbound_credentials(params: &Value, bound: &[(String, Uuid)]) -> Value {
    rewrite(params, "", &mut Mode::Redact { bound }).unwrap_or_else(|_| Value::Object(Map::new()))
}

pub(crate) fn retained_bound_credential_fields(
    params: &Value,
    bound: &[(String, Uuid)],
) -> HashSet<String> {
    let mut leaves = Vec::new();
    collect_credential_text(params, "", &mut leaves);
    leaves
        .into_iter()
        .filter(|leaf| is_bound_reference(bound, &leaf.field_key, &leaf.value))
        .map(|leaf| leaf.field_key)
        .collect()
}

/// Persistence invariant: no plaintext credential leaf reaches `params`.
///
/// The write path materializes literals before it calls the repository; this
/// guard is what keeps a writer that bypasses that path from storing one.
pub fn ensure_no_plaintext_credentials(params: &Value) -> Result<(), AppError> {
    rewrite(params, "", &mut Mode::Guard).map(|_| ())
}

/// Collect the non-empty text of every credential leaf, with its dotted path.
fn collect_credential_text(value: &Value, path: &str, out: &mut Vec<CredentialLeaf>) {
    match value {
        Value::Object(map) => {
            for (key, child) in map {
                let child_path = join_path(path, key);
                if is_credential_field(key) {
                    if let LeafValue::Text(text) = leaf_value(child) {
                        out.push(CredentialLeaf {
                            field_key: child_path,
                            value: text.to_string(),
                        });
                    }
                    continue;
                }
                collect_credential_text(child, &child_path, out);
            }
        }
        Value::Array(items) => {
            for (index, child) in items.iter().enumerate() {
                collect_credential_text(child, &join_path(path, &index.to_string()), out);
            }
        }
        _ => {}
    }
}

/// Paths of every credential leaf present in a tree, whatever it holds.
fn credential_paths(value: &Value, path: &str, out: &mut HashSet<String>) {
    match value {
        Value::Object(map) => {
            for (key, child) in map {
                let child_path = join_path(path, key);
                if is_credential_field(key) {
                    out.insert(child_path);
                    continue;
                }
                credential_paths(child, &child_path, out);
            }
        }
        Value::Array(items) => {
            for (index, child) in items.iter().enumerate() {
                credential_paths(child, &join_path(path, &index.to_string()), out);
            }
        }
        _ => {}
    }
}

/// Put a leaf back at its dotted path.
///
/// Object segments are created as needed; an array segment must already exist,
/// because a missing hop is not something this projection may invent.
fn set_leaf(tree: &mut Value, path: &str, leaf: Value) -> bool {
    let segments: Vec<&str> = path.split('.').collect();
    let Some((last, parents)) = segments.split_last() else {
        return false;
    };
    let mut cursor = tree;
    for segment in parents {
        cursor = match cursor {
            Value::Object(map) => map
                .entry((*segment).to_string())
                .or_insert_with(|| Value::Object(Map::new())),
            Value::Array(items) => match segment
                .parse::<usize>()
                .ok()
                .and_then(|index| items.get_mut(index))
            {
                Some(child) => child,
                None => return false,
            },
            _ => return false,
        };
    }
    match cursor {
        Value::Object(map) => {
            map.insert((*last).to_string(), leaf);
            true
        }
        _ => false,
    }
}

/// Restore a stored plaintext credential that the incoming payload does not
/// address.
///
/// A plaintext leaf of a row written before this projection is redacted from
/// every ordinary read, so the client cannot have seen it and cannot have meant
/// to remove it. Without this step an unrelated edit (a port change, a rename)
/// would silently destroy a saved credential. A leaf the payload does address —
/// including an explicit empty value — stays the caller's decision, and a bound
/// reference is never carried over because the client does see it.
pub fn carry_over_stored_credentials(
    incoming: &Value,
    stored: &Value,
    bound: &[(String, Uuid)],
) -> Value {
    let mut present = HashSet::new();
    credential_paths(incoming, "", &mut present);
    let mut stored_leaves = Vec::new();
    collect_credential_text(stored, "", &mut stored_leaves);

    let mut carried = incoming.clone();
    for leaf in stored_leaves {
        if present.contains(&leaf.field_key)
            || is_bound_reference(bound, &leaf.field_key, &leaf.value)
        {
            continue;
        }
        set_leaf(&mut carried, &leaf.field_key, Value::String(leaf.value));
    }
    carried
}

#[cfg(test)]
mod tests {
    use super::{
        CredentialLeaf, carry_over_stored_credentials, ensure_no_plaintext_credentials,
        finalize_credential_params, is_bound_reference, plan_credential_params,
        redact_unbound_credentials,
    };
    use piping_inventory_domain::errors::AppError;
    use serde_json::json;
    use uuid::Uuid;

    fn bound(field_key: &str, secret_id: Uuid) -> Vec<(String, Uuid)> {
        vec![(field_key.to_string(), secret_id)]
    }

    #[test]
    fn inherited_credential_clear_survives_every_projection() {
        let params = json!({
            "credentials": {"password": {"unset": true}},
            "jump": [{"credentials": {"private_key": {"unset": true}}}]
        });
        let planned = plan_credential_params(&params, &[]).expect("valid inherited clear");
        assert!(planned.literals.is_empty());
        assert_eq!(planned.params, params);
        assert_eq!(
            finalize_credential_params(&params, &[], &[]).expect("clear finalization"),
            params
        );
        assert_eq!(redact_unbound_credentials(&params, &[]), params);
        ensure_no_plaintext_credentials(&params).expect("clear markers contain no secret");
        assert_eq!(
            carry_over_stored_credentials(
                &params,
                &json!({"credentials": {"password": "legacy-value"}}),
                &[],
            ),
            params,
            "an explicit clear must not restore the hidden legacy credential"
        );
        assert!(
            plan_credential_params(
                &json!({"credentials": {"password": {"unset": true, "extra": 1}}}),
                &[],
            )
            .is_err(),
            "only the exact clear marker is supported"
        );
    }

    #[test]
    fn plaintext_credentials_are_split_off_for_materialization() {
        let secret_id = Uuid::now_v7();
        let params = json!({
            "host": "host.example",
            "credentials": { "username": "ops", "password": "plaintext-canary" },
            "jump": [{ "connconf_record_id": "a", "credentials": { "private_key": "key-canary" } }]
        });

        let plan = plan_credential_params(&params, &bound("credentials.passphrase", secret_id))
            .expect("plaintext plan");

        assert_eq!(
            plan.literals,
            vec![
                CredentialLeaf {
                    field_key: "credentials.password".into(),
                    value: "plaintext-canary".into(),
                },
                CredentialLeaf {
                    field_key: "jump.0.credentials.private_key".into(),
                    value: "key-canary".into(),
                },
            ]
        );
        assert_eq!(
            plan.params,
            json!({
                "host": "host.example",
                "credentials": { "username": "ops" },
                "jump": [{ "connconf_record_id": "a", "credentials": {} }]
            })
        );
    }

    #[test]
    fn a_bound_secret_reference_survives_a_write_unchanged() {
        let secret_id = Uuid::now_v7();
        let params = json!({ "credentials": { "password": secret_id.to_string() } });

        let plan = plan_credential_params(&params, &bound("credentials.password", secret_id))
            .expect("bound plan");

        assert!(plan.literals.is_empty());
        assert_eq!(plan.params, params);
    }

    #[test]
    fn an_unbound_secret_reference_is_refused_instead_of_stored_as_a_password() {
        let params = json!({ "credentials": { "password": Uuid::now_v7().to_string() } });

        let result = plan_credential_params(&params, &[]);

        assert!(
            matches!(&result, Err(AppError::Validation(message)) if message.contains("not bound")),
            "unexpected result: {result:?}"
        );
    }

    #[test]
    fn credential_keys_are_matched_case_insensitively_and_must_be_strings() {
        let params = json!({ "credentials": { "PASSWORD": "plaintext-canary" } });
        let plan = plan_credential_params(&params, &[]).expect("case-insensitive plan");
        assert_eq!(plan.literals.len(), 1);
        assert!(plan.params["credentials"].get("PASSWORD").is_none());

        let nested = json!({ "credentials": { "password": { "value": "plaintext-canary" } } });
        assert!(plan_credential_params(&nested, &[]).is_err());
    }

    #[test]
    fn finalize_replaces_materialized_leaves_and_drops_unreferenced_ones() {
        let secret_id = Uuid::now_v7();
        let params = json!({
            "credentials": { "username": "ops", "password": "plaintext-canary", "private_key": "" }
        });

        let finalized = finalize_credential_params(
            &params,
            &[("credentials.password".to_string(), secret_id)],
            &[],
        )
        .expect("finalize");

        assert_eq!(
            finalized,
            json!({ "credentials": { "username": "ops", "password": secret_id.to_string() } })
        );
    }

    #[test]
    fn finalize_keeps_a_bound_reference_the_caller_resent() {
        let secret_id = Uuid::now_v7();
        let params = json!({
            "credentials": { "username": "ops", "password": secret_id.to_string() }
        });
        let bound = bound("credentials.password", secret_id);

        let finalized =
            finalize_credential_params(&params, &[], &bound).expect("finalize bound reference");

        assert_eq!(finalized, params);
    }

    #[test]
    fn redaction_keeps_only_bound_references_and_never_a_literal() {
        let secret_id = Uuid::now_v7();
        let params = json!({
            "host": "host.example",
            "credentials": { "username": "ops", "password": secret_id.to_string(), "private_key": "legacy-canary" }
        });

        let redacted =
            redact_unbound_credentials(&params, &bound("credentials.password", secret_id));

        assert_eq!(
            redacted,
            json!({
                "host": "host.example",
                "credentials": { "username": "ops", "password": secret_id.to_string() }
            })
        );
        assert!(!redacted.to_string().contains("legacy-canary"));
    }

    #[test]
    fn persistence_guard_refuses_a_plaintext_leaf_anywhere_in_the_tree() {
        assert!(ensure_no_plaintext_credentials(&json!({ "host": "host.example" })).is_ok());
        assert!(
            ensure_no_plaintext_credentials(&json!({
                "jump": [{ "credentials": { "password": "plaintext-canary" } }]
            }))
            .is_err()
        );
    }

    #[test]
    fn an_unrelated_edit_does_not_destroy_a_saved_plaintext_credential() {
        let secret_id = Uuid::now_v7();
        let stored = json!({
            "host": "host.example",
            "port": 22,
            "credentials": { "username": "ops", "password": "legacy-canary" }
        });
        let incoming = json!({
            "host": "host.example",
            "port": 2222,
            "credentials": { "username": "ops" }
        });
        let bound = bound("credentials.private_key", secret_id);

        let carried = carry_over_stored_credentials(&incoming, &stored, &bound);

        assert_eq!(carried["port"], json!(2222));
        assert_eq!(carried["credentials"]["password"], json!("legacy-canary"));
    }

    #[test]
    fn a_bound_reference_or_an_explicit_empty_value_is_not_carried_over() {
        let secret_id = Uuid::now_v7();
        let stored = json!({
            "credentials": { "password": secret_id.to_string(), "private_key": "legacy-canary" }
        });
        let bound = bound("credentials.password", secret_id);

        let unrelated_edit = json!({ "host": "host.example" });
        let carried = carry_over_stored_credentials(&unrelated_edit, &stored, &bound);
        assert_eq!(
            carried,
            json!({ "host": "host.example", "credentials": { "private_key": "legacy-canary" } })
        );
        assert!(is_bound_reference(
            &bound,
            "credentials.password",
            &secret_id.to_string()
        ));

        let explicit_clear = json!({ "credentials": { "private_key": "" } });
        let carried = carry_over_stored_credentials(&explicit_clear, &stored, &bound);
        assert_eq!(carried, json!({ "credentials": { "private_key": "" } }));
    }
}
