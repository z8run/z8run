use std::collections::HashMap;
use std::sync::Arc;

use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use z8run_runtime::host::HostContext;
use z8run_runtime::{ManifestCredential, PluginCapabilities, PluginManifest, WasmSandbox};

const MODULE: &str = r#"(module
  (import "z8" "http_fetch" (func $fetch (param i32 i32) (result i32)))
  (memory (export "memory") 2)
  (global $next (mut i32) (i32.const 1024))
  (func (export "z8_alloc") (param $n i32) (result i32) (local $p i32)
    (local.set $p (global.get $next))
    (global.set $next (i32.add (global.get $next) (local.get $n)))
    (local.get $p))
  (func (export "z8_process") (param $p i32) (param $n i32) (result i32)
    (call $fetch (local.get $p) (local.get $n))))"#;

fn manifest() -> PluginManifest {
    PluginManifest {
        name: "http-plugin".into(),
        version: "0.1.0".into(),
        description: String::new(),
        author: String::new(),
        license: String::new(),
        category: "network".into(),
        icon: String::new(),
        inputs: vec![],
        outputs: vec![],
        capabilities: PluginCapabilities {
            http_hosts: vec!["127.0.0.1".into()],
            ..Default::default()
        },
        credentials: vec![ManifestCredential {
            name: "api".into(),
            description: String::new(),
            hosts: vec!["127.0.0.1".into()],
            header: "Authorization".into(),
            prefix: "Bearer ".into(),
        }],
        events: vec![],
        wasm_file: "plugin.wasm".into(),
        min_runtime_version: String::new(),
        config: Value::Null,
    }
}

async fn process(payload: Value, credentials: HashMap<String, String>) -> Value {
    let manifest = manifest();
    let host = Arc::new(HostContext::new(&manifest, credentials));
    let sandbox = WasmSandbox::default_sandbox().unwrap();
    let module = sandbox.compile(MODULE.as_bytes()).unwrap();
    let payload = payload.to_string();
    let result = tokio::task::spawn_blocking(move || {
        let mut instance = sandbox.instantiate_module(&module, Some(host)).unwrap();
        instance.call_process(&payload).unwrap()
    })
    .await
    .unwrap();
    serde_json::from_str(&result).unwrap()
}

async fn local_server() -> (String, tokio::task::JoinHandle<String>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut request = Vec::new();
        let mut chunk = [0; 1024];
        while !request.windows(4).any(|window| window == b"\r\n\r\n") {
            let count = stream.read(&mut chunk).await.unwrap();
            if count == 0 {
                break;
            }
            request.extend_from_slice(&chunk[..count]);
        }
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
            .await
            .unwrap();
        String::from_utf8(request).unwrap()
    });
    (address.to_string(), server)
}

#[tokio::test(flavor = "multi_thread")]
async fn approved_http_fetch_injects_credentials_and_enforces_capabilities() {
    let (address, server) = local_server().await;
    let response = process(
        json!({
            "method": "GET",
            "url": format!("http://{address}/x"),
            "credential": "api"
        }),
        HashMap::from([("api".to_string(), "s3cret".to_string())]),
    )
    .await;
    assert_eq!(response["status"], 200);
    assert_eq!(response["body"], "ok");
    let request = server.await.unwrap().to_ascii_lowercase();
    assert!(
        request.contains("authorization: bearer s3cret"),
        "{request}"
    );

    let response = process(
        json!({ "method": "GET", "url": "https://example.com/" }),
        HashMap::new(),
    )
    .await;
    assert_eq!(response, json!({ "error": "host_not_allowed" }));

    let response = process(
        json!({
            "method": "GET",
            "url": "https://127.0.0.1/",
            "headers": { "Authorization": "x" }
        }),
        HashMap::new(),
    )
    .await;
    assert_eq!(response, json!({ "error": "invalid_request" }));

    let response = process(
        json!({
            "method": "GET",
            "url": "https://127.0.0.1/",
            "credential": "api"
        }),
        HashMap::new(),
    )
    .await;
    assert_eq!(response, json!({ "error": "credential_unbound" }));

    let sandbox = WasmSandbox::default_sandbox().unwrap();
    let module = sandbox.compile(MODULE.as_bytes()).unwrap();
    let result = tokio::task::spawn_blocking(move || sandbox.instantiate_module(&module, None))
        .await
        .unwrap();
    let err = match result {
        Err(err) => err,
        Ok(_) => panic!("module importing z8.http_fetch instantiated without a grant"),
    };
    assert!(err.to_string().contains("http_fetch"), "{err}");
}
