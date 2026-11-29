use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;

use reqwest::Method;
use serde::de::{self, MapAccess, Visitor};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Number, Value};

use crate::integrations::netbox::{
    NetboxClient, NetboxPrecondition, NetboxRequestError, NetboxResourceDescriptor,
    NetboxResourceRegistry, NetboxResponse,
};
use piping_inventory_domain::errors::AppError;

const DEFAULT_BULK_CHUNK_SIZE: usize = 100;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NetboxPage {
    pub count: usize,
    pub results: Vec<Value>,
    pub next: Option<String>,
    pub previous: Option<String>,
}

struct SampleEnvelope(Map<String, Value>);

impl<'de> Deserialize<'de> for SampleEnvelope {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct EnvelopeVisitor;

        impl<'de> Visitor<'de> for EnvelopeVisitor {
            type Value = SampleEnvelope;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a NetBox list envelope")
            }

            fn visit_map<M: MapAccess<'de>>(self, mut entries: M) -> Result<Self::Value, M::Error> {
                let mut envelope = Map::new();
                while let Some((name, value)) = entries.next_entry()? {
                    if envelope.insert(name, value).is_some() {
                        return Err(de::Error::custom("duplicate NetBox envelope member"));
                    }
                }
                Ok(SampleEnvelope(envelope))
            }
        }

        deserializer.deserialize_map(EnvelopeVisitor)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BulkFailure {
    pub index: usize,
    pub id: Option<Value>,
    pub message: String,
    pub details: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BulkResult {
    pub succeeded_ids: Vec<Value>,
    pub failed: Vec<BulkFailure>,
}

pub struct NetboxRepository {
    client: NetboxClient,
    registry: Arc<NetboxResourceRegistry>,
    bulk_chunk_size: usize,
}

impl NetboxRepository {
    pub fn new(client: NetboxClient, registry: Arc<NetboxResourceRegistry>) -> Self {
        Self {
            client,
            registry,
            bulk_chunk_size: DEFAULT_BULK_CHUNK_SIZE,
        }
    }

    pub async fn create_webhook(&self, payload: &Value) -> Result<Value, AppError> {
        self.client.create_webhook(payload).await
    }

    pub async fn update_webhook(
        &self,
        webhook_id: impl ToString,
        payload: &Value,
    ) -> Result<Value, AppError> {
        self.client.update_webhook(webhook_id, payload).await
    }

    pub async fn delete_webhook(&self, webhook_id: impl ToString) -> Result<(), AppError> {
        self.client.delete_webhook(webhook_id).await
    }

    fn descriptor(&self, resource_key: &str) -> Result<&NetboxResourceDescriptor, AppError> {
        self.registry.get_descriptor(resource_key).ok_or_else(|| {
            AppError::Validation(format!(
                "Resource '{}' not found in NetBox registry",
                resource_key
            ))
        })
    }

    fn json_number(value: usize) -> Value {
        Value::Number(Number::from(value as u64))
    }

    fn value_to_scalar_string(value: &Value) -> Option<String> {
        match value {
            Value::String(value) => Some(value.clone()),
            Value::Number(value) => Some(value.to_string()),
            Value::Bool(value) => Some(value.to_string()),
            _ => None,
        }
    }

    fn extract_id(value: &Value) -> Option<Value> {
        match value {
            Value::Object(map) => map.get("id").cloned(),
            _ => None,
        }
    }

    fn extract_error_message(value: &Value) -> String {
        if let Value::Object(map) = value {
            for key in ["message", "error", "detail"] {
                if let Some(Value::String(message)) = map.get(key) {
                    return message.clone();
                }
            }
            if let Some(errors) = map.get("errors") {
                return errors.to_string();
            }
        }
        value.to_string()
    }

    fn extract_error_details(value: &Value) -> Option<Value> {
        if let Value::Object(map) = value {
            if let Some(details) = map.get("details") {
                return Some(details.clone());
            }
            if let Some(errors) = map.get("errors") {
                return Some(errors.clone());
            }
        }
        None
    }

    fn normalize_payload(value: Value) -> Result<Map<String, Value>, AppError> {
        match value {
            Value::Object(map) => Ok(map),
            _ => Err(AppError::Validation(
                "NetBox payload must be a JSON object".to_string(),
            )),
        }
    }

    fn validate_filter_keys(
        descriptor: &NetboxResourceDescriptor,
        filters: &HashMap<String, Value>,
    ) -> Result<(), AppError> {
        let extra_params = [
            "brief",
            "fields",
            "exclude",
            "depth",
            "render_config_context",
            "ordering",
        ];

        let mut invalid: Vec<String> = Vec::new();
        for key in filters.keys() {
            if extra_params.contains(&key.as_str()) {
                continue;
            }
            if !descriptor.filter_params.contains_key(key) {
                invalid.push(key.clone());
            }
        }

        if invalid.is_empty() {
            Ok(())
        } else {
            invalid.sort();
            Err(AppError::Validation(format!(
                "Unknown filter parameter(s) for '{}': {}",
                descriptor.resource_key,
                invalid.join(", ")
            )))
        }
    }

    pub async fn get(
        &self,
        resource_key: &str,
        resource_id: impl ToString,
        params: Option<HashMap<String, Value>>,
    ) -> Result<NetboxResponse, NetboxRequestError> {
        let descriptor = self.descriptor(resource_key)?;
        if !descriptor.supports_operation("get") {
            return Err(NetboxRequestError::Transport(AppError::Validation(
                format!("Resource '{}' does not support get operation", resource_key),
            )));
        }
        let path = descriptor.get_detail_path(&resource_id.to_string());
        let response = self
            .client
            .request_json(
                Method::GET,
                &path,
                params.as_ref(),
                None,
                NetboxPrecondition::Unconditional,
            )
            .await?;
        let (body, validator) = response.into_parts();
        Ok(NetboxResponse::from_parts(
            Self::normalize_detail_body(body),
            validator,
        ))
    }

    /// Keep the existing detail shape while the server-supplied validator
    /// travels with the body.
    fn normalize_detail_body(response: Value) -> Value {
        if response.is_null() || response.is_object() {
            return response;
        }
        match response {
            Value::Array(values) => values.into_iter().next().unwrap_or(Value::Null),
            _ => Value::Null,
        }
    }

    fn parse_list_response(response: Value) -> Result<NetboxPage, AppError> {
        let invalid = || AppError::Validation("Invalid NetBox list response".to_string());
        let page = match response {
            Value::Array(results) => NetboxPage {
                count: results.len(),
                results,
                next: None,
                previous: None,
            },
            object @ Value::Object(_) => serde_json::from_value(object).map_err(|_| invalid())?,
            _ => return Err(invalid()),
        };
        if !Self::valid_list_page(&page) {
            return Err(invalid());
        }
        Ok(page)
    }

    fn valid_list_page(page: &NetboxPage) -> bool {
        page.count >= page.results.len() && page.results.iter().all(Value::is_object)
    }

    pub async fn list(
        &self,
        resource_key: &str,
        limit: Option<usize>,
        offset: Option<usize>,
        filters: Option<HashMap<String, Value>>,
        ordering: Option<String>,
    ) -> Result<NetboxPage, AppError> {
        let descriptor = self.descriptor(resource_key)?;
        if !descriptor.supports_operation("list") {
            return Err(AppError::Validation(format!(
                "Resource '{}' does not support list operation",
                resource_key
            )));
        }

        let mut params: HashMap<String, Value> = HashMap::new();
        if let Some(limit) = limit {
            params.insert("limit".to_string(), Self::json_number(limit));
        }
        if let Some(offset) = offset {
            params.insert("offset".to_string(), Self::json_number(offset));
        }

        let mut ordering_value = ordering;
        if let Some(mut filters) = filters {
            filters.retain(|_, value| !value.is_null());
            if let Some(ordering_override) = filters.remove("ordering")
                && ordering_value.is_none()
            {
                ordering_value = Self::value_to_scalar_string(&ordering_override);
            }
            Self::validate_filter_keys(descriptor, &filters)?;
            for (key, value) in filters {
                params.insert(key, value);
            }
        }

        if let Some(ordering) = ordering_value
            && descriptor.ordering_supported
            && !ordering.is_empty()
        {
            params.insert("ordering".to_string(), Value::String(ordering));
        }

        let response = self
            .client
            .request_json(
                Method::GET,
                &descriptor.list_path,
                Some(&params),
                None,
                NetboxPrecondition::Unconditional,
            )
            .await?
            .into_body();
        Self::parse_list_response(response)
    }

    /// Read at most one object from the first page of the proved LIST resource.
    pub(crate) async fn sample_record(
        &self,
        resource_key: &str,
    ) -> Result<Option<Value>, AppError> {
        let descriptor = self.descriptor(resource_key)?;
        if !descriptor.supports_operation("list") {
            return Err(AppError::Validation(format!(
                "Resource '{}' does not support list operation",
                resource_key
            )));
        }
        let guard = self
            .registry
            .sample_list_envelope_guard(resource_key)
            .ok_or_else(|| {
                AppError::Validation("model has no proved paginated list envelope".into())
            })?;
        let page = self.client.get_sample_page(&descriptor.list_path).await?;
        Self::parse_sample_page(&page, guard.as_ref())
    }

    fn parse_sample_page(
        body: &[u8],
        guard: Option<&jsonschema::Validator>,
    ) -> Result<Option<Value>, AppError> {
        let invalid = || AppError::External("netbox_sample:envelope".to_string());
        // Keep explicit null distinct from an omitted key for the schema's required members.
        let SampleEnvelope(members) = serde_json::from_slice(body).map_err(|_| invalid())?;
        let envelope = Value::Object(members);
        if guard.is_some_and(|guard| !guard.is_valid(&envelope)) {
            return Err(invalid());
        }
        let mut page = Self::parse_list_response(envelope).map_err(|_| invalid())?;
        if page.results.len() > 1
            || page.previous.is_some()
            || page.results.is_empty() != (page.count == 0)
            || page.next.is_some() != (page.count > 1)
        {
            return Err(invalid());
        }
        Ok(page.results.pop())
    }

    pub async fn create(&self, resource_key: &str, data: Value) -> Result<Value, AppError> {
        let descriptor = self.descriptor(resource_key)?;
        if !descriptor.supports_operation("create") {
            return Err(AppError::Validation(format!(
                "Resource '{}' does not support create operation",
                resource_key
            )));
        }
        let payload = Value::Object(Self::normalize_payload(data)?);
        Ok(self
            .client
            .request_json(
                Method::POST,
                &descriptor.list_path,
                None,
                Some(&payload),
                NetboxPrecondition::Unconditional,
            )
            .await?
            .into_body())
    }

    /// Update one mapped object.
    ///
    /// The precondition is required so an unconditional PATCH is a named caller
    /// decision instead of a default: there is no second conditional entry point
    /// that could bypass it.
    pub async fn update(
        &self,
        resource_key: &str,
        resource_id: impl ToString,
        data: Value,
        precondition: NetboxPrecondition<'_>,
    ) -> Result<NetboxResponse, NetboxRequestError> {
        let descriptor = self.descriptor(resource_key)?;
        if !descriptor.supports_operation("update") {
            return Err(NetboxRequestError::Transport(AppError::Validation(
                format!(
                    "Resource '{}' does not support update operation",
                    resource_key
                ),
            )));
        }
        let payload = Value::Object(Self::normalize_payload(data)?);
        let path = descriptor.get_detail_path(&resource_id.to_string());
        self.client
            .request_json(Method::PATCH, &path, None, Some(&payload), precondition)
            .await
    }

    /// Delete one mapped object under the same explicit precondition contract.
    pub async fn delete(
        &self,
        resource_key: &str,
        resource_id: impl ToString,
        precondition: NetboxPrecondition<'_>,
    ) -> Result<(), NetboxRequestError> {
        let descriptor = self.descriptor(resource_key)?;
        if !descriptor.supports_operation("delete") {
            return Err(NetboxRequestError::Transport(AppError::Validation(
                format!(
                    "Resource '{}' does not support delete operation",
                    resource_key
                ),
            )));
        }
        let path = descriptor.get_detail_path(&resource_id.to_string());
        self.client
            .request_json(Method::DELETE, &path, None, None, precondition)
            .await?;
        Ok(())
    }

    pub async fn bulk_create(
        &self,
        resource_key: &str,
        inputs: Vec<Value>,
    ) -> Result<BulkResult, AppError> {
        let descriptor = self.descriptor(resource_key)?;

        if inputs.is_empty() {
            return Ok(BulkResult {
                succeeded_ids: Vec::new(),
                failed: Vec::new(),
            });
        }

        // Fallback: NetBox 4.x exposes `bulk_update`/`bulk_delete` on most
        // resources but only single `create` (POST per row). When bulk_create
        // is absent, fan out to per-record POSTs so the sync engine works
        // uniformly without forcing every resource into a bulk-capable list.
        if !descriptor.supports_operation("bulk_create") {
            if !descriptor.supports_operation("create") {
                return Err(AppError::Validation(format!(
                    "Resource '{}' does not support create operations",
                    resource_key
                )));
            }
            let mut succeeded_ids: Vec<Value> = Vec::new();
            let mut failed: Vec<BulkFailure> = Vec::new();
            for (index, input) in inputs.into_iter().enumerate() {
                match self.create(resource_key, input).await {
                    Ok(value) => {
                        if let Some(id) = value.get("id").cloned() {
                            succeeded_ids.push(id);
                        }
                    }
                    Err(error) => {
                        failed.push(BulkFailure {
                            index,
                            id: None,
                            message: error.to_string(),
                            details: None,
                        });
                    }
                }
            }
            return Ok(BulkResult {
                succeeded_ids,
                failed,
            });
        }

        let chunk_size = self.bulk_chunk_size.max(1);
        let mut succeeded_ids = Vec::new();
        let mut failed = Vec::new();

        for (chunk_idx, chunk) in inputs.chunks(chunk_size).enumerate() {
            let result = self.bulk_create_native(descriptor, chunk).await?;
            let offset = chunk_idx * chunk_size;
            succeeded_ids.extend(result.succeeded_ids);
            for failure in result.failed {
                failed.push(BulkFailure {
                    index: failure.index + offset,
                    id: failure.id,
                    message: failure.message,
                    details: failure.details,
                });
            }
        }

        Ok(BulkResult {
            succeeded_ids,
            failed,
        })
    }

    async fn bulk_create_native(
        &self,
        descriptor: &NetboxResourceDescriptor,
        inputs: &[Value],
    ) -> Result<BulkResult, AppError> {
        let payload = Value::Array(inputs.to_vec());
        let response = self
            .client
            .request_json(
                Method::POST,
                &descriptor.list_path,
                None,
                Some(&payload),
                NetboxPrecondition::Unconditional,
            )
            .await?
            .into_body();
        Ok(Self::parse_bulk_response(response, inputs))
    }

    pub async fn bulk_update(
        &self,
        resource_key: &str,
        inputs: Vec<Value>,
    ) -> Result<BulkResult, AppError> {
        let descriptor = self.descriptor(resource_key)?;
        if !descriptor.supports_operation("bulk_update") {
            return Err(AppError::Validation(format!(
                "Resource '{}' does not support bulk update operations",
                resource_key
            )));
        }

        if inputs.is_empty() {
            return Ok(BulkResult {
                succeeded_ids: Vec::new(),
                failed: Vec::new(),
            });
        }

        let chunk_size = self.bulk_chunk_size.max(1);
        let mut succeeded_ids = Vec::new();
        let mut failed = Vec::new();

        for (chunk_idx, chunk) in inputs.chunks(chunk_size).enumerate() {
            let result = self.bulk_update_native(descriptor, chunk).await?;
            let offset = chunk_idx * chunk_size;
            succeeded_ids.extend(result.succeeded_ids);
            for failure in result.failed {
                failed.push(BulkFailure {
                    index: failure.index + offset,
                    id: failure.id,
                    message: failure.message,
                    details: failure.details,
                });
            }
        }

        Ok(BulkResult {
            succeeded_ids,
            failed,
        })
    }

    async fn bulk_update_native(
        &self,
        descriptor: &NetboxResourceDescriptor,
        inputs: &[Value],
    ) -> Result<BulkResult, AppError> {
        let payload = Value::Array(inputs.to_vec());
        let response = self
            .client
            .request_json(
                Method::PATCH,
                &descriptor.list_path,
                None,
                Some(&payload),
                NetboxPrecondition::Unconditional,
            )
            .await?
            .into_body();

        if let Value::Array(items) = &response
            && items.is_empty()
        {
            let succeeded_ids = inputs
                .iter()
                .filter_map(Self::extract_id)
                .collect::<Vec<_>>();
            return Ok(BulkResult {
                succeeded_ids,
                failed: Vec::new(),
            });
        }

        Ok(Self::parse_bulk_response(response, inputs))
    }

    fn parse_bulk_response(response: Value, inputs: &[Value]) -> BulkResult {
        let mut succeeded_ids = Vec::new();
        let mut failed = Vec::new();

        match response {
            Value::Array(items) => {
                for (idx, item) in items.into_iter().enumerate() {
                    if let Some(id) = Self::extract_id(&item) {
                        succeeded_ids.push(id);
                    } else {
                        failed.push(BulkFailure {
                            index: idx,
                            id: None,
                            message: Self::extract_error_message(&item),
                            details: Self::extract_error_details(&item),
                        });
                    }
                }
            }
            Value::Object(map) => {
                if let Some(Value::Array(results)) = map.get("results") {
                    for (idx, item) in results.iter().enumerate() {
                        if let Some(id) = Self::extract_id(item) {
                            succeeded_ids.push(id);
                        } else {
                            failed.push(BulkFailure {
                                index: idx,
                                id: None,
                                message: Self::extract_error_message(item),
                                details: Self::extract_error_details(item),
                            });
                        }
                    }
                }
                if let Some(Value::Array(errors)) = map.get("errors") {
                    for error in errors {
                        let idx = error
                            .get("index")
                            .and_then(|value| value.as_u64())
                            .or_else(|| error.get("idx").and_then(|value| value.as_u64()))
                            .unwrap_or(0) as usize;
                        failed.push(BulkFailure {
                            index: idx,
                            id: None,
                            message: Self::extract_error_message(error),
                            details: Self::extract_error_details(error),
                        });
                    }
                }
                if succeeded_ids.is_empty() && failed.is_empty() {
                    for (idx, input) in inputs.iter().enumerate() {
                        failed.push(BulkFailure {
                            index: idx,
                            id: Self::extract_id(input),
                            message: "NetBox bulk response was empty".to_string(),
                            details: None,
                        });
                    }
                }
            }
            _ => {
                for (idx, input) in inputs.iter().enumerate() {
                    failed.push(BulkFailure {
                        index: idx,
                        id: Self::extract_id(input),
                        message: "NetBox bulk response was invalid".to_string(),
                        details: None,
                    });
                }
            }
        }

        BulkResult {
            succeeded_ids,
            failed,
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::integrations::netbox::{FilterParam, NetboxResourceDescriptor};

    fn descriptor_with_filters() -> NetboxResourceDescriptor {
        NetboxResourceDescriptor {
            resource_key: "dcim.sites".to_string(),
            list_path: "dcim/sites/".to_string(),
            detail_path_template: "dcim/sites/{id}/".to_string(),
            operations_supported: ["list".to_string()].into_iter().collect(),
            filter_params: [(
                "name".to_string(),
                FilterParam {
                    param_type: "string".to_string(),
                    description: "Name filter".to_string(),
                },
            )]
            .into_iter()
            .collect(),
            ordering_supported: true,
            fields_meta: Vec::new(),
            changelog_message_supported: false,
        }
    }

    #[test]
    fn list_response_preserves_valid_collection_shapes_and_empty_pages() {
        let page = NetboxRepository::parse_list_response(json!({
            "count": 2,
            "results": [{"id": 1}],
            "next": "dcim/sites/?offset=1",
            "previous": null
        }))
        .expect("valid paginated collection");
        assert_eq!(page.count, 2);
        assert_eq!(page.results, vec![json!({"id": 1})]);
        assert_eq!(page.next.as_deref(), Some("dcim/sites/?offset=1"));
        assert_eq!(page.previous, None);

        let page = NetboxRepository::parse_list_response(json!([{"id": 2}]))
            .expect("valid unpaginated collection");
        assert_eq!(page.count, 1);
        assert_eq!(page.results, vec![json!({"id": 2})]);
        assert_eq!(page.next, None);

        let page = NetboxRepository::parse_list_response(json!({"count": 0, "results": []}))
            .expect("a declared empty collection is valid");
        assert_eq!(page.count, 0);
        assert!(page.results.is_empty());
    }

    #[test]
    fn malformed_list_response_is_never_an_empty_inventory() {
        for response in [
            Value::Null,
            json!(true),
            json!(42),
            json!("sensitive-canary"),
            json!({}),
            json!({"count": 0}),
            json!({"results": []}),
            json!({"count": "sensitive-canary", "results": []}),
            json!({"count": -1, "results": []}),
            json!({"count": 0.5, "results": []}),
            json!({"count": 0, "results": null}),
            json!({"count": 0, "results": "sensitive-canary"}),
            json!({"count": 0, "results": [], "next": 3}),
            json!({"count": 0, "results": [], "previous": {}}),
            json!({"count": 1, "results": [false]}),
            json!({"count": 0, "results": [{"id": 1}]}),
            json!(["sensitive-canary"]),
        ] {
            let error = NetboxRepository::parse_list_response(response)
                .expect_err("malformed collection must block capture");
            assert!(error.to_string().contains("Invalid NetBox list response"));
            assert!(!error.to_string().contains("sensitive-canary"));
        }
    }

    #[test]
    fn sample_page_is_the_declared_envelope_with_zero_or_one_record() {
        let empty = json!({
            "count": 0,
            "results": [],
            "next": null,
            "previous": null
        });
        let empty = NetboxRepository::parse_sample_page(empty.to_string().as_bytes(), None)
            .expect("a declared empty page is a correct sample page");
        assert_eq!(empty, None);

        let one = json!({
            "count": 9,
            "results": [{"id": 7, "name": "site-a"}],
            "next": "api/dcim/sites/?limit=1&offset=1",
            "previous": null
        });
        let one = NetboxRepository::parse_sample_page(one.to_string().as_bytes(), None)
            .expect("one declared record is a sample");
        assert_eq!(one, Some(json!({"id": 7, "name": "site-a"})));
    }

    #[test]
    fn sample_page_rejects_missing_required_envelope_members() {
        let mut shape = json!({
            "paths": {
                "/api/dcim/sites/": {"get": {"responses": {"200": {"content": {
                    "application/json": {"schema": {"$ref": "#/components/schemas/Page"}}
                }}}}}
            },
            "components": {"schemas": {
                "WriteOnlyText": {"type": "string", "writeOnly": true},
                "Marker": {
                    "type": "object",
                    "required": ["key", "internal"],
                    "properties": {
                        "key": {"type": "integer", "minimum": 1},
                        "internal": {"$ref": "#/components/schemas/WriteOnlyText"}
                    }
                },
                "Page": {
                    "type": "object",
                    "required": ["count", "results", "next", "previous", "snapshot", "markers", "internal"],
                    "additionalProperties": false,
                    "properties": {
                        "count": {"type": "integer"},
                        "results": {"type": "array", "items": {"type": "object"}},
                        "next": {"type": "string", "nullable": true},
                        "previous": {"type": "string", "nullable": true},
                        "snapshot": {"type": "string", "minLength": 1},
                        "markers": {"type": "array", "items": {
                            "allOf": [{"$ref": "#/components/schemas/Marker"}], "nullable": true
                        }},
                        "internal": {"$ref": "#/components/schemas/WriteOnlyText"}
                    }
                }
            }}
        });
        let registry = NetboxResourceRegistry::from_schema(shape.clone()).expect("list schema");
        let guard = registry
            .sample_list_envelope_guard("dcim.sites")
            .expect("envelope proof");
        let valid = json!({
            "count": 0, "results": [], "next": null, "previous": null,
            "snapshot": "a", "markers": [{"key": 1}, null]
        });
        let parse = |page: &Value| {
            NetboxRepository::parse_sample_page(page.to_string().as_bytes(), guard.as_ref())
        };
        assert!(matches!(parse(&valid), Ok(None)), "present null is allowed");
        for name in ["next", "previous", "snapshot", "markers"] {
            let mut page = valid.clone();
            page.as_object_mut().expect("envelope").remove(name);
            assert!(
                matches!(parse(&page), Err(AppError::External(message)) if message == "netbox_sample:envelope"),
                "missing required member: {name}"
            );
        }
        for (name, wrong) in [
            ("snapshot", json!(7)),
            ("snapshot", json!("")),
            ("snapshot", Value::Null),
            ("markers", json!([{"key": "1"}])),
            ("markers", json!([{"key": 0}])),
            ("markers", json!([{}])),
            ("undeclared", json!(true)),
        ] {
            let mut page = valid.clone();
            page[name] = wrong;
            assert!(
                matches!(parse(&page), Err(AppError::External(message)) if message == "netbox_sample:envelope"),
                "unproved member: {name}"
            );
        }
        let mut page = valid;
        page["count"] = json!(1);
        page["results"] = json!([{"id": 7}]);
        page["internal"] = json!("hidden");
        page["markers"][0]["internal"] = json!("hidden");
        assert!(matches!(parse(&page), Ok(Some(record)) if record == json!({"id": 7})));

        let mut unsupported = shape.clone();
        unsupported["components"]["schemas"]["Page"]["properties"]["snapshot"] =
            json!({"$ref": "#/components/schemas/Missing"});
        let registry = NetboxResourceRegistry::from_schema(unsupported).expect("list schema");
        assert!(registry.sample_list_envelope_guard("dcim.sites").is_none());

        shape["components"]["schemas"]["Page"]["required"] = json!(["count", "results"]);
        let registry = NetboxResourceRegistry::from_schema(shape).expect("list schema");
        let guard = registry
            .sample_list_envelope_guard("dcim.sites")
            .expect("envelope proof");
        assert!(matches!(
            NetboxRepository::parse_sample_page(br#"{"count":0,"results":[]}"#, guard.as_ref()),
            Ok(None)
        ));
    }

    #[test]
    fn sample_page_refuses_a_bare_array_a_second_record_and_a_wrong_envelope() {
        for response in [
            r#"[{"id": 7, "name": "sensitive-canary"}]"#,
            r#"{"count": 2, "results": [{"id": 1}, {"id": 2}], "next": "/api/?offset=1"}"#,
            r#"{"count": 1, "results": [{"id": 1}, {"id": 2}], "results": [{"id": 1}]}"#,
            r#"{"count": 1, "results": ["sensitive-canary"]}"#,
            r#"{"count": 0}"#,
            r#"{"count": 2, "results": []}"#,
            r#"{"count": "sensitive-canary", "results": []}"#,
            r#"{"count": 0, "results": [], "next": 3}"#,
            r#"{"count": 1, "results": [{"id": 1}], "previous": "/api/?offset=0"}"#,
        ] {
            let Err(error) = NetboxRepository::parse_sample_page(response.as_bytes(), None) else {
                panic!("accepted an invalid sample page");
            };
            assert!(
                error.to_string().contains("netbox_sample:envelope"),
                "unexpected error: {error}"
            );
            assert!(!error.to_string().contains("sensitive-canary"));
        }
    }

    #[test]
    fn parse_bulk_response_array_tracks_failures() {
        let response = json!([
            { "id": 1, "name": "ok" },
            { "error": "bad" }
        ]);
        let inputs = vec![json!({"id": 1}), json!({"id": 2})];
        let result = NetboxRepository::parse_bulk_response(response, &inputs);
        assert_eq!(result.succeeded_ids.len(), 1);
        assert_eq!(result.failed.len(), 1);
        assert_eq!(result.failed[0].index, 1);
    }

    #[test]
    fn parse_bulk_response_object_handles_results_and_errors() {
        let response = json!({
            "results": [
                { "id": 10 },
                { "message": "failed" }
            ],
            "errors": [
                { "index": 1, "message": "failed" }
            ]
        });
        let inputs = vec![json!({"id": 10}), json!({"id": 11})];
        let result = NetboxRepository::parse_bulk_response(response, &inputs);
        assert!(result.succeeded_ids.iter().any(|id| id == &json!(10)));
        assert!(!result.failed.is_empty());
    }

    #[test]
    fn validate_filter_keys_rejects_unknown_params() {
        let descriptor = descriptor_with_filters();
        let filters = HashMap::from([("unknown".to_string(), json!("value"))]);
        let error =
            NetboxRepository::validate_filter_keys(&descriptor, &filters).expect_err("unknown");
        assert!(
            error.to_string().contains("Unknown filter parameter"),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn validate_filter_keys_allows_known_and_extra_params() {
        let descriptor = descriptor_with_filters();
        let filters = HashMap::from([
            ("name".to_string(), json!("site-a")),
            ("ordering".to_string(), json!("name")),
            ("fields".to_string(), json!("name")),
        ]);
        NetboxRepository::validate_filter_keys(&descriptor, &filters).expect("valid");
    }
}
