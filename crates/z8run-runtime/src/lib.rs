//! # z8run-runtime
//!
//! WASM runtime for executing nodes/plugins in a secure sandbox.
//! Uses wasmtime as the WebAssembly execution engine.

pub mod executor;
pub mod host;
pub mod manifest;
pub mod registry;
pub mod sandbox;

use sha2::{Digest, Sha256};
use std::sync::Arc;
use thiserror::Error;
use tracing::info;
use z8run_core::engine::FlowEngine;

pub use executor::{WasmNodeExecutor, WasmNodeFactory};
pub use host::HostContext;
pub use manifest::{
    ManifestCredential, ManifestEvent, ManifestPort, PluginCapabilities, PluginManifest,
};
pub use registry::{PluginRegistry, RegisteredPlugin};
pub use sandbox::{SandboxConfig, WasmSandbox};

/// WASM runtime errors.
#[derive(Debug, Error)]
pub enum RuntimeError {
    #[error("WASM module not found: {0}")]
    ModuleNotFound(String),

    #[error("Error loading WASM module: {0}")]
    ModuleLoad(String),

    #[error("Error instantiating WASM module: {0}")]
    Instantiation(String),

    #[error("Exported function not found: {0}")]
    FunctionNotFound(String),

    #[error("WASM execution error: {0}")]
    Execution(String),

    #[error("Plugin limit exceeded: {0}")]
    LimitExceeded(String),

    #[error("Module exceeded memory limit: {used_mb}MB (maximum: {limit_mb}MB)")]
    MemoryLimitExceeded { used_mb: u64, limit_mb: u64 },

    #[error("Manifest error: {0}")]
    Manifest(String),
}

/// Loads all plugins from a registry and registers them with the flow engine.
///
/// Returns the manifests of the plugins that were registered; the rest are
/// logged and skipped.
pub async fn register_plugins(
    engine: &FlowEngine,
    registry: &PluginRegistry,
) -> Result<Vec<PluginManifest>, RuntimeError> {
    let plugins = registry.list().await;
    let mut registered = Vec::new();

    for plugin in &plugins {
        match load_and_register_plugin(engine, plugin).await {
            Ok(_) => {
                info!(
                    plugin = %plugin.manifest.name,
                    version = %plugin.manifest.version,
                    "Plugin registered with engine"
                );
                registered.push(plugin.manifest.clone());
            }
            Err(e) => {
                tracing::warn!(
                    plugin = %plugin.manifest.name,
                    error = %e,
                    "Failed to register plugin"
                );
            }
        }
    }

    Ok(registered)
}

/// Helper function to load a plugin from disk and register it with the engine.
async fn load_and_register_plugin(
    engine: &FlowEngine,
    plugin: &RegisteredPlugin,
) -> Result<(), RuntimeError> {
    // Built-in nodes are registered first. A plugin with the same name would
    // silently replace one (say, http-request) for every flow on the server.
    if engine.has_node_type(&plugin.manifest.name).await {
        return Err(RuntimeError::Manifest(format!(
            "node type '{}' is already registered (built-in or another plugin); \
             rename the plugin",
            plugin.manifest.name
        )));
    }

    // Load WASM bytes from disk
    let wasm_bytes = tokio::fs::read(&plugin.wasm_path)
        .await
        .map_err(|e| RuntimeError::ModuleLoad(e.to_string()))?;
    let wasm_sha256 = hex::encode(Sha256::digest(&wasm_bytes));
    if wasm_sha256 != plugin.wasm_sha256 {
        return Err(RuntimeError::Manifest(format!(
            "plugin '{}' module changed after approval",
            plugin.manifest.name
        )));
    }

    // Create factory from manifest and bytes
    let factory = WasmNodeFactory::from_manifest_and_bytes(plugin.manifest.clone(), wasm_bytes)?;

    // Register with engine
    engine.register_node_type(Arc::new(factory)).await;

    Ok(())
}
