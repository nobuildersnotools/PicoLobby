use crate::server::packet_registry::{PacketRegistry, PacketRegistryEncodeError};
use minecraft_protocol::prelude::{Dimension, ProtocolVersion};
use net::raw_packet::RawPacket;
use pico_registries::registry_provider::DimensionInfo;
use std::borrow::Borrow;
use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::{Arc, Mutex, OnceLock, RwLock};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ChunkPacketCacheKey {
    hash: u64,
    protocol_version: ProtocolVersion,
    view_distance: i32,
    center_chunk: (i32, i32),
    dimension: i8,
    biome_id: i32,
    dimension_height: i32,
    dimension_min_y: i32,
    dimension_protocol_id: u32,
    dimension_registry_key: String,
}

impl ChunkPacketCacheKey {
    pub fn new(
        protocol_version: ProtocolVersion,
        view_distance: i32,
        center_chunk: (i32, i32),
        dimension: Dimension,
        biome_id: i32,
        dimension_info: &DimensionInfo,
    ) -> Self {
        let dimension = dimension.legacy_i8();
        let dimension_registry_key = dimension_info.registry_key.to_string();
        let hash = chunk_packet_cache_key_hash(
            protocol_version,
            view_distance,
            center_chunk,
            dimension,
            biome_id,
            dimension_info,
            &dimension_registry_key,
        );

        Self {
            hash,
            protocol_version,
            view_distance,
            center_chunk,
            dimension,
            biome_id,
            dimension_height: dimension_info.height,
            dimension_min_y: dimension_info.min_y,
            dimension_protocol_id: dimension_info.protocol_id,
            dimension_registry_key,
        }
    }
}

impl Hash for ChunkPacketCacheKey {
    fn hash<H: Hasher>(&self, state: &mut H) {
        state.write_u64(self.hash);
    }
}

fn chunk_packet_cache_key_hash(
    protocol_version: ProtocolVersion,
    view_distance: i32,
    center_chunk: (i32, i32),
    dimension: i8,
    biome_id: i32,
    dimension_info: &DimensionInfo,
    dimension_registry_key: &str,
) -> u64 {
    let mut hasher = DefaultHasher::new();
    protocol_version.hash(&mut hasher);
    view_distance.hash(&mut hasher);
    center_chunk.hash(&mut hasher);
    dimension.hash(&mut hasher);
    biome_id.hash(&mut hasher);
    dimension_info.height.hash(&mut hasher);
    dimension_info.min_y.hash(&mut hasher);
    dimension_info.protocol_id.hash(&mut hasher);
    dimension_registry_key.hash(&mut hasher);
    hasher.finish()
}

type CachedChunkPackets = Arc<[RawPacket]>;
type CacheCell = OnceLock<Result<CachedChunkPackets, String>>;

/// A cached packet compared and hashed by its encoded bytes, so identical
/// packets from different cache entries share one allocation.
///
/// Entries are never evicted, so the intern table holds strong references:
/// everything it keeps alive is also referenced by some cache entry.
struct InternedPacket(RawPacket);

impl PartialEq for InternedPacket {
    fn eq(&self, other: &Self) -> bool {
        self.0.bytes() == other.0.bytes()
    }
}

impl Eq for InternedPacket {}

impl Hash for InternedPacket {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.0.bytes().hash(state);
    }
}

impl Borrow<[u8]> for InternedPacket {
    fn borrow(&self) -> &[u8] {
        self.0.bytes()
    }
}

#[derive(Default)]
pub struct ChunkPacketCache {
    packets: RwLock<HashMap<ChunkPacketCacheKey, Arc<CacheCell>>>,
    /// Packets that encode to the same bytes are stored once. Different view
    /// distances / spawn chunks of one version share most chunks, and versions
    /// with the same packet id and layout produce identical packets.
    interned: Mutex<HashSet<InternedPacket>>,
}

impl ChunkPacketCache {
    /// Returns the encoded packets for `key`, building them with
    /// `build_packets` on first use.
    ///
    /// Building a large view distance takes a while. When called on a
    /// multi-threaded Tokio runtime, the build (and any wait for another
    /// connection building the same key) runs via `block_in_place`, so the
    /// worker's other tasks move to another thread instead of stalling.
    pub fn get_or_encode<I, F>(
        &self,
        key: ChunkPacketCacheKey,
        protocol_version: ProtocolVersion,
        build_packets: F,
    ) -> Result<CachedChunkPackets, String>
    where
        I: IntoIterator<Item = PacketRegistry>,
        F: FnOnce() -> I,
    {
        let cell = self.get_or_create_cell(key);
        let result = cell.get().map_or_else(
            || {
                run_blocking(|| {
                    cell.get_or_init(|| {
                        encode_packets(protocol_version, build_packets())
                            .map(|packets| self.intern(packets))
                    })
                })
            },
            |result| result,
        );
        match result {
            Ok(packets) => Ok(Arc::clone(packets)),
            Err(err) => Err(err.clone()),
        }
    }

    #[allow(dead_code)]
    pub fn get_cached(
        &self,
        key: &ChunkPacketCacheKey,
    ) -> Option<Result<CachedChunkPackets, String>> {
        let cell = self
            .packets
            .read()
            .ok()
            .and_then(|cache| cache.get(key).cloned())?;

        cell.get().map(|result| match result {
            Ok(packets) => Ok(Arc::clone(packets)),
            Err(err) => Err(err.clone()),
        })
    }

    /// Total bytes held by the cache's unique packets.
    #[allow(dead_code)]
    pub fn resident_bytes(&self) -> usize {
        lock(&self.interned)
            .iter()
            .map(|packet| packet.0.size())
            .sum()
    }

    fn get_or_create_cell(&self, key: ChunkPacketCacheKey) -> Arc<CacheCell> {
        if let Some(cell) = self
            .packets
            .read()
            .ok()
            .and_then(|cache| cache.get(&key).cloned())
        {
            return cell;
        }

        let mut cache = match self.packets.write() {
            Ok(cache) => cache,
            Err(poisoned) => poisoned.into_inner(),
        };
        Arc::clone(cache.entry(key).or_default())
    }

    fn intern(&self, packets: Vec<RawPacket>) -> CachedChunkPackets {
        let mut interned = lock(&self.interned);
        packets
            .into_iter()
            .map(|packet| {
                let existing = interned.get(packet.bytes()).map(|entry| entry.0.clone());
                existing.unwrap_or_else(|| {
                    interned.insert(InternedPacket(packet.clone()));
                    packet
                })
            })
            .collect()
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.packets.read().map_or(0, |cache| cache.len())
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Runs `f`, telling a multi-threaded Tokio runtime that this thread is about
/// to block. Outside a runtime, or on a current-thread runtime (where
/// `block_in_place` is unavailable), `f` simply runs inline.
fn run_blocking<R>(f: impl FnOnce() -> R) -> R {
    match tokio::runtime::Handle::try_current() {
        Ok(handle) if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(f)
        }
        _ => f(),
    }
}

fn encode_packets<I>(
    protocol_version: ProtocolVersion,
    packets: I,
) -> Result<Vec<RawPacket>, String>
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
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::handlers::play::send_chunks_circularly::CircularChunkPacketIterator;
    use pico_registries::Identifier;

    fn dimension_info() -> DimensionInfo {
        DimensionInfo {
            height: 256,
            min_y: 0,
            protocol_id: 0,
            registry_key: Identifier::vanilla_unchecked("overworld"),
        }
    }

    fn key(protocol_version: ProtocolVersion) -> ChunkPacketCacheKey {
        ChunkPacketCacheKey::new(
            protocol_version,
            0,
            (0, 0),
            Dimension::Overworld,
            1,
            &dimension_info(),
        )
    }

    fn iterator(protocol_version: ProtocolVersion) -> CircularChunkPacketIterator {
        CircularChunkPacketIterator::new(
            (0, 0),
            0,
            None,
            1,
            &dimension_info(),
            true,
            protocol_version,
        )
    }

    #[test]
    fn cache_matches_uncached_packet_order() {
        let cache = ChunkPacketCache::default();
        let protocol_version = ProtocolVersion::V1_20_5;

        let cached = cache
            .get_or_encode(key(protocol_version), protocol_version, || {
                iterator(protocol_version)
            })
            .unwrap();
        let uncached = encode_packets(protocol_version, iterator(protocol_version)).unwrap();

        assert_eq!(cached.len(), uncached.len());
        assert_eq!(
            cached.iter().map(RawPacket::bytes).collect::<Vec<&[u8]>>(),
            uncached
                .iter()
                .map(RawPacket::bytes)
                .collect::<Vec<&[u8]>>()
        );
    }

    #[test]
    fn v1_17_cache_includes_legacy_light_update_packet() {
        let cache = ChunkPacketCache::default();
        let protocol_version = ProtocolVersion::V1_17;

        let cached = cache
            .get_or_encode(key(protocol_version), protocol_version, || {
                iterator(protocol_version)
            })
            .unwrap();

        assert_eq!(cached.len(), 2);
    }

    #[test]
    fn protocol_versions_do_not_share_cached_packets() {
        let cache = ChunkPacketCache::default();

        let v1_20_5 = cache
            .get_or_encode(
                key(ProtocolVersion::V1_20_5),
                ProtocolVersion::V1_20_5,
                || iterator(ProtocolVersion::V1_20_5),
            )
            .unwrap();
        let v1_19 = cache
            .get_or_encode(key(ProtocolVersion::V1_19), ProtocolVersion::V1_19, || {
                iterator(ProtocolVersion::V1_19)
            })
            .unwrap();

        assert_eq!(cache.len(), 2);
        assert_ne!(v1_20_5[0].bytes(), v1_19[0].bytes());
    }

    fn key_with_view_distance(
        protocol_version: ProtocolVersion,
        view_distance: i32,
    ) -> ChunkPacketCacheKey {
        ChunkPacketCacheKey::new(
            protocol_version,
            view_distance,
            (0, 0),
            Dimension::Overworld,
            1,
            &dimension_info(),
        )
    }

    #[test]
    fn identical_packets_share_storage_across_entries() {
        let cache = ChunkPacketCache::default();
        let protocol_version = ProtocolVersion::V1_20_5;
        let encode = |view_distance| {
            cache
                .get_or_encode(
                    key_with_view_distance(protocol_version, view_distance),
                    protocol_version,
                    || {
                        CircularChunkPacketIterator::new(
                            (0, 0),
                            view_distance,
                            None,
                            1,
                            &dimension_info(),
                            true,
                            protocol_version,
                        )
                    },
                )
                .unwrap()
        };

        let near = encode(0);
        let far = encode(1);

        assert_eq!(cache.len(), 2);
        // The spiral starts at the center chunk for both view distances.
        assert_eq!(near[0].bytes(), far[0].bytes());
        assert_eq!(near[0].bytes().as_ptr(), far[0].bytes().as_ptr());
        let unique: usize = far.iter().map(RawPacket::size).sum();
        assert_eq!(cache.resident_bytes(), unique);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn builds_on_a_multi_threaded_runtime() {
        let cache = ChunkPacketCache::default();
        let protocol_version = ProtocolVersion::V1_20_5;

        let packets = cache
            .get_or_encode(key(protocol_version), protocol_version, || {
                iterator(protocol_version)
            })
            .unwrap();

        assert_eq!(packets.len(), 1);
    }
}
