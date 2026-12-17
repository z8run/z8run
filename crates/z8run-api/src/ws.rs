//! WebSocket server for real-time communication.

use axum::{
    extract::{
        ws::{Message, WebSocket, WebSocketUpgrade},
        State,
    },
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
    routing::get,
    Router,
};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use tokio::time::{interval, Duration};
use tracing::{debug, info, warn};
use uuid::Uuid;

use crate::auth::decode_jwt;
use crate::presence::PresenceUser;
use crate::state::AppState;
use z8run_core::engine::EngineEvent;

/// WebSocket subprotocol used to carry the auth token.
pub const AUTH_PROTOCOL: &str = "z8.jwt";

/// Mounts the WebSocket routes.
pub fn ws_routes() -> Router<Arc<AppState>> {
    Router::new().route("/engine", get(ws_handler))
}

/// Extracts the JWT from the `Sec-WebSocket-Protocol` header.
///
/// The client offers two subprotocols: our marker (`z8.jwt`) and the token
/// itself. We read the token from the header rather than the query string so
/// it never lands in access logs or proxy logs.
fn token_from_protocols(headers: &HeaderMap) -> Option<String> {
    let raw = headers.get("sec-websocket-protocol")?.to_str().ok()?;
    let mut parts = raw.split(',').map(|p| p.trim());
    // First entry must be our marker; the second is the token.
    if parts.next() != Some(AUTH_PROTOCOL) {
        return None;
    }
    parts.next().filter(|t| !t.is_empty()).map(str::to_string)
}

/// WebSocket upgrade handler.
///
/// Requires authentication, validated before the connection is upgraded. The
/// JWT is taken from the HttpOnly `z8_session` cookie (browsers, sent
/// automatically on a same-origin handshake) or, as a fallback, the
/// `Sec-WebSocket-Protocol` header (non-browser clients using a bearer token).
/// Unauthenticated clients get `401` instead of the engine event stream.
async fn ws_handler(
    ws: WebSocketUpgrade,
    headers: HeaderMap,
    State(state): State<Arc<AppState>>,
) -> impl IntoResponse {
    let subprotocol_token = token_from_protocols(&headers);
    let cookie_token = crate::auth::token_from_cookies(&headers);
    if cookie_token.is_some() && !crate::auth::request_origin_allowed(&headers) {
        warn!("WebSocket rejected: origin not allowed");
        return (StatusCode::FORBIDDEN, "Origin not allowed").into_response();
    }
    let token = match cookie_token.or_else(|| subprotocol_token.clone()) {
        Some(t) => t,
        None => {
            warn!("WebSocket rejected: missing token");
            return (StatusCode::UNAUTHORIZED, "Missing authentication token").into_response();
        }
    };

    let claims = match decode_jwt(&token, &state.jwt_secret) {
        Ok(c) if !c.is_expired() => c,
        _ => {
            warn!("WebSocket rejected: invalid or expired token");
            return (StatusCode::UNAUTHORIZED, "Invalid or expired token").into_response();
        }
    };

    // Same checks as the REST middlewares: the user must still exist and be a
    // live member of the token's workspace.
    let user = match state.user_storage.get_user_by_id(claims.sub).await {
        Ok(user) => user,
        Err(z8run_storage::StorageError::UserNotFound(_)) => {
            return (StatusCode::UNAUTHORIZED, "Unknown user").into_response();
        }
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };
    match state
        .workspaces
        .get_workspace_role(claims.workspace_id, claims.sub)
        .await
    {
        Ok(Some(_)) => {}
        Ok(None) => {
            return (
                StatusCode::FORBIDDEN,
                "Not a member of the active workspace",
            )
                .into_response();
        }
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }

    let (user_id, workspace_id, username) = (claims.sub, claims.workspace_id, user.username);
    // When the client authenticated via subprotocol, echo it back so the
    // handshake completes; cookie-authenticated clients need no subprotocol.
    if subprotocol_token.is_some() {
        ws.protocols([AUTH_PROTOCOL])
            .on_upgrade(move |socket| handle_socket(socket, state, user_id, workspace_id, username))
    } else {
        ws.on_upgrade(move |socket| handle_socket(socket, state, user_id, workspace_id, username))
    }
}

/// Live authorization: the user still exists and is still a member of the
/// workspace. Any storage error fails closed.
async fn still_authorized(state: &AppState, user_id: Uuid, workspace_id: Uuid) -> bool {
    state.user_storage.get_user_by_id(user_id).await.is_ok()
        && matches!(
            state
                .workspaces
                .get_workspace_role(workspace_id, user_id)
                .await,
            Ok(Some(_))
        )
}

/// Converts an EngineEvent to a JSON value for the frontend.
pub(crate) fn event_to_json(event: &EngineEvent) -> serde_json::Value {
    match event {
        EngineEvent::FlowStarted { flow_id, trace_id } => serde_json::json!({
            "type": "flow_started",
            "flow_id": flow_id.to_string(),
            "trace_id": trace_id.to_string(),
        }),
        EngineEvent::NodeStarted { flow_id, node_id } => serde_json::json!({
            "type": "node_started",
            "flow_id": flow_id.to_string(),
            "node_id": node_id.to_string(),
        }),
        EngineEvent::NodeWaitingExternal { flow_id, node_id } => serde_json::json!({
            "type": "node_waiting_external",
            "flow_id": flow_id.to_string(),
            "node_id": node_id.to_string(),
        }),
        EngineEvent::NodeExternalResolved { flow_id, node_id } => serde_json::json!({
            "type": "node_external_resolved",
            "flow_id": flow_id.to_string(),
            "node_id": node_id.to_string(),
        }),
        EngineEvent::NodeCompleted {
            flow_id,
            node_id,
            duration_us,
            output_preview,
        } => {
            let mut v = serde_json::json!({
                "type": "node_completed",
                "flow_id": flow_id.to_string(),
                "node_id": node_id.to_string(),
                "duration_us": duration_us,
            });
            if let Some(preview) = output_preview {
                v["output"] = preview.clone();
            }
            v
        }
        EngineEvent::NodeSkipped { flow_id, node_id } => serde_json::json!({
            "type": "node_skipped",
            "flow_id": flow_id.to_string(),
            "node_id": node_id.to_string(),
        }),
        EngineEvent::NodeError {
            flow_id,
            node_id,
            error,
        } => serde_json::json!({
            "type": "node_error",
            "flow_id": flow_id.to_string(),
            "node_id": node_id.to_string(),
            "error": error,
        }),
        EngineEvent::MessageSent {
            flow_id,
            from_node,
            to_node,
            message_id,
            payload_preview,
        } => {
            let mut v = serde_json::json!({
                "type": "message_sent",
                "flow_id": flow_id.to_string(),
                "from_node": from_node.to_string(),
                "to_node": to_node.to_string(),
                "message_id": message_id.to_string(),
            });
            if let Some(preview) = payload_preview {
                v["payload"] = preview.clone();
            }
            v
        }
        EngineEvent::FlowCompleted {
            flow_id,
            trace_id,
            duration_ms,
        } => serde_json::json!({
            "type": "flow_completed",
            "flow_id": flow_id.to_string(),
            "trace_id": trace_id.to_string(),
            "duration_ms": duration_ms,
        }),
        EngineEvent::FlowError {
            flow_id,
            trace_id,
            error,
        } => serde_json::json!({
            "type": "flow_error",
            "flow_id": flow_id.to_string(),
            "trace_id": trace_id.to_string(),
            "error": error,
        }),
        EngineEvent::FlowStopped {
            flow_id,
            trace_id,
            duration_ms,
        } => serde_json::json!({
            "type": "flow_stopped",
            "flow_id": flow_id.to_string(),
            "trace_id": trace_id.to_string(),
            "duration_ms": duration_ms,
        }),
        EngineEvent::StreamChunk {
            flow_id,
            node_id,
            chunk,
            done,
        } => serde_json::json!({
            "type": "stream_chunk",
            "flow_id": flow_id.to_string(),
            "node_id": node_id.to_string(),
            "chunk": chunk,
            "done": done,
        }),
    }
}

/// How often an idle connection re-checks that its member is still authorized.
const REVALIDATE_EVERY: Duration = Duration::from_secs(5);

/// Handles an active WebSocket connection with keepalive pings.
///
/// Engine events are filtered to flows of the token's workspace (SEC-003) and
/// each forwarded event re-checks live membership, so a revoked member or
/// deleted user stops receiving previews at once and the socket is closed;
/// idle sockets are re-checked every few seconds.
async fn handle_socket(
    mut socket: WebSocket,
    state: Arc<AppState>,
    user_id: Uuid,
    workspace_id: Uuid,
    username: String,
) {
    info!(user_id = %user_id, workspace_id = %workspace_id, "New WebSocket connection established");
    let conn_id = Uuid::now_v7();
    let mut presence_rx = state.presence.subscribe();

    // Subscribe to engine events
    let mut event_rx = state.events.subscribe();

    let mut revalidate = interval(REVALIDATE_EVERY);
    revalidate.tick().await; // consume the immediate first tick

    // Ping interval to keep the connection alive
    let mut ping_interval = interval(Duration::from_secs(30));
    let mut presence_heartbeat = interval(Duration::from_secs(5));
    presence_heartbeat.tick().await;
    ping_interval.tick().await; // consume the immediate first tick
    let mut flow_in_workspace: HashMap<Uuid, bool> = HashMap::new();
    let mut joined_flows = HashSet::new();

    loop {
        tokio::select! {
            _ = revalidate.tick() => {
                if !still_authorized(&state, user_id, workspace_id).await {
                    info!(user_id = %user_id, "WebSocket closed: membership revoked");
                    let _ = socket.send(Message::Close(None)).await;
                    break;
                }
            }

            // Keepalive ping
            _ = ping_interval.tick() => {
                if socket.send(Message::Ping(vec![1, 2, 3, 4].into())).await.is_err() {
                    warn!("Failed to send ping, closing WebSocket");
                    break;
                }
            }

            _ = presence_heartbeat.tick(), if state.cluster.is_some() => {
                if let Some(cluster) = &state.cluster {
                    for flow_id in joined_flows.iter().copied() {
                        match cluster.heartbeat_presence(workspace_id, flow_id, user_id, conn_id).await {
                            Ok(Some(update)) => state.presence.publish(update),
                            Ok(None) => {}
                            Err(error) => warn!(%error, %flow_id, "Shared presence heartbeat failed"),
                        }
                    }
                }
            }

            // Client messages
            msg = socket.recv() => {
                match msg {
                    Some(Ok(Message::Text(text))) => {
                        if text.len() > 4096 {
                            debug!("Ignoring oversized WebSocket client message");
                            continue;
                        }
                        let message = match serde_json::from_str::<serde_json::Value>(&text) {
                            Ok(message) => message,
                            Err(_) => {
                                debug!(text = %text, "Client message received");
                                continue;
                            }
                        };
                        match message.get("type").and_then(serde_json::Value::as_str) {
                            Some("presence.join") | Some("presence.leave") => {
                                let Some(flow_id) = message
                                    .get("flow_id")
                                    .and_then(serde_json::Value::as_str)
                                    .and_then(|value| Uuid::parse_str(value).ok())
                                else {
                                    debug!("Ignoring presence message with invalid flow id");
                                    continue;
                                };
                                if message["type"] == "presence.join" {
                                    if joined_flows.contains(&flow_id) || joined_flows.len() >= 16 {
                                        continue;
                                    }
                                    if !still_authorized(&state, user_id, workspace_id).await {
                                        let _ = socket.send(Message::Close(None)).await;
                                        break;
                                    }
                                    match state.storage.get_flow_workspace(flow_id).await {
                                        Ok(flow_workspace) if flow_workspace == workspace_id => {
                                            if let Some(cluster) = &state.cluster {
                                                match cluster
                                                    .join_presence(workspace_id, flow_id, user_id, conn_id)
                                                    .await
                                                {
                                                    Ok(Some(update)) => {
                                                        joined_flows.insert(flow_id);
                                                        state.presence.publish(update);
                                                    }
                                                    Ok(None) => {}
                                                    Err(error) => warn!(%error, %flow_id, "Shared presence join failed"),
                                                }
                                            } else {
                                                joined_flows.insert(flow_id);
                                                let _ = state.presence.join(
                                                    conn_id,
                                                    flow_id,
                                                    workspace_id,
                                                    PresenceUser {
                                                        user_id,
                                                        username: username.clone(),
                                                    },
                                                );
                                            }
                                        }
                                        Ok(_) | Err(z8run_storage::StorageError::FlowNotFound(_)) => {}
                                        Err(error) => warn!(%error, "Presence join validation failed"),
                                    }
                                } else if joined_flows.remove(&flow_id) {
                                    if let Some(cluster) = &state.cluster {
                                        match cluster.leave_presence(workspace_id, flow_id, conn_id).await {
                                            Ok(Some(update)) => state.presence.publish(update),
                                            Ok(None) => {}
                                            Err(error) => warn!(%error, %flow_id, "Shared presence leave failed"),
                                        }
                                    } else {
                                        let _ = state.presence.leave(conn_id, flow_id);
                                    }
                                }
                            }
                            _ => debug!(text = %text, "Client message received"),
                        }
                    }
                    Some(Ok(Message::Pong(_))) => {
                        // Client responded to our ping - connection is alive
                    }
                    Some(Ok(Message::Ping(data))) => {
                        let _ = socket.send(Message::Pong(data)).await;
                    }
                    Some(Ok(Message::Close(_))) | None => {
                        info!("WebSocket connection closed by client");
                        break;
                    }
                    Some(Err(e)) => {
                        warn!("WebSocket recv error: {}", e);
                        break;
                    }
                    _ => {}
                }
            }

            update = presence_rx.recv() => {
                match update {
                    Ok(update)
                        if update.workspace_id == workspace_id
                            && joined_flows.contains(&update.flow_id) =>
                    {
                        if !still_authorized(&state, user_id, workspace_id).await {
                            info!(user_id = %user_id, "WebSocket closed: membership revoked");
                            let _ = socket.send(Message::Close(None)).await;
                            break;
                        }
                        let text = serde_json::to_string(&serde_json::json!({
                            "type": "flow_presence",
                            "flow_id": update.flow_id.to_string(),
                            "users": update.users,
                        }))
                        .unwrap_or_default();
                        if socket.send(Message::Text(text.into())).await.is_err() {
                            warn!("Failed to send presence update to WebSocket client");
                            break;
                        }
                    }
                    Ok(_) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                        warn!(lagged = n, "WebSocket presence receiver lagged");
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }

            // Engine events -> forward to client as JSON (only for flows of the workspace)
            // Local and cross-pod events are filtered by the same workspace checks.
            event = event_rx.recv() => {
                match event {
                    Ok(json) => {
                        let Some(flow_id) = json
                            .get("flow_id")
                            .and_then(serde_json::Value::as_str)
                            .and_then(|value| Uuid::parse_str(value).ok())
                        else {
                            continue;
                        };
                        if !flow_in_workspace.contains_key(&flow_id) {
                            let in_workspace = match state.storage.get_flow_workspace(flow_id).await {
                                Ok(ws) => ws == workspace_id,
                                Err(z8run_storage::StorageError::FlowNotFound(_)) => false,
                                Err(_) => continue,
                            };
                            if flow_in_workspace.len() >= 4096 {
                                flow_in_workspace.clear();
                            }
                            flow_in_workspace.insert(flow_id, in_workspace);
                        }
                        if flow_in_workspace.get(&flow_id) != Some(&true) {
                            continue;
                        }
                        if !still_authorized(&state, user_id, workspace_id).await {
                            info!(user_id = %user_id, "WebSocket closed: membership revoked");
                            let _ = socket.send(Message::Close(None)).await;
                            break;
                        }
                        let text = serde_json::to_string(&json).unwrap_or_default();
                        if socket.send(Message::Text(text.into())).await.is_err() {
                            warn!("Failed to send event to WebSocket client");
                            break;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                        warn!(lagged = n, "WebSocket client lagged, missed events");
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                        debug!("Event broadcast closed; waiting for client disconnect");
                        tokio::time::sleep(Duration::from_secs(5)).await;
                    }
                }
            }
        }
    }

    if let Some(cluster) = &state.cluster {
        for flow_id in joined_flows {
            match cluster.leave_presence(workspace_id, flow_id, conn_id).await {
                Ok(Some(update)) => state.presence.publish(update),
                Ok(None) => {}
                Err(error) => warn!(%error, %flow_id, "Shared presence cleanup failed"),
            }
        }
    } else {
        let _ = state.presence.leave_all(conn_id);
    }
}

#[cfg(test)]
mod tests {
    use super::event_to_json;
    use z8run_core::engine::EngineEvent;

    #[test]
    fn external_wait_events_are_serialized_for_the_editor() {
        let flow_id = uuid::Uuid::now_v7();
        let node_id = uuid::Uuid::now_v7();
        let waiting = event_to_json(&EngineEvent::NodeWaitingExternal { flow_id, node_id });
        assert_eq!(waiting["type"], "node_waiting_external");
        assert_eq!(waiting["flow_id"], flow_id.to_string());
        assert_eq!(waiting["node_id"], node_id.to_string());

        let resumed = event_to_json(&EngineEvent::NodeExternalResolved { flow_id, node_id });
        assert_eq!(resumed["type"], "node_external_resolved");
        assert_eq!(resumed["flow_id"], flow_id.to_string());
        assert_eq!(resumed["node_id"], node_id.to_string());
    }
}
