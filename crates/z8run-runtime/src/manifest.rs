//! WASM plugin manifest.
//!
//! Each plugin is distributed with a manifest that declares
//! metadata, ports, required host capabilities, etc.

use serde::{Deserialize, Serialize};

/// WASM plugin/node manifest.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PluginManifest {
    /// Unique plugin name (e.g., "http-request").
    pub name: String,
    /// Semantic version of the plugin.
    pub version: String,
    /// Human-readable description.
    pub description: String,
    /// Plugin author.
    pub author: String,
    /// License.
    #[serde(default)]
    pub license: String,
    /// Category for the editor (e.g., "network", "transform", "io").
    pub category: String,
    /// Node icon in the editor (name or URL).
    #[serde(default)]
    pub icon: String,
    /// Input port definitions.
    pub inputs: Vec<ManifestPort>,
    /// Output port definitions.
    pub outputs: Vec<ManifestPort>,
    /// Required WASI capabilities.
    #[serde(default)]
    pub capabilities: PluginCapabilities,
    /// Host-side credentials the plugin may request for HTTP calls.
    #[serde(default)]
    pub credentials: Vec<ManifestCredential>,
    /// Inbound connector event types declared by the plugin.
    #[serde(default)]
    pub events: Vec<ManifestEvent>,
    /// WASM file relative to manifest.
    pub wasm_file: String,
    /// Minimum z8run runtime version required.
    #[serde(default)]
    pub min_runtime_version: String,
    /// Default node configuration, shown as editable fields in the editor and
    /// passed to `z8_configure`. Written as a `[config]` table in TOML.
    #[serde(default, skip_serializing_if = "serde_json::Value::is_null")]
    pub config: serde_json::Value,
}

/// Port declared in the manifest.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManifestPort {
    pub name: String,
    #[serde(rename = "type")]
    pub port_type: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub required: bool,
}

/// Host capabilities requested by a plugin.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PluginCapabilities {
    /// HTTP hostnames the plugin may contact through `z8.http_fetch`.
    #[serde(default)]
    pub http_hosts: Vec<String>,
    /// Memory limit in MB (0 = use system default).
    #[serde(default)]
    pub memory_limit_mb: u64,
}

/// A secret the host injects into requests; the plugin names it but never sees its value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestCredential {
    pub name: String,
    #[serde(default)]
    pub description: String,
    /// Hosts (subset of `capabilities.http_hosts`) this credential may be sent to.
    pub hosts: Vec<String>,
    /// Request header the host sets, e.g. `Authorization`.
    pub header: String,
    /// Text put before the secret, e.g. `Bearer `.
    #[serde(default)]
    pub prefix: String,
}

/// An inbound connector event the plugin declares; delivered through z8run's signed ingress.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestEvent {
    #[serde(rename = "type")]
    pub event_type: String,
    pub source_kind: String,
    #[serde(default)]
    pub subject_fields: Vec<String>,
}

impl PluginManifest {
    /// Loads a manifest from a TOML file.
    pub fn from_toml(content: &str) -> Result<Self, toml::de::Error> {
        toml::from_str(content)
    }

    /// Checks the fields that become identifiers and paths on the server.
    ///
    /// The name is the node type and the plugin's directory name, so it is
    /// limited to lowercase letters, digits, `-` and `_` (1-64 chars). The
    /// wasm file must be a relative path inside the plugin directory.
    pub fn validate(&self) -> Result<(), String> {
        if !is_valid_plugin_name(&self.name) {
            return Err(format!(
                "invalid plugin name '{}': use 1-64 lowercase letters, digits, '-' or '_', \
                 starting with a letter or digit",
                self.name
            ));
        }
        let wasm = std::path::Path::new(&self.wasm_file);
        let inside = !self.wasm_file.is_empty()
            && wasm
                .components()
                .all(|c| matches!(c, std::path::Component::Normal(_)));
        if !inside {
            return Err(format!(
                "wasm_file '{}' must be a relative path inside the plugin directory",
                self.wasm_file
            ));
        }
        if !(self.config.is_null() || self.config.is_object()) {
            return Err("[config] must be a table".to_string());
        }
        let mut http_hosts = std::collections::HashSet::new();
        for host in &self.capabilities.http_hosts {
            let bytes = host.as_bytes();
            if bytes.is_empty()
                || bytes.len() > 253
                || bytes[0] == b'.'
                || bytes[0] == b'-'
                || bytes[bytes.len() - 1] == b'.'
                || bytes[bytes.len() - 1] == b'-'
                || !bytes.iter().all(|b| {
                    b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'.' || *b == b'-'
                })
            {
                return Err(format!(
                    "invalid http host '{host}': use a lowercase hostname without scheme, port or path"
                ));
            }
            if !http_hosts.insert(host.as_str()) {
                return Err(format!("duplicate http host '{host}'"));
            }
        }

        let mut credential_names = std::collections::HashSet::new();
        for credential in &self.credentials {
            let name = &credential.name;
            if !is_valid_plugin_name(name) {
                return Err(format!("invalid credential name '{name}'"));
            }
            if !credential_names.insert(name.as_str()) {
                return Err(format!("duplicate credential '{name}'"));
            }
            let header = &credential.header;
            let header_bytes = header.as_bytes();
            let forbidden = [
                "host",
                "cookie",
                "content-length",
                "transfer-encoding",
                "connection",
            ];
            if header_bytes.is_empty()
                || header_bytes.len() > 64
                || !header_bytes
                    .iter()
                    .all(|b| b.is_ascii_alphanumeric() || *b == b'-')
                || forbidden
                    .iter()
                    .any(|forbidden| header.eq_ignore_ascii_case(forbidden))
            {
                return Err(format!(
                    "credential '{name}' uses a forbidden header '{header}'"
                ));
            }
            if credential.prefix.len() > 32
                || !credential
                    .prefix
                    .bytes()
                    .all(|b| (0x20..=0x7e).contains(&b))
            {
                return Err(format!(
                    "credential '{name}' prefix must be printable ASCII up to 32 bytes"
                ));
            }
            if credential.hosts.is_empty()
                || credential
                    .hosts
                    .iter()
                    .any(|host| !http_hosts.contains(host.as_str()))
            {
                return Err(format!(
                    "credential '{name}' may only be sent to hosts listed in capabilities.http_hosts"
                ));
            }
        }

        let mut event_types = std::collections::HashSet::new();
        for event in &self.events {
            if !is_valid_token(&event.event_type, b"._-") {
                return Err(format!("invalid event type '{}'", event.event_type));
            }
            if !is_valid_token(&event.source_kind, b"._-") {
                return Err(format!(
                    "invalid source kind '{}' for event '{}'",
                    event.source_kind, event.event_type
                ));
            }
            if !event_types.insert(event.event_type.as_str()) {
                return Err(format!("duplicate event type '{}'", event.event_type));
            }
            let mut subject_fields = std::collections::HashSet::new();
            for field in &event.subject_fields {
                if !is_valid_token(field, b"_") || !subject_fields.insert(field.as_str()) {
                    return Err(format!(
                        "invalid subject field '{field}' for event '{}'",
                        event.event_type
                    ));
                }
            }
        }
        Ok(())
    }
    /// Whether this manifest asks for host capabilities requiring operator approval.
    pub fn requests_capabilities(&self) -> bool {
        !self.capabilities.http_hosts.is_empty()
            || !self.credentials.is_empty()
            || !self.events.is_empty()
    }

    /// Summarizes requested capabilities for operator approval.
    pub fn capability_summary(&self) -> String {
        let hosts = self.capabilities.http_hosts.join(", ");
        let credentials = self
            .credentials
            .iter()
            .map(|credential| credential.name.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        let events = self
            .events
            .iter()
            .map(|event| event.event_type.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        format!("http_hosts=[{hosts}]; credentials=[{credentials}]; events=[{events}]")
    }
}

/// Whether `name` can be used as a plugin name (see [`PluginManifest::validate`]).
pub fn is_valid_plugin_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 64
        && (bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-' || *b == b'_')
}
fn is_valid_token(value: &str, extra: &[u8]) -> bool {
    let bytes = value.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 64
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || extra.contains(b))
}

impl PluginManifest {
    /// Serializes the manifest to TOML.
    pub fn to_toml(&self) -> Result<String, toml::ser::Error> {
        toml::to_string_pretty(self)
    }
}
