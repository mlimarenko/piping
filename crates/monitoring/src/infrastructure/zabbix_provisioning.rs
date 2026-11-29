//! Zabbix 7+ write-side provider for provisioning.
//!
//! Reads reuse the canonical `zabbix_rpc` transport from `providers.rs`; this
//! module only adds the host lifecycle methods (`host.get/create/update`,
//! `host.massadd/massremove`, interfaces, user macros, catalogs). The provider
//! never decides ownership or authorization: the application passes an explicit
//! writer credential, an owned host id and a validated desired host.
//!
//! Ownership markers are ordinary host tags in the reserved `piping.` namespace.
//! They make create recovery possible after a lost response and make a foreign
//! host with the same name a conflict instead of an adoption.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use super::super::domain::provisioning::{
    CollectorChoice, DesiredZabbixHost, InterfaceSpec, MacroSpec, OWNERSHIP_TAG_PREFIX, TagSpec,
};
use super::super::domain::source::ResolvedMetricQuerySource;
use super::providers::zabbix_rpc;

const INTERFACE_TYPE_AGENT: i64 = 1;
const INTERFACE_TYPE_SNMP: i64 = 2;
const INTERFACE_TYPE_IPMI: i64 = 3;
const INTERFACE_TYPE_JMX: i64 = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RpcFailure {
    /// The server answered with a Zabbix/API/HTTP error; a write definitely did
    /// not take effect in the API's own transaction.
    Definite,
    /// No trustworthy answer (timeout, connection reset). A create may have
    /// landed; callers must recover by ownership before retrying.
    Uncertain,
}

#[derive(Debug, Clone)]
pub struct RpcError {
    pub failure: RpcFailure,
    pub message: String,
}

impl RpcError {
    fn definite(message: impl Into<String>) -> Self {
        Self {
            failure: RpcFailure::Definite,
            message: message.into(),
        }
    }

    fn uncertain(message: impl Into<String>) -> Self {
        Self {
            failure: RpcFailure::Uncertain,
            message: message.into(),
        }
    }
}

impl std::fmt::Display for RpcError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for RpcError {}

fn classify_rpc_error(message: String) -> RpcError {
    if message.starts_with("Zabbix API error:") {
        return RpcError::definite(message);
    }
    if message.starts_with("Zabbix API returned HTTP") {
        // A gateway/timeout answer is not the Zabbix API's own error object.
        if message.ends_with("HTTP 502")
            || message.ends_with("HTTP 503")
            || message.ends_with("HTTP 504")
        {
            return RpcError::uncertain(message);
        }
        return RpcError::definite(message);
    }
    RpcError::uncertain(message)
}

#[derive(Debug, Clone)]
pub struct ZabbixClient {
    http: reqwest::Client,
    source: ResolvedMetricQuerySource,
}

impl ZabbixClient {
    pub fn new(source: ResolvedMetricQuerySource) -> Result<Self, String> {
        let http = super::providers::metric_query_http_client(source.pinned_resolution.as_ref())?;
        Ok(Self { http, source })
    }

    pub async fn call(&self, method: &str, params: Value) -> Result<Value, RpcError> {
        zabbix_rpc(&self.http, &self.source, method, params)
            .await
            .map_err(classify_rpc_error)
    }

    pub async fn api_version(&self) -> Result<String, RpcError> {
        // Zabbix rejects `apiinfo.version` when an Authorization header is
        // present. The version probe is deliberately anonymous; every other
        // call carries the writer Bearer token.
        let mut anonymous = self.source.clone();
        anonymous.token = None;
        let value = zabbix_rpc(&self.http, &anonymous, "apiinfo.version", json!({}))
            .await
            .map_err(classify_rpc_error)?;
        value
            .as_str()
            .map(str::to_string)
            .ok_or_else(|| RpcError::definite("Zabbix apiinfo.version was not a string"))
    }

    pub async fn fetch_catalog(&self) -> Result<ZabbixCatalog, RpcError> {
        let version = self.api_version().await?;
        let groups = self
            .call(
                "hostgroup.get",
                json!({"output": ["groupid", "name"], "sortfield": "name"}),
            )
            .await?;
        let templates = self
            .call(
                "template.get",
                json!({"output": ["templateid", "name"], "sortfield": "name"}),
            )
            .await?;
        let proxies = self
            .call(
                "proxy.get",
                json!({"output": ["proxyid", "name"], "sortfield": "name"}),
            )
            .await?;
        let proxy_groups = self
            .call(
                "proxygroup.get",
                json!({"output": ["proxy_groupid", "name"], "sortfield": "name"}),
            )
            .await?;
        Ok(ZabbixCatalog {
            api_version: version,
            groups: catalog_rows(&groups, "groupid", "hostgroup.get")?,
            templates: catalog_rows(&templates, "templateid", "template.get")?,
            proxies: catalog_rows(&proxies, "proxyid", "proxy.get")?,
            proxy_groups: catalog_rows(&proxy_groups, "proxy_groupid", "proxygroup.get")?,
        })
    }

    pub async fn get_host(&self, hostid: &str) -> Result<Option<RemoteHost>, RpcError> {
        let mut params = host_read_params();
        params["hostids"] = json!([hostid]);
        let result = self.call("host.get", params).await?;
        let rows = response_rows(&result, "host.get")?;
        match rows {
            [] => Ok(None),
            [row] => Ok(Some(parse_remote_host(row)?)),
            _ => Err(RpcError::definite(
                "Zabbix host.get returned more than one row for a single hostid",
            )),
        }
    }

    /// Find hosts by exact visible or technical name. Used only for conflict
    /// detection before a create; a match is never silently adopted.
    pub async fn find_hosts_by_name(&self, name: &str) -> Result<Vec<RemoteHost>, RpcError> {
        let mut params = host_read_params();
        params["filter"] = json!({"host": [name]});
        let result = self.call("host.get", params).await?;
        response_rows(&result, "host.get")?
            .iter()
            .map(parse_remote_host)
            .collect()
    }

    /// Find hosts carrying a Piping ownership marker. This survives a lost
    /// create response: the marker is written in the same create call.
    pub async fn find_hosts_by_object(
        &self,
        kind: &str,
        object_id: Uuid,
    ) -> Result<Vec<RemoteHost>, RpcError> {
        let marker = format!("{kind}:{object_id}");
        let mut params = host_read_params();
        params["tags"] = json!([{
            "tag": format!("{OWNERSHIP_TAG_PREFIX}object"), "value": marker, "operator": "1"
        }]);
        let result = self.call("host.get", params).await?;
        response_rows(&result, "host.get")?
            .iter()
            .map(parse_remote_host)
            .collect()
    }

    pub async fn create_host(
        &self,
        write: &ResolvedWriteHost,
        ownership: &Ownership,
    ) -> Result<String, RpcError> {
        if write.desired.groups.is_empty() {
            return Err(RpcError::definite(
                "Zabbix host.create requires at least one host group",
            ));
        }
        let payload = host_payload(&write.desired, write, ownership, None);
        let result = self.call("host.create", payload).await?;
        let ids = result
            .get("hostids")
            .and_then(Value::as_array)
            .ok_or_else(|| RpcError::definite("Zabbix host.create returned no hostids"))?;
        let hostid = ids
            .first()
            .and_then(Value::as_str)
            .ok_or_else(|| RpcError::definite("Zabbix host.create returned an invalid hostid"))?;
        Ok(hostid.to_string())
    }

    pub async fn update_host(
        &self,
        hostid: &str,
        write: &ResolvedWriteHost,
        ownership: &Ownership,
    ) -> Result<(), RpcError> {
        let payload = host_scalar_payload(write, hostid);
        let _ = ownership;
        self.call("host.update", payload).await?;
        Ok(())
    }

    pub async fn update_tags(&self, hostid: &str, tags: &[TagSpec]) -> Result<(), RpcError> {
        self.call(
            "host.update",
            json!({
                "hostid": hostid,
                "tags": tags.iter().map(|tag| json!({"tag": tag.tag, "value": tag.value})).collect::<Vec<_>>(),
            }),
        )
        .await?;
        Ok(())
    }

    pub async fn mass_add(
        &self,
        hostid: &str,
        groups: &[String],
        templates: &[String],
    ) -> Result<(), RpcError> {
        if groups.is_empty() && templates.is_empty() {
            return Ok(());
        }
        self.call(
            "host.massadd",
            json!({
                "hosts": [{"hostid": hostid}],
                "groups": groups.iter().map(|id| json!({"groupid": id})).collect::<Vec<_>>(),
                "templates": templates.iter().map(|id| json!({"templateid": id})).collect::<Vec<_>>(),
            }),
        )
        .await?;
        Ok(())
    }

    pub async fn mass_remove(
        &self,
        hostid: &str,
        groups: &[String],
        templates: &[String],
        templates_clear: &[String],
    ) -> Result<(), RpcError> {
        if groups.is_empty() && templates.is_empty() && templates_clear.is_empty() {
            return Ok(());
        }
        self.call(
            "host.massremove",
            mass_remove_payload(hostid, groups, templates, templates_clear),
        )
        .await?;
        Ok(())
    }

    pub async fn create_interface(
        &self,
        hostid: &str,
        interface_spec: &InterfaceSpec,
        interface_value: Value,
    ) -> Result<String, RpcError> {
        let mut payload = interface_value;
        if let Some(object) = payload.as_object_mut() {
            object.insert("hostid".to_string(), Value::String(hostid.to_string()));
        }
        let result = self.call("hostinterface.create", payload).await?;
        let ids = result
            .get("interfaceids")
            .and_then(Value::as_array)
            .ok_or_else(|| RpcError::definite("Zabbix hostinterface.create returned no id"))?;
        ids.first()
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| {
                RpcError::definite(format!(
                    "Zabbix hostinterface.create returned an invalid id for {}",
                    interface_spec.role
                ))
            })
    }

    pub async fn update_interface(
        &self,
        interfaceid: &str,
        interface_value: Value,
    ) -> Result<(), RpcError> {
        let mut payload = interface_value;
        if let Some(object) = payload.as_object_mut() {
            object.insert(
                "interfaceid".to_string(),
                Value::String(interfaceid.to_string()),
            );
        }
        self.call("hostinterface.update", payload).await?;
        Ok(())
    }

    pub async fn delete_interfaces(&self, interfaceids: &[String]) -> Result<(), RpcError> {
        if interfaceids.is_empty() {
            return Ok(());
        }
        self.call("hostinterface.delete", json!(interfaceids))
            .await?;
        Ok(())
    }

    pub async fn create_macro(
        &self,
        hostid: &str,
        macro_spec: &MacroSpec,
        value: &str,
    ) -> Result<String, RpcError> {
        let macro_type = macro_wire_type(macro_spec);
        let result = self
            .call(
                "usermacro.create",
                json!({
                    "hostid": hostid,
                    "macro": macro_spec.key,
                    "value": value,
                    "type": macro_type,
                }),
            )
            .await?;
        let ids = result
            .get("hostmacroids")
            .and_then(Value::as_array)
            .ok_or_else(|| RpcError::definite("Zabbix usermacro.create returned no id"))?;
        ids.first()
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| RpcError::definite("Zabbix usermacro.create returned an invalid id"))
    }

    pub async fn update_macro(
        &self,
        macroid: &str,
        value: &str,
        macro_type: i64,
    ) -> Result<(), RpcError> {
        self.call(
            "usermacro.update",
            json!({"hostmacroid": macroid, "value": value, "type": macro_type}),
        )
        .await?;
        Ok(())
    }

    pub async fn delete_macros(&self, macroids: &[String]) -> Result<(), RpcError> {
        if macroids.is_empty() {
            return Ok(());
        }
        self.call("usermacro.delete", json!(macroids)).await?;
        Ok(())
    }

    pub async fn create_group(&self, name: &str) -> Result<String, RpcError> {
        let result = self.call("hostgroup.create", json!({"name": name})).await?;
        result
            .get("groupids")
            .and_then(Value::as_array)
            .and_then(|ids| ids.first())
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| RpcError::definite("Zabbix hostgroup.create returned no id"))
    }

    pub async fn disable_host(&self, hostid: &str) -> Result<(), RpcError> {
        self.call("host.update", json!({"hostid": hostid, "status": 1}))
            .await?;
        Ok(())
    }
}

#[derive(Debug, Clone, Default)]
pub struct ZabbixCatalog {
    pub api_version: String,
    pub groups: Vec<CatalogEntry>,
    pub templates: Vec<CatalogEntry>,
    pub proxies: Vec<CatalogEntry>,
    pub proxy_groups: Vec<CatalogEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogEntry {
    pub id: String,
    pub name: String,
}

fn catalog_rows(
    value: &Value,
    id_field: &str,
    method: &str,
) -> Result<Vec<CatalogEntry>, RpcError> {
    response_rows(value, method)?
        .iter()
        .map(|row| {
            let id = row.get(id_field).and_then(Value::as_str).ok_or_else(|| {
                RpcError::definite(format!("Zabbix {method} row has no `{id_field}`"))
            })?;
            let name = row.get("name").and_then(Value::as_str).unwrap_or_default();
            Ok(CatalogEntry {
                id: id.to_string(),
                name: name.to_string(),
            })
        })
        .collect()
}

fn response_rows<'a>(value: &'a Value, method: &str) -> Result<&'a [Value], RpcError> {
    value
        .as_array()
        .map(Vec::as_slice)
        .ok_or_else(|| RpcError::definite(format!("Zabbix {method} result was not an array")))
}

#[derive(Debug, Clone)]
pub struct RemoteHost {
    pub hostid: String,
    pub host: String,
    pub name: String,
    pub status: i64,
    pub monitored_by: i64,
    pub proxy_id: Option<String>,
    pub proxy_group_id: Option<String>,
    pub interfaces: Vec<RemoteInterface>,
    pub groups: Vec<String>,
    pub templates: Vec<String>,
    pub tags: Vec<TagSpec>,
    pub macros: Vec<RemoteMacro>,
    pub inventory: BTreeMap<String, String>,
    pub tls_connect: i64,
    pub tls_accept: i64,
    pub tls_issuer: Option<String>,
    pub tls_subject: Option<String>,
}

impl RemoteHost {
    pub fn has_ownership_markers(&self) -> bool {
        self.tags
            .iter()
            .any(|tag| tag.tag.starts_with(OWNERSHIP_TAG_PREFIX))
    }

    pub fn object_marker(&self) -> Option<&str> {
        self.tags
            .iter()
            .find(|tag| tag.tag == format!("{OWNERSHIP_TAG_PREFIX}object"))
            .map(|tag| tag.value.as_str())
    }

    pub fn owner_marker(&self) -> Option<&str> {
        self.tags
            .iter()
            .find(|tag| tag.tag == format!("{OWNERSHIP_TAG_PREFIX}owner"))
            .map(|tag| tag.value.as_str())
    }

    pub fn binding_marker(&self) -> Option<&str> {
        self.tags
            .iter()
            .find(|tag| tag.tag == format!("{OWNERSHIP_TAG_PREFIX}binding"))
            .map(|tag| tag.value.as_str())
    }

    pub fn is_owned_by(&self, ownership: &Ownership) -> bool {
        self.object_marker() == Some(ownership.object_marker().as_str())
            && self.owner_marker() == Some(ownership.instance_id.to_string().as_str())
            && self.binding_marker() == Some(ownership.binding_id.to_string().as_str())
    }
}

#[derive(Debug, Clone)]
pub struct RemoteInterface {
    pub interfaceid: String,
    pub interface_type: i64,
    pub main: i64,
    pub useip: i64,
    pub ip: String,
    pub dns: String,
    pub port: String,
    pub details: Value,
}

#[derive(Debug, Clone)]
pub struct RemoteMacro {
    pub macroid: String,
    pub key: String,
    pub value: String,
    pub macro_type: i64,
}

/// The exact numeric Zabbix macro type provisioning writes for a desired macro.
/// It is the single owner of that mapping: the desired model can express text
/// (0) or a secret reference that the writer always sends as secret text (1),
/// and it has no path that can write an operator's vault macro type (2).
pub fn macro_wire_type(macro_spec: &MacroSpec) -> i64 {
    if macro_spec.secret_ref.is_some() {
        1
    } else {
        0
    }
}

fn host_read_params() -> Value {
    json!({
        "output": "extend",
        "selectInterfaces": ["interfaceid", "type", "main", "useip", "ip", "dns", "port", "details"],
        "selectHostGroups": ["groupid", "name"],
        "selectParentTemplates": ["templateid", "name"],
        "selectTags": "extend",
        "selectMacros": ["hostmacroid", "macro", "value", "type"],
        "selectInventory": "extend",
    })
}

fn parse_remote_host(row: &Value) -> Result<RemoteHost, RpcError> {
    let hostid = string_field(row, "hostid", "host.get")?;
    let host = string_field(row, "host", "host.get")?;
    let name = row
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or(&host)
        .to_string();
    let status = row
        .get("status")
        .and_then(|value| value.as_str())
        .and_then(|value| value.parse::<i64>().ok())
        .unwrap_or(0);
    let proxy_id = row
        .get("proxyid")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty() && *value != "0")
        .map(str::to_string);
    let proxy_group_id = row
        .get("proxy_groupid")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty() && *value != "0")
        .map(str::to_string);
    let monitored_by = numeric_field(row, "monitored_by").unwrap_or(0);
    let interfaces = selected_host_collection(row, "interfaces")?
        .iter()
        .map(parse_remote_interface)
        .collect::<Result<Vec<_>, _>>()?;
    let groups = id_list(
        selected_host_collection(row, "hostgroups")?,
        "groupid",
        "host.get hostgroups",
    )?;
    let templates = id_list(
        selected_host_collection(row, "parentTemplates")?,
        "templateid",
        "host.get templates",
    )?;
    let tags = selected_host_collection(row, "tags")?
        .iter()
        .map(parse_remote_tag)
        .collect::<Result<Vec<_>, _>>()?;
    let macros = selected_host_collection(row, "macros")?
        .iter()
        .map(parse_remote_macro)
        .collect::<Result<Vec<_>, _>>()?;
    let inventory = parse_remote_inventory(row)?;
    let tls_connect = numeric_field(row, "tls_connect").unwrap_or(1);
    let tls_accept = numeric_field(row, "tls_accept").unwrap_or(1);
    Ok(RemoteHost {
        hostid,
        host,
        name,
        status,
        monitored_by,
        proxy_id,
        proxy_group_id,
        interfaces,
        groups,
        templates,
        tags,
        macros,
        inventory,
        tls_connect,
        tls_accept,
        tls_issuer: optional_string(row, "tls_issuer"),
        tls_subject: optional_string(row, "tls_subject"),
    })
}

fn parse_remote_interface(row: &Value) -> Result<RemoteInterface, RpcError> {
    Ok(RemoteInterface {
        interfaceid: string_field(row, "interfaceid", "host.get interface")?,
        interface_type: required_numeric_field(row, "type", "host.get interface")?,
        main: numeric_field(row, "main").unwrap_or(0),
        useip: numeric_field(row, "useip").unwrap_or(1),
        ip: row
            .get("ip")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        dns: row
            .get("dns")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        port: row
            .get("port")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        details: row.get("details").cloned().unwrap_or(Value::Null),
    })
}

fn parse_remote_tag(row: &Value) -> Result<TagSpec, RpcError> {
    Ok(TagSpec {
        tag: string_field(row, "tag", "host.get tag")?,
        // A host tag value is optional in the API object, but a present value is
        // a string. It feeds the full merged tag list, so a present non-string
        // must not become empty text and erase the operator value.
        value: optional_string_field(row, "value", "host.get tag")?.unwrap_or_default(),
    })
}

fn parse_remote_macro(row: &Value) -> Result<RemoteMacro, RpcError> {
    Ok(RemoteMacro {
        macroid: string_field(row, "hostmacroid", "host.get macro")?,
        key: string_field(row, "macro", "host.get macro")?,
        // `value` is present as a string for text and vault macros and is the
        // only property the API unsets, for a secret macro. An absent value is
        // therefore accepted; a present non-string is a contract violation.
        value: optional_string_field(row, "value", "host.get macro")?.unwrap_or_default(),
        // `type` is requested and always present, and carries 0/1/2 today.
        // A present but unparsable type must not silently become plaintext.
        macro_type: required_numeric_field(row, "type", "host.get macro")?,
    })
}

/// One canonical shape guard for a requested `host.get` select. A missing or
/// wrong-typed property is refused, never read as an empty collection: planning
/// from a false empty set skips managed removals, and a whole-collection write
/// (tags, macros, interfaces) then replaces values an operator owns.
fn selected_host_collection<'a>(row: &'a Value, field: &str) -> Result<&'a [Value], RpcError> {
    row.get(field)
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .ok_or_else(|| {
            RpcError::definite(format!(
                "Zabbix host.get omitted or malformed selected {field}"
            ))
        })
}

/// Inventory is the one selected property with a documented empty form: an empty
/// array means inventory is disabled, and the property may be absent. Its value
/// is only a merge base for a partial update, never a removal authority, so
/// "no inventory data" is preserved instead of treated as a contract failure.
fn parse_remote_inventory(row: &Value) -> Result<BTreeMap<String, String>, RpcError> {
    match row.get("inventory") {
        None | Some(Value::Null) => Ok(BTreeMap::new()),
        Some(Value::Array(rows)) if rows.is_empty() => Ok(BTreeMap::new()),
        Some(Value::Object(object)) => Ok(object
            .iter()
            .filter_map(|(key, value)| {
                value
                    .as_str()
                    .filter(|value| !value.is_empty())
                    .map(|value| (key.clone(), value.to_string()))
            })
            .collect()),
        Some(_) => Err(RpcError::definite(
            "Zabbix host.get returned malformed selected inventory".to_string(),
        )),
    }
}

fn string_field(row: &Value, field: &str, context: &str) -> Result<String, RpcError> {
    row.get(field)
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| RpcError::definite(format!("Zabbix {context} row has no `{field}`")))
}

/// Optional string property: absent is allowed, a present non-string is a
/// contract violation. Defaulting a present object, array, bool, number or null
/// to empty text would feed a false empty operator value into planning.
fn optional_string_field(
    row: &Value,
    field: &str,
    context: &str,
) -> Result<Option<String>, RpcError> {
    match row.get(field) {
        None => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.clone())),
        Some(_) => Err(RpcError::definite(format!(
            "Zabbix {context} `{field}` is not a string"
        ))),
    }
}

/// Required numeric property in either wire form the API uses for integer
/// fields: a numeric string or a JSON number. A present but unparsable value is
/// refused, because a default would silently change the meaning of the field.
fn required_numeric_field(row: &Value, field: &str, context: &str) -> Result<i64, RpcError> {
    numeric_field(row, field)
        .ok_or_else(|| RpcError::definite(format!("Zabbix {context} row has no numeric `{field}`")))
}

fn optional_string(row: &Value, field: &str) -> Option<String> {
    row.get(field)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn numeric_field(row: &Value, field: &str) -> Option<i64> {
    row.get(field).and_then(|value| match value {
        Value::String(value) => value.parse::<i64>().ok(),
        Value::Number(value) => value.as_i64(),
        _ => None,
    })
}

fn id_list(rows: &[Value], field: &str, context: &str) -> Result<Vec<String>, RpcError> {
    rows.iter()
        .map(|row| string_field(row, field, context))
        .collect()
}

#[derive(Debug, Clone)]
pub struct Ownership {
    pub instance_id: Uuid,
    pub binding_id: Uuid,
    pub object_kind: String,
    pub object_id: Uuid,
}

impl Ownership {
    pub fn object_marker(&self) -> String {
        format!("{}:{}", self.object_kind, self.object_id)
    }

    pub fn tags(&self) -> Vec<TagSpec> {
        vec![
            TagSpec {
                tag: format!("{OWNERSHIP_TAG_PREFIX}managed"),
                value: "1".to_string(),
            },
            TagSpec {
                tag: format!("{OWNERSHIP_TAG_PREFIX}owner"),
                value: self.instance_id.to_string(),
            },
            TagSpec {
                tag: format!("{OWNERSHIP_TAG_PREFIX}object"),
                value: self.object_marker(),
            },
            TagSpec {
                tag: format!("{OWNERSHIP_TAG_PREFIX}binding"),
                value: self.binding_id.to_string(),
            },
        ]
    }
}

/// Secret material resolved immediately before the provider call. Never
/// serialized, logged or stored.
#[derive(Debug, Clone)]
pub struct ResolvedWriteHost {
    pub desired: DesiredZabbixHost,
    pub macro_values: BTreeMap<String, String>,
    pub snmp_community: BTreeMap<String, String>,
    pub snmp_auth: BTreeMap<String, (String, String)>,
    pub tls_psk: Option<String>,
}

fn host_payload(
    desired: &DesiredZabbixHost,
    write: &ResolvedWriteHost,
    ownership: &Ownership,
    hostid: Option<&str>,
) -> Value {
    let mut payload = json!({
        "host": desired.name,
        "name": desired.name,
        "status": if desired.enabled { 0 } else { 1 },
        "groups": desired.groups.iter().map(|id| json!({"groupid": id})).collect::<Vec<_>>(),
        "templates": desired.templates.iter().map(|id| json!({"templateid": id})).collect::<Vec<_>>(),
        "interfaces": rendered_interfaces(desired, write),
        "tags": rendered_tags(desired, ownership),
        "macros": rendered_macros(desired, write),
    });
    let object = payload.as_object_mut().expect("payload is an object");
    if let Some(hostid) = hostid {
        object.insert("hostid".to_string(), Value::String(hostid.to_string()));
    }
    apply_collector(object, &desired.collector);
    if let Some(inventory) = &desired.inventory {
        object.insert(
            "inventory_mode".to_string(),
            Value::Number(if inventory.mode == "manual" { 0 } else { -1 }.into()),
        );
        object.insert(
            "inventory".to_string(),
            serde_json::to_value(&inventory.fields).unwrap_or_else(|_| json!({})),
        );
    }
    if let Some(connect) = desired.tls.connect {
        object.insert("tls_connect".to_string(), Value::Number(connect.into()));
    }
    if let Some(accept) = desired.tls.accept {
        object.insert("tls_accept".to_string(), Value::Number(accept.into()));
    }
    if let Some(issuer) = &desired.tls.issuer {
        object.insert("tls_issuer".to_string(), Value::String(issuer.clone()));
    }
    if let Some(subject) = &desired.tls.subject {
        object.insert("tls_subject".to_string(), Value::String(subject.clone()));
    }
    if let Some(identity) = &desired.tls.psk_identity {
        object.insert(
            "tls_psk_identity".to_string(),
            Value::String(identity.clone()),
        );
    }
    if let Some(psk) = &write.tls_psk {
        object.insert("tls_psk".to_string(), Value::String(psk.clone()));
    }
    if desired.interfaces.is_empty() {
        object.remove("interfaces");
    }
    if desired.templates.is_empty() {
        object.remove("templates");
    }
    if desired.macros.is_empty() {
        object.remove("macros");
    }
    payload
}

fn mass_remove_payload(
    hostid: &str,
    groups: &[String],
    templates: &[String],
    templates_clear: &[String],
) -> Value {
    let mut payload = json!({
        "hostids": [hostid],
        "groupids": groups,
        "templateids": templates,
    });
    if !templates_clear.is_empty()
        && let Some(object) = payload.as_object_mut()
    {
        // Zabbix 7 `templateids` links without clearing template items;
        // `templateids_clear` is the destructive unlink-and-clear operation.
        object.insert(
            "templateids_clear".to_string(),
            serde_json::json!(templates_clear),
        );
    }
    payload
}

fn apply_collector(object: &mut serde_json::Map<String, Value>, collector: &CollectorChoice) {
    match collector {
        CollectorChoice::Server => {
            object.insert("monitored_by".to_string(), Value::Number(0.into()));
        }
        CollectorChoice::Proxy { proxy } => {
            object.insert("monitored_by".to_string(), Value::Number(1.into()));
            object.insert("proxyid".to_string(), Value::String(proxy.clone()));
        }
        CollectorChoice::ProxyGroup { proxy_group } => {
            object.insert("monitored_by".to_string(), Value::Number(2.into()));
            object.insert(
                "proxy_groupid".to_string(),
                Value::String(proxy_group.clone()),
            );
        }
    }
}

fn rendered_tags(desired: &DesiredZabbixHost, ownership: &Ownership) -> Value {
    let mut tags = BTreeMap::<String, String>::new();
    for tag in &desired.tags {
        tags.insert(tag.tag.clone(), tag.value.clone());
    }
    for tag in ownership.tags() {
        tags.insert(tag.tag, tag.value);
    }
    Value::Array(
        tags.into_iter()
            .map(|(tag, value)| json!({"tag": tag, "value": value}))
            .collect(),
    )
}

fn rendered_macros(desired: &DesiredZabbixHost, write: &ResolvedWriteHost) -> Value {
    Value::Array(
        desired
            .macros
            .iter()
            .map(|macro_spec| {
                let value = write
                    .macro_values
                    .get(&macro_spec.key)
                    .cloned()
                    .unwrap_or_default();
                json!({
                    "macro": macro_spec.key,
                    "value": value,
                    "type": macro_wire_type(macro_spec),
                })
            })
            .collect(),
    )
}

fn interface_type(role: &str) -> Option<i64> {
    match role {
        "agent" => Some(INTERFACE_TYPE_AGENT),
        "snmp" => Some(INTERFACE_TYPE_SNMP),
        "ipmi" => Some(INTERFACE_TYPE_IPMI),
        "jmx" => Some(INTERFACE_TYPE_JMX),
        _ => None,
    }
}

fn default_port(role: &str) -> &'static str {
    match role {
        "agent" => "10050",
        "snmp" => "161",
        "jmx" => "12345",
        "ipmi" => "623",
        _ => "10050",
    }
}

pub fn rendered_interface_value(
    interface_spec: &InterfaceSpec,
    write: &ResolvedWriteHost,
    main: bool,
) -> Value {
    let interface_type = interface_type(&interface_spec.role).unwrap_or(INTERFACE_TYPE_AGENT);
    let ip = interface_spec.ip.clone().unwrap_or_default();
    let dns = interface_spec.dns.clone().unwrap_or_default();
    let mut value = json!({
        "type": interface_type,
        "main": if main { 1 } else { 0 },
        "useip": if interface_spec.use_ip { 1 } else { 0 },
        "ip": ip,
        "dns": dns,
        "port": interface_spec.port.map(|port| port.to_string()).unwrap_or_else(|| default_port(&interface_spec.role).to_string()),
    });
    if let Some(snmp) = &interface_spec.snmp {
        let mut details = json!({"version": snmp.version});
        if let Some(object) = details.as_object_mut() {
            if snmp.version == "3" {
                object.insert(
                    "securityname".to_string(),
                    Value::String(snmp.security_name.clone().unwrap_or_default()),
                );
                object.insert(
                    "securitylevel".to_string(),
                    Value::Number(snmp.security_level.unwrap_or(0).into()),
                );
                if let Some(protocol) = snmp.auth_protocol {
                    object.insert("authprotocol".to_string(), Value::Number(protocol.into()));
                }
                if let Some(protocol) = snmp.priv_protocol {
                    object.insert("privprotocol".to_string(), Value::Number(protocol.into()));
                }
                if let Some(context) = &snmp.context_name {
                    object.insert("contextname".to_string(), Value::String(context.clone()));
                }
                if let Some((auth, priv_value)) = write.snmp_auth.get(&interface_spec.role) {
                    if snmp.auth_protocol.is_some() {
                        object.insert("authpassphrase".to_string(), Value::String(auth.clone()));
                    }
                    if snmp.priv_protocol.is_some() {
                        object.insert(
                            "privpassphrase".to_string(),
                            Value::String(priv_value.clone()),
                        );
                    }
                }
            } else if let Some(community) = write
                .snmp_community
                .get(&interface_spec.role)
                .or(snmp.community_macro_ref.as_ref())
            {
                object.insert("community".to_string(), Value::String(community.clone()));
            }
        }
        value["details"] = details;
    }
    value
}

fn rendered_interfaces(desired: &DesiredZabbixHost, write: &ResolvedWriteHost) -> Value {
    let mut seen = BTreeSet::new();
    Value::Array(
        desired
            .interfaces
            .iter()
            .map(|interface_spec| {
                let main = seen.insert(interface_spec.role.clone());
                rendered_interface_value(interface_spec, write, main)
            })
            .collect(),
    )
}

/// Scalar-only update payload. Zabbix `host.update` replaces whole collections
/// (groups, interfaces, tags, macros), so those are always applied through
/// their point APIs or through an explicit tags update.
fn host_scalar_payload(write: &ResolvedWriteHost, hostid: &str) -> Value {
    let desired = &write.desired;
    let mut payload = json!({
        "hostid": hostid,
        "host": desired.name,
        "name": desired.name,
        "status": if desired.enabled { 0 } else { 1 },
    });
    let object = payload.as_object_mut().expect("payload is an object");
    apply_collector(object, &desired.collector);
    if let Some(inventory) = &desired.inventory {
        object.insert(
            "inventory_mode".to_string(),
            Value::Number(if inventory.mode == "manual" { 0 } else { -1 }.into()),
        );
        object.insert(
            "inventory".to_string(),
            serde_json::to_value(&inventory.fields).unwrap_or_else(|_| json!({})),
        );
    }
    if let Some(connect) = desired.tls.connect {
        object.insert("tls_connect".to_string(), Value::Number(connect.into()));
    }
    if let Some(accept) = desired.tls.accept {
        object.insert("tls_accept".to_string(), Value::Number(accept.into()));
    }
    if let Some(issuer) = &desired.tls.issuer {
        object.insert("tls_issuer".to_string(), Value::String(issuer.clone()));
    }
    if let Some(subject) = &desired.tls.subject {
        object.insert("tls_subject".to_string(), Value::String(subject.clone()));
    }
    if let Some(identity) = &desired.tls.psk_identity {
        object.insert(
            "tls_psk_identity".to_string(),
            Value::String(identity.clone()),
        );
    }
    if let Some(psk) = &write.tls_psk {
        object.insert("tls_psk".to_string(), Value::String(psk.clone()));
    }
    payload
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::domain::provisioning::{InventorySpec, MacroSpec, TlsSpec};

    #[test]
    fn rpc_error_classifies_api_errors_and_gateway_timeouts() {
        assert_eq!(
            classify_rpc_error("Zabbix API error: bad".to_string()).failure,
            RpcFailure::Definite
        );
        assert_eq!(
            classify_rpc_error("Zabbix API returned HTTP 504".to_string()).failure,
            RpcFailure::Uncertain
        );
        assert_eq!(
            classify_rpc_error("error sending request".to_string()).failure,
            RpcFailure::Uncertain
        );
    }

    // Shape of a real `host.get` row for the selects `host_read_params()` asks
    // for: every selected collection is present even when it is empty.
    fn canonical_host_row() -> Value {
        json!({
            "hostid": "42",
            "host": "role-bound",
            "name": "Role bound",
            "status": "0",
            "parentTemplates": [{"templateid": "11", "host": "Linux by Zabbix agent", "link_type": "0"}],
            "hostgroups": [{"groupid": "7", "name": "Managed"}],
            "interfaces": [{
                "interfaceid": "31", "hostid": "42", "main": "1", "type": "1",
                "useip": "1", "ip": "192.0.2.42", "dns": "", "port": "10050", "details": []
            }],
            "tags": [{"tag": "piping.managed", "value": "1", "automatic": "0"}],
            "macros": [{"hostmacroid": "9", "macro": "{$PIPING}", "value": "kept", "type": "0"}],
            "inventory": {"type": "server", "serial": ""}
        })
    }

    fn host_row(mutate: impl FnOnce(&mut serde_json::Map<String, Value>)) -> Value {
        let mut row = canonical_host_row();
        mutate(row.as_object_mut().expect("row is an object"));
        row
    }

    #[test]
    fn host_reads_select_the_canonical_zabbix_7_hostgroups() {
        let params = host_read_params();
        assert_eq!(params["selectHostGroups"], json!(["groupid", "name"]));
        assert!(params.get("selectGroups").is_none());
        let remote = parse_remote_host(&host_row(|row| {
            row.insert(
                "hostgroups".to_string(),
                json!([{"groupid": "7"}, {"groupid": "11"}]),
            );
        }))
        .unwrap();
        assert_eq!(remote.groups, vec!["7".to_owned(), "11".to_owned()]);
    }

    #[test]
    fn missing_or_malformed_selected_hostgroups_are_refused() {
        let legacy_only = host_row(|row| {
            row.insert("groups".to_string(), json!([{"groupid": "7"}]));
            row.remove("hostgroups");
        });
        assert!(parse_remote_host(&legacy_only).is_err());
        for invalid in [Value::Null, json!({}), json!("invalid")] {
            let row = host_row(|row| {
                row.insert("hostgroups".to_string(), invalid.clone());
            });
            assert!(parse_remote_host(&row).is_err());
        }
    }

    #[test]
    fn selected_collections_keep_operator_values() {
        let remote = parse_remote_host(&canonical_host_row()).unwrap();
        assert_eq!(remote.groups, vec!["7".to_owned()]);
        assert_eq!(remote.templates, vec!["11".to_owned()]);
        assert_eq!(
            remote.interfaces.len(),
            1,
            "the operator interface must stay visible to the planner"
        );
        assert_eq!(remote.interfaces[0].interfaceid, "31");
        assert_eq!(remote.interfaces[0].interface_type, 1);
        assert_eq!(remote.interfaces[0].ip, "192.0.2.42");
        assert_eq!(
            remote.tags,
            vec![TagSpec {
                tag: "piping.managed".to_owned(),
                value: "1".to_owned()
            }]
        );
        assert_eq!(remote.macros.len(), 1);
        assert_eq!(remote.macros[0].macroid, "9");
        assert_eq!(remote.macros[0].key, "{$PIPING}");
        assert_eq!(remote.macros[0].value, "kept");
        assert_eq!(
            remote.inventory.get("type").map(String::as_str),
            Some("server")
        );
        assert!(
            !remote.inventory.contains_key("serial"),
            "empty inventory values stay filtered from the merge base"
        );
    }

    #[test]
    fn legitimately_empty_selected_collections_are_accepted() {
        let remote = parse_remote_host(&host_row(|row| {
            for field in [
                "hostgroups",
                "parentTemplates",
                "interfaces",
                "tags",
                "macros",
            ] {
                row.insert(field.to_string(), json!([]));
            }
            row.insert("inventory".to_string(), json!([]));
        }))
        .unwrap();
        assert!(remote.groups.is_empty());
        assert!(remote.templates.is_empty());
        assert!(remote.interfaces.is_empty());
        assert!(remote.tags.is_empty());
        assert!(remote.macros.is_empty());
        assert!(remote.inventory.is_empty());
        assert!(
            !remote.has_ownership_markers(),
            "a host without tags is genuinely unowned, not a parse failure"
        );
    }

    #[test]
    fn missing_selected_collections_are_refused_before_planning() {
        for field in [
            "hostgroups",
            "parentTemplates",
            "interfaces",
            "tags",
            "macros",
        ] {
            let row = host_row(|row| {
                row.remove(field);
            });
            let error = parse_remote_host(&row)
                .expect_err("an absent selected collection must not become an empty one");
            assert_eq!(
                error.failure,
                RpcFailure::Definite,
                "{field} must fail before a plan or a remote write"
            );
            assert!(error.message.contains(field), "{}", error.message);
        }
    }

    #[test]
    fn wrong_typed_selected_collections_are_refused() {
        for field in [
            "hostgroups",
            "parentTemplates",
            "interfaces",
            "tags",
            "macros",
        ] {
            for invalid in [Value::Null, json!({}), json!("invalid"), json!(7)] {
                let row = host_row(|row| {
                    row.insert(field.to_string(), invalid.clone());
                });
                let error = parse_remote_host(&row).expect_err("wrong type must be refused");
                assert_eq!(error.failure, RpcFailure::Definite);
            }
        }
    }

    #[test]
    fn malformed_selected_elements_are_refused_not_dropped() {
        let cases = [
            ("tags", json!([{"value": "no-name"}])),
            ("tags", json!([{"tag": 5, "value": "not-a-string"}])),
            ("tags", json!(["not-an-object"])),
            ("macros", json!([{"macro": "{$X}", "value": "v"}])),
            ("macros", json!([{"hostmacroid": "9", "value": "v"}])),
            ("hostgroups", json!([{"name": "no-id"}])),
            ("hostgroups", json!(["not-an-object"])),
            (
                "parentTemplates",
                json!([{"host": "Linux by Zabbix agent"}]),
            ),
            ("parentTemplates", json!(["not-an-object"])),
            ("interfaces", json!([{"type": "1"}])),
            ("interfaces", json!([{"interfaceid": "31"}])),
            (
                "interfaces",
                json!([{"interfaceid": "31", "type": "agent"}]),
            ),
            (
                "macros",
                json!([{"hostmacroid": 9, "macro": "{$X}", "type": "0"}]),
            ),
        ];
        for (field, invalid) in cases {
            let row = host_row(|row| {
                row.insert(field.to_string(), invalid.clone());
            });
            let error = parse_remote_host(&row).expect_err("a malformed element must be refused");
            assert_eq!(error.failure, RpcFailure::Definite, "{field}: {invalid}");
        }
    }

    #[test]
    fn disabled_or_absent_inventory_is_not_a_contract_failure() {
        for accepted in [json!([]), Value::Null, json!({"location": "dc-1"})] {
            let row = host_row(|row| {
                row.insert("inventory".to_string(), accepted.clone());
            });
            parse_remote_host(&row).expect("a documented empty inventory form is accepted");
        }
        let absent = host_row(|row| {
            row.remove("inventory");
        });
        assert!(
            parse_remote_host(&absent).unwrap().inventory.is_empty(),
            "inventory is a merge base only, so absence cannot erase anything"
        );
        for invalid in [json!([{"type": "server"}]), json!("server"), json!(3)] {
            let row = host_row(|row| {
                row.insert("inventory".to_string(), invalid.clone());
            });
            let error = parse_remote_host(&row).expect_err("a malformed inventory body is refused");
            assert_eq!(error.failure, RpcFailure::Definite);
        }
    }

    #[test]
    fn optional_wire_fields_of_selected_elements_stay_accepted() {
        let row = host_row(|row| {
            row.insert(
                "tags".to_string(),
                json!([{"tag": "no-value"}, {"tag": "empty-value", "value": ""}]),
            );
            row.insert(
                "macros".to_string(),
                json!([{"hostmacroid": "9", "macro": "{$SECRET}", "type": "1"}]),
            );
        });
        let remote = parse_remote_host(&row).unwrap();
        assert_eq!(remote.tags[0].value, "");
        assert_eq!(remote.tags[1].value, "");
        assert_eq!(remote.macros[0].value, "");
        assert_eq!(
            remote.macros[0].macro_type, 1,
            "a secret macro value is write-only, so its absence is not malformed"
        );
    }

    #[test]
    fn present_non_string_tag_value_is_refused() {
        for invalid in [
            json!({}),
            json!(["erased"]),
            json!(true),
            json!(0),
            Value::Null,
        ] {
            let row = host_row(|row| {
                row.insert(
                    "tags".to_string(),
                    json!([{"tag": "operator", "value": invalid.clone()}]),
                );
            });
            let error = parse_remote_host(&row)
                .expect_err("a present non-string tag value must not become empty text");
            assert_eq!(error.failure, RpcFailure::Definite, "{invalid}");
            assert!(
                error.message.contains("value"),
                "the failure names the property: {}",
                error.message
            );
        }
    }

    #[test]
    fn present_non_string_macro_value_is_refused() {
        for invalid in [
            json!({}),
            json!(["erased"]),
            json!(true),
            json!(0),
            Value::Null,
        ] {
            let row = host_row(|row| {
                row.insert(
                    "macros".to_string(),
                    json!([{"hostmacroid": "9", "macro": "{$X}", "type": "0", "value": invalid.clone()}]),
                );
            });
            let error = parse_remote_host(&row)
                .expect_err("a present non-string macro value must not become empty text");
            assert_eq!(error.failure, RpcFailure::Definite, "{invalid}");
        }
    }

    #[test]
    fn macro_type_is_required_and_not_defaulted_to_plaintext() {
        for invalid in [
            json!("text"),
            json!(""),
            json!({}),
            json!([]),
            json!(true),
            json!(1.5),
            Value::Null,
        ] {
            let row = host_row(|row| {
                row.insert(
                    "macros".to_string(),
                    json!([{"hostmacroid": "9", "macro": "{$X}", "value": "v", "type": invalid.clone()}]),
                );
            });
            let error = parse_remote_host(&row)
                .expect_err("a present unparsable macro type must not become plaintext");
            assert_eq!(error.failure, RpcFailure::Definite, "{invalid}");
        }
        let absent_type = host_row(|row| {
            row.insert(
                "macros".to_string(),
                json!([{"hostmacroid": "9", "macro": "{$X}", "value": "v"}]),
            );
        });
        assert!(
            parse_remote_host(&absent_type).is_err(),
            "host_read_params requests `type`, so its absence is a contract violation"
        );
    }

    #[test]
    fn operator_macro_types_and_numeric_wire_forms_are_preserved() {
        for (wire, expected) in [
            (json!("0"), 0),
            (json!("1"), 1),
            (json!("2"), 2),
            (json!(0), 0),
            (json!(2), 2),
            // No enum restriction: a parseable type outside today's 0/1/2 is kept.
            (json!("7"), 7),
        ] {
            let row = host_row(|row| {
                row.insert(
                    "macros".to_string(),
                    json!([{"hostmacroid": "9", "macro": "{$X}", "value": "v", "type": wire.clone()}]),
                );
            });
            let remote = parse_remote_host(&row).unwrap();
            assert_eq!(remote.macros[0].macro_type, expected, "{wire}");
        }

        // A vault macro keeps its type and its readable value reference.
        let vault = host_row(|row| {
            row.insert(
                "macros".to_string(),
                json!([{"hostmacroid": "9", "macro": "{$VAULT}", "type": "2", "value": "path/to/secret"}]),
            );
        });
        let remote = parse_remote_host(&vault).unwrap();
        assert_eq!(remote.macros[0].macro_type, 2);
        assert_eq!(remote.macros[0].value, "path/to/secret");
    }

    #[test]
    fn desired_macro_type_is_the_exact_wire_type_the_writer_sends() {
        let plain = MacroSpec {
            key: "{$X}".to_owned(),
            value: Some("v".to_owned()),
            secret_ref: None,
            macro_type: None,
        };
        let secret = MacroSpec {
            key: "{$Y}".to_owned(),
            value: None,
            secret_ref: Some(Uuid::new_v4()),
            macro_type: None,
        };
        assert_eq!(macro_wire_type(&plain), 0);
        assert_eq!(macro_wire_type(&secret), 1);
    }

    fn payload_fixture() -> ResolvedWriteHost {
        let mut inventory = BTreeMap::new();
        inventory.insert("type".to_string(), "server".to_string());
        inventory.insert("serial".to_string(), "fixture-serial".to_string());
        ResolvedWriteHost {
            desired: DesiredZabbixHost {
                name: "edge-1".to_string(),
                enabled: true,
                groups: vec!["2".to_string()],
                templates: vec![],
                interfaces: vec![],
                collector: CollectorChoice::Server,
                tags: vec![],
                macros: vec![],
                inventory: Some(piping_backend_inventory(inventory)),
                tls: TlsSpec {
                    connect: Some(2),
                    accept: Some(2),
                    issuer: None,
                    subject: None,
                    psk_identity: Some("piping".to_string()),
                    psk_secret_ref: None,
                },
                template_removal: "keep".to_string(),
                auto_create_groups: false,
                group_name_template: None,
            },
            macro_values: BTreeMap::new(),
            snmp_community: BTreeMap::new(),
            snmp_auth: BTreeMap::new(),
            tls_psk: Some("fixture-psk".to_string()),
        }
    }

    fn piping_backend_inventory(fields: BTreeMap<String, String>) -> InventorySpec {
        InventorySpec {
            mode: "manual".to_string(),
            fields,
            remove: vec![],
        }
    }

    #[test]
    fn inventory_is_a_zabbix_object_and_scalar_update_carries_psk() {
        let write = payload_fixture();
        let ownership = Ownership {
            instance_id: Uuid::new_v4(),
            binding_id: Uuid::new_v4(),
            object_kind: "device".to_string(),
            object_id: Uuid::new_v4(),
        };
        let create = host_payload(&write.desired, &write, &ownership, None);
        assert!(create["inventory"].is_object());
        assert_eq!(create["inventory"]["type"], serde_json::json!("server"));
        assert!(create.get("tls_psk").is_some());

        let update = host_scalar_payload(&write, "42");
        assert!(update["inventory"].is_object());
        assert_eq!(
            update["inventory"]["serial"],
            serde_json::json!("fixture-serial")
        );
        assert!(update.get("tls_psk").is_some());

        let mut rotated = write;
        rotated.tls_psk = Some("rotated-fixture-psk".to_string());
        let rotated_payload = host_scalar_payload(&rotated, "42");
        assert_ne!(rotated_payload.get("tls_psk"), update.get("tls_psk"));
    }

    #[test]
    fn template_unlink_and_clear_use_distinct_zabbix_fields() {
        let unlink = mass_remove_payload("42", &[], &["7".to_string()], &[]);
        assert_eq!(unlink["templateids"], serde_json::json!(["7"]));
        assert!(unlink.get("templateids_clear").is_none());

        let clear = mass_remove_payload("42", &[], &[], &["8".to_string()]);
        assert_eq!(clear["templateids"], serde_json::json!([]));
        assert_eq!(clear["templateids_clear"], serde_json::json!(["8"]));
    }

    #[test]
    fn interface_payload_preserves_explicit_dns_selection() {
        let spec: InterfaceSpec = serde_json::from_value(json!({
            "role":"agent","use_ip":false,"ip":"192.0.2.20","dns":"agent.example"
        }))
        .unwrap();
        let payload = rendered_interface_value(&spec, &payload_fixture(), true);
        assert_eq!(payload["useip"], 0);
        assert_eq!(payload["dns"], "agent.example");
        assert_eq!(payload["ip"], "192.0.2.20");
    }

    #[test]
    fn ownership_tags_are_reserved_from_policy_tags() {
        let ownership = Ownership {
            instance_id: Uuid::new_v4(),
            binding_id: Uuid::new_v4(),
            object_kind: "device".to_string(),
            object_id: Uuid::new_v4(),
        };
        let tags = ownership.tags();
        assert!(
            tags.iter()
                .all(|tag| tag.tag.starts_with(OWNERSHIP_TAG_PREFIX))
        );
        assert_eq!(
            ownership.object_marker(),
            format!("device:{}", ownership.object_id)
        );
    }

    #[test]
    fn ownership_requires_the_installation_object_and_binding_together() {
        let ownership = Ownership {
            instance_id: Uuid::new_v4(),
            binding_id: Uuid::new_v4(),
            object_kind: "device".to_owned(),
            object_id: Uuid::new_v4(),
        };
        let remote = parse_remote_host(&host_row(|row| {
            row.insert("tags".to_string(), json!(ownership.tags()));
        }))
        .unwrap();
        assert!(remote.has_ownership_markers());
        assert!(remote.is_owned_by(&ownership));
        let other_binding = Ownership {
            binding_id: Uuid::new_v4(),
            ..ownership.clone()
        };
        assert!(!remote.is_owned_by(&other_binding));
        let other_installation = Ownership {
            instance_id: Uuid::new_v4(),
            ..ownership
        };
        assert!(!remote.is_owned_by(&other_installation));
    }

    #[test]
    fn adoption_distinguishes_unowned_hosts_from_partial_or_complete_ownership() {
        for tag in [
            "piping.owner",
            "piping.object",
            "piping.binding",
            "piping.managed",
        ] {
            let remote = parse_remote_host(&host_row(|row| {
                row.insert(
                    "tags".to_string(),
                    json!([{"tag": tag, "value": "existing"}]),
                );
            }))
            .unwrap();
            assert!(remote.has_ownership_markers());
        }
        let unowned = parse_remote_host(&host_row(|row| {
            row.insert(
                "tags".to_string(),
                json!([{"tag": "customer", "value": "preserve"}]),
            );
        }))
        .unwrap();
        assert!(!unowned.has_ownership_markers());
    }
}
