use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::{postgres::PgListener, PgPool};
use tokio::sync::broadcast;
use tracing::warn;
use uuid::Uuid;

use crate::presence::{PresenceUpdate, PresenceUser};

const CHANNEL: &str = "z8run_events";
const MAX_NOTIFICATION_BYTES: usize = 7_900;
const PRESENCE_TTL_SECS: f64 = 15.0;
const RECONNECT_DELAY: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) enum ClusterPayload {
    EngineEvent { event: Value },
    PresenceChanged { workspace_id: Uuid, flow_id: Uuid },
    PresenceResync,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ClusterNotification {
    pub origin: Uuid,
    pub payload: ClusterPayload,
}

pub(crate) struct HookSlotRequest<'a> {
    pub workspace_id: Uuid,
    pub flow_id: Uuid,
    pub trace_id: Uuid,
    pub method: &'a str,
    pub path: &'a str,
    pub node_id: &'a str,
    pub max_concurrency: usize,
    pub lease_seconds: u64,
}

/// PostgreSQL-backed coordination. The pool is cloned from the CLI's existing
/// `PgStorage` pool; this type never opens a second pool.
#[derive(Clone)]
pub struct PgClusterCoordinator {
    pool: PgPool,
    instance_id: Uuid,
}

impl PgClusterCoordinator {
    pub fn new(pool: PgPool, instance_id: Uuid) -> Self {
        Self { pool, instance_id }
    }

    pub fn instance_id(&self) -> Uuid {
        self.instance_id
    }

    pub(crate) fn subscribe(&self) -> broadcast::Receiver<ClusterNotification> {
        let (tx, rx) = broadcast::channel(1024);
        let pool = self.pool.clone();
        tokio::spawn(async move {
            loop {
                let mut listener = match PgListener::connect_with(&pool).await {
                    Ok(listener) => listener,
                    Err(error) => {
                        warn!(%error, "PostgreSQL cluster listener could not connect; retrying");
                        tokio::time::sleep(RECONNECT_DELAY).await;
                        continue;
                    }
                };
                if let Err(error) = listener.listen(CHANNEL).await {
                    warn!(%error, "PostgreSQL cluster listener could not subscribe; retrying");
                    tokio::time::sleep(RECONNECT_DELAY).await;
                    continue;
                }
                let _ = tx.send(ClusterNotification {
                    origin: Uuid::nil(),
                    payload: ClusterPayload::PresenceResync,
                });

                loop {
                    match listener.recv().await {
                        Ok(notification) => {
                            match serde_json::from_str::<ClusterNotification>(
                                notification.payload(),
                            ) {
                                Ok(message) => {
                                    let _ = tx.send(message);
                                }
                                Err(error) => {
                                    warn!(%error, "Ignoring invalid PostgreSQL cluster notification")
                                }
                            }
                        }
                        Err(error) => {
                            warn!(%error, "PostgreSQL cluster listener disconnected; reconnecting");
                            break;
                        }
                    }
                }
                tokio::time::sleep(RECONNECT_DELAY).await;
            }
        });
        rx
    }

    pub(crate) async fn publish_engine_event(&self, event: Value) -> anyhow::Result<()> {
        self.notify(ClusterPayload::EngineEvent { event }).await
    }

    pub(crate) async fn publish_presence_changed(
        &self,
        workspace_id: Uuid,
        flow_id: Uuid,
    ) -> anyhow::Result<()> {
        self.notify(ClusterPayload::PresenceChanged {
            workspace_id,
            flow_id,
        })
        .await
    }

    async fn notify(&self, payload: ClusterPayload) -> anyhow::Result<()> {
        let message = ClusterNotification {
            origin: self.instance_id,
            payload,
        };
        let json = serde_json::to_string(&message)?;
        if json.len() >= MAX_NOTIFICATION_BYTES {
            anyhow::bail!("cluster notification exceeds the PostgreSQL payload limit");
        }
        sqlx::query("SELECT pg_notify($1, $2)")
            .bind(CHANNEL)
            .bind(json)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub(crate) async fn acquire_hook_slot(
        &self,
        request: HookSlotRequest<'_>,
    ) -> Result<Option<bool>, sqlx::Error> {
        let HookSlotRequest {
            workspace_id,
            flow_id,
            trace_id,
            method,
            path,
            node_id,
            max_concurrency,
            lease_seconds,
        } = request;
        let workspace_id = workspace_id.to_string();
        let flow_id = flow_id.to_string();
        let mut tx = self.pool.begin().await?;

        // The same row lock is held by flow stop/deploy transactions. It
        // serializes slot claims and prevents a claim racing an undeploy.
        let flow_workspace: Option<(String,)> =
            sqlx::query_as("SELECT workspace_id FROM flows WHERE id = $1 FOR UPDATE")
                .bind(&flow_id)
                .fetch_optional(&mut *tx)
                .await?;
        if flow_workspace.as_ref().map(|row| row.0.as_str()) != Some(workspace_id.as_str()) {
            tx.rollback().await?;
            return Ok(None);
        }
        let active_route: Option<(i32,)> = sqlx::query_as(
            "SELECT 1 FROM flow_deployments d JOIN hook_routes r ON r.flow_id = d.flow_id \
             WHERE d.flow_id = $1 AND d.revision_id IS NOT NULL \
             AND r.method = $2 AND r.path = $3 AND r.node_id = $4",
        )
        .bind(&flow_id)
        .bind(method)
        .bind(path)
        .bind(node_id)
        .fetch_optional(&mut *tx)
        .await?;
        if active_route.is_none() {
            tx.rollback().await?;
            return Ok(None);
        }

        sqlx::query("DELETE FROM hook_slots WHERE flow_id = $1 AND lease_until <= NOW()")
            .bind(&flow_id)
            .execute(&mut *tx)
            .await?;
        let active: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM hook_slots WHERE flow_id = $1 AND lease_until > NOW()",
        )
        .bind(&flow_id)
        .fetch_one(&mut *tx)
        .await?;
        if active >= i64::try_from(max_concurrency).unwrap_or(i64::MAX) {
            tx.rollback().await?;
            return Ok(Some(false));
        }

        let lease_seconds = lease_seconds.min(i32::MAX as u64) as f64;
        sqlx::query(
            "INSERT INTO hook_slots (flow_id, trace_id, owner_id, lease_until) \
             VALUES ($1, $2, $3, NOW() + ($4::double precision * INTERVAL '1 second'))",
        )
        .bind(&flow_id)
        .bind(trace_id.to_string())
        .bind(self.instance_id.to_string())
        .bind(lease_seconds)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(Some(true))
    }

    pub(crate) async fn renew_hook_slot(
        &self,
        flow_id: Uuid,
        trace_id: Uuid,
        lease_seconds: u64,
    ) -> Result<bool, sqlx::Error> {
        let lease_seconds = lease_seconds.min(i32::MAX as u64) as f64;
        let cancel_requested: Option<(bool,)> = sqlx::query_as(
            "UPDATE hook_slots \
             SET lease_until = NOW() + ($4::double precision * INTERVAL '1 second') \
             WHERE flow_id = $1 AND trace_id = $2 AND owner_id = $3 AND lease_until > NOW() \
             RETURNING cancel_requested",
        )
        .bind(flow_id.to_string())
        .bind(trace_id.to_string())
        .bind(self.instance_id.to_string())
        .bind(lease_seconds)
        .fetch_optional(&self.pool)
        .await?;
        // Losing an expired or replaced lease cancels the local execution.
        Ok(cancel_requested.is_none_or(|row| row.0))
    }

    pub(crate) async fn release_hook_slot(
        &self,
        flow_id: Uuid,
        trace_id: Uuid,
    ) -> Result<(), sqlx::Error> {
        sqlx::query(
            "DELETE FROM hook_slots WHERE flow_id = $1 AND trace_id = $2 AND owner_id = $3",
        )
        .bind(flow_id.to_string())
        .bind(trace_id.to_string())
        .bind(self.instance_id.to_string())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub(crate) async fn request_hook_cancellation(
        &self,
        flow_id: Uuid,
    ) -> Result<u64, sqlx::Error> {
        let result = sqlx::query(
            "UPDATE hook_slots SET cancel_requested = TRUE WHERE flow_id = $1 AND lease_until > NOW()",
        )
        .bind(flow_id.to_string())
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected())
    }

    pub(crate) async fn join_presence(
        &self,
        workspace_id: Uuid,
        flow_id: Uuid,
        user_id: Uuid,
        connection_id: Uuid,
    ) -> Result<Option<PresenceUpdate>, sqlx::Error> {
        let workspace_id_str = workspace_id.to_string();
        let flow_id_str = flow_id.to_string();
        let user_id_str = user_id.to_string();
        let connection_id_str = connection_id.to_string();
        let mut tx = self.pool.begin().await?;
        sqlx::query(
            "DELETE FROM workspace_presence WHERE workspace_id = $1 AND flow_id = $2 \
             AND heartbeat_at <= NOW() - ($3::double precision * INTERVAL '1 second')",
        )
        .bind(&workspace_id_str)
        .bind(&flow_id_str)
        .bind(PRESENCE_TTL_SECS)
        .execute(&mut *tx)
        .await?;
        let inserted = sqlx::query(
            "INSERT INTO workspace_presence (workspace_id, flow_id, user_id, connection_id, heartbeat_at) \
             SELECT $1, $2, $3, $4, NOW() \
             WHERE EXISTS (SELECT 1 FROM flows WHERE id = $2 AND workspace_id = $1) \
             AND EXISTS (SELECT 1 FROM workspace_members WHERE workspace_id = $1 AND user_id = $3) \
             ON CONFLICT (workspace_id, flow_id, connection_id) \
             DO UPDATE SET user_id = EXCLUDED.user_id, heartbeat_at = NOW()",
        )
        .bind(&workspace_id_str)
        .bind(&flow_id_str)
        .bind(&user_id_str)
        .bind(&connection_id_str)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        if inserted.rows_affected() == 0 {
            return Ok(None);
        }
        let update = self.list_presence(workspace_id, flow_id).await?;
        if let Err(error) = self.publish_presence_changed(workspace_id, flow_id).await {
            warn!(%error, %flow_id, "Could not publish shared presence join");
        }
        Ok(Some(update))
    }

    pub(crate) async fn heartbeat_presence(
        &self,
        workspace_id: Uuid,
        flow_id: Uuid,
        user_id: Uuid,
        connection_id: Uuid,
    ) -> Result<Option<PresenceUpdate>, sqlx::Error> {
        let workspace_id_str = workspace_id.to_string();
        let flow_id_str = flow_id.to_string();
        let user_id_str = user_id.to_string();
        let connection_id_str = connection_id.to_string();
        let mut tx = self.pool.begin().await?;
        let stale = sqlx::query(
            "DELETE FROM workspace_presence WHERE workspace_id = $1 AND flow_id = $2 \
             AND heartbeat_at <= NOW() - ($3::double precision * INTERVAL '1 second')",
        )
        .bind(&workspace_id_str)
        .bind(&flow_id_str)
        .bind(PRESENCE_TTL_SECS)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        let invalid_removed = sqlx::query(
            "DELETE FROM workspace_presence p WHERE p.workspace_id = $1 AND p.flow_id = $2 \
             AND p.connection_id = $3 AND ( \
                 NOT EXISTS (SELECT 1 FROM workspace_members m WHERE m.workspace_id = $1 AND m.user_id = p.user_id) \
                 OR NOT EXISTS (SELECT 1 FROM flows f WHERE f.id = $2 AND f.workspace_id = $1))",
        )
        .bind(&workspace_id_str)
        .bind(&flow_id_str)
        .bind(&connection_id_str)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        let updated = sqlx::query(
            "UPDATE workspace_presence p SET heartbeat_at = NOW() \
             WHERE p.workspace_id = $1 AND p.flow_id = $2 AND p.user_id = $3 AND p.connection_id = $4 \
             AND EXISTS (SELECT 1 FROM workspace_members m WHERE m.workspace_id = $1 AND m.user_id = $3)",
        )
        .bind(&workspace_id_str)
        .bind(&flow_id_str)
        .bind(&user_id_str)
        .bind(&connection_id_str)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        let inserted = if updated == 0 {
            sqlx::query(
                "INSERT INTO workspace_presence (workspace_id, flow_id, user_id, connection_id, heartbeat_at) \
                 SELECT $1, $2, $3, $4, NOW() \
                 WHERE EXISTS (SELECT 1 FROM flows WHERE id = $2 AND workspace_id = $1) \
                 AND EXISTS (SELECT 1 FROM workspace_members WHERE workspace_id = $1 AND user_id = $3) \
                 ON CONFLICT (workspace_id, flow_id, connection_id) DO NOTHING",
            )
            .bind(&workspace_id_str)
            .bind(&flow_id_str)
            .bind(&user_id_str)
            .bind(&connection_id_str)
            .execute(&mut *tx)
            .await?
            .rows_affected()
        } else {
            0
        };
        tx.commit().await?;
        let shared_change = stale > 0 || invalid_removed > 0 || inserted > 0;
        if updated == 0 && !shared_change {
            return Ok(None);
        }
        let update = self.list_presence(workspace_id, flow_id).await?;
        if shared_change {
            if let Err(error) = self.publish_presence_changed(workspace_id, flow_id).await {
                warn!(%error, %flow_id, "Could not publish shared presence heartbeat");
            }
        }
        Ok(Some(update))
    }

    pub(crate) async fn leave_presence(
        &self,
        workspace_id: Uuid,
        flow_id: Uuid,
        connection_id: Uuid,
    ) -> Result<Option<PresenceUpdate>, sqlx::Error> {
        let mut tx = self.pool.begin().await?;
        let removed = sqlx::query(
            "DELETE FROM workspace_presence WHERE workspace_id = $1 AND flow_id = $2 AND connection_id = $3",
        )
        .bind(workspace_id.to_string())
        .bind(flow_id.to_string())
        .bind(connection_id.to_string())
        .execute(&mut *tx)
        .await?
        .rows_affected();
        tx.commit().await?;
        if removed == 0 {
            return Ok(None);
        }
        let update = self.list_presence(workspace_id, flow_id).await?;
        if let Err(error) = self.publish_presence_changed(workspace_id, flow_id).await {
            warn!(%error, %flow_id, "Could not publish shared presence leave");
        }
        Ok(Some(update))
    }

    pub(crate) async fn list_presence(
        &self,
        workspace_id: Uuid,
        flow_id: Uuid,
    ) -> Result<PresenceUpdate, sqlx::Error> {
        let rows: Vec<(String, String)> = sqlx::query_as(
            "SELECT p.user_id, u.username FROM workspace_presence p \
             JOIN workspace_members m ON m.workspace_id = p.workspace_id AND m.user_id = p.user_id \
             JOIN users u ON u.id = p.user_id \
             WHERE p.workspace_id = $1 AND p.flow_id = $2 \
             AND p.heartbeat_at > NOW() - ($3::double precision * INTERVAL '1 second') \
             ORDER BY u.username, p.user_id",
        )
        .bind(workspace_id.to_string())
        .bind(flow_id.to_string())
        .bind(PRESENCE_TTL_SECS)
        .fetch_all(&self.pool)
        .await?;
        let mut users = Vec::with_capacity(rows.len());
        for (user_id, username) in rows {
            if let Ok(user_id) = Uuid::parse_str(&user_id) {
                if !users
                    .iter()
                    .any(|user: &PresenceUser| user.user_id == user_id)
                {
                    users.push(PresenceUser { user_id, username });
                }
            }
        }
        Ok(PresenceUpdate {
            flow_id,
            workspace_id,
            users,
        })
    }

    pub(crate) async fn list_live_presence(&self) -> Result<Vec<PresenceUpdate>, sqlx::Error> {
        let flows: Vec<(String, String)> = sqlx::query_as(
            "SELECT DISTINCT workspace_id, flow_id FROM workspace_presence \
             WHERE heartbeat_at > NOW() - ($1::double precision * INTERVAL '1 second')",
        )
        .bind(PRESENCE_TTL_SECS)
        .fetch_all(&self.pool)
        .await?;
        let mut updates = Vec::with_capacity(flows.len());
        for (workspace_id, flow_id) in flows {
            let (Ok(workspace_id), Ok(flow_id)) =
                (Uuid::parse_str(&workspace_id), Uuid::parse_str(&flow_id))
            else {
                continue;
            };
            updates.push(self.list_presence(workspace_id, flow_id).await?);
        }
        Ok(updates)
    }

    pub(crate) async fn prune_stale_presence(&self) -> Result<Vec<PresenceUpdate>, sqlx::Error> {
        let changed: Vec<(String, String)> = sqlx::query_as(
            "WITH removed AS ( \
                 DELETE FROM workspace_presence \
                 WHERE heartbeat_at <= NOW() - ($1::double precision * INTERVAL '1 second') \
                 RETURNING workspace_id, flow_id \
             ) SELECT DISTINCT workspace_id, flow_id FROM removed",
        )
        .bind(PRESENCE_TTL_SECS)
        .fetch_all(&self.pool)
        .await?;
        let mut updates = Vec::with_capacity(changed.len());
        for (workspace_id, flow_id) in changed {
            let (Ok(workspace_id), Ok(flow_id)) =
                (Uuid::parse_str(&workspace_id), Uuid::parse_str(&flow_id))
            else {
                continue;
            };
            updates.push(self.list_presence(workspace_id, flow_id).await?);
        }
        Ok(updates)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::OnceCell;
    use z8run_core::flow::Flow;
    use z8run_storage::postgres::PgStorage;
    use z8run_storage::repository::{
        personal_workspace_id, FlowRepository, HookRoute, UserRecord, UserRepository,
    };

    static RESET: OnceCell<()> = OnceCell::const_new();

    async fn test_storage() -> Option<PgStorage> {
        let url = std::env::var("Z8_TEST_POSTGRES_URL").ok()?;
        let database = url
            .rsplit('/')
            .next()
            .unwrap_or("")
            .split('?')
            .next()
            .unwrap_or("");
        assert!(
            database.contains("test"),
            "refusing to wipe '{database}': test database name required"
        );
        RESET
            .get_or_init(|| async {
                let pool = sqlx::PgPool::connect(&url)
                    .await
                    .expect("connect test postgres");
                sqlx::raw_sql("DROP SCHEMA public CASCADE; CREATE SCHEMA public;")
                    .execute(&pool)
                    .await
                    .expect("reset test schema");
                PgStorage::new(&url)
                    .await
                    .expect("connect storage")
                    .migrate()
                    .await
                    .expect("migrate");
            })
            .await;
        Some(PgStorage::new(&url).await.expect("connect test postgres"))
    }

    #[tokio::test]
    async fn replica_safety_shares_hook_slots_presence_and_notifications() {
        let Some(pg) = test_storage().await else {
            eprintln!("skipped: Z8_TEST_POSTGRES_URL is not set");
            return;
        };
        let owner_id = Uuid::now_v7();
        pg.create_user(&UserRecord {
            id: owner_id,
            email: format!("{owner_id}@example.test"),
            username: format!("user-{}", owner_id.simple()),
            password_hash: "x".into(),
            roles: vec!["user".into()],
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        })
        .await
        .unwrap();
        let workspace_id = personal_workspace_id(owner_id);
        let flow = Flow::new("replica safety");
        pg.save_flow_in_workspace(workspace_id, &flow, Some(owner_id))
            .await
            .unwrap();
        pg.deploy_flow_in_workspace(
            workspace_id,
            flow.id,
            Some(owner_id),
            &flow,
            &[HookRoute {
                method: "POST".into(),
                path: "/".into(),
                node_id: "trigger".into(),
                node_type: "webhook-trigger".into(),
            }],
        )
        .await
        .unwrap();

        let instance_a = Uuid::now_v7();
        let instance_b = Uuid::now_v7();
        let a = PgClusterCoordinator::new(pg.pool().clone(), instance_a);
        let b = PgClusterCoordinator::new(pg.pool().clone(), instance_b);
        let mut notifications = b.subscribe();
        let ready = tokio::time::timeout(Duration::from_secs(5), notifications.recv())
            .await
            .expect("listener connected")
            .expect("initial presence resync");
        assert!(matches!(ready.payload, ClusterPayload::PresenceResync));

        let mut claims = Vec::new();
        for index in 0..11 {
            let coordinator = if index % 2 == 0 { a.clone() } else { b.clone() };
            let trace_id = Uuid::now_v7();
            claims.push(tokio::spawn(async move {
                let owner_id = coordinator.instance_id();
                let result = coordinator
                    .acquire_hook_slot(HookSlotRequest {
                        workspace_id,
                        flow_id: flow.id,
                        trace_id,
                        method: "POST",
                        path: "/",
                        node_id: "trigger",
                        max_concurrency: 10,
                        lease_seconds: 30,
                    })
                    .await;
                (coordinator, owner_id, trace_id, result)
            }));
        }
        let mut accepted = Vec::new();
        let mut rejected = 0;
        for claim in claims {
            let (coordinator, owner_id, trace_id, result) = claim.await.unwrap();
            match result.unwrap() {
                Some(true) => accepted.push((coordinator, owner_id, trace_id)),
                Some(false) => rejected += 1,
                None => panic!("deployed route must accept slot claims"),
            }
        }
        assert_eq!(accepted.len(), 10);
        assert_eq!(rejected, 1);

        b.request_hook_cancellation(flow.id).await.unwrap();
        let (_, _, trace_id) = accepted
            .iter()
            .find(|(_, owner_id, _)| *owner_id == instance_a)
            .expect("replica A owns one accepted slot");
        assert!(a.renew_hook_slot(flow.id, *trace_id, 30).await.unwrap());
        for (coordinator, _, trace_id) in accepted {
            coordinator
                .release_hook_slot(flow.id, trace_id)
                .await
                .unwrap();
        }

        let trace_b = Uuid::now_v7();
        assert_eq!(
            b.acquire_hook_slot(HookSlotRequest {
                workspace_id,
                flow_id: flow.id,
                trace_id: trace_b,
                method: "POST",
                path: "/",
                node_id: "trigger",
                max_concurrency: 10,
                lease_seconds: 30,
            })
            .await
            .unwrap(),
            Some(true)
        );
        assert!(!b.renew_hook_slot(flow.id, trace_b, 30).await.unwrap());
        b.release_hook_slot(flow.id, trace_b).await.unwrap();
        let connection_id = Uuid::now_v7();
        assert!(a
            .join_presence(workspace_id, flow.id, owner_id, connection_id)
            .await
            .unwrap()
            .is_some());
        let presence = b.list_presence(workspace_id, flow.id).await.unwrap();
        assert_eq!(presence.users.len(), 1);
        assert_eq!(presence.users[0].user_id, owner_id);
        b.leave_presence(workspace_id, flow.id, connection_id)
            .await
            .unwrap();

        let event = serde_json::json!({"type":"flow_started", "flow_id": flow.id});
        a.publish_engine_event(event.clone()).await.unwrap();
        let forwarded = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let notification = notifications.recv().await.unwrap();
                if notification.origin == instance_a
                    && matches!(&notification.payload, ClusterPayload::EngineEvent { .. })
                {
                    break notification;
                }
            }
        })
        .await
        .expect("event relayed to second coordinator");
        assert!(
            matches!(forwarded.payload, ClusterPayload::EngineEvent { event: value } if value == event)
        );
    }
}
