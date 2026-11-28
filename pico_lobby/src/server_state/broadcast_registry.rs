//! Per-session lobby broadcast channels plus a pre-built fan-out snapshot.
//!
//! Movement is the hottest broadcast (every player, up to 20 times a second)
//! and goes to every visible player except the mover. Rather than collecting a
//! fresh recipient list and cloning a sender per recipient on each update, the
//! registry keeps the visible recipients already grouped by protocol version
//! behind an `Arc`. The snapshot is rebuilt only when membership or visibility
//! changes (join, leave, visibility toggle), so a movement broadcast just clones
//! one `Arc` and encodes each packet once per version.

use super::LobbySessionId;
use minecraft_protocol::prelude::ProtocolVersion;
use net::raw_packet::RawPacket;
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use tokio::sync::mpsc;

pub type LobbyBroadcastSender = mpsc::Sender<RawPacket>;

#[derive(Clone)]
pub struct LobbyBroadcastTarget {
    pub session_id: LobbySessionId,
    pub sender: LobbyBroadcastSender,
}

/// Visible recipients sharing one protocol version.
pub struct LobbyBroadcastBucket {
    pub protocol_version: ProtocolVersion,
    pub targets: Vec<LobbyBroadcastTarget>,
}

struct Entry {
    sender: LobbyBroadcastSender,
    protocol_version: ProtocolVersion,
    players_visible: bool,
}

pub struct LobbyBroadcastRegistry {
    entries: HashMap<LobbySessionId, Entry>,
    visible_buckets: Arc<[LobbyBroadcastBucket]>,
}

impl Default for LobbyBroadcastRegistry {
    fn default() -> Self {
        Self {
            entries: HashMap::new(),
            visible_buckets: Arc::from(Vec::new()),
        }
    }
}

impl LobbyBroadcastRegistry {
    pub fn insert(
        &mut self,
        session_id: LobbySessionId,
        sender: LobbyBroadcastSender,
        protocol_version: ProtocolVersion,
        players_visible: bool,
    ) {
        self.entries.insert(
            session_id,
            Entry {
                sender,
                protocol_version,
                players_visible,
            },
        );
        self.rebuild();
    }

    pub fn remove(&mut self, session_id: LobbySessionId) {
        if self.entries.remove(&session_id).is_some() {
            self.rebuild();
        }
    }

    pub fn set_players_visible(&mut self, session_id: LobbySessionId, players_visible: bool) {
        if let Some(entry) = self.entries.get_mut(&session_id)
            && entry.players_visible != players_visible
        {
            entry.players_visible = players_visible;
            self.rebuild();
        }
    }

    pub fn sender(&self, session_id: LobbySessionId) -> Option<&LobbyBroadcastSender> {
        self.entries.get(&session_id).map(|entry| &entry.sender)
    }

    /// Recipients that currently see other players, grouped by version.
    pub fn visible_buckets(&self) -> Arc<[LobbyBroadcastBucket]> {
        Arc::clone(&self.visible_buckets)
    }

    fn rebuild(&mut self) {
        let mut buckets: BTreeMap<ProtocolVersion, Vec<LobbyBroadcastTarget>> = BTreeMap::new();
        for (session_id, entry) in &self.entries {
            if entry.players_visible {
                buckets
                    .entry(entry.protocol_version)
                    .or_default()
                    .push(LobbyBroadcastTarget {
                        session_id: *session_id,
                        sender: entry.sender.clone(),
                    });
            }
        }
        self.visible_buckets = buckets
            .into_iter()
            .map(|(protocol_version, targets)| LobbyBroadcastBucket {
                protocol_version,
                targets,
            })
            .collect();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sender() -> LobbyBroadcastSender {
        mpsc::channel(1).0
    }

    fn snapshot(registry: &LobbyBroadcastRegistry) -> Vec<(ProtocolVersion, Vec<u64>)> {
        registry
            .visible_buckets()
            .iter()
            .map(|bucket| {
                let mut ids = bucket
                    .targets
                    .iter()
                    .map(|target| target.session_id.get())
                    .collect::<Vec<_>>();
                ids.sort_unstable();
                (bucket.protocol_version, ids)
            })
            .collect()
    }

    #[test]
    fn snapshot_groups_visible_sessions_by_version() {
        let mut registry = LobbyBroadcastRegistry::default();
        registry.insert(
            LobbySessionId::new(1),
            sender(),
            ProtocolVersion::V1_8,
            true,
        );
        registry.insert(
            LobbySessionId::new(2),
            sender(),
            ProtocolVersion::V1_8,
            true,
        );
        registry.insert(
            LobbySessionId::new(3),
            sender(),
            ProtocolVersion::V1_21,
            true,
        );
        registry.insert(
            LobbySessionId::new(4),
            sender(),
            ProtocolVersion::V1_21,
            false,
        );

        assert_eq!(
            snapshot(&registry),
            vec![
                (ProtocolVersion::V1_8, vec![1, 2]),
                (ProtocolVersion::V1_21, vec![3]),
            ]
        );
    }

    #[test]
    fn snapshot_tracks_visibility_and_removal() {
        let mut registry = LobbyBroadcastRegistry::default();
        registry.insert(
            LobbySessionId::new(1),
            sender(),
            ProtocolVersion::V1_8,
            true,
        );
        registry.insert(
            LobbySessionId::new(2),
            sender(),
            ProtocolVersion::V1_8,
            true,
        );

        registry.set_players_visible(LobbySessionId::new(1), false);
        assert_eq!(snapshot(&registry), vec![(ProtocolVersion::V1_8, vec![2])]);

        registry.set_players_visible(LobbySessionId::new(1), true);
        registry.remove(LobbySessionId::new(2));
        assert_eq!(snapshot(&registry), vec![(ProtocolVersion::V1_8, vec![1])]);
        assert!(registry.sender(LobbySessionId::new(2)).is_none());
    }
}
