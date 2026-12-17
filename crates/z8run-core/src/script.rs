//! Script node configuration and the API-owned execution boundary.

use serde::Deserialize;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

/// Runtime selected for a script job. Runtime images are operator configured.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, serde::Serialize)]
pub enum ScriptLanguage {
    #[default]
    #[serde(rename = "typescript")]
    TypeScript,
    #[serde(rename = "python")]
    Python,
    #[serde(rename = "bash")]
    Bash,
}

impl ScriptLanguage {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::TypeScript => "typescript",
            Self::Python => "python",
            Self::Bash => "bash",
        }
    }
}

/// Runs user code outside the API process, with secrets resolved for one workspace.
#[async_trait::async_trait]
pub trait ScriptGateway: Send + Sync {
    async fn run(
        &self,
        workspace_id: Uuid,
        language: ScriptLanguage,
        source: &str,
        parameters: Value,
        secret_refs: &BTreeMap<String, String>,
        timeout_ms: u64,
    ) -> Result<Value, String>;
}

/// The non-secret manifest mounted into a one-shot runner Job.
/// Secret values are separate Secret data keys and never enter this manifest.
#[derive(Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ScriptRunnerManifest {
    pub language: ScriptLanguage,
    pub source: String,
    pub parameters: Value,
    pub secret_env: Vec<ScriptEnvBinding>,
    pub timeout_ms: u64,
}

/// Maps a user-selected environment variable to a mounted Secret data key.
#[derive(Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ScriptEnvBinding {
    pub name: String,
    pub secret_key: String,
}

#[derive(Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ScriptNodeConfig {
    pub language: ScriptLanguage,
    pub source: String,
    pub parameters_schema: Value,
    pub parameters: Value,
    pub secret_env: BTreeMap<String, String>,
    pub timeout_ms: u64,
}

impl Default for ScriptNodeConfig {
    fn default() -> Self {
        Self {
            language: ScriptLanguage::default(),
            source: String::new(),
            parameters_schema: serde_json::json!({
                "type": "object",
                "properties": {},
                "required": [],
                "additionalProperties": false
            }),
            parameters: serde_json::json!({}),
            secret_env: BTreeMap::new(),
            timeout_ms: 60_000,
        }
    }
}

impl ScriptNodeConfig {
    pub fn validate(&self) -> Result<(), String> {
        if self.source.trim().is_empty() {
            return Err("script source is required".into());
        }
        if self.source.len() > MAX_SOURCE_BYTES {
            return Err("script source exceeds 64 KiB".into());
        }
        if !(MIN_TIMEOUT_MS..=MAX_TIMEOUT_MS).contains(&self.timeout_ms) {
            return Err("script timeoutMs must be between 1000 and 300000".into());
        }

        let (properties, required) = validate_schema(&self.parameters_schema)?;
        validate_parameters(&self.parameters, &properties, &required, true)?;

        if self.secret_env.len() > MAX_FIELDS {
            return Err("script secretEnv may contain at most 32 entries".into());
        }
        for (name, reference) in &self.secret_env {
            if !valid_script_env_name(name) {
                return Err(format!("script secretEnv name '{name}' is invalid"));
            }
            let Some(key) = reference.strip_prefix("vault:") else {
                return Err(format!(
                    "script secretEnv '{name}' must use a vault reference"
                ));
            };
            if key.is_empty() {
                return Err(format!("script secretEnv '{name}' requires a vault key"));
            }
        }
        Ok(())
    }

    pub fn validate_runtime_parameters(&self, parameters: &Value) -> Result<(), String> {
        let (properties, required) = validate_schema(&self.parameters_schema)?;
        validate_parameters(parameters, &properties, &required, false)
    }
}

fn validate_parameters(
    parameters: &Value,
    properties: &BTreeMap<String, ParameterType>,
    required: &BTreeSet<String>,
    allow_templates: bool,
) -> Result<(), String> {
    let parameters = parameters
        .as_object()
        .ok_or_else(|| "script parameters must be an object".to_string())?;
    if parameters.len() > MAX_FIELDS {
        return Err("script parameters may contain at most 32 fields".into());
    }
    for name in parameters.keys() {
        if !properties.contains_key(name) {
            return Err(format!(
                "script parameter '{name}' is not declared in parametersSchema"
            ));
        }
    }
    for name in required {
        if !parameters.contains_key(name) {
            return Err(format!("required script parameter '{name}' is missing"));
        }
    }
    for (name, value) in parameters {
        let expected = properties.get(name).ok_or_else(|| {
            format!("script parameter '{name}' is not declared in parametersSchema")
        })?;
        if !matches_parameter_type(value, *expected, allow_templates) {
            return Err(format!(
                "script parameter '{name}' does not match its declared type"
            ));
        }
    }
    Ok(())
}

pub const MAX_SOURCE_BYTES: usize = 64 * 1024;
pub const MAX_SCRIPT_SECRET_BYTES: usize = 900 * 1024;
pub const MAX_FIELDS: usize = 32;
pub const MIN_TIMEOUT_MS: u64 = 1_000;
pub const MAX_TIMEOUT_MS: u64 = 300_000;

/// Validates script-node configuration before a flow snapshot is stored.
pub fn validate_script_config(config: &Value) -> Result<(), String> {
    let config: ScriptNodeConfig = serde_json::from_value(config.clone())
        .map_err(|_| "script config must contain valid field values".to_string())?;
    config.validate()
}

fn validate_schema(
    schema: &Value,
) -> Result<(BTreeMap<String, ParameterType>, BTreeSet<String>), String> {
    let schema = schema
        .as_object()
        .ok_or_else(|| "parametersSchema must be a JSON Schema object".to_string())?;
    if schema.get("type").and_then(Value::as_str) != Some("object") {
        return Err("parametersSchema.type must be 'object'".into());
    }
    if schema
        .get("additionalProperties")
        .is_some_and(|value| value != &Value::Bool(false))
    {
        return Err("parametersSchema.additionalProperties must be false".into());
    }
    if schema.keys().any(|key| {
        !matches!(
            key.as_str(),
            "type" | "properties" | "required" | "additionalProperties" | "description"
        )
    }) {
        return Err("parametersSchema contains unsupported JSON Schema keywords".into());
    }
    if schema
        .get("description")
        .is_some_and(|value| !value.is_string())
    {
        return Err("parametersSchema.description must be a string".into());
    }
    let raw_properties = schema
        .get("properties")
        .and_then(Value::as_object)
        .ok_or_else(|| "parametersSchema.properties must be an object".to_string())?;
    if raw_properties.len() > MAX_FIELDS {
        return Err("parametersSchema may contain at most 32 fields".into());
    }

    let mut properties = BTreeMap::new();
    for (name, raw_property) in raw_properties {
        if name.trim().is_empty() {
            return Err("parametersSchema property names must not be empty".into());
        }
        let property = raw_property
            .as_object()
            .ok_or_else(|| format!("parametersSchema property '{name}' must be an object"))?;
        if property
            .keys()
            .any(|key| !matches!(key.as_str(), "type" | "description"))
        {
            return Err(format!(
                "parametersSchema property '{name}' contains unsupported keywords"
            ));
        }
        if property
            .get("description")
            .is_some_and(|value| !value.is_string())
        {
            return Err(format!(
                "parametersSchema property '{name}' description must be a string"
            ));
        }
        let kind = match property.get("type").and_then(Value::as_str) {
            Some("string") => ParameterType::String,
            Some("number") => ParameterType::Number,
            Some("boolean") => ParameterType::Boolean,
            _ => {
                return Err(format!(
                    "parametersSchema property '{name}' type must be string, number, or boolean"
                ));
            }
        };
        properties.insert(name.clone(), kind);
    }

    let required = match schema.get("required") {
        None => BTreeSet::new(),
        Some(value) => {
            let names = value
                .as_array()
                .ok_or_else(|| "parametersSchema.required must be an array".to_string())?;
            let mut required = BTreeSet::new();
            for name in names {
                let name = name.as_str().ok_or_else(|| {
                    "parametersSchema.required entries must be strings".to_string()
                })?;
                if !properties.contains_key(name) || !required.insert(name.to_string()) {
                    return Err(
                        "parametersSchema.required contains an unknown or duplicate property"
                            .into(),
                    );
                }
            }
            required
        }
    };
    Ok((properties, required))
}

#[derive(Clone, Copy)]
enum ParameterType {
    String,
    Number,
    Boolean,
}

fn matches_parameter_type(value: &Value, expected: ParameterType, allow_template: bool) -> bool {
    match expected {
        ParameterType::String => value.is_string(),
        ParameterType::Number => {
            value.is_number() || (allow_template && value.as_str().is_some_and(is_exact_template))
        }
        ParameterType::Boolean => {
            value.is_boolean() || (allow_template && value.as_str().is_some_and(is_exact_template))
        }
    }
}

fn is_exact_template(value: &str) -> bool {
    value
        .strip_prefix("{")
        .and_then(|value| value.strip_suffix("}"))
        .is_some_and(|expression| {
            !expression.trim().is_empty() && !expression.contains('{') && !expression.contains('}')
        })
}

pub fn valid_script_env_name(name: &str) -> bool {
    let mut chars = name.bytes();
    chars.next().is_some_and(|first| first.is_ascii_uppercase())
        && chars.all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit() || byte == b'_')
        && !matches!(
            name,
            "PATH"
                | "HOME"
                | "TMPDIR"
                | "UV_CACHE_DIR"
                | "PYTHONPATH"
                | "PYTHONHOME"
                | "PYTHONSTARTUP"
                | "PYTHONINSPECT"
                | "BASH_ENV"
                | "ENV"
                | "IFS"
                | "LD_PRELOAD"
                | "LD_LIBRARY_PATH"
                | "DENO_DIR"
                | "NODE_OPTIONS"
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> Value {
        serde_json::json!({
            "language": "typescript",
            "source": "const result = { ok: true }; console.log(JSON.stringify(result));",
            "parametersSchema": {
                "type": "object",
                "properties": {
                    "count": { "type": "number" },
                    "enabled": { "type": "boolean" },
                    "name": { "type": "string" }
                },
                "required": ["count", "enabled", "name"],
                "additionalProperties": false
            },
            "parameters": {
                "count": "{payload.count}",
                "enabled": "{payload.enabled}",
                "name": "{payload.name}"
            },
            "secretEnv": { "API_TOKEN": "vault:service-token" },
            "timeoutMs": 30000
        })
    }

    #[test]
    fn accepts_scalar_schema_exact_templates_and_vault_refs() {
        assert!(validate_script_config(&config()).is_ok());
    }

    #[test]
    fn rejects_non_vault_secret_and_malformed_schema_parameters() {
        let mut value = config();
        value["secretEnv"]["API_TOKEN"] = Value::String("plain-secret".into());
        assert!(validate_script_config(&value).is_err());

        let mut value = config();
        value["parameters"]["count"] = Value::String("not-a-number".into());
        assert!(validate_script_config(&value).is_err());

        let mut value = config();
        value["parameters"]["count"] = Value::String("{{payload.count}}".into());
        assert!(validate_script_config(&value).is_err());

        let mut value = config();
        value["parametersSchema"]["properties"]["nested"] = serde_json::json!({"type": "object"});
        assert!(validate_script_config(&value).is_err());
    }

    #[test]
    fn rejects_invalid_environment_names_and_limits() {
        let mut value = config();
        value["secretEnv"] = serde_json::json!({"token": "vault:service-token"});
        assert!(validate_script_config(&value).is_err());

        let mut value = config();
        value["secretEnv"] = serde_json::json!({"PATH": "vault:service-token"});
        assert!(validate_script_config(&value).is_err());

        let mut value = config();
        value["timeoutMs"] = Value::from(999);
        assert!(validate_script_config(&value).is_err());

        let mut value = config();
        value["source"] = Value::String("x".repeat(MAX_SOURCE_BYTES + 1));
        assert!(validate_script_config(&value).is_err());
    }

    #[test]
    fn runner_manifest_keeps_secret_values_out_of_the_input_contract() {
        let manifest = ScriptRunnerManifest {
            language: ScriptLanguage::Python,
            source: "print('{}')".into(),
            parameters: serde_json::json!({}),
            secret_env: vec![ScriptEnvBinding {
                name: "API_TOKEN".into(),
                secret_key: "secret-0".into(),
            }],
            timeout_ms: 10_000,
        };
        let serialized = serde_json::to_string(&manifest).unwrap();
        assert!(serialized.contains("secret-0"));
        assert!(!serialized.contains("service-token"));
    }
}
