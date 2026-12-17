//! Isolated one-shot Kubernetes Jobs for user-provided scripts.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use reqwest::{Client, Method, RequestBuilder, Response, StatusCode};
use serde_json::{json, Value};
use tokio::time::{sleep, Instant};
use url::Url;
use uuid::Uuid;
use z8run_core::script::{
    valid_script_env_name, ScriptEnvBinding, ScriptGateway, ScriptLanguage, ScriptRunnerManifest,
    MAX_FIELDS, MAX_SCRIPT_SECRET_BYTES, MAX_SOURCE_BYTES, MAX_TIMEOUT_MS, MIN_TIMEOUT_MS,
};
use z8run_storage::credential_vault::CredentialVault;

const SERVICE_ACCOUNT_DIR: &str = "/var/run/secrets/kubernetes.io/serviceaccount";
const MAX_KUBERNETES_RESPONSE_BYTES: usize = 128 * 1024;
const MAX_SCRIPT_LOG_BYTES: usize = 1024 * 1024 + 128;
const JOB_STARTUP_GRACE_SECONDS: u64 = 30;
const JOB_TTL_SECONDS: u64 = 300;
const JOB_LABEL_KEY: &str = "z8run.io/script-runner";

pub(crate) struct ApiScriptGateway {
    vault: Arc<dyn CredentialVault>,
    kubernetes: Option<Arc<KubernetesClient>>,
    images: ScriptImages,
}

impl ApiScriptGateway {
    pub(crate) fn from_env(vault: Arc<dyn CredentialVault>) -> Self {
        let images = if std::env::var("Z8_SCRIPTS_ENABLED").as_deref() == Ok("true") {
            ScriptImages::from_env()
        } else {
            ScriptImages::default()
        };
        let kubernetes = if images.any_configured() {
            match KubernetesClient::in_cluster() {
                Ok(client) => Some(Arc::new(client)),
                Err(error) => {
                    tracing::warn!(reason = error, "Script Jobs are unavailable");
                    None
                }
            }
        } else {
            None
        };
        Self {
            vault,
            kubernetes,
            images,
        }
    }

    async fn run_job(
        &self,
        workspace_id: Uuid,
        language: ScriptLanguage,
        source: &str,
        parameters: Value,
        secret_refs: &BTreeMap<String, String>,
        timeout_ms: u64,
    ) -> Result<Value, &'static str> {
        if source.trim().is_empty() || source.len() > MAX_SOURCE_BYTES {
            return Err("Script source is invalid");
        }
        if !(MIN_TIMEOUT_MS..=MAX_TIMEOUT_MS).contains(&timeout_ms)
            || secret_refs.len() > MAX_FIELDS
            || !parameters.is_object()
        {
            return Err("Script configuration is invalid");
        }
        let image = self
            .images
            .for_language(language)
            .ok_or("Script image is missing or disabled")?;
        let kubernetes = self
            .kubernetes
            .as_ref()
            .ok_or("Kubernetes script runner is unavailable")?;

        let (secret_env, mut secret_values, mut total_bytes) =
            self.resolve_secrets(workspace_id, secret_refs).await?;
        let manifest = ScriptRunnerManifest {
            language,
            source: source.to_string(),
            parameters,
            secret_env,
            timeout_ms,
        };
        let manifest_bytes =
            serde_json::to_vec(&manifest).map_err(|_| "Script manifest is invalid")?;
        total_bytes = total_bytes
            .checked_add(manifest_bytes.len())
            .ok_or("Script input exceeds the Secret size limit")?;
        if total_bytes > MAX_SCRIPT_SECRET_BYTES {
            return Err("Script input exceeds the Secret size limit");
        }

        let execution_id = Uuid::now_v7().simple().to_string();
        let job_name = format!("script-{execution_id}");
        let secret_name = format!("script-input-{execution_id}");
        let job = build_job_manifest(&job_name, &secret_name, image, timeout_ms);
        let mut cleanup = JobCleanup::new(
            Arc::clone(kubernetes),
            job_name.clone(),
            secret_name.clone(),
        );
        let job_response = match kubernetes.create_job(&job).await {
            Ok(response) => response,
            Err(error) => {
                let _ = cleanup.delete().await;
                return Err(error);
            }
        };
        let Some(job_uid) = job_response
            .get("metadata")
            .and_then(|metadata| metadata.get("uid"))
            .and_then(Value::as_str)
            .filter(|uid| !uid.is_empty())
        else {
            let _ = cleanup.delete().await;
            return Err("Kubernetes did not return the script Job UID");
        };

        let mut secret_data = BTreeMap::new();
        secret_data.insert("manifest.json".to_string(), BASE64.encode(manifest_bytes));
        for (key, value) in secret_values.iter_mut() {
            secret_data.insert(key.clone(), BASE64.encode(std::mem::take(value)));
        }
        let secret = json!({
            "apiVersion": "v1",
            "kind": "Secret",
            "metadata": {
                "name": secret_name,
                "namespace": kubernetes.namespace.as_str(),
                "labels": { (JOB_LABEL_KEY): "true" },
                "ownerReferences": [{
                    "apiVersion": "batch/v1",
                    "kind": "Job",
                    "name": job_name,
                    "uid": job_uid,
                    "controller": false,
                    "blockOwnerDeletion": false
                }]
            },
            "type": "Opaque",
            "data": secret_data
        });
        if kubernetes.create_secret(&secret).await.is_err() {
            let _ = cleanup.delete().await;
            return Err("Kubernetes could not create the script input Secret");
        }

        let result = async {
            kubernetes.wait_for_job(&job_name, timeout_ms).await?;
            let pod_name = kubernetes.script_pod_name(&job_name).await?;
            let logs = kubernetes.script_logs(&pod_name).await?;
            serde_json::from_slice(&logs).map_err(|_| "Script runner returned invalid JSON")
        }
        .await;
        let cleanup_result = cleanup.delete().await;
        if cleanup_result.is_err() {
            return Err("Kubernetes could not clean up the script Job and Secret");
        }
        result
    }

    async fn resolve_secrets(
        &self,
        workspace_id: Uuid,
        secret_refs: &BTreeMap<String, String>,
    ) -> Result<(Vec<ScriptEnvBinding>, BTreeMap<String, Vec<u8>>, usize), &'static str> {
        let mut names = BTreeSet::new();
        let mut bindings = Vec::with_capacity(secret_refs.len());
        let mut values = BTreeMap::new();
        let mut total_bytes = 0usize;
        for (index, (name, reference)) in secret_refs.iter().enumerate() {
            if !valid_script_env_name(name) || !names.insert(name.as_str()) {
                return Err("Script secret environment configuration is invalid");
            }
            let key = reference
                .strip_prefix("vault:")
                .filter(|key| !key.is_empty())
                .filter(|key| !key.starts_with(crate::integrations::INTEGRATION_VAULT_PREFIX))
                .ok_or("Script secrets must be workspace vault references")?;
            let value = self
                .vault
                .retrieve_in_workspace(workspace_id, key)
                .await
                .map_err(|_| "Script credential could not be resolved")?;
            total_bytes = total_bytes
                .checked_add(value.len())
                .ok_or("Script input exceeds the Secret size limit")?;
            if total_bytes > MAX_SCRIPT_SECRET_BYTES {
                return Err("Script input exceeds the Secret size limit");
            }
            let secret_key = format!("secret-{index}");
            bindings.push(ScriptEnvBinding {
                name: name.clone(),
                secret_key: secret_key.clone(),
            });
            values.insert(secret_key, value.into_bytes());
        }
        Ok((bindings, values, total_bytes))
    }
}

#[async_trait::async_trait]
impl ScriptGateway for ApiScriptGateway {
    async fn run(
        &self,
        workspace_id: Uuid,
        language: ScriptLanguage,
        source: &str,
        parameters: Value,
        secret_refs: &BTreeMap<String, String>,
        timeout_ms: u64,
    ) -> Result<Value, String> {
        self.run_job(
            workspace_id,
            language,
            source,
            parameters,
            secret_refs,
            timeout_ms,
        )
        .await
        .map_err(str::to_string)
    }
}

#[derive(Default)]
struct ScriptImages {
    typescript: Option<String>,
    python: Option<String>,
    bash: Option<String>,
}

impl ScriptImages {
    fn from_env() -> Self {
        Self {
            typescript: configured_image("Z8_SCRIPT_IMAGE_TS"),
            python: configured_image("Z8_SCRIPT_IMAGE_PY"),
            bash: configured_image("Z8_SCRIPT_IMAGE_BASH"),
        }
    }

    fn any_configured(&self) -> bool {
        self.typescript.is_some() || self.python.is_some() || self.bash.is_some()
    }

    fn for_language(&self, language: ScriptLanguage) -> Option<&str> {
        match language {
            ScriptLanguage::TypeScript => self.typescript.as_deref(),
            ScriptLanguage::Python => self.python.as_deref(),
            ScriptLanguage::Bash => self.bash.as_deref(),
        }
    }
}

fn configured_image(name: &'static str) -> Option<String> {
    match std::env::var(name) {
        Ok(image) if image.is_empty() => None,
        Ok(image) if is_digest_pinned_image(&image) => Some(image),
        Ok(_) => {
            tracing::warn!(
                variable = name,
                "Ignoring script image that is not pinned by digest"
            );
            None
        }
        Err(_) => None,
    }
}

fn is_digest_pinned_image(image: &str) -> bool {
    image.rsplit_once("@sha256:").is_some_and(|(name, digest)| {
        !name.is_empty()
            && digest.len() == 64
            && digest.bytes().all(|byte| byte.is_ascii_hexdigit())
    })
}

enum KubernetesTokenSource {
    ServiceAccountFile(PathBuf),
    #[cfg(test)]
    Static(String),
}

struct KubernetesClient {
    base_url: Url,
    namespace: String,
    token_source: KubernetesTokenSource,
    http: Client,
}

impl KubernetesClient {
    #[allow(clippy::disallowed_methods)] // Kubernetes requires its projected CA, outside user egress policy.
    fn in_cluster() -> Result<Self, &'static str> {
        let host = std::env::var("KUBERNETES_SERVICE_HOST")
            .map_err(|_| "Kubernetes service host is missing")?;
        let port = std::env::var("KUBERNETES_SERVICE_PORT_HTTPS")
            .or_else(|_| std::env::var("KUBERNETES_SERVICE_PORT"))
            .unwrap_or_else(|_| "443".to_string());
        let port = port
            .parse::<u16>()
            .map_err(|_| "Kubernetes service port is invalid")?;
        let authority = if host.parse::<std::net::Ipv6Addr>().is_ok() {
            format!("[{host}]:{port}")
        } else {
            format!("{host}:{port}")
        };
        let base_url = Url::parse(&format!("https://{authority}/"))
            .map_err(|_| "Kubernetes service URL is invalid")?;
        let namespace = std::fs::read_to_string(format!("{SERVICE_ACCOUNT_DIR}/namespace"))
            .map_err(|_| "Kubernetes service account namespace is missing")?;
        let namespace = namespace.trim().to_string();
        if !valid_namespace(&namespace) {
            return Err("Kubernetes service account namespace is invalid");
        }
        let token_path = PathBuf::from(format!("{SERVICE_ACCOUNT_DIR}/token"));
        if std::fs::read_to_string(&token_path)
            .map_err(|_| "Kubernetes service account token is missing")?
            .trim()
            .is_empty()
        {
            return Err("Kubernetes service account token is empty");
        }
        let ca = std::fs::read(format!("{SERVICE_ACCOUNT_DIR}/ca.crt"))
            .map_err(|_| "Kubernetes service account CA is missing")?;
        let certificate = reqwest::Certificate::from_pem(&ca)
            .map_err(|_| "Kubernetes service account CA is invalid")?;
        let http = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .add_root_certificate(certificate)
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(15))
            .build()
            .map_err(|_| "Kubernetes HTTP client could not be created")?;
        Ok(Self {
            base_url,
            namespace,
            token_source: KubernetesTokenSource::ServiceAccountFile(token_path),
            http,
        })
    }

    fn request(&self, method: Method, path: &str) -> Result<RequestBuilder, &'static str> {
        let url = self
            .base_url
            .join(path)
            .map_err(|_| "Kubernetes API path is invalid")?;
        let token = match &self.token_source {
            KubernetesTokenSource::ServiceAccountFile(path) => std::fs::read_to_string(path)
                .map_err(|_| "Kubernetes service account token is missing")?,
            #[cfg(test)]
            KubernetesTokenSource::Static(token) => token.clone(),
        };
        let token = token.trim();
        if token.is_empty() {
            return Err("Kubernetes service account token is empty");
        }
        Ok(self.http.request(method, url).bearer_auth(token))
    }

    async fn create_job(&self, body: &Value) -> Result<Value, &'static str> {
        let path = format!("apis/batch/v1/namespaces/{}/jobs", self.namespace);
        let response = self
            .request(Method::POST, &path)?
            .json(body)
            .send()
            .await
            .map_err(|_| "Kubernetes could not create the script Job")?;
        let body = response_bytes(response, MAX_KUBERNETES_RESPONSE_BYTES).await?;
        serde_json::from_slice(&body).map_err(|_| "Kubernetes returned an invalid Job")
    }

    async fn create_secret(&self, body: &Value) -> Result<(), &'static str> {
        let path = format!("api/v1/namespaces/{}/secrets", self.namespace);
        let response = self
            .request(Method::POST, &path)?
            .json(body)
            .send()
            .await
            .map_err(|_| "Kubernetes could not create the script input Secret")?;
        expect_success(response).await
    }

    async fn wait_for_job(&self, name: &str, timeout_ms: u64) -> Result<(), &'static str> {
        let path = format!("apis/batch/v1/namespaces/{}/jobs/{name}", self.namespace);
        let deadline = Instant::now()
            + Duration::from_millis(timeout_ms)
            + Duration::from_secs(JOB_STARTUP_GRACE_SECONDS);
        loop {
            let response = self
                .request(Method::GET, &path)?
                .send()
                .await
                .map_err(|_| "Kubernetes could not read the script Job")?;
            let body = response_bytes(response, MAX_KUBERNETES_RESPONSE_BYTES).await?;
            let job: Value = serde_json::from_slice(&body)
                .map_err(|_| "Kubernetes returned an invalid script Job status")?;
            let status = job.get("status").unwrap_or(&Value::Null);
            if status
                .get("succeeded")
                .and_then(Value::as_u64)
                .is_some_and(|count| count > 0)
                || has_job_condition(status, "Complete")
            {
                return Ok(());
            }
            if status
                .get("failed")
                .and_then(Value::as_u64)
                .is_some_and(|count| count > 0)
                || has_job_condition(status, "Failed")
            {
                return Err("Script Job failed");
            }
            if Instant::now() >= deadline {
                return Err("Script Job timed out");
            }
            sleep(Duration::from_millis(250)).await;
        }
    }

    async fn script_pod_name(&self, job_name: &str) -> Result<String, &'static str> {
        let path = format!("api/v1/namespaces/{}/pods", self.namespace);
        let response = self
            .request(Method::GET, &path)?
            .query(&[(
                "labelSelector",
                format!("batch.kubernetes.io/job-name={job_name}"),
            )])
            .send()
            .await
            .map_err(|_| "Kubernetes could not find the script pod")?;
        let body = response_bytes(response, MAX_KUBERNETES_RESPONSE_BYTES).await?;
        let pods: Value = serde_json::from_slice(&body)
            .map_err(|_| "Kubernetes returned an invalid script pod list")?;
        pods.get("items")
            .and_then(Value::as_array)
            .and_then(|items| items.first())
            .and_then(|pod| pod.get("metadata"))
            .and_then(|metadata| metadata.get("name"))
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
            .map(str::to_string)
            .ok_or("Kubernetes did not return a script pod")
    }

    async fn script_logs(&self, pod_name: &str) -> Result<Vec<u8>, &'static str> {
        let path = format!("api/v1/namespaces/{}/pods/{pod_name}/log", self.namespace);
        let limit_bytes = MAX_SCRIPT_LOG_BYTES.to_string();
        let response = self
            .request(Method::GET, &path)?
            .query(&[("container", "script-runner"), ("limitBytes", &limit_bytes)])
            .send()
            .await
            .map_err(|_| "Kubernetes could not read script output")?;
        response_bytes(response, MAX_SCRIPT_LOG_BYTES).await
    }

    async fn delete_job(&self, name: &str) -> Result<(), &'static str> {
        let path = format!("apis/batch/v1/namespaces/{}/jobs/{name}", self.namespace);
        let response = self
            .request(Method::DELETE, &path)?
            .query(&[("propagationPolicy", "Background")])
            .send()
            .await
            .map_err(|_| "Kubernetes could not delete the script Job")?;
        expect_deleted(response).await
    }

    async fn delete_secret(&self, name: &str) -> Result<(), &'static str> {
        let path = format!("api/v1/namespaces/{}/secrets/{name}", self.namespace);
        let response = self
            .request(Method::DELETE, &path)?
            .send()
            .await
            .map_err(|_| "Kubernetes could not delete the script Secret")?;
        expect_deleted(response).await
    }
}

fn valid_namespace(namespace: &str) -> bool {
    !namespace.is_empty()
        && namespace.len() <= 63
        && namespace
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
        && namespace
            .bytes()
            .next()
            .is_some_and(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
        && namespace
            .bytes()
            .last()
            .is_some_and(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
}

fn has_job_condition(status: &Value, kind: &str) -> bool {
    status
        .get("conditions")
        .and_then(Value::as_array)
        .is_some_and(|conditions| {
            conditions.iter().any(|condition| {
                condition.get("type").and_then(Value::as_str) == Some(kind)
                    && condition.get("status").and_then(Value::as_str) == Some("True")
            })
        })
}

fn build_job_manifest(job_name: &str, secret_name: &str, image: &str, timeout_ms: u64) -> Value {
    let active_deadline_seconds = timeout_ms.div_ceil(1_000) + JOB_STARTUP_GRACE_SECONDS;
    let labels = json!({ (JOB_LABEL_KEY): "true", "app.kubernetes.io/managed-by": "z8run" });
    json!({
        "apiVersion": "batch/v1",
        "kind": "Job",
        "metadata": {
            "name": job_name,
            "labels": labels
        },
        "spec": {
            "backoffLimit": 0,
            "completions": 1,
            "parallelism": 1,
            "activeDeadlineSeconds": active_deadline_seconds,
            "ttlSecondsAfterFinished": JOB_TTL_SECONDS,
            "template": {
                "metadata": { "labels": labels },
                "spec": {
                    "restartPolicy": "Never",
                    "automountServiceAccountToken": false,
                    "terminationGracePeriodSeconds": 0,
                    "securityContext": {
                        "runAsNonRoot": true,
                        "runAsUser": 10001,
                        "runAsGroup": 10001,
                        "fsGroup": 10001,
                        "seccompProfile": { "type": "RuntimeDefault" }
                    },
                    "containers": [{
                        "name": "script-runner",
                        "image": image,
                        "imagePullPolicy": "IfNotPresent",
                        "securityContext": {
                            "allowPrivilegeEscalation": false,
                            "readOnlyRootFilesystem": true,
                            "runAsNonRoot": true,
                            "runAsUser": 10001,
                            "runAsGroup": 10001,
                            "capabilities": { "drop": ["ALL"] }
                        },
                        "resources": {
                            "requests": {
                                "cpu": "100m",
                                "memory": "128Mi",
                                "ephemeral-storage": "128Mi"
                            },
                            "limits": {
                                "cpu": "500m",
                                "memory": "512Mi",
                                "ephemeral-storage": "1Gi"
                            }
                        },
                        "volumeMounts": [
                            { "name": "script-input", "mountPath": "/run/z8run/secrets", "readOnly": true },
                            { "name": "workspace", "mountPath": "/workspace" }
                        ]
                    }],
                    "volumes": [
                        {
                            "name": "script-input",
                            "secret": { "secretName": secret_name, "defaultMode": 288 }
                        },
                        {
                            "name": "workspace",
                            "emptyDir": { "sizeLimit": "1Gi" }
                        }
                    ]
                }
            }
        }
    })
}

async fn response_bytes(mut response: Response, max_bytes: usize) -> Result<Vec<u8>, &'static str> {
    if !response.status().is_success() {
        return Err("Kubernetes API request failed");
    }
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| "Kubernetes API response could not be read")?
    {
        if body.len().saturating_add(chunk.len()) > max_bytes {
            return Err("Kubernetes API response exceeded the size limit");
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

async fn expect_success(response: Response) -> Result<(), &'static str> {
    if response.status().is_success() {
        Ok(())
    } else {
        Err("Kubernetes API request failed")
    }
}

async fn expect_deleted(response: Response) -> Result<(), &'static str> {
    if response.status().is_success() || response.status() == StatusCode::NOT_FOUND {
        Ok(())
    } else {
        Err("Kubernetes API cleanup failed")
    }
}

struct JobCleanup {
    kubernetes: Arc<KubernetesClient>,
    job_name: String,
    secret_name: String,
    armed: bool,
}

impl JobCleanup {
    fn new(kubernetes: Arc<KubernetesClient>, job_name: String, secret_name: String) -> Self {
        Self {
            kubernetes,
            job_name,
            secret_name,
            armed: true,
        }
    }

    async fn delete(&mut self) -> Result<(), &'static str> {
        let job_result = self.kubernetes.delete_job(&self.job_name).await;
        let secret_result = self.kubernetes.delete_secret(&self.secret_name).await;
        if job_result.is_ok() && secret_result.is_ok() {
            self.armed = false;
            Ok(())
        } else {
            Err("Kubernetes API cleanup failed")
        }
    }
}

impl Drop for JobCleanup {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let kubernetes = Arc::clone(&self.kubernetes);
        let job_name = self.job_name.clone();
        let secret_name = self.secret_name.clone();
        handle.spawn(async move {
            for attempt in 0..3 {
                let _ = kubernetes.delete_job(&job_name).await;
                let _ = kubernetes.delete_secret(&secret_name).await;
                if attempt < 2 {
                    sleep(Duration::from_millis(250)).await;
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::extract::{Path, Query, State};
    use axum::http::HeaderMap;
    use axum::routing::{get, post};
    use axum::{Json, Router};
    use std::sync::Mutex;
    use z8run_storage::StorageError;

    #[test]
    fn kubernetes_client_uses_rotated_service_account_tokens() {
        let token_path = std::env::temp_dir().join(format!("z8run-token-{}.txt", Uuid::now_v7()));
        std::fs::write(&token_path, "first-token\n").unwrap();
        let kubernetes = KubernetesClient {
            base_url: Url::parse("https://kubernetes.default/").unwrap(),
            namespace: "default".into(),
            token_source: KubernetesTokenSource::ServiceAccountFile(token_path.clone()),
            http: test_http_client(),
        };

        let first_request = kubernetes
            .request(Method::GET, "api/v1")
            .unwrap()
            .build()
            .unwrap();
        assert_eq!(
            first_request.headers().get("authorization").unwrap(),
            "Bearer first-token"
        );

        std::fs::write(&token_path, "rotated-token\n").unwrap();
        let rotated_request = kubernetes
            .request(Method::GET, "api/v1")
            .unwrap()
            .build()
            .unwrap();
        assert_eq!(
            rotated_request.headers().get("authorization").unwrap(),
            "Bearer rotated-token"
        );
        std::fs::remove_file(token_path).unwrap();
    }

    #[allow(clippy::disallowed_methods)] // The fake API is loopback-only and must bypass ambient proxies.
    fn test_http_client() -> Client {
        Client::builder().no_proxy().build().unwrap()
    }

    async fn start_fake_gateway(
        fake: FakeCluster,
    ) -> (ApiScriptGateway, tokio::task::JoinHandle<()>) {
        let app = Router::new()
            .route(
                "/apis/batch/v1/namespaces/{namespace}/jobs",
                post(create_job),
            )
            .route(
                "/apis/batch/v1/namespaces/{namespace}/jobs/{name}",
                get(get_job).delete(delete_job),
            )
            .route(
                "/api/v1/namespaces/{namespace}/secrets",
                post(create_secret),
            )
            .route(
                "/api/v1/namespaces/{namespace}/secrets/{name}",
                axum::routing::delete(delete_secret),
            )
            .route("/api/v1/namespaces/{namespace}/pods", get(list_pods))
            .route(
                "/api/v1/namespaces/{namespace}/pods/{name}/log",
                get(get_logs),
            )
            .with_state(fake);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let kubernetes = Arc::new(KubernetesClient {
            base_url: Url::parse(&format!("http://{address}/")).unwrap(),
            namespace: "z8run-tests".into(),
            token_source: KubernetesTokenSource::Static("test-token".into()),
            http: test_http_client(),
        });
        let gateway = ApiScriptGateway {
            vault: Arc::new(TestVault),
            kubernetes: Some(kubernetes),
            images: ScriptImages {
                typescript: Some("runner/ts@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into()),
                python: Some("runner/py@sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".into()),
                bash: Some("runner/bash@sha256:cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc".into()),
            },
        };
        (gateway, server)
    }

    #[test]
    fn job_manifest_is_restricted_and_contains_no_script_or_environment_values() {
        let job = build_job_manifest(
            "script-abc",
            "script-input-abc",
            "registry.invalid/runner@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            300_000,
        );
        let pod = &job["spec"]["template"]["spec"];
        let container = &pod["containers"][0];
        assert_eq!(pod["automountServiceAccountToken"], false);
        assert_eq!(
            pod["securityContext"]["seccompProfile"]["type"],
            "RuntimeDefault"
        );
        assert_eq!(container["securityContext"]["readOnlyRootFilesystem"], true);
        assert_eq!(
            container["securityContext"]["allowPrivilegeEscalation"],
            false
        );
        assert_eq!(
            container["securityContext"]["capabilities"]["drop"][0],
            "ALL"
        );
        assert_eq!(container["resources"]["limits"]["cpu"], "500m");
        assert_eq!(container["resources"]["limits"]["memory"], "512Mi");
        assert_eq!(container["resources"]["limits"]["ephemeral-storage"], "1Gi");
        assert!(container.get("env").is_none());
        assert!(pod.get("hostNetwork").is_none());
        assert!(pod["volumes"]
            .as_array()
            .unwrap()
            .iter()
            .all(|volume| volume.get("hostPath").is_none()));
        assert_eq!(
            pod["volumes"][0]["secret"]["secretName"],
            "script-input-abc"
        );
        assert_eq!(job["spec"]["activeDeadlineSeconds"], 330);
        assert_eq!(job["spec"]["ttlSecondsAfterFinished"], 300);
        let serialized = serde_json::to_string(&job).unwrap();
        assert!(!serialized.contains("script source"));
        assert!(!serialized.contains("vault:"));
    }

    #[tokio::test]
    async fn creates_secret_owned_by_job_and_cleans_up_after_success() {
        let fake = FakeCluster::default();
        let (gateway, server) = start_fake_gateway(fake.clone()).await;
        let mut secret_refs = BTreeMap::new();
        secret_refs.insert("API_TOKEN".to_string(), "vault:service-token".to_string());

        for language in [
            ScriptLanguage::TypeScript,
            ScriptLanguage::Python,
            ScriptLanguage::Bash,
        ] {
            let output = gateway
                .run(
                    Uuid::now_v7(),
                    language,
                    "print(1)",
                    json!({ "n": 1 }),
                    &secret_refs,
                    1_000,
                )
                .await
                .unwrap();
            assert_eq!(output, json!({ "ok": true }));
        }

        server.abort();
        let state = fake.0.lock().unwrap();
        assert_eq!(state.jobs.len(), 3);
        assert_eq!(state.secrets.len(), 3);
        assert_eq!(state.deleted_jobs, 3);
        assert_eq!(state.deleted_secrets, 3);
        for (job, secret) in state.jobs.iter().zip(&state.secrets) {
            let container = &job["spec"]["template"]["spec"]["containers"][0];
            assert!(container.get("env").is_none());
            assert!(job["spec"]["template"]["spec"]["automountServiceAccountToken"] == false);
            assert!(job["metadata"]["labels"][JOB_LABEL_KEY] == "true");
            assert_eq!(secret["metadata"]["ownerReferences"][0]["uid"], "job-uid");
            assert_eq!(secret["data"]["secret-0"], BASE64.encode(b"token-value"));
            let manifest_bytes = BASE64
                .decode(secret["data"]["manifest.json"].as_str().unwrap())
                .unwrap();
            let manifest: Value = serde_json::from_slice(&manifest_bytes).unwrap();
            assert_eq!(manifest["secretEnv"][0]["name"], "API_TOKEN");
            assert_eq!(manifest["secretEnv"][0]["secretKey"], "secret-0");
            assert_eq!(manifest["source"], "print(1)");
            assert_eq!(manifest["parameters"], json!({ "n": 1 }));
            assert!(!serde_json::to_string(&job).unwrap().contains("token-value"));
        }
    }

    #[tokio::test]
    async fn cleans_up_after_failed_jobs_and_invalid_runner_output() {
        let fake = FakeCluster::default();
        fake.0.lock().unwrap().job_status = json!({ "failed": 1 });
        let (gateway, server) = start_fake_gateway(fake.clone()).await;
        let secret_refs = BTreeMap::new();

        let error = gateway
            .run(
                Uuid::now_v7(),
                ScriptLanguage::Bash,
                "exit 1",
                json!({}),
                &secret_refs,
                1_000,
            )
            .await
            .unwrap_err();
        assert_eq!(error, "Script Job failed");

        {
            let mut state = fake.0.lock().unwrap();
            state.job_status = json!({ "succeeded": 1 });
            state.logs = "not json".into();
        }
        let error = gateway
            .run(
                Uuid::now_v7(),
                ScriptLanguage::Bash,
                "printf '{}'",
                json!({}),
                &secret_refs,
                1_000,
            )
            .await
            .unwrap_err();
        assert_eq!(error, "Script runner returned invalid JSON");

        server.abort();
        let state = fake.0.lock().unwrap();
        assert_eq!(state.jobs.len(), 2);
        assert_eq!(state.secrets.len(), 2);
        assert_eq!(state.deleted_jobs, 2);
        assert_eq!(state.deleted_secrets, 2);
    }

    #[derive(Clone, Default)]
    struct FakeCluster(Arc<Mutex<FakeClusterState>>);

    struct FakeClusterState {
        jobs: Vec<Value>,
        secrets: Vec<Value>,
        deleted_jobs: usize,
        deleted_secrets: usize,
        job_status: Value,
        logs: String,
    }

    impl Default for FakeClusterState {
        fn default() -> Self {
            Self {
                jobs: Vec::new(),
                secrets: Vec::new(),
                deleted_jobs: 0,
                deleted_secrets: 0,
                job_status: json!({ "succeeded": 1 }),
                logs: "{\"ok\":true}\n".into(),
            }
        }
    }

    fn assert_auth(headers: &HeaderMap) {
        assert_eq!(headers.get("authorization").unwrap(), "Bearer test-token");
    }

    async fn create_job(
        State(state): State<FakeCluster>,
        headers: HeaderMap,
        Json(mut job): Json<Value>,
    ) -> (StatusCode, Json<Value>) {
        assert_auth(&headers);
        job["metadata"]["uid"] = json!("job-uid");
        state.0.lock().unwrap().jobs.push(job.clone());
        (StatusCode::CREATED, Json(job))
    }

    async fn get_job(State(state): State<FakeCluster>, headers: HeaderMap) -> Json<Value> {
        assert_auth(&headers);
        let status = state.0.lock().unwrap().job_status.clone();
        Json(json!({ "status": status }))
    }

    async fn create_secret(
        State(state): State<FakeCluster>,
        headers: HeaderMap,
        Json(secret): Json<Value>,
    ) -> StatusCode {
        assert_auth(&headers);
        state.0.lock().unwrap().secrets.push(secret);
        StatusCode::CREATED
    }

    async fn delete_job(
        State(state): State<FakeCluster>,
        headers: HeaderMap,
        Path((_namespace, _name)): Path<(String, String)>,
    ) -> StatusCode {
        assert_auth(&headers);
        state.0.lock().unwrap().deleted_jobs += 1;
        StatusCode::OK
    }

    async fn delete_secret(
        State(state): State<FakeCluster>,
        headers: HeaderMap,
        Path((_namespace, _name)): Path<(String, String)>,
    ) -> StatusCode {
        assert_auth(&headers);
        state.0.lock().unwrap().deleted_secrets += 1;
        StatusCode::OK
    }

    async fn list_pods(
        State(_state): State<FakeCluster>,
        headers: HeaderMap,
        Query(_query): Query<BTreeMap<String, String>>,
    ) -> Json<Value> {
        assert_auth(&headers);
        Json(json!({ "items": [{ "metadata": { "name": "script-pod" } }] }))
    }

    async fn get_logs(
        State(state): State<FakeCluster>,
        headers: HeaderMap,
        Path((_namespace, _name)): Path<(String, String)>,
        Query(query): Query<BTreeMap<String, String>>,
    ) -> String {
        assert_auth(&headers);
        assert_eq!(query["container"], "script-runner");
        assert_eq!(query["limitBytes"], MAX_SCRIPT_LOG_BYTES.to_string());
        state.0.lock().unwrap().logs.clone()
    }

    struct TestVault;

    #[async_trait::async_trait]
    impl CredentialVault for TestVault {
        async fn store_in_workspace(
            &self,
            _workspace_id: Uuid,
            _key: &str,
            _value: &str,
            _created_by: Option<Uuid>,
        ) -> Result<(), StorageError> {
            Err(StorageError::Encryption("unused".into()))
        }

        async fn retrieve_in_workspace(
            &self,
            _workspace_id: Uuid,
            key: &str,
        ) -> Result<String, StorageError> {
            if key == "service-token" {
                Ok("token-value".into())
            } else {
                Err(StorageError::Encryption("missing".into()))
            }
        }

        async fn delete_in_workspace(
            &self,
            _workspace_id: Uuid,
            _key: &str,
        ) -> Result<(), StorageError> {
            Err(StorageError::Encryption("unused".into()))
        }

        async fn list_keys_in_workspace(
            &self,
            _workspace_id: Uuid,
        ) -> Result<Vec<String>, StorageError> {
            Err(StorageError::Encryption("unused".into()))
        }

        async fn issue_temporary_token_in_workspace(
            &self,
            _workspace_id: Uuid,
            _credential_key: &str,
            _ttl_seconds: u64,
        ) -> Result<String, StorageError> {
            Err(StorageError::Encryption("unused".into()))
        }
    }
}
