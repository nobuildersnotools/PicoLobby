//! Caches for packets whose bytes depend only on the protocol version and the
//! (immutable) server configuration, such as registry data, tags, the command
//! tree and the lobby hotbar items. They are encoded once per key and then
//! emitted through [`crate::server::batch::Batch::chain_raw_packet_cache`].

use crate::server::packet_registry::{PacketRegistry, PacketRegistryEncodeError};
use minecraft_protocol::prelude::ProtocolVersion;
use net::raw_packet::RawPacket;
use std::collections::HashMap;
use std::fmt;
use std::hash::Hash;
use std::sync::{Arc, OnceLock, RwLock};

pub type CachedPackets = Arc<[RawPacket]>;
pub type CachedPacketsResult = Result<CachedPackets, String>;

/// A lazily-filled map where every key is initialised at most once, without
/// holding the map lock while the value is being built.
pub struct KeyedOnceCache<K, T> {
    cells: RwLock<HashMap<K, Arc<OnceLock<T>>>>,
}

impl<K, T> Default for KeyedOnceCache<K, T> {
    fn default() -> Self {
        Self {
            cells: RwLock::new(HashMap::new()),
        }
    }
}

impl<K, T> fmt::Debug for KeyedOnceCache<K, T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let len = self.cells.read().map_or(0, |cells| cells.len());
        f.debug_struct("KeyedOnceCache")
            .field("entries", &len)
            .finish()
    }
}

impl<K: Eq + Hash, T: Clone> KeyedOnceCache<K, T> {
    pub fn get_or_init<F>(&self, key: K, init: F) -> T
    where
        F: FnOnce() -> T,
    {
        self.cell(key).get_or_init(init).clone()
    }

    fn cell(&self, key: K) -> Arc<OnceLock<T>> {
        if let Some(cell) = self
            .cells
            .read()
            .ok()
            .and_then(|cells| cells.get(&key).cloned())
        {
            return cell;
        }
        let mut cells = match self.cells.write() {
            Ok(cells) => cells,
            Err(poisoned) => poisoned.into_inner(),
        };
        Arc::clone(cells.entry(key).or_default())
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.cells.read().map_or(0, |cells| cells.len())
    }
}

/// Per-version cache of encoded packets.
pub type VersionPacketCache = KeyedOnceCache<ProtocolVersion, CachedPacketsResult>;

impl VersionPacketCache {
    /// Returns the cached packets for `protocol_version`, encoding the output of
    /// `build` on first use.
    pub fn get_or_encode<I, F>(
        &self,
        protocol_version: ProtocolVersion,
        build: F,
    ) -> CachedPacketsResult
    where
        I: IntoIterator<Item = PacketRegistry>,
        F: FnOnce() -> Result<I, String>,
    {
        self.get_or_init(protocol_version, || {
            encode_packets(protocol_version, build()?)
        })
    }
}

/// Encodes `packets` for `protocol_version`, preserving their order.
pub fn encode_packets<I>(protocol_version: ProtocolVersion, packets: I) -> CachedPacketsResult
where
    I: IntoIterator<Item = PacketRegistry>,
{
    packets
        .into_iter()
        .map(|packet| {
            packet
                .encode_packet(protocol_version)
                .map_err(|err: PacketRegistryEncodeError| err.to_string())
        })
        .collect::<Result<Vec<_>, _>>()
        .map(Into::into)
}

#[cfg(test)]
mod tests {
    use super::*;
    use minecraft_packets::configuration::finish_configuration_packet::FinishConfigurationPacket;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn builds_each_version_once() {
        let cache = VersionPacketCache::default();
        let builds = AtomicUsize::new(0);
        let build = || {
            builds.fetch_add(1, Ordering::Relaxed);
            Ok(vec![PacketRegistry::FinishConfiguration(
                FinishConfigurationPacket {},
            )])
        };

        let first = cache.get_or_encode(ProtocolVersion::V1_21, build).unwrap();
        let second = cache.get_or_encode(ProtocolVersion::V1_21, build).unwrap();
        cache
            .get_or_encode(ProtocolVersion::V1_20_5, build)
            .unwrap();

        assert!(Arc::ptr_eq(&first, &second));
        assert_eq!(builds.load(Ordering::Relaxed), 2);
        assert_eq!(cache.len(), 2);
    }

    #[test]
    fn build_errors_are_cached() {
        let cache = VersionPacketCache::default();
        let result = cache.get_or_encode(ProtocolVersion::V1_21, || {
            Err::<Vec<PacketRegistry>, _>("boom".to_string())
        });
        assert_eq!(result.unwrap_err(), "boom");
    }
}
