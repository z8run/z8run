use std::{
    collections::{HashMap, HashSet},
    sync::Mutex,
};

use tokio::sync::broadcast;
use uuid::Uuid;

const CHANNEL_CAPACITY: usize = 256;

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub(crate) struct PresenceUser {
    pub user_id: Uuid,
    pub username: String,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub(crate) struct PresenceUpdate {
    pub flow_id: Uuid,
    pub workspace_id: Uuid,
    pub users: Vec<PresenceUser>,
}

struct PresenceEntry {
    workspace_id: Uuid,
    user: PresenceUser,
}

pub(crate) struct PresenceHub {
    inner: Mutex<HashMap<Uuid, HashMap<Uuid, PresenceEntry>>>,
    tx: broadcast::Sender<PresenceUpdate>,
}

impl PresenceHub {
    pub(crate) fn new() -> Self {
        let (tx, _) = broadcast::channel(CHANNEL_CAPACITY);
        Self {
            inner: Mutex::new(HashMap::new()),
            tx,
        }
    }

    pub(crate) fn subscribe(&self) -> broadcast::Receiver<PresenceUpdate> {
        self.tx.subscribe()
    }

    pub(crate) fn publisher(&self) -> broadcast::Sender<PresenceUpdate> {
        self.tx.clone()
    }

    pub(crate) fn publish(&self, update: PresenceUpdate) {
        let _ = self.tx.send(update);
    }

    pub(crate) fn join(
        &self,
        conn_id: Uuid,
        flow_id: Uuid,
        workspace_id: Uuid,
        user: PresenceUser,
    ) -> PresenceUpdate {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let connections = inner.entry(flow_id).or_default();
        connections.insert(conn_id, PresenceEntry { workspace_id, user });
        let update = Self::update(flow_id, workspace_id, connections);
        let _ = self.tx.send(update.clone());
        update
    }

    pub(crate) fn leave(&self, conn_id: Uuid, flow_id: Uuid) -> Option<PresenceUpdate> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let connections = inner.get_mut(&flow_id)?;
        let entry = connections.remove(&conn_id)?;
        let update = Self::update(flow_id, entry.workspace_id, connections);
        let empty = connections.is_empty();
        if empty {
            inner.remove(&flow_id);
        }
        let _ = self.tx.send(update.clone());
        Some(update)
    }

    pub(crate) fn leave_all(&self, conn_id: Uuid) -> Vec<PresenceUpdate> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut updates = Vec::with_capacity(inner.len());
        inner.retain(|flow_id, connections| {
            if let Some(entry) = connections.remove(&conn_id) {
                let update = Self::update(*flow_id, entry.workspace_id, connections);
                let _ = self.tx.send(update.clone());
                updates.push(update);
            }
            !connections.is_empty()
        });
        updates
    }

    fn update(
        flow_id: Uuid,
        workspace_id: Uuid,
        connections: &HashMap<Uuid, PresenceEntry>,
    ) -> PresenceUpdate {
        let mut seen = HashSet::with_capacity(connections.len());
        let mut users = Vec::with_capacity(connections.len());
        for entry in connections.values() {
            if seen.insert(entry.user.user_id) {
                users.push(entry.user.clone());
            }
        }
        users.sort_by(|a, b| a.username.cmp(&b.username).then(a.user_id.cmp(&b.user_id)));
        PresenceUpdate {
            flow_id,
            workspace_id,
            users,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user(user_id: u128, username: &str) -> PresenceUser {
        PresenceUser {
            user_id: Uuid::from_u128(user_id),
            username: username.to_string(),
        }
    }

    #[test]
    fn joins_deduplicate_users_and_sort_names() {
        let hub = PresenceHub::new();
        let flow_id = Uuid::now_v7();
        let workspace_id = Uuid::now_v7();
        let first = Uuid::now_v7();
        let second = Uuid::now_v7();

        hub.join(first, flow_id, workspace_id, user(1, "zoe"));
        let update = hub.join(second, flow_id, workspace_id, user(1, "zoe"));
        assert_eq!(update.users, vec![user(1, "zoe")]);

        let update = hub.join(Uuid::now_v7(), flow_id, workspace_id, user(2, "alice"));
        assert_eq!(update.users, vec![user(2, "alice"), user(1, "zoe")]);
    }

    #[test]
    fn leave_all_removes_a_connection_from_every_flow() {
        let hub = PresenceHub::new();
        let workspace_id = Uuid::now_v7();
        let conn_id = Uuid::now_v7();
        let user = user(1, "alice");
        let flow_a = Uuid::now_v7();
        let flow_b = Uuid::now_v7();

        hub.join(conn_id, flow_a, workspace_id, user.clone());
        hub.join(conn_id, flow_b, workspace_id, user);
        let mut updates = hub.leave_all(conn_id);
        updates.sort_by_key(|update| update.flow_id);

        assert_eq!(updates.len(), 2);
        assert!(updates.iter().all(|update| update.users.is_empty()));
        assert!(hub.leave_all(conn_id).is_empty());
    }
}
