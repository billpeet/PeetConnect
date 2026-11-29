//! Who may use the relay, and who is connected to it.
//!
//! The relay admits registered devices only, so it never becomes an open relay. The allow-list
//! lives in memory: loaded from the database at start, updated on registration, and reloaded
//! every few seconds so the admin subcommands' changes take effect. A device connected to the
//! relay counts as online.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, RwLock};

use iroh_base::EndpointId;
use iroh_relay::server::{Access, AccessControl, ClientRequest, ConnectionId};

pub type Key = [u8; 32];

#[derive(Debug, Default)]
pub struct Registry {
    keys: RwLock<HashSet<Key>>,
    /// Open relay connections per device. One device can hold several briefly.
    connected: Mutex<HashMap<Key, usize>>,
}

impl Registry {
    /// Replaces the allow-list. Returns the keys that were dropped.
    pub fn replace(&self, keys: impl IntoIterator<Item = Key>) -> Vec<Key> {
        let new: HashSet<Key> = keys.into_iter().collect();
        let mut current = self.keys.write().expect("registry poisoned");
        let removed = current.difference(&new).copied().collect();
        *current = new;
        removed
    }

    pub fn add(&self, key: Key) {
        self.keys.write().expect("registry poisoned").insert(key);
    }

    pub fn is_registered(&self, key: &Key) -> bool {
        self.keys.read().expect("registry poisoned").contains(key)
    }

    pub fn is_connected(&self, key: &Key) -> bool {
        self.connected
            .lock()
            .expect("registry poisoned")
            .get(key)
            .is_some_and(|n| *n > 0)
    }

    pub fn len(&self) -> usize {
        self.keys.read().expect("registry poisoned").len()
    }
}

/// The relay's access control.
#[derive(Debug, Clone)]
pub struct Gate(pub Arc<Registry>);

impl AccessControl for Gate {
    #[allow(clippy::unused_async_trait_impl)] // the trait is async; the allow-list is in memory
    async fn on_connect(&self, request: &ClientRequest) -> Access {
        let key = *request.endpoint_id().as_bytes();
        if self.0.is_registered(&key) {
            *self
                .0
                .connected
                .lock()
                .expect("registry poisoned")
                .entry(key)
                .or_default() += 1;
            tracing::debug!(endpoint = %request.endpoint_id().fmt_short(), "relay client admitted");
            Access::Allow
        } else {
            // Debug only: a refused device retries with backoff, so this repeats.
            tracing::debug!(endpoint = %request.endpoint_id().fmt_short(), "relay client refused: not registered");
            Access::Deny {
                reason: Some("this device is not registered with the broker".into()),
            }
        }
    }

    fn on_disconnect(&self, endpoint_id: EndpointId, _connection_id: ConnectionId) {
        let key = *endpoint_id.as_bytes();
        let mut connected = self.0.connected.lock().expect("registry poisoned");
        if let Some(n) = connected.get_mut(&key) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                connected.remove(&key);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replace_reports_removals() {
        let registry = Registry::default();
        registry.add([1; 32]);
        registry.add([2; 32]);
        let removed = registry.replace([[2; 32], [3; 32]]);
        assert_eq!(removed, vec![[1; 32]]);
        assert!(registry.is_registered(&[3; 32]));
        assert!(!registry.is_registered(&[1; 32]));
        assert_eq!(registry.len(), 2);
    }
}
