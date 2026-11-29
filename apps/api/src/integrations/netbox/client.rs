use std::collections::HashMap;

use piping_inventory_domain::config::{DEFAULT_HTTP_TIMEOUT, NetboxConfig};
use piping_inventory_domain::errors::AppError;
use piping_inventory_domain::observability::metrics::{self, ExternalTarget};
use reqwest::header::{
    ACCEPT, AUTHORIZATION, CACHE_CONTROL, CONTENT_TYPE, ETAG, HeaderMap, HeaderValue, IF_MATCH,
};
use reqwest::{Method, StatusCode, Url};
use serde_json::Value;

const SCHEMA_PATH: &str = "api/schema/";
const SAMPLE_CACHE_CONTROL: &str = "no-cache, no-store";
const SAMPLE_PAGE_MAX_BYTES: usize = 2 * 1024 * 1024;
// The stock NetBox 4.7.1 OpenAPI response alone exceeds 13 MiB on the wire.
const SAMPLE_SCHEMA_MAX_BYTES: usize = 32 * 1024 * 1024;

enum SampleBody {
    Page,
    Schema,
}

/// NetBox API client with token auth and pagination helpers
pub struct NetboxClient {
    base_url: String,
    client: reqwest::Client,
}

/// Capture needs HTTP status evidence without exposing provider error bodies.
pub(crate) enum CaptureGetResponse {
    Json(Value),
    HttpStatus(u16),
}

/// Opaque NetBox validator: the server-supplied `ETag` field value, kept byte
/// for byte.
///
/// NetBox compares `If-Match` literally, so the weak prefix (`W/`), the quotes
/// and every byte between them stay exactly as received. The value is never
/// derived from a payload, a timestamp or an object id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetboxValidator {
    value: HeaderValue,
}

impl NetboxValidator {
    /// Accept exactly one quoted entity-tag: `"..."` or `W/"..."`.
    ///
    /// A wildcard, an unquoted value, an empty value or a list of tags cannot
    /// become a precondition: each one either matches anything or is not one
    /// validator. A comma inside the quotes is opaque and stays part of the tag.
    pub fn from_header(value: &HeaderValue) -> Result<Self, NetboxPreconditionRefusal> {
        let bytes = value.as_bytes();
        let tag = bytes.strip_prefix(b"W/").unwrap_or(bytes);
        if tag == b"*" {
            return Err(NetboxPreconditionRefusal::Wildcard);
        }
        if tag.len() < 2 || !tag.starts_with(b"\"") || !tag.ends_with(b"\"") {
            return Err(NetboxPreconditionRefusal::Malformed);
        }
        let inner = &tag[1..tag.len() - 1];
        if inner.contains(&b'"') {
            return Err(NetboxPreconditionRefusal::Malformed);
        }
        let value = value.clone();
        Ok(Self { value })
    }

    /// The exact header field value the server sent.
    pub fn as_header_value(&self) -> HeaderValue {
        self.value.clone()
    }

    /// The exact bytes of the validator, for comparison and logging.
    pub fn as_bytes(&self) -> &[u8] {
        self.value.as_bytes()
    }
}

/// Why a captured `ETag` cannot serve as a write precondition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NetboxPreconditionRefusal {
    /// The response carried no `ETag`, so no validator exists to send.
    Missing,
    /// `*` matches any current representation and therefore guards nothing.
    Wildcard,
    /// The header was present but is not exactly one quoted entity-tag, which
    /// includes a list of tags.
    Malformed,
}

impl NetboxPreconditionRefusal {
    /// Stable machine-readable code for logs, durable conflict records and tests.
    pub fn code(self) -> &'static str {
        match self {
            Self::Missing => "netbox_precondition_missing",
            Self::Wildcard => "netbox_precondition_wildcard",
            Self::Malformed => "netbox_precondition_malformed",
        }
    }
}

/// Precondition attached to one NetBox request.
///
/// `IfMatch` is the only conditional form this transport implements: it sends
/// the captured validator and the client never repeats that request without the
/// header. `Unconditional` is an explicit caller decision for paths that have no
/// proven validator, never a silent fallback produced from a missing token.
#[derive(Debug, Clone, Copy)]
pub enum NetboxPrecondition<'a> {
    Unconditional,
    IfMatch(&'a NetboxValidator),
}

/// Decoded NetBox body plus the outcome of the server-supplied validator.
#[derive(Debug)]
pub struct NetboxResponse {
    body: Value,
    validator: Result<NetboxValidator, NetboxPreconditionRefusal>,
}

impl NetboxResponse {
    pub(crate) fn from_parts(
        body: Value,
        validator: Result<NetboxValidator, NetboxPreconditionRefusal>,
    ) -> Self {
        Self { body, validator }
    }

    pub fn body(&self) -> &Value {
        &self.body
    }

    pub fn into_body(self) -> Value {
        self.body
    }

    pub fn into_parts(self) -> (Value, Result<NetboxValidator, NetboxPreconditionRefusal>) {
        (self.body, self.validator)
    }

    /// The validator a conditional write may send, or the exact reason this
    /// response cannot guard one.
    ///
    /// `Missing` means the header was absent; a present but unusable header
    /// keeps its own refusal (`Wildcard`, `Malformed`). Reading the body never
    /// depends on this outcome, and refusing here happens before any request is
    /// built, so a guarded write cannot degrade into an unconditional one.
    pub fn require_validator(&self) -> Result<&NetboxValidator, NetboxPreconditionRefusal> {
        self.validator.as_ref().map_err(|refusal| *refusal)
    }
}

/// Failure of one NetBox request with the conditional outcome kept typed.
#[derive(Debug)]
pub enum NetboxRequestError {
    /// NetBox answered 412: the validator no longer matches the remote row.
    ///
    /// The request did not modify the row and the transport never repeats it;
    /// this is a durable conflict for the caller, not a transient network error.
    PreconditionFailed,
    /// URL, transport, status or decoding failure.
    Transport(AppError),
}

impl std::fmt::Display for NetboxRequestError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::PreconditionFailed => formatter.write_str("netbox_precondition_failed"),
            Self::Transport(error) => write!(formatter, "{error}"),
        }
    }
}

impl std::error::Error for NetboxRequestError {}

impl From<AppError> for NetboxRequestError {
    fn from(error: AppError) -> Self {
        Self::Transport(error)
    }
}

impl From<NetboxRequestError> for AppError {
    fn from(error: NetboxRequestError) -> Self {
        match error {
            NetboxRequestError::PreconditionFailed => {
                AppError::Conflict("netbox_precondition_failed".to_string())
            }
            NetboxRequestError::Transport(error) => error,
        }
    }
}

/// One NetBox object type (content type) as event rules and the registry see it.
///
/// `key` is the canonical `app_label.model` spelling (NetBox's `value` when
/// present), which is what event-rule `object_types` accepts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetboxObjectType {
    pub id: i64,
    pub key: String,
    pub app_label: String,
    pub model: String,
}

impl NetboxClient {
    /// GET-only capture boundary. Neither schema paths nor pagination links may
    /// replace the authenticated origin or introduce query/fragment components.
    /// The existing client's no-redirect/no-retry policy remains authoritative.
    pub(crate) async fn capture_get(
        &self,
        path: &str,
        params: &[(&str, String)],
    ) -> Result<CaptureGetResponse, AppError> {
        let mut url = self.direct_url(path, "netbox_capture:request_path")?;
        let mut call = metrics::start_external_call(ExternalTarget::Netbox, "capture_get");
        if !params.is_empty() {
            let mut query = url.query_pairs_mut();
            for (key, value) in params {
                query.append_pair(key, value);
            }
        }
        let response = self
            .client
            .get(url)
            .send()
            .await
            .map_err(|_| AppError::External("netbox_capture:request_failed".into()))?;
        if !response.status().is_success() {
            return Ok(CaptureGetResponse::HttpStatus(response.status().as_u16()));
        }
        let bytes = response
            .bytes()
            .await
            .map_err(|_| AppError::External("netbox_capture:response_read".into()))?;
        let value = serde_json::from_slice(&bytes)
            .map_err(|_| AppError::External("netbox_capture:response_encoding".into()))?;
        call.succeeded();
        Ok(CaptureGetResponse::Json(value))
    }

    pub fn from_config(config: &NetboxConfig) -> Result<Self, AppError> {
        Self::new(config.base_url.clone(), config.api_token.clone())
    }

    pub fn new(base_url: String, api_token: String) -> Result<Self, AppError> {
        let mut headers = HeaderMap::new();
        headers.insert(ACCEPT, HeaderValue::from_static("application/json"));
        let auth_value = format!("Token {}", api_token);
        let mut authorization = HeaderValue::from_str(&auth_value)
            .map_err(|e| AppError::Validation(format!("Invalid NetBox token: {}", e)))?;
        authorization.set_sensitive(true);
        headers.insert(AUTHORIZATION, authorization);

        let client = reqwest::Client::builder()
            .timeout(DEFAULT_HTTP_TIMEOUT)
            .default_headers(headers)
            // The outbox owns retries. In particular, a possible POST must never
            // be resent by an HTTP retry policy or a redirect behind that owner.
            .retry(reqwest::retry::never())
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| AppError::External(format!("Failed to build NetBox client: {}", e)))?;

        Ok(Self { base_url, client })
    }

    /// Absolute URL for one path this client may request directly.
    ///
    /// The origin is validated here, so a configured base URL cannot smuggle
    /// credentials, a query or a fragment into a request that is built outside
    /// [`Self::request_json`]. `code` stays the caller's own refusal code.
    fn direct_url(&self, path: &str, code: &'static str) -> Result<Url, AppError> {
        let invalid = || AppError::Validation(code.to_string());
        let base = Url::parse(&self.base_url).map_err(|_| invalid())?;
        if !matches!(base.scheme(), "http" | "https")
            || base.host_str().is_none()
            || !base.username().is_empty()
            || base.password().is_some()
            || base.query().is_some()
            || base.fragment().is_some()
            || !valid_direct_path(path)
        {
            return Err(invalid());
        }
        Url::parse(&format!("{}/{}", self.base_url.trim_end_matches('/'), path))
            .map_err(|_| invalid())
    }

    /// The one canonical schema endpoint of this instance.
    fn schema_url(&self) -> Result<Url, AppError> {
        let url = format!("{}/{}", self.base_url.trim_end_matches('/'), SCHEMA_PATH);
        Url::parse(&url).map_err(|e| AppError::Validation(format!("Invalid NetBox URL: {}", e)))
    }

    pub async fn validate_connection(&self) -> Result<(), AppError> {
        let _ = self
            .request_json(
                Method::GET,
                "api/status/",
                None,
                None,
                NetboxPrecondition::Unconditional,
            )
            .await?;
        Ok(())
    }

    pub async fn request_json(
        &self,
        method: Method,
        path: &str,
        params: Option<&HashMap<String, Value>>,
        body: Option<&Value>,
        precondition: NetboxPrecondition<'_>,
    ) -> Result<NetboxResponse, NetboxRequestError> {
        let url = format!(
            "{}/{}",
            self.base_url.trim_end_matches('/'),
            path.trim_start_matches('/')
        );
        let mut url = Url::parse(&url)
            .map_err(|e| AppError::Validation(format!("Invalid NetBox URL: {}", e)))?;

        let operation = if method == Method::GET {
            "get"
        } else if method == Method::POST {
            "post"
        } else if method == Method::PATCH {
            "patch"
        } else if method == Method::DELETE {
            "delete"
        } else {
            "other"
        };
        let mut call = metrics::start_external_call(ExternalTarget::Netbox, operation);

        if let Some(params) = params {
            let mut pairs = url.query_pairs_mut();
            for (key, value) in params {
                match value {
                    Value::String(value) => {
                        pairs.append_pair(key, value);
                    }
                    Value::Number(value) => {
                        pairs.append_pair(key, &value.to_string());
                    }
                    Value::Bool(value) => {
                        pairs.append_pair(key, &value.to_string());
                    }
                    Value::Array(items) => {
                        for item in items {
                            if let Some(text) = scalar_to_string(item) {
                                pairs.append_pair(key, &text);
                            }
                        }
                    }
                    Value::Null => {}
                    Value::Object(_) => {
                        pairs.append_pair(key, &value.to_string());
                    }
                }
            }
        }

        let deleting = method == Method::DELETE;
        let mut builder = self.client.request(method, url);

        if let NetboxPrecondition::IfMatch(validator) = precondition {
            builder = builder.header(IF_MATCH, validator.as_header_value());
        }

        if let Some(body) = body {
            builder = builder.json(body);
        }

        let response = builder.send().await.map_err(|e| {
            AppError::External(format!("NetBox request failed: {}", e.without_url()))
        })?;

        let status = response.status();
        // The validator belongs to this exact response, so it is captured before
        // the body is consumed. A present but unusable ETag keeps its refusal:
        // only an absent header means `Missing`.
        let validator = match response.headers().get(ETAG) {
            Some(value) => NetboxValidator::from_header(value),
            None => Err(NetboxPreconditionRefusal::Missing),
        };
        if status == StatusCode::PRECONDITION_FAILED {
            // Typed conflict: the row was not modified by this request, and no
            // retry without the header may follow.
            return Err(NetboxRequestError::PreconditionFailed);
        }
        // A retry after a completed DELETE has the same successful absent state.
        // No other method or status is suppressed.
        if deleting && status == StatusCode::NOT_FOUND {
            call.succeeded();
            return Ok(NetboxResponse::from_parts(Value::Null, validator));
        }
        if !status.is_success() {
            return Err(AppError::External(format!("NetBox returned status {}", status)).into());
        }

        let bytes = response.bytes().await.map_err(|e| {
            AppError::External(format!(
                "Failed to read NetBox response: {}",
                e.without_url()
            ))
        })?;
        if bytes.is_empty() {
            call.succeeded();
            return Ok(NetboxResponse::from_parts(Value::Null, validator));
        }
        let value = serde_json::from_slice::<Value>(&bytes)
            .map_err(|e| AppError::External(format!("Invalid NetBox JSON: {}", e)))?;
        call.succeeded();
        Ok(NetboxResponse::from_parts(value, validator))
    }

    pub async fn list_webhooks_by_name(&self, name: &str) -> Result<Vec<Value>, AppError> {
        let mut params = HashMap::new();
        params.insert("name".to_string(), Value::String(name.to_string()));
        let response = self
            .request_json(
                Method::GET,
                "api/extras/webhooks/",
                Some(&params),
                None,
                NetboxPrecondition::Unconditional,
            )
            .await?
            .into_body();
        match response {
            Value::Object(map) => Ok(map
                .get("results")
                .and_then(|value| value.as_array())
                .cloned()
                .unwrap_or_default()),
            Value::Array(items) => Ok(items),
            _ => Ok(Vec::new()),
        }
    }

    pub async fn create_webhook(&self, payload: &Value) -> Result<Value, AppError> {
        Ok(self
            .request_json(
                Method::POST,
                "api/extras/webhooks/",
                None,
                Some(payload),
                NetboxPrecondition::Unconditional,
            )
            .await?
            .into_body())
    }

    pub async fn update_webhook(
        &self,
        webhook_id: impl ToString,
        payload: &Value,
    ) -> Result<Value, AppError> {
        let path = format!(
            "api/extras/webhooks/{}/",
            webhook_id.to_string().trim_matches('/')
        );
        Ok(self
            .request_json(
                Method::PATCH,
                &path,
                None,
                Some(payload),
                NetboxPrecondition::Unconditional,
            )
            .await?
            .into_body())
    }

    pub async fn delete_webhook(&self, webhook_id: impl ToString) -> Result<(), AppError> {
        let path = format!(
            "api/extras/webhooks/{}/",
            webhook_id.to_string().trim_matches('/')
        );
        let _ = self
            .request_json(
                Method::DELETE,
                &path,
                None,
                None,
                NetboxPrecondition::Unconditional,
            )
            .await?;
        Ok(())
    }

    pub async fn list_event_rules_by_name(&self, name: &str) -> Result<Vec<Value>, AppError> {
        let mut params = HashMap::new();
        params.insert("name".to_string(), Value::String(name.to_string()));
        let response = self
            .request_json(
                Method::GET,
                "api/extras/event-rules/",
                Some(&params),
                None,
                NetboxPrecondition::Unconditional,
            )
            .await?
            .into_body();
        match response {
            Value::Object(map) => Ok(map
                .get("results")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default()),
            Value::Array(items) => Ok(items),
            _ => Ok(Vec::new()),
        }
    }

    pub async fn create_event_rule(&self, payload: &Value) -> Result<Value, AppError> {
        Ok(self
            .request_json(
                Method::POST,
                "api/extras/event-rules/",
                None,
                Some(payload),
                NetboxPrecondition::Unconditional,
            )
            .await?
            .into_body())
    }

    pub async fn update_event_rule(
        &self,
        event_rule_id: impl ToString,
        payload: &Value,
    ) -> Result<Value, AppError> {
        let path = format!(
            "api/extras/event-rules/{}/",
            event_rule_id.to_string().trim_matches('/')
        );
        Ok(self
            .request_json(
                Method::PATCH,
                &path,
                None,
                Some(payload),
                NetboxPrecondition::Unconditional,
            )
            .await?
            .into_body())
    }

    pub async fn delete_event_rule(&self, event_rule_id: impl ToString) -> Result<(), AppError> {
        let path = format!(
            "api/extras/event-rules/{}/",
            event_rule_id.to_string().trim_matches('/')
        );
        let _ = self
            .request_json(
                Method::DELETE,
                &path,
                None,
                None,
                NetboxPrecondition::Unconditional,
            )
            .await?;
        Ok(())
    }

    pub async fn get_object_type_key(&self, object_type_id: i64) -> Result<String, AppError> {
        let path = format!("api/core/object-types/{}/", object_type_id);
        let response = self
            .request_json(
                Method::GET,
                &path,
                None,
                None,
                NetboxPrecondition::Unconditional,
            )
            .await?
            .into_body();
        let map = response.as_object().ok_or_else(|| {
            AppError::External("NetBox object type response must be a JSON object".to_string())
        })?;
        if let Some(value) = map.get("value").and_then(Value::as_str)
            && !value.trim().is_empty()
        {
            return Ok(value.trim().to_string());
        }
        let app_label = map
            .get("app_label")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| {
                AppError::External("NetBox object type response missing app_label".to_string())
            })?;
        let model = map
            .get("model")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| {
                AppError::External("NetBox object type response missing model".to_string())
            })?;
        Ok(format!("{app_label}.{model}"))
    }

    /// List every object type the instance exposes. Event-rule subscriptions
    /// need canonical keys, and the API is paginated.
    pub async fn list_object_types(&self) -> Result<Vec<NetboxObjectType>, AppError> {
        let mut out = Vec::new();
        let mut offset: u64 = 0;
        loop {
            let mut params = HashMap::new();
            params.insert("limit".to_string(), Value::from(100));
            params.insert("offset".to_string(), Value::from(offset));
            let response = self
                .request_json(
                    Method::GET,
                    "api/core/object-types/",
                    Some(&params),
                    None,
                    NetboxPrecondition::Unconditional,
                )
                .await?
                .into_body();
            let results = response
                .get("results")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let total = response
                .get("count")
                .and_then(Value::as_u64)
                .unwrap_or(results.len() as u64);
            for row in &results {
                let map = row.as_object().ok_or_else(|| {
                    AppError::External("NetBox object type row must be a JSON object".to_string())
                })?;
                let app_label = map
                    .get("app_label")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .ok_or_else(|| {
                        AppError::External(
                            "NetBox object type response missing app_label".to_string(),
                        )
                    })?;
                let model = map
                    .get("model")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .ok_or_else(|| {
                        AppError::External("NetBox object type response missing model".to_string())
                    })?;
                let key = map
                    .get("value")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("{app_label}.{model}"));
                out.push(NetboxObjectType {
                    id: map.get("id").and_then(Value::as_i64).unwrap_or(0),
                    key,
                    app_label: app_label.to_string(),
                    model: model.to_string(),
                });
            }
            offset += results.len() as u64;
            if results.is_empty() || offset >= total {
                break;
            }
        }
        Ok(out)
    }

    /// Read the schema from its canonical endpoint; YAML also accepts JSON.
    pub async fn get_schema(&self) -> Result<Value, AppError> {
        let response = self
            .client
            .request(Method::GET, self.schema_url()?)
            .send()
            .await
            .map_err(|e| {
                AppError::External(format!("NetBox request failed: {}", e.without_url()))
            })?;

        let status = response.status();
        if !status.is_success() {
            return Err(AppError::External(format!(
                "NetBox returned status {}",
                status
            )));
        }

        let body = response.text().await.map_err(|e| {
            AppError::External(format!(
                "Failed to read NetBox response: {}",
                e.without_url()
            ))
        })?;
        if body.trim().is_empty() {
            return Ok(Value::Null);
        }

        serde_yml::from_str::<Value>(&body)
            .map_err(|_| AppError::External("Invalid NetBox schema".into()))
    }

    /// Read the bounded JSON body of the first page without following pagination.
    pub(crate) async fn get_sample_page(&self, list_path: &str) -> Result<Vec<u8>, AppError> {
        let mut url = self.direct_url(list_path, "netbox_sample:request_path")?;
        {
            let mut query = url.query_pairs_mut();
            query.append_pair("limit", "1");
            query.append_pair("offset", "0");
        }
        self.get_sample_body(url, SampleBody::Page).await
    }

    /// Fetch a read schema for this credential without using the discovery cache.
    pub(crate) async fn get_sample_schema(&self) -> Result<Value, AppError> {
        let url = self.direct_url(SCHEMA_PATH, "netbox_sample:request_path")?;
        let bytes = self.get_sample_body(url, SampleBody::Schema).await?;
        let body = std::str::from_utf8(&bytes)
            .map_err(|_| AppError::External("netbox_sample:response_encoding".into()))?;
        // Deserialize through a YAML mapping so duplicate keys in the proof are rejected.
        serde_yml::from_str::<serde_yml::Value>(body)
            .and_then(serde_yml::from_value)
            .map_err(|_| AppError::External("netbox_sample:response_encoding".into()))
    }

    async fn get_sample_body(&self, url: Url, kind: SampleBody) -> Result<Vec<u8>, AppError> {
        let (operation, limit) = match kind {
            SampleBody::Page => ("sample_get", SAMPLE_PAGE_MAX_BYTES),
            SampleBody::Schema => ("sample_schema_get", SAMPLE_SCHEMA_MAX_BYTES),
        };
        let mut call = metrics::start_external_call(ExternalTarget::Netbox, operation);
        let mut response = self
            .client
            .get(url)
            .header(CACHE_CONTROL, SAMPLE_CACHE_CONTROL)
            .send()
            .await
            .map_err(|_| AppError::External("netbox_sample:request_failed".into()))?;
        let status = response.status();
        if status != StatusCode::OK {
            return Err(AppError::External(format!(
                "NetBox returned status {status}"
            )));
        }
        if matches!(kind, SampleBody::Page) && !is_json_media_type(response.headers()) {
            return Err(AppError::External("netbox_sample:content_type".into()));
        }

        let too_large = || AppError::External("netbox_sample:response_too_large".into());
        if response
            .content_length()
            .is_some_and(|length| length > limit as u64)
        {
            return Err(too_large());
        }
        let mut body = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| AppError::External("netbox_sample:response_read".into()))?
        {
            if body.len().saturating_add(chunk.len()) > limit {
                return Err(too_large());
            }
            body.extend_from_slice(&chunk);
        }
        call.succeeded();
        Ok(body)
    }
}

/// One path this client may request directly: below `api/` and free
/// of traversal, query and fragment components.
fn valid_direct_path(path: &str) -> bool {
    path.starts_with("api/")
        && path.ends_with('/')
        && !path.split('/').any(|part| part == "." || part == "..")
        && path
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'-' | b'_'))
        && !path.contains("//")
}

/// `application/json`, with parameters such as a charset allowed.
fn is_json_media_type(headers: &HeaderMap) -> bool {
    let content_types = headers.get_all(CONTENT_TYPE);
    let mut values = content_types.iter();
    let json = values
        .next()
        .and_then(|value| value.to_str().ok())
        .map(|value| value.split(';').next().unwrap_or_default().trim())
        .is_some_and(|essence| essence.eq_ignore_ascii_case("application/json"));
    json && values.next().is_none()
}

fn scalar_to_string(value: &Value) -> Option<String> {
    match value {
        Value::String(value) => Some(value.clone()),
        Value::Number(value) => Some(value.to_string()),
        Value::Bool(value) => Some(value.to_string()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};

    use axum::Router;
    use axum::body::Body;
    use axum::extract::State;
    use axum::http::Uri;
    use axum::response::IntoResponse;
    use futures_util::stream;
    use reqwest::header::LOCATION;

    use super::*;

    /// The scripted body of one fake NetBox reply.
    enum ScriptedBody {
        /// A JSON document served as `application/json`.
        Json(Value),
        /// One text body with the given content type and a declared length.
        Text(&'static str, String),
        /// Chunks served without a declared length, so the response is chunked.
        Chunked(&'static str, Vec<String>),
        /// No body at all.
        Empty,
    }

    /// One scripted NetBox reply: status, optional `ETag` and a body.
    struct ScriptedReply {
        status: u16,
        etag: Option<&'static str>,
        location: Option<&'static str>,
        body: ScriptedBody,
    }

    impl ScriptedReply {
        fn json(status: u16, etag: Option<&'static str>, body: Value) -> Self {
            Self {
                status,
                etag,
                location: None,
                body: ScriptedBody::Json(body),
            }
        }

        fn empty(status: u16, etag: Option<&'static str>) -> Self {
            Self {
                status,
                etag,
                location: None,
                body: ScriptedBody::Empty,
            }
        }

        fn text(status: u16, content_type: &'static str, body: String) -> Self {
            Self {
                status,
                etag: None,
                location: None,
                body: ScriptedBody::Text(content_type, body),
            }
        }

        fn chunked(status: u16, content_type: &'static str, chunks: Vec<String>) -> Self {
            Self {
                status,
                etag: None,
                location: None,
                body: ScriptedBody::Chunked(content_type, chunks),
            }
        }

        fn redirect(status: u16, location: &'static str) -> Self {
            Self {
                status,
                etag: None,
                location: Some(location),
                body: ScriptedBody::Empty,
            }
        }
    }

    /// Exactly what Piping put on the wire for one request.
    #[derive(Clone)]
    struct RecordedRequest {
        method: String,
        target: String,
        cache_control: Option<String>,
        if_match: Option<String>,
    }

    #[derive(Default)]
    struct TransportLedger {
        replies: VecDeque<ScriptedReply>,
        requests: Vec<RecordedRequest>,
    }

    struct FakeNetbox {
        base_url: String,
        ledger: Arc<Mutex<TransportLedger>>,
        task: tokio::task::JoinHandle<Result<(), std::io::Error>>,
    }

    impl Drop for FakeNetbox {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    impl FakeNetbox {
        async fn start(replies: Vec<ScriptedReply>) -> Self {
            let ledger = Arc::new(Mutex::new(TransportLedger {
                replies: replies.into(),
                requests: Vec::new(),
            }));
            let app = Router::new().fallback(handle).with_state(ledger.clone());
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("fake netbox listener");
            let base_url = format!(
                "http://{}",
                listener.local_addr().expect("fake netbox address")
            );
            let task = tokio::spawn(async move { axum::serve(listener, app).await });
            Self {
                base_url,
                ledger,
                task,
            }
        }

        fn client(&self) -> NetboxClient {
            NetboxClient::new(self.base_url.clone(), "private-test-token".into()).expect("client")
        }

        fn requests(&self) -> Vec<RecordedRequest> {
            self.ledger.lock().expect("ledger").requests.clone()
        }

        fn mutation_count(&self) -> usize {
            self.requests()
                .iter()
                .filter(|request| request.method != "GET")
                .count()
        }
    }

    async fn handle(
        State(ledger): State<Arc<Mutex<TransportLedger>>>,
        method: Method,
        headers: HeaderMap,
        uri: Uri,
    ) -> axum::response::Response {
        let reply = {
            let mut ledger = ledger.lock().expect("ledger");
            ledger.requests.push(RecordedRequest {
                method: method.to_string(),
                target: uri
                    .path_and_query()
                    .map(|target| target.as_str().to_string())
                    .unwrap_or_default(),
                cache_control: header_text(&headers, CACHE_CONTROL),
                if_match: header_text(&headers, IF_MATCH),
            });
            ledger.replies.pop_front()
        };
        let Some(reply) = reply else {
            return (StatusCode::INTERNAL_SERVER_ERROR, "unscripted request").into_response();
        };
        let status = StatusCode::from_u16(reply.status).expect("scripted status");
        let mut response = match reply.body {
            ScriptedBody::Empty => (status, String::new()).into_response(),
            ScriptedBody::Json(value) => {
                let mut response = (status, value.to_string()).into_response();
                response
                    .headers_mut()
                    .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
                response
            }
            ScriptedBody::Text(content_type, body) => {
                let mut response = (status, body).into_response();
                response
                    .headers_mut()
                    .insert(CONTENT_TYPE, HeaderValue::from_static(content_type));
                response
            }
            ScriptedBody::Chunked(content_type, chunks) => {
                let chunk_stream = stream::iter(
                    chunks
                        .into_iter()
                        .map(|chunk| Ok::<_, std::io::Error>(chunk.into_bytes())),
                );
                let mut response = axum::response::Response::new(Body::from_stream(chunk_stream));
                *response.status_mut() = status;
                response
                    .headers_mut()
                    .insert(CONTENT_TYPE, HeaderValue::from_static(content_type));
                response
            }
        };
        if let Some(location) = reply.location {
            response
                .headers_mut()
                .insert(LOCATION, HeaderValue::from_static(location));
        }
        if let Some(etag) = reply.etag {
            response.headers_mut().insert(
                ETAG,
                HeaderValue::from_bytes(etag.as_bytes()).expect("scripted etag"),
            );
        }
        response
    }

    fn header_text(headers: &HeaderMap, name: reqwest::header::HeaderName) -> Option<String> {
        headers
            .get(name)
            .map(|value| String::from_utf8_lossy(value.as_bytes()).into_owned())
    }

    async fn get_detail(client: &NetboxClient) -> NetboxResponse {
        client
            .request_json(
                Method::GET,
                "api/dcim/sites/7/",
                None,
                None,
                NetboxPrecondition::Unconditional,
            )
            .await
            .expect("detail get")
    }

    #[tokio::test]
    async fn repository_update_requires_declared_detail_patch() {
        use crate::integrations::netbox::{NetboxRepository, NetboxResourceRegistry};
        use serde_json::json;

        let server = FakeNetbox::start(vec![
            ScriptedReply::json(200, Some("\"site-7-v1\""), json!({"id": 7, "name": "A"})),
            ScriptedReply::json(200, Some("\"site-7-v2\""), json!({"id": 7, "name": "B"})),
        ])
        .await;
        let schema = |detail: Value| {
            json!({
                "paths": {
                    "/api/dcim/sites/": {"get": {}},
                    "/api/dcim/sites/{id}/": detail
                },
                "components": {"schemas": {"Site": {
                    "type": "object", "properties": {
                        "id": {"type": "integer", "readOnly": true},
                        "name": {"type": "string"}
                    }
                }}}
            })
        };
        let detail = json!({
            "get": {"responses": {"200": {"content": {"application/json": {
                "schema": {"$ref": "#/components/schemas/Site"}
            }}}}},
            "put": {"responses": {"200": {"description": "updated"}}}
        });
        let registry =
            Arc::new(NetboxResourceRegistry::from_schema(schema(detail.clone())).unwrap());
        let repository = NetboxRepository::new(server.client(), registry);
        let read = repository.get("dcim.sites", 7, None).await.expect("read");
        assert_eq!(read.body()["name"], "A");
        let validator = read.require_validator().expect("ETag");
        assert!(
            repository
                .update(
                    "dcim.sites",
                    7,
                    json!({"name": "B"}),
                    NetboxPrecondition::IfMatch(validator)
                )
                .await
                .is_err()
        );
        assert_eq!(server.mutation_count(), 0);

        let mut detail_with_patch = detail;
        detail_with_patch["patch"] = json!({"responses": {"200": {"description": "updated"}}});
        let registry =
            Arc::new(NetboxResourceRegistry::from_schema(schema(detail_with_patch)).unwrap());
        let repository = NetboxRepository::new(server.client(), registry);
        repository
            .update(
                "dcim.sites",
                7,
                json!({"name": "B"}),
                NetboxPrecondition::IfMatch(validator),
            )
            .await
            .expect("PATCH");
        assert_eq!(server.mutation_count(), 1);
        let requests = server.requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].method, "GET");
        assert_eq!(requests[0].target, "/api/dcim/sites/7/");
        assert_eq!(requests[1].method, "PATCH");
        assert_eq!(requests[1].target, requests[0].target);
        assert_eq!(requests[1].if_match.as_deref(), Some("\"site-7-v1\""));
    }

    #[tokio::test]
    async fn detail_get_keeps_the_server_validator_byte_exact() {
        let server = FakeNetbox::start(vec![
            ScriptedReply::json(
                200,
                Some("W/\"site-7-v1\""),
                serde_json::json!({"id": 7, "last_updated": "2026-01-01T00:00:00Z"}),
            ),
            ScriptedReply::json(200, Some("\"site-7-v2\""), serde_json::json!({"id": 7})),
        ])
        .await;
        let client = server.client();

        let weak = get_detail(&client).await;
        assert_eq!(weak.body()["id"], serde_json::json!(7));
        assert_eq!(
            weak.require_validator().expect("weak validator").as_bytes(),
            b"W/\"site-7-v1\"".as_slice()
        );

        let strong = get_detail(&client).await;
        assert_eq!(
            strong
                .require_validator()
                .expect("strong validator")
                .as_bytes(),
            b"\"site-7-v2\"".as_slice()
        );
        assert_eq!(
            strong
                .require_validator()
                .expect("strong validator")
                .as_header_value(),
            HeaderValue::from_bytes(b"\"site-7-v2\"").expect("expected header value")
        );

        let requests = server.requests();
        assert_eq!(requests.len(), 2);
        assert!(
            requests.iter().all(|request| request.if_match.is_none()),
            "a read must not invent a precondition"
        );
    }

    #[tokio::test]
    async fn guarded_writes_send_the_captured_validator_exactly_once() {
        let server = FakeNetbox::start(vec![
            ScriptedReply::json(200, Some("W/\"site-7-v1\""), serde_json::json!({"id": 7})),
            ScriptedReply::json(
                200,
                Some("W/\"site-7-v2\""),
                serde_json::json!({"id": 7, "name": "renamed"}),
            ),
            ScriptedReply::empty(204, None),
        ])
        .await;
        let client = server.client();

        let fetched = get_detail(&client).await;
        let validator = fetched
            .require_validator()
            .expect("captured validator")
            .clone();

        let patched = client
            .request_json(
                Method::PATCH,
                "api/dcim/sites/7/",
                None,
                Some(&serde_json::json!({"name": "renamed"})),
                NetboxPrecondition::IfMatch(&validator),
            )
            .await
            .expect("guarded patch");
        assert_eq!(patched.body()["name"], serde_json::json!("renamed"));
        assert_eq!(
            patched
                .require_validator()
                .expect("patch validator")
                .as_bytes(),
            b"W/\"site-7-v2\"".as_slice()
        );

        let deleted = client
            .request_json(
                Method::DELETE,
                "api/dcim/sites/7/",
                None,
                None,
                NetboxPrecondition::IfMatch(patched.require_validator().expect("patch validator")),
            )
            .await
            .expect("guarded delete");
        assert_eq!(deleted.body(), &Value::Null);
        assert_eq!(
            deleted.require_validator().err(),
            Some(NetboxPreconditionRefusal::Missing)
        );

        let requests = server.requests();
        assert_eq!(
            requests
                .iter()
                .map(|request| request.method.as_str())
                .collect::<Vec<_>>(),
            vec!["GET", "PATCH", "DELETE"]
        );
        assert_eq!(requests[0].if_match, None);
        assert_eq!(requests[1].if_match.as_deref(), Some("W/\"site-7-v1\""));
        assert_eq!(requests[2].if_match.as_deref(), Some("W/\"site-7-v2\""));
        assert_eq!(server.mutation_count(), 2, "each mutation is sent once");
    }

    #[tokio::test]
    async fn captured_refusals_travel_from_the_response_to_the_guarded_consumer() {
        let server = FakeNetbox::start(vec![
            ScriptedReply::json(200, None, serde_json::json!({"id": 7})),
            ScriptedReply::json(200, Some("*"), serde_json::json!({"id": 7})),
            ScriptedReply::json(200, Some("W/*"), serde_json::json!({"id": 7})),
            ScriptedReply::json(200, Some("\"a\",\"b\""), serde_json::json!({"id": 7})),
            ScriptedReply::json(200, Some("unquoted"), serde_json::json!({"id": 7})),
            ScriptedReply::json(200, Some(""), serde_json::json!({"id": 7})),
            ScriptedReply::json(200, Some("\"a,b\""), serde_json::json!({"id": 7})),
        ])
        .await;
        let client = server.client();

        let captured = [
            NetboxPreconditionRefusal::Missing,
            NetboxPreconditionRefusal::Wildcard,
            NetboxPreconditionRefusal::Wildcard,
            NetboxPreconditionRefusal::Malformed,
            NetboxPreconditionRefusal::Malformed,
            NetboxPreconditionRefusal::Malformed,
        ];
        for expected in captured {
            let response = get_detail(&client).await;
            assert_eq!(
                response.body()["id"],
                serde_json::json!(7),
                "the body decodes regardless of the validator outcome"
            );
            assert_eq!(response.require_validator().err(), Some(expected));
        }

        let quoted_comma = get_detail(&client).await;
        assert_eq!(
            quoted_comma
                .require_validator()
                .expect("quoted comma stays opaque")
                .as_bytes(),
            b"\"a,b\"".as_slice()
        );
        assert_eq!(
            NetboxPreconditionRefusal::Wildcard.code(),
            "netbox_precondition_wildcard"
        );
        assert_eq!(
            server.mutation_count(),
            0,
            "a refusal cannot be turned into a write request"
        );
    }

    #[tokio::test]
    async fn http_412_is_a_typed_conflict_and_the_write_is_not_repeated() {
        let server = FakeNetbox::start(vec![
            ScriptedReply::json(200, Some("\"site-7-v1\""), serde_json::json!({"id": 7})),
            ScriptedReply::json(
                412,
                None,
                serde_json::json!({"detail": "Precondition failed."}),
            ),
        ])
        .await;
        let client = server.client();

        let fetched = get_detail(&client).await;
        let validator = fetched
            .require_validator()
            .expect("captured validator")
            .clone();
        let error = client
            .request_json(
                Method::PATCH,
                "api/dcim/sites/7/",
                None,
                Some(&serde_json::json!({"name": "renamed"})),
                NetboxPrecondition::IfMatch(&validator),
            )
            .await
            .expect_err("412 must not be reported as success");
        assert!(
            matches!(&error, NetboxRequestError::PreconditionFailed),
            "unexpected outcome: {error}"
        );
        assert_eq!(error.to_string(), "netbox_precondition_failed");
        match AppError::from(error) {
            AppError::Conflict(code) => assert_eq!(code, "netbox_precondition_failed"),
            other => panic!("unexpected mapping: {other}"),
        }
        assert_eq!(server.mutation_count(), 1, "412 is never retried");
    }

    #[tokio::test]
    async fn unconditional_write_sends_no_if_match() {
        let server = FakeNetbox::start(vec![ScriptedReply::json(
            200,
            Some("\"site-7-v2\""),
            serde_json::json!({"id": 7, "name": "renamed"}),
        )])
        .await;
        let client = server.client();

        let response = client
            .request_json(
                Method::PATCH,
                "api/dcim/sites/7/",
                None,
                Some(&serde_json::json!({"name": "renamed"})),
                NetboxPrecondition::Unconditional,
            )
            .await
            .expect("unconditional patch");
        assert_eq!(response.body()["id"], serde_json::json!(7));

        let requests = server.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, "PATCH");
        assert_eq!(requests[0].if_match, None);
    }

    fn sample_page_body() -> Value {
        serde_json::json!({
            "count": 1,
            "results": [{"id": 7, "name": "site-a"}],
            "next": null,
            "previous": null
        })
    }

    fn assert_cache_bypass(request: &RecordedRequest) {
        let cache_control = request
            .cache_control
            .as_deref()
            .expect("the sample request carries a cache policy");
        assert!(cache_control.contains("no-cache"), "got {cache_control}");
        assert!(cache_control.contains("no-store"), "got {cache_control}");
    }

    #[tokio::test]
    async fn sample_page_is_one_get_with_limit_offset_and_cache_bypass() {
        let server =
            FakeNetbox::start(vec![ScriptedReply::json(200, None, sample_page_body())]).await;
        let client = server.client();

        let body = client
            .get_sample_page("api/dcim/sites/")
            .await
            .expect("one declared sample page");
        let page: Value = serde_json::from_slice(&body).expect("JSON sample page");
        assert_eq!(page["results"][0]["id"], serde_json::json!(7));

        let requests = server.requests();
        assert_eq!(requests.len(), 1, "a sample is exactly one request");
        assert_eq!(requests[0].method, "GET");
        assert_eq!(requests[0].target, "/api/dcim/sites/?limit=1&offset=0");
        assert_eq!(requests[0].if_match, None);
        assert_cache_bypass(&requests[0]);
    }

    #[tokio::test]
    async fn sample_page_refuses_non_200_and_non_json_without_following_it() {
        let server = FakeNetbox::start(vec![
            ScriptedReply::redirect(302, "/api/auth/login/?next=/api/dcim/sites/"),
            ScriptedReply::text(
                200,
                "text/html",
                "<html>sensitive-canary</html>".to_string(),
            ),
        ])
        .await;
        let client = server.client();

        let status_error = client
            .get_sample_page("api/dcim/sites/")
            .await
            .expect_err("a redirect is not a 200 sample");
        assert!(
            status_error.to_string().contains("302"),
            "unexpected error: {status_error}"
        );
        assert!(!status_error.to_string().contains("sensitive-canary"));

        let media_error = client
            .get_sample_page("api/dcim/sites/")
            .await
            .expect_err("html is not a JSON sample");
        assert!(
            media_error
                .to_string()
                .contains("netbox_sample:content_type"),
            "unexpected error: {media_error}"
        );
        assert!(!media_error.to_string().contains("sensitive-canary"));

        assert_eq!(
            server.requests().len(),
            2,
            "the redirect target is never requested"
        );
    }

    #[tokio::test]
    async fn sample_page_refuses_a_chunked_body_above_the_cap() {
        // Each chunk is under the cap, the accumulated stream is over it, and
        // the response declares no length, so only the byte counter can refuse.
        let chunk = "x".repeat(SAMPLE_PAGE_MAX_BYTES / 2 + 1);
        let server = FakeNetbox::start(vec![ScriptedReply::chunked(
            200,
            "application/json",
            vec![chunk.clone(), chunk, "sensitive-canary".to_string()],
        )])
        .await;
        let client = server.client();

        let error = client
            .get_sample_page("api/dcim/sites/")
            .await
            .expect_err("a chunked body above the cap is refused");
        assert!(
            error
                .to_string()
                .contains("netbox_sample:response_too_large"),
            "unexpected error: {error}"
        );
        assert!(!error.to_string().contains("sensitive-canary"));
        assert_eq!(server.requests().len(), 1);
    }

    #[tokio::test]
    async fn sample_page_refuses_a_declared_length_above_the_cap() {
        let body = "x".repeat(SAMPLE_PAGE_MAX_BYTES + 1);
        let server =
            FakeNetbox::start(vec![ScriptedReply::text(200, "application/json", body)]).await;
        let client = server.client();

        let error = client
            .get_sample_page("api/dcim/sites/")
            .await
            .expect_err("a declared length above the cap is refused");
        assert!(
            error
                .to_string()
                .contains("netbox_sample:response_too_large"),
            "unexpected error: {error}"
        );
    }

    #[tokio::test]
    async fn sample_schema_get_bypasses_cache_and_rejects_ambiguous_yaml() {
        let server = FakeNetbox::start(vec![
            ScriptedReply::text(
                200,
                "application/yaml",
                "openapi: 3.0.0\ninfo:\n  title: sample\n".to_string(),
            ),
            ScriptedReply::text(
                200,
                "application/yaml",
                "properties:\n  sample:\n    type: string\n    writeOnly: true\n    writeOnly: false\n"
                    .to_string(),
            ),
        ])
        .await;
        let client = server.client();

        let schema = client.get_sample_schema().await.expect("sample schema");
        assert_eq!(schema["openapi"], serde_json::json!("3.0.0"));

        let requests = server.requests();
        assert_eq!(requests.len(), 1, "the sample schema is one request");
        assert_eq!(requests[0].method, "GET");
        assert_eq!(requests[0].target, "/api/schema/");
        assert_cache_bypass(&requests[0]);

        let Err(error) = client.get_sample_schema().await else {
            panic!("accepted duplicate schema keys");
        };
        assert!(matches!(error, AppError::External(message)
            if message == "netbox_sample:response_encoding"));
        assert_eq!(server.requests().len(), 2, "one request per schema read");
    }

    #[tokio::test]
    async fn sample_schema_refuses_a_status_error_without_leaking_the_body() {
        let server = FakeNetbox::start(vec![ScriptedReply::text(
            503,
            "text/plain",
            "sensitive-canary".to_string(),
        )])
        .await;
        let client = server.client();

        let error = client
            .get_sample_schema()
            .await
            .expect_err("503 is not a schema");
        assert!(
            error.to_string().contains("503"),
            "unexpected error: {error}"
        );
        assert!(!error.to_string().contains("sensitive-canary"));
        assert_eq!(server.requests().len(), 1);
    }
}
