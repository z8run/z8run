//! OpenAPI 3 JSON parsing for the workspace spec library.

use serde_json::{Map, Value};
use std::collections::HashSet;

/// Maximum operations parsed from one workspace spec.
pub const MAX_OPENAPI_OPERATIONS: usize = 2_000;
const MAX_OPENAPI_PARAMETERS_PER_LIST: usize = 200;
const MAX_OPENAPI_PARAMETER_INSTANCES: usize = 20_000;
const MAX_OPENAPI_EXPANDED_BYTES: usize = 8 * 1024 * 1024;
const MAX_OPENAPI_PARAMETERS_PER_OPERATION: usize = 200;

#[derive(Default)]
struct ParseBudget {
    parameter_instances: usize,
    expanded_bytes: usize,
}

impl ParseBudget {
    fn add_parameter(&mut self, name: &str, schema: Option<&Value>) -> Result<(), OpenApiError> {
        let parameter_instances = self
            .parameter_instances
            .checked_add(1)
            .filter(|count| *count <= MAX_OPENAPI_PARAMETER_INSTANCES)
            .ok_or_else(|| {
                OpenApiError::Invalid(format!(
                    "OpenAPI spec exceeds {MAX_OPENAPI_PARAMETER_INSTANCES} parameter instances"
                ))
            })?;
        let bytes = std::mem::size_of::<Parameter>()
            .saturating_add(name.len())
            .saturating_add(schema.map_or(0, estimated_value_size));
        self.add_expanded_bytes(bytes)?;
        self.parameter_instances = parameter_instances;
        Ok(())
    }

    fn clone_parameters(
        &mut self,
        parameters: &[Parameter],
    ) -> Result<Vec<Parameter>, OpenApiError> {
        for parameter in parameters {
            self.add_parameter(&parameter.name, Some(&parameter.schema))?;
        }
        Ok(parameters.to_vec())
    }

    fn add_expanded_bytes(&mut self, bytes: usize) -> Result<(), OpenApiError> {
        let Some(total) = self
            .expanded_bytes
            .checked_add(bytes)
            .filter(|total| *total <= MAX_OPENAPI_EXPANDED_BYTES)
        else {
            return Err(OpenApiError::Invalid(
                "OpenAPI spec exceeds the 8 MiB parser expansion limit".into(),
            ));
        };
        self.expanded_bytes = total;
        Ok(())
    }
}

fn estimated_value_size(value: &Value) -> usize {
    match value {
        Value::String(value) => std::mem::size_of::<Value>().saturating_add(value.len()),
        Value::Array(values) => values
            .iter()
            .fold(std::mem::size_of::<Value>(), |total, value| {
                total.saturating_add(estimated_value_size(value))
            }),
        Value::Object(object) => estimated_object_size(object),
        _ => std::mem::size_of::<Value>(),
    }
}

fn estimated_object_size(object: &Map<String, Value>) -> usize {
    object
        .iter()
        .fold(std::mem::size_of::<Value>(), |total, (key, value)| {
            total
                .saturating_add(std::mem::size_of::<String>())
                .saturating_add(key.len())
                .saturating_add(32)
                .saturating_add(estimated_value_size(value))
        })
}

fn estimated_string_vec_size(values: &[String]) -> usize {
    if values.is_empty() {
        return 0;
    }
    let elements = values.iter().fold(0usize, |total, value| {
        total
            .saturating_add(std::mem::size_of::<String>())
            .saturating_add(value.len())
    });
    std::mem::size_of::<Vec<String>>().saturating_add(elements.saturating_mul(2))
}

pub(crate) fn validate_operation_path(path: &str) -> Result<(), &'static str> {
    if !path.starts_with('/') || path.contains('?') || path.contains('#') {
        return Err("OpenAPI operation path must be absolute and have no query or fragment");
    }
    if path.contains('\\') || path.chars().any(char::is_control) {
        return Err("OpenAPI operation path must not contain backslashes or control characters");
    }
    if contains_dot_segment(path) {
        return Err("OpenAPI operation path contains a dot segment");
    }
    Ok(())
}

fn contains_dot_segment(path: &str) -> bool {
    path.split('/').any(|segment| {
        matches!(segment, "." | "..")
            || (segment.contains('%')
                && urlencoding::decode(segment)
                    .is_ok_and(|decoded| matches!(decoded.as_ref(), "." | "..")))
    })
}

/// A failure while reading or validating an OpenAPI document.
#[derive(Debug, thiserror::Error)]
pub enum OpenApiError {
    /// The document is not OpenAPI 3.0 or 3.1 JSON.
    #[error("{0}")]
    Unsupported(String),
    /// The document has a malformed or unsupported structure.
    #[error("{0}")]
    Invalid(String),
}

/// A parsed OpenAPI document summary and its HTTP operations.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct ParsedSpec {
    pub title: String,
    pub version: String,
    pub servers: Vec<String>,
    pub operations: Vec<Operation>,
}

/// A parameter used by one operation.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct Parameter {
    pub name: String,
    pub location: ParameterLocation,
    pub required: bool,
    pub schema: Value,
}

/// The supported locations of an OpenAPI parameter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ParameterLocation {
    Path,
    Query,
    Header,
}

/// A single OpenAPI operation, ready for display in the editor.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Operation {
    pub operation_id: String,
    pub method: String,
    pub path: String,
    pub summary: Option<String>,
    pub parameters: Vec<Parameter>,
    pub request_body: Option<RequestBody>,
    pub security_schemes: Vec<String>,
}

/// The JSON request body shape accepted by an operation.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RequestBody {
    pub required: bool,
    pub schema: Value,
}

/// Parses OpenAPI 3.0 or 3.1 JSON into operations without making network requests.
///
/// Local component references are resolved one level. Remote schema and request-body
/// references remain as `$ref` objects; external references are never fetched.
///
/// # Errors
///
/// Returns [`OpenApiError::Unsupported`] for other OpenAPI versions and
/// [`OpenApiError::Invalid`] for malformed document structure.
pub fn parse_operations(spec: &Value) -> Result<ParsedSpec, OpenApiError> {
    let openapi_version = spec
        .get("openapi")
        .and_then(Value::as_str)
        .ok_or_else(unsupported_version)?;
    if !openapi_version.starts_with("3.0.") && !openapi_version.starts_with("3.1.") {
        return Err(unsupported_version());
    }

    let info = spec
        .get("info")
        .and_then(Value::as_object)
        .ok_or_else(|| OpenApiError::Invalid("info must be an object".into()))?;
    let title = required_string(info, "title", "info")?;
    let version = required_string(info, "version", "info")?;
    let servers = parse_servers(spec)?;
    let paths = spec
        .get("paths")
        .and_then(Value::as_object)
        .ok_or_else(|| OpenApiError::Invalid("paths must be an object".into()))?;

    let mut operations = Vec::new();
    let mut budget = ParseBudget::default();
    let document_security = spec
        .get("security")
        .map(|security| parse_security_schemes(Some(security)))
        .unwrap_or_default();
    let document_security_bytes = estimated_string_vec_size(&document_security);
    for (path, path_item) in paths {
        let path_item = path_item
            .as_object()
            .ok_or_else(|| OpenApiError::Invalid(format!("path item {path} must be an object")))?;
        validate_operation_path(path)
            .map_err(|message| OpenApiError::Invalid(message.to_string()))?;
        let path_parameters = parse_parameters(spec, path_item.get("parameters"), &mut budget)?;
        for (method, operation) in path_item {
            if !is_operation_method(method) {
                continue;
            }
            if operations.len() == MAX_OPENAPI_OPERATIONS {
                return Err(OpenApiError::Invalid(format!(
                    "spec contains more than {MAX_OPENAPI_OPERATIONS} operations"
                )));
            }
            let operation = operation.as_object().ok_or_else(|| {
                OpenApiError::Invalid(format!("{method} {path} operation must be an object"))
            })?;
            let mut parameters = budget.clone_parameters(&path_parameters)?;
            for parameter in parse_parameters(spec, operation.get("parameters"), &mut budget)? {
                if let Some(existing) = parameters.iter_mut().find(|current| {
                    current.name == parameter.name && current.location == parameter.location
                }) {
                    *existing = parameter;
                } else {
                    parameters.push(parameter);
                }
            }
            if parameters.len() > MAX_OPENAPI_PARAMETERS_PER_OPERATION {
                return Err(OpenApiError::Invalid(format!(
                    "OpenAPI operation exceeds {MAX_OPENAPI_PARAMETERS_PER_OPERATION} parameters"
                )));
            }
            let method = method.to_ascii_uppercase();
            let operation_id = operation
                .get("operationId")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| format!("{method} {path}"));
            let summary = operation
                .get("summary")
                .and_then(Value::as_str)
                .map(str::to_string);
            let request_body = operation
                .get("requestBody")
                .map(|body| parse_request_body(spec, body, &mut budget))
                .transpose()?
                .flatten();
            let (security_schemes, security_bytes) =
                if let Some(security) = operation.get("security") {
                    let schemes = parse_security_schemes(Some(security));
                    let bytes = estimated_string_vec_size(&schemes);
                    (schemes, bytes)
                } else {
                    budget.add_expanded_bytes(document_security_bytes)?;
                    (document_security.clone(), 0)
                };
            let operation_bytes = operation_id
                .len()
                .saturating_add(method.len())
                .saturating_add(path.len())
                .saturating_add(summary.as_ref().map_or(0, |summary| summary.len()))
                .saturating_add(security_bytes);
            budget.add_expanded_bytes(operation_bytes)?;
            operations.push(Operation {
                operation_id,
                method,
                path: path.to_string(),
                summary,
                parameters,
                request_body,
                security_schemes,
            });
        }
    }

    Ok(ParsedSpec {
        title,
        version,
        servers,
        operations,
    })
}

fn unsupported_version() -> OpenApiError {
    OpenApiError::Unsupported("Only OpenAPI 3.0/3.1 JSON is supported".into())
}

fn required_string(
    object: &Map<String, Value>,
    key: &str,
    parent: &str,
) -> Result<String, OpenApiError> {
    object
        .get(key)
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .map(str::to_string)
        .ok_or_else(|| OpenApiError::Invalid(format!("{parent}.{key} must be a non-empty string")))
}

fn parse_servers(spec: &Value) -> Result<Vec<String>, OpenApiError> {
    let Some(servers) = spec.get("servers") else {
        return Ok(Vec::new());
    };
    let servers = servers
        .as_array()
        .ok_or_else(|| OpenApiError::Invalid("servers must be an array".into()))?;
    servers
        .iter()
        .map(|server| {
            server
                .get("url")
                .and_then(Value::as_str)
                .filter(|url| !url.trim().is_empty())
                .map(str::to_string)
                .ok_or_else(|| OpenApiError::Invalid("each server must have a url".into()))
        })
        .collect()
}

fn is_operation_method(method: &str) -> bool {
    matches!(
        method,
        "get" | "put" | "post" | "delete" | "options" | "head" | "patch" | "trace"
    )
}

fn parse_parameters(
    spec: &Value,
    parameters: Option<&Value>,
    budget: &mut ParseBudget,
) -> Result<Vec<Parameter>, OpenApiError> {
    let Some(parameters) = parameters else {
        return Ok(Vec::new());
    };
    let parameters = parameters
        .as_array()
        .ok_or_else(|| OpenApiError::Invalid("parameters must be an array".into()))?;
    if parameters.len() > MAX_OPENAPI_PARAMETERS_PER_LIST {
        return Err(OpenApiError::Invalid(format!(
            "OpenAPI parameter list exceeds {MAX_OPENAPI_PARAMETERS_PER_LIST} entries"
        )));
    }
    let mut parsed = Vec::with_capacity(parameters.len());
    for raw_parameter in parameters {
        let parameter = resolve_component_ref(spec, raw_parameter, "parameters");
        let location = match parameter.get("in").and_then(Value::as_str) {
            Some("cookie") => continue,
            Some("path") => ParameterLocation::Path,
            Some("query") => ParameterLocation::Query,
            Some("header") => ParameterLocation::Header,
            _ => {
                return Err(OpenApiError::Invalid(
                    "parameter reference must resolve to a path, query, or header parameter".into(),
                ));
            }
        };
        let parameter = parameter
            .as_object()
            .ok_or_else(|| OpenApiError::Invalid("parameter must be an object".into()))?;
        let name = parameter
            .get("name")
            .and_then(Value::as_str)
            .filter(|name| !name.trim().is_empty())
            .ok_or_else(|| {
                OpenApiError::Invalid("parameter.name must be a non-empty string".into())
            })?;
        if location == ParameterLocation::Header
            && ["accept", "content-type", "authorization"]
                .iter()
                .any(|reserved| name.eq_ignore_ascii_case(reserved))
        {
            continue;
        }
        if location == ParameterLocation::Path
            && parameter.get("required").and_then(Value::as_bool) == Some(false)
        {
            return Err(OpenApiError::Invalid(
                "path parameters must be required".into(),
            ));
        }
        let required = location == ParameterLocation::Path
            || parameter
                .get("required")
                .and_then(Value::as_bool)
                .unwrap_or(false);
        let raw_schema = parameter.get("schema").or_else(|| {
            parameter
                .get("content")
                .and_then(|content| content.get("application/json"))
                .and_then(|json| json.get("schema"))
        });
        let schema = raw_schema.map(|schema| resolve_schema_ref(spec, schema));
        budget.add_parameter(name, schema)?;
        parsed.push(Parameter {
            name: name.to_string(),
            location,
            required,
            schema: schema.cloned().unwrap_or(Value::Null),
        });
    }
    Ok(parsed)
}

fn resolve_component_ref<'a>(spec: &'a Value, value: &'a Value, component: &str) -> &'a Value {
    let Some(reference) = value.get("$ref").and_then(Value::as_str) else {
        return value;
    };
    let prefix = format!("#/components/{component}/");
    if !reference.starts_with(&prefix) {
        return value;
    }
    spec.pointer(&reference[1..]).unwrap_or(value)
}

fn resolve_schema_ref<'a>(spec: &'a Value, schema: &'a Value) -> &'a Value {
    resolve_component_ref(spec, schema, "schemas")
}

fn parse_request_body(
    spec: &Value,
    request_body: &Value,
    budget: &mut ParseBudget,
) -> Result<Option<RequestBody>, OpenApiError> {
    let body = resolve_component_ref(spec, request_body, "requestBodies");
    let body = body
        .as_object()
        .ok_or_else(|| OpenApiError::Invalid("requestBody must be an object".into()))?;
    let Some(content) = body.get("content").and_then(Value::as_object) else {
        if body.contains_key("$ref") {
            budget.add_expanded_bytes(estimated_object_size(body))?;
            return Ok(Some(RequestBody {
                required: body
                    .get("required")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                schema: Value::Object(body.clone()),
            }));
        }
        return Ok(None);
    };
    let Some(schema) = content
        .get("application/json")
        .and_then(|json| json.get("schema"))
    else {
        return Ok(None);
    };
    let schema = resolve_schema_ref(spec, schema);
    budget.add_expanded_bytes(estimated_value_size(schema))?;
    Ok(Some(RequestBody {
        required: body
            .get("required")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        schema: schema.clone(),
    }))
}

fn parse_security_schemes(security: Option<&Value>) -> Vec<String> {
    let mut schemes = Vec::new();
    let mut seen = HashSet::new();
    if let Some(requirements) = security.and_then(Value::as_array) {
        for requirement in requirements {
            if let Some(map) = requirement.as_object() {
                for name in map.keys() {
                    if seen.insert(name.as_str()) {
                        schemes.push(name.clone());
                    }
                }
            }
        }
    }
    schemes
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> Value {
        serde_json::from_str(include_str!("../tests/fixtures/petstore-3.0.json")).unwrap()
    }

    #[test]
    fn parses_openapi_30_operations_and_local_references() {
        let parsed = parse_operations(&fixture()).unwrap();
        assert_eq!(parsed.title, "Pet Store");
        assert_eq!(parsed.version, "1.0.0");
        assert_eq!(parsed.servers, vec!["https://pets.example.test/v1"]);
        assert_eq!(parsed.operations.len(), 3);

        let get_pet = parsed
            .operations
            .iter()
            .find(|operation| operation.operation_id == "getPet")
            .unwrap();
        assert_eq!(get_pet.method, "GET");
        assert_eq!(get_pet.path, "/pets/{petId}");
        assert_eq!(get_pet.parameters.len(), 4);
        assert!(get_pet
            .parameters
            .iter()
            .any(|parameter| parameter.name == "petId" && parameter.required));
        assert!(!get_pet
            .parameters
            .iter()
            .any(|parameter| parameter.name.eq_ignore_ascii_case("authorization")));
        assert_eq!(
            get_pet
                .parameters
                .iter()
                .find(|parameter| parameter.name == "filter")
                .unwrap()
                .schema,
            serde_json::json!({"$ref":"https://example.test/schemas/filter.json"})
        );

        let create_pet = parsed
            .operations
            .iter()
            .find(|operation| operation.operation_id == "createPet")
            .unwrap();
        let request_body = create_pet.request_body.as_ref().unwrap();
        assert!(request_body.required);
        assert_eq!(request_body.schema["type"], "object");
        assert_eq!(create_pet.security_schemes, ["apiKey"]);
    }

    #[test]
    fn accepts_openapi_31_and_rejects_swagger_20() {
        let mut spec = fixture();
        spec["openapi"] = Value::String("3.1.1".into());
        assert!(parse_operations(&spec).is_ok());
        spec["openapi"] = Value::String("2.0".into());
        assert!(matches!(
            parse_operations(&spec),
            Err(OpenApiError::Unsupported(message))
                if message == "Only OpenAPI 3.0/3.1 JSON is supported"
        ));
    }

    #[test]
    fn rejects_more_than_two_thousand_operations() {
        let paths = (0..=MAX_OPENAPI_OPERATIONS)
            .map(|index| {
                (
                    format!("/items/{index}"),
                    serde_json::json!({"get":{"responses":{"200":{"description":"OK"}}}}),
                )
            })
            .collect::<Map<_, _>>();
        let spec = serde_json::json!({
            "openapi":"3.0.3",
            "info":{"title":"Items","version":"1"},
            "paths":paths
        });
        assert!(matches!(
            parse_operations(&spec),
            Err(OpenApiError::Invalid(message)) if message.contains("2000 operations")
        ));
    }

    #[test]
    fn rejects_parameter_schema_expansion_over_the_budget() {
        let reference = serde_json::json!({"$ref":"#/components/parameters/large"});
        let spec = serde_json::json!({
            "openapi":"3.0.3",
            "info":{"title":"Large schema","version":"1"},
            "paths":{"/items":{"get":{"parameters":[
                reference.clone(), reference.clone(), reference.clone(), reference.clone(),
                reference.clone(), reference.clone(), reference.clone(), reference.clone(),
                reference.clone(), reference.clone()
            ]}}},
            "components":{"parameters":{"large":{
                "name":"filter",
                "in":"query",
                "schema":{"type":"string","example":"x"}
            }}}
        });
        let mut spec = spec;
        spec["components"]["parameters"]["large"]["schema"]["example"] =
            Value::String("x".repeat(1024 * 1024));
        assert!(matches!(
            parse_operations(&spec),
            Err(OpenApiError::Invalid(message)) if message.contains("expansion limit")
        ));
    }

    #[test]
    fn rejects_parameter_lists_over_the_limit() {
        let parameters = (0..=MAX_OPENAPI_PARAMETERS_PER_LIST)
            .map(|index| serde_json::json!({"name":format!("filter{index}"),"in":"query"}))
            .collect::<Vec<_>>();
        let spec = serde_json::json!({
            "openapi":"3.0.3",
            "info":{"title":"Items","version":"1"},
            "paths":{"/items":{"get":{"parameters":parameters}}}
        });
        assert!(matches!(
            parse_operations(&spec),
            Err(OpenApiError::Invalid(message)) if message.contains("parameter list exceeds")
        ));
    }

    #[test]
    fn rejects_operations_over_the_parameter_limit() {
        let path_parameters = (0..101)
            .map(|index| serde_json::json!({"name":format!("path{index}"),"in":"query"}))
            .collect::<Vec<_>>();
        let operation_parameters = (0..100)
            .map(|index| serde_json::json!({"name":format!("operation{index}"),"in":"query"}))
            .collect::<Vec<_>>();
        let spec = serde_json::json!({
            "openapi":"3.0.3",
            "info":{"title":"Items","version":"1"},
            "paths":{"/items":{
                "parameters":path_parameters,
                "get":{"parameters":operation_parameters}
            }}
        });
        assert!(matches!(
            parse_operations(&spec),
            Err(OpenApiError::Invalid(message)) if message.contains("operation exceeds 200 parameters")
        ));
    }

    #[test]
    fn inherits_document_security_and_allows_operation_override() {
        let spec = serde_json::json!({
            "openapi":"3.0.3",
            "info":{"title":"Pets","version":"1"},
            "security":[{"apiKey":[]}],
            "paths":{"/pets":{
                "get":{},
                "post":{"security":[]}
            }}
        });
        let parsed = parse_operations(&spec).unwrap();
        let get = parsed
            .operations
            .iter()
            .find(|operation| operation.method == "GET")
            .unwrap();
        let post = parsed
            .operations
            .iter()
            .find(|operation| operation.method == "POST")
            .unwrap();
        assert_eq!(get.security_schemes, ["apiKey"]);
        assert!(post.security_schemes.is_empty());
    }

    #[test]
    fn rejects_paths_rewritten_by_http_url_normalization() {
        for path in [
            "/files/..\\admin",
            "/files/.\t./admin",
            "/files/%2e%2e/secret",
        ] {
            let mut paths = Map::new();
            paths.insert(path.into(), serde_json::json!({"get":{}}));
            let spec = serde_json::json!({
                "openapi":"3.0.3",
                "info":{"title":"Files","version":"1"},
                "paths":paths
            });
            assert!(matches!(
                parse_operations(&spec),
                Err(OpenApiError::Invalid(_))
            ));
        }
    }
}
