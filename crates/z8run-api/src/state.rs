//! Application shared state.

use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::{broadcast, RwLock};
use z8run_core::engine::FlowEngine;
use z8run_core::nodes::http_out::{self, WebhookResponders};
use z8run_storage::credential_vault::CredentialVault;
use z8run_storage::repository::{
    ExecutionRepository, FlowRepository, UserRepository, WorkspaceRepository,
};

/// Global application state, shared between handlers.
pub struct AppState {
    /// Flow engine.
    pub engine: FlowEngine,
    /// Storage backend (SQLite or PostgreSQL).
    pub storage: Arc<dyn FlowRepository>,
    /// User storage backend for authentication.
    pub user_storage: Arc<dyn UserRepository>,
    /// Workspace membership storage (tenant boundary).
    pub workspaces: Arc<dyn WorkspaceRepository>,
    /// Execution-history storage (records flow runs).
    pub executions: Arc<dyn ExecutionRepository>,
    /// Credential vault for storing encrypted secrets.
    pub vault: Arc<dyn CredentialVault>,
    /// Workspace-scoped Resonate HTTP and promise-binding gateway.
    pub(crate) resonate_gateway: Arc<crate::resonate::ApiResonateGateway>,
    /// API-owned durable Flyte 2 run gateway.
    pub(crate) flyte2_gateway: Arc<crate::flyte2::ApiFlyte2Gateway>,
    /// Encryption key for durable execution checkpoints, derived from the persistent JWT secret.
    pub(crate) checkpoint_crypto: z8run_storage::credential_vault::VaultCrypto,
    /// Workspace vault and Kubernetes gateway for isolated script Jobs.
    pub(crate) script_gateway: Arc<crate::script_jobs::ApiScriptGateway>,
    /// Secret for signing JWT tokens.
    pub jwt_secret: String,
    /// Server port.
    pub port: u16,
    /// Optional OIDC provider, fully validated and discovered before startup.
    pub oidc: Option<Arc<crate::oidc::OidcProvider>>,
    /// Per-process, advisory editor presence. It is never an authorization source.
    pub(crate) presence: crate::presence::PresenceHub,
    /// Shared PostgreSQL coordination, absent for single-process SQLite.
    pub(crate) cluster: Option<Arc<crate::cluster::PgClusterCoordinator>>,
    /// Local plus cross-pod engine events delivered to WebSocket connections.
    pub(crate) events: broadcast::Sender<serde_json::Value>,
    /// Hook response channels keyed by trace_id.
    pub webhook_responders: WebhookResponders,
    /// Body, concurrency and time limits for public hooks (A-06).
    pub hook_limits: crate::hook_limits::HookLimits,
    /// WASM plugins registered with the engine, listed in the editor.
    plugin_nodes: std::sync::RwLock<Vec<z8run_runtime::PluginManifest>>,
    /// Built-in and approved plugin connectors available to ingress and binding routes.
    connectors: std::sync::RwLock<Vec<crate::integrations::ConnectorSpec>>,
}

pub struct AppStateConfig {
    pub jwt_secret: String,
    pub port: u16,
    pub cluster: Option<Arc<crate::cluster::PgClusterCoordinator>>,
}

impl AppState {
    pub fn new(
        storage: Arc<dyn FlowRepository>,
        user_storage: Arc<dyn UserRepository>,
        workspaces: Arc<dyn WorkspaceRepository>,
        executions: Arc<dyn ExecutionRepository>,
        vault: Arc<dyn CredentialVault>,
        config: AppStateConfig,
    ) -> Self {
        let AppStateConfig {
            jwt_secret,
            port,
            cluster,
        } = config;
        let resonate_gateway = Arc::new(crate::resonate::ApiResonateGateway::new(
            Arc::clone(&storage),
            Arc::clone(&vault),
        ));
        let script_gateway = Arc::new(crate::script_jobs::ApiScriptGateway::from_env(Arc::clone(
            &vault,
        )));
        let flyte2_gateway = Arc::new(crate::flyte2::ApiFlyte2Gateway::new(
            Arc::clone(&storage),
            Arc::clone(&vault),
        ));
        let checkpoint_crypto =
            z8run_storage::credential_vault::VaultCrypto::from_secret(&jwt_secret);
        let responders: WebhookResponders = Arc::new(RwLock::new(HashMap::new()));
        http_out::init_webhook_responders(Arc::clone(&responders));

        let engine = FlowEngine::new();
        let instance_id = cluster
            .as_ref()
            .map(|cluster| cluster.instance_id())
            .unwrap_or_else(uuid::Uuid::now_v7);
        let presence = crate::presence::PresenceHub::new();
        let (events, _) = broadcast::channel(1024);

        crate::execution_recorder::spawn(
            engine.subscribe_events(),
            Arc::clone(&executions),
            instance_id,
        );

        if cluster.is_some() {
            crate::execution_recorder::spawn_stale_reaper(Arc::clone(&executions));
        }
        crate::event_fanout::spawn(
            engine.subscribe_events(),
            events.clone(),
            presence.publisher(),
            cluster.clone(),
            instance_id,
        );

        Self {
            engine,
            storage,
            workspaces,
            user_storage,
            executions,
            vault,
            resonate_gateway,
            flyte2_gateway,
            checkpoint_crypto,
            script_gateway,
            jwt_secret,
            port,
            oidc: None,
            presence,
            cluster,
            events,
            webhook_responders: responders,
            hook_limits: crate::hook_limits::HookLimits::from_env(),
            connectors: std::sync::RwLock::new(Vec::new()),
            plugin_nodes: std::sync::RwLock::new(Vec::new()),
        }
    }

    /// Registers the stateful Resonate executor after built-in nodes.
    pub async fn register_resonate_node(&self) {
        let gateway: Arc<dyn z8run_core::resonate::ResonateGateway> =
            Arc::clone(&self.resonate_gateway) as Arc<dyn z8run_core::resonate::ResonateGateway>;
        self.engine
            .register_node_type(Arc::new(
                z8run_core::nodes::resonate::ResonateNodeFactory::new(gateway),
            ))
            .await;
    }

    /// Registers the stateful Flyte 2 executor after built-in nodes.
    pub async fn register_flyte2_node(&self) {
        let gateway: Arc<dyn z8run_core::flyte2::Flyte2Gateway> =
            Arc::clone(&self.flyte2_gateway) as Arc<dyn z8run_core::flyte2::Flyte2Gateway>;
        self.engine
            .register_node_type(Arc::new(z8run_core::nodes::flyte2::Flyte2NodeFactory::new(
                gateway,
            )))
            .await;
    }

    /// Registers the stateful isolated script executor after built-in nodes.
    pub async fn register_script_node(&self) {
        let gateway: Arc<dyn z8run_core::script::ScriptGateway> =
            Arc::clone(&self.script_gateway) as Arc<dyn z8run_core::script::ScriptGateway>;
        self.engine
            .register_node_type(Arc::new(z8run_core::nodes::script::ScriptNodeFactory::new(
                gateway,
            )))
            .await;
    }

    /// Enables the configured OIDC provider.
    pub fn with_oidc(mut self, provider: Arc<crate::oidc::OidcProvider>) -> Self {
        self.oidc = Some(provider);
        self
    }

    /// Records the plugins registered with the engine at startup.
    pub fn set_plugin_nodes(&self, plugins: Vec<z8run_runtime::PluginManifest>) {
        *self.plugin_nodes.write().unwrap_or_else(|e| e.into_inner()) = plugins;
    }

    /// Plugins registered with the engine.
    pub fn plugin_nodes(&self) -> Vec<z8run_runtime::PluginManifest> {
        self.plugin_nodes
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
    /// Returns a registered connector spec by ID.
    pub fn connector(&self, id: &str) -> Option<crate::integrations::ConnectorSpec> {
        self.connectors
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .iter()
            .find(|connector| connector.id == id)
            .cloned()
    }

    /// Adds connector specs declared by successfully registered plugins.
    pub fn add_plugin_connectors(&self, plugins: &[z8run_runtime::PluginManifest]) {
        let mut connectors = self
            .connectors
            .write()
            .unwrap_or_else(|error| error.into_inner());
        for manifest in plugins
            .iter()
            .filter(|manifest| !manifest.events.is_empty())
        {
            if connectors
                .iter()
                .any(|connector| connector.id == manifest.name)
            {
                tracing::warn!(
                    connector = %manifest.name,
                    "Plugin connector conflicts with an existing connector; skipped"
                );
                continue;
            }
            connectors.push(crate::integrations::ConnectorSpec {
                id: manifest.name.clone(),
                event_types: manifest.events.clone(),
            });
        }
    }
}
