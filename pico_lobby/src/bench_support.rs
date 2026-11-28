use crate::configuration::config::Config;
use crate::configuration::lobby::{LobbyNpcConfig, LobbyServerEntry};
use crate::handlers::play::send_chunks_circularly::CircularChunkPacketIterator;
use crate::server::batch::{Batch, OutboundPacket};
use crate::server::chunk_packet_cache::{ChunkPacketCache, ChunkPacketCacheKey};
use crate::server::lobby_chat::{
    chat_component_for_plan, escape_minimessage_text, private_message_packets_for_plan,
};
use crate::server::lobby_visibility::movement_visibility_packets_inline;
use crate::server::packet_registry::PacketRegistry;
use crate::server_state::{
    EntityId, LobbyChatPlan, LobbyPosition, LobbyPrivateMessagePlan, LobbyRecipient, LobbySession,
    LobbySessionId, LobbyState,
};
use futures::StreamExt;
use minecraft_packets::play::move_entity_packet::{MoveEntityPosPacket, RelativeMoveDelta};
use minecraft_packets::play::remove_entities_packet::RemoveEntitiesPacket;
use minecraft_packets::play::scoreboard_packets::{
    SetDisplayObjectivePacket, SetObjectivePacket, SetPlayerTeamPacket, SetScorePacket,
};
use minecraft_packets::play::set_container_slot_packet::SetContainerSlotPacket;
use minecraft_packets::play::system_chat_message_packet::SystemChatMessagePacket;
use minecraft_packets::play::{LobbySlot, VoidChunkContext};
use minecraft_protocol::prelude::{Dimension, ProtocolVersion, State, Uuid};
use net::raw_packet::RawPacket;
use pico_nbt::{IndexMap, Value};
use pico_precomputed_registries::PrecomputedRegistries;
use pico_registries::Identifier;
use pico_registries::registry_provider::{
    Dimension as RegistryDimension, DimensionInfo, RegistryProvider,
};
use pico_structures::prelude::{Schematic, World};
use pico_text_component::prelude::{Component, parse_mini_message};
use std::sync::{Arc, LazyLock};

#[derive(Copy, Clone)]
pub enum BenchProtocol {
    Legacy,
    LightUpdate,
    Modern,
    Latest,
}

impl BenchProtocol {
    const fn version(self) -> ProtocolVersion {
        match self {
            Self::Legacy => ProtocolVersion::V1_8,
            Self::LightUpdate => ProtocolVersion::V1_17,
            Self::Modern => ProtocolVersion::V1_20_5,
            Self::Latest => ProtocolVersion::V26_1,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Legacy => "v1_8",
            Self::LightUpdate => "v1_17",
            Self::Modern => "v1_20_5",
            Self::Latest => "v26_1",
        }
    }
}

pub const PROTOCOLS: [BenchProtocol; 4] = [
    BenchProtocol::Legacy,
    BenchProtocol::LightUpdate,
    BenchProtocol::Modern,
    BenchProtocol::Latest,
];

pub const VIEW_DISTANCES: [i32; 3] = [0, 2, 4];

pub struct HotChunkCache {
    cache: ChunkPacketCache,
    key: ChunkPacketCacheKey,
    version: ProtocolVersion,
    view_distance: i32,
}

impl HotChunkCache {
    pub fn new(protocol: BenchProtocol, view_distance: i32) -> Self {
        let version = protocol.version();
        let cache = ChunkPacketCache::default();
        let key = chunk_cache_key(version, view_distance);
        let _ = cache
            .get_or_encode(key.clone(), version, || {
                chunk_iterator(version, view_distance)
            })
            .expect("warm chunk cache");
        Self {
            cache,
            key,
            version,
            view_distance,
        }
    }

    pub fn get(&self) -> usize {
        let packets = match self.cache.get_cached(&self.key) {
            Some(packets) => packets.expect("read hot chunk cache"),
            None => self
                .cache
                .get_or_encode(self.key.clone(), self.version, || {
                    chunk_iterator(self.version, self.view_distance)
                })
                .expect("read hot chunk cache"),
        };
        cached_packet_bytes(&packets)
    }
}

pub fn collect_chunk_packets(protocol: BenchProtocol, view_distance: i32) -> usize {
    chunk_iterator(protocol.version(), view_distance).count()
}

pub fn encode_chunk_packets(protocol: BenchProtocol, view_distance: i32) -> usize {
    let version = protocol.version();
    chunk_iterator(version, view_distance)
        .map(|packet| {
            packet
                .encode_packet(version)
                .expect("encode chunk packet")
                .size()
        })
        .sum()
}

pub fn chunk_cache_cold(protocol: BenchProtocol, view_distance: i32) -> usize {
    let version = protocol.version();
    let cache = ChunkPacketCache::default();
    let packets = cache
        .get_or_encode(chunk_cache_key(version, view_distance), version, || {
            chunk_iterator(version, view_distance)
        })
        .expect("encode cold chunk cache");
    cached_packet_bytes(&packets)
}

pub fn chunk_cache_hot(protocol: BenchProtocol, view_distance: i32) -> usize {
    HotChunkCache::new(protocol, view_distance).get()
}

pub struct LobbyMovementPlanFixture {
    state: LobbyState,
    entity_id: EntityId,
    step: u32,
}

impl LobbyMovementPlanFixture {
    pub fn new(player_count: usize) -> Self {
        let mut state = LobbyState::new();
        let mut entity_id = EntityId::new(0);
        for index in 0..player_count {
            let session = state.insert(LobbySession::new(
                Uuid::from_u128((index as u128) + 1),
                format!("Player{index}"),
                None,
                ProtocolVersion::V1_20_5,
                LobbyPosition::new(index as f64, 64.0, 0.0, 0.0, 0.0),
            ));
            if index == 0 {
                entity_id = session.entity_id;
            }
        }
        Self {
            state,
            entity_id,
            step: 0,
        }
    }

    pub fn next_plan(&mut self) -> usize {
        self.step = self.step.wrapping_add(1);
        self.state
            .update_position_with_movement_plan(
                self.entity_id,
                LobbyPosition::new(f64::from(self.step), 64.0, 0.0, 0.0, 0.0),
            )
            .map_or(0, |plan| usize::from(plan.absolute_sync))
    }
}

pub fn movement_visibility_inline() -> usize {
    movement_visibility_packets_inline(
        ProtocolVersion::V1_20_5,
        EntityId::new(300),
        LobbyPosition::new(0.0, 64.0, 0.0, 0.0, 0.0),
        LobbyPosition::new(0.25, 64.0, 0.0, 15.0, 0.0),
    )
    .into_iter()
    .count()
}

pub fn movement_visibility_allocating() -> usize {
    movement_visibility_packets_inline(
        ProtocolVersion::V1_20_5,
        EntityId::new(300),
        LobbyPosition::new(0.0, 64.0, 0.0, 0.0, 0.0),
        LobbyPosition::new(0.25, 64.0, 0.0, 15.0, 0.0),
    )
    .into_iter()
    .collect::<Vec<_>>()
    .len()
}

pub async fn drain_mixed_batch() -> usize {
    let mut batch = Batch::with_capacity(4);
    batch.push_item(chat_packet("direct"));
    batch.queue(movement_packet);
    batch.queue_async(|| async { scoreboard_packet() });
    batch.chain_iter([selector_slot_packet(), chunk_packet()]);

    drain_batch(batch).await
}

pub async fn drain_raw_cache_batch() -> usize {
    let mut batch = Batch::with_capacity(1);
    batch.chain_raw_packet_cache(Arc::clone(&RAW_CACHE_BATCH_PACKETS));

    drain_batch(batch).await
}

pub fn encode_representative_packets(protocol: BenchProtocol) -> usize {
    let version = protocol.version();
    representative_packets(protocol)
        .iter()
        .map(|packet| packet.encode_packet(version).expect("encode packet").size())
        .sum()
}

pub fn decode_representative_packets() -> usize {
    decode_fixtures()
        .iter()
        .map(|(version, raw_packet)| {
            let packet = PacketRegistry::decode_packet_ref(*version, State::Play, raw_packet)
                .expect("decode");
            decoded_packet_weight(packet)
        })
        .sum()
}

pub fn format_lobby_chat() -> usize {
    chat_component_for_plan(&chat_plan()).to_json().len()
}

pub fn private_message_packets() -> usize {
    private_message_packets_for_plan(&private_message_plan()).len()
}

pub fn escape_minimessage() -> usize {
    escape_minimessage_text("<red>Alice & Bob</red> > lobby").len()
}

pub fn component_json() -> usize {
    component_fixture().to_json().len()
}

pub fn component_nbt() -> usize {
    component_fixture().to_nbt().id() as usize
}

pub fn component_nbt_encode() -> usize {
    use minecraft_protocol::prelude::{BinaryWriter, EncodePacket};
    let mut writer = BinaryWriter::with_capacity(256);
    COMPONENT_FIXTURE
        .encode(&mut writer, ProtocolVersion::V26_3)
        .expect("encode component");
    writer.len()
}

static COMPONENT_FIXTURE: LazyLock<Component> = LazyLock::new(component_fixture);

pub fn component_legacy() -> usize {
    component_fixture().to_legacy_text().len()
}

// Pre-computed fixture data — initialized once, reused every bench iteration.
static NBT_FIXTURE: LazyLock<Value> = LazyLock::new(nbt_fixture);
static NBT_FIXTURE_BYTES: LazyLock<Vec<u8>> = LazyLock::new(|| {
    let mut buf = Vec::with_capacity(NBT_ENCODE_CAP);
    pico_nbt::to_writer_value(&mut buf, &NBT_FIXTURE, Some("root")).expect("encode nbt fixture");
    buf
});
static DEFAULT_CONFIG_TOML: LazyLock<String> =
    LazyLock::new(|| toml::to_string_pretty(&Config::default()).expect("serialize default config"));
static LOBBY_HEAVY_CONFIG_TOML: LazyLock<String> = LazyLock::new(lobby_heavy_config_toml);

// Generous capacity so the encoding Vec never reallocates (samples LongArray alone is ~516 bytes).
const NBT_ENCODE_CAP: usize = 1024;

pub fn nbt_to_bytes() -> usize {
    let mut buf = Vec::with_capacity(NBT_ENCODE_CAP);
    pico_nbt::to_writer_value(&mut buf, &NBT_FIXTURE, Some("root")).expect("encode nbt");
    buf.len()
}

pub fn nbt_from_slice() -> usize {
    let (name, value) = pico_nbt::from_slice(&NBT_FIXTURE_BYTES).expect("decode nbt");
    name.len() + value.id() as usize
}

pub fn default_config_parse() -> usize {
    let config: Config = toml::from_str(&DEFAULT_CONFIG_TOML).expect("parse default config");
    config.lobby.servers.len()
}

pub fn lobby_heavy_config_parse() -> usize {
    let config: Config =
        toml::from_str(&LOBBY_HEAVY_CONFIG_TOML).expect("parse lobby-heavy config");
    config.lobby.servers.len() + config.lobby.npcs.len()
}

fn chunk_iterator(version: ProtocolVersion, view_distance: i32) -> CircularChunkPacketIterator {
    CircularChunkPacketIterator::new(
        (0, 0),
        view_distance,
        None,
        1,
        &dimension_info(),
        true,
        version,
    )
}

fn chunk_cache_key(version: ProtocolVersion, view_distance: i32) -> ChunkPacketCacheKey {
    ChunkPacketCacheKey::new(
        version,
        view_distance,
        (0, 0),
        Dimension::Overworld,
        1,
        &dimension_info(),
    )
}

fn dimension_info() -> DimensionInfo {
    DimensionInfo {
        height: 256,
        min_y: 0,
        protocol_id: 0,
        registry_key: Identifier::vanilla_unchecked("overworld"),
    }
}

fn cached_packet_bytes(packets: &Arc<[RawPacket]>) -> usize {
    packets.iter().map(RawPacket::size).sum()
}

async fn drain_batch(batch: Batch<PacketRegistry>) -> usize {
    let mut stream = batch.into_outbound_stream();
    let mut total = 0;
    while let Some(packet) = stream.next().await {
        total += match packet {
            OutboundPacket::Registry(packet) => registry_packet_weight(&packet),
            OutboundPacket::Raw(packet) => packet.size(),
        };
    }
    total
}

fn registry_packet_weight(_packet: &PacketRegistry) -> usize {
    1
}

static RAW_CACHE_BATCH_PACKETS: LazyLock<Arc<[RawPacket]>> = LazyLock::new(|| {
    let version = ProtocolVersion::V1_20_5;
    let cache = ChunkPacketCache::default();
    cache
        .get_or_encode(chunk_cache_key(version, 2), version, || {
            chunk_iterator(version, 2)
        })
        .expect("build raw packet cache")
});

static REPRESENTATIVE_LEGACY_PACKETS: LazyLock<Vec<PacketRegistry>> =
    LazyLock::new(|| build_representative_packets(ProtocolVersion::V1_8));
static REPRESENTATIVE_LIGHT_PACKETS: LazyLock<Vec<PacketRegistry>> =
    LazyLock::new(|| build_representative_packets(ProtocolVersion::V1_17));
static REPRESENTATIVE_MODERN_PACKETS: LazyLock<Vec<PacketRegistry>> =
    LazyLock::new(|| build_representative_packets(ProtocolVersion::V1_20_5));
static REPRESENTATIVE_LATEST_PACKETS: LazyLock<Vec<PacketRegistry>> =
    LazyLock::new(|| build_representative_packets(ProtocolVersion::V26_1));

fn representative_packets(protocol: BenchProtocol) -> &'static [PacketRegistry] {
    match protocol {
        BenchProtocol::Legacy => &REPRESENTATIVE_LEGACY_PACKETS,
        BenchProtocol::LightUpdate => &REPRESENTATIVE_LIGHT_PACKETS,
        BenchProtocol::Modern => &REPRESENTATIVE_MODERN_PACKETS,
        BenchProtocol::Latest => &REPRESENTATIVE_LATEST_PACKETS,
    }
}

fn build_representative_packets(version: ProtocolVersion) -> Vec<PacketRegistry> {
    let component = component_fixture();
    let mut packets = vec![
        crate::server::lobby_chat::chat_packet_for_version(version, &component),
        movement_packet(),
        scoreboard_packet(),
        PacketRegistry::SetDisplayObjective(SetDisplayObjectivePacket::sidebar("picolobby")),
        PacketRegistry::SetPlayerTeam(SetPlayerTeamPacket::create(
            "plsb00",
            Component::new(""),
            Component::new("Line"),
            Component::new(""),
            vec!["\u{00a7}0".to_string()],
        )),
        PacketRegistry::SetScore(SetScorePacket::change("\u{00a7}0", "picolobby", 1)),
        selector_slot_packet(),
        chunk_packet(),
    ];

    if version.is_after_inclusive(ProtocolVersion::V1_19) {
        packets.push(PacketRegistry::SystemChatMessage(
            SystemChatMessagePacket::component(&component),
        ));
    }

    if version.is_after_inclusive(ProtocolVersion::V26_1) {
        packets.push(PacketRegistry::RemoveEntities(
            RemoveEntitiesPacket::single(300),
        ));
    }

    packets
}

fn chat_packet(message: &str) -> PacketRegistry {
    crate::server::lobby_chat::chat_packet_for_version(
        ProtocolVersion::V1_20_5,
        &Component::new(message),
    )
}

fn movement_packet() -> PacketRegistry {
    let delta = RelativeMoveDelta::new_unchecked(2048, -1024, 512);
    PacketRegistry::MoveEntityPos(MoveEntityPosPacket::new(300, delta, true))
}

fn scoreboard_packet() -> PacketRegistry {
    PacketRegistry::SetObjective(SetObjectivePacket::create(
        "picolobby",
        Component::new("PicoLobby"),
    ))
}

fn selector_slot_packet() -> PacketRegistry {
    PacketRegistry::SetContainerSlot(SetContainerSlotPacket::hotbar(
        4,
        LobbySlot::new(345, 1, None, Vec::new()),
    ))
}

fn chunk_packet() -> PacketRegistry {
    let context = VoidChunkContext {
        chunk_x: 0,
        chunk_z: 0,
        biome_index: 1,
        dimension_height: 256,
        dimension_min_y: 0,
        has_sky_light: true,
    };
    PacketRegistry::ChunkDataAndUpdateLight(Box::new(
        minecraft_packets::play::chunk_data_and_update_light_packet::ChunkDataAndUpdateLightPacket::void(
            context,
        ),
    ))
}

static DECODE_FIXTURES: LazyLock<Vec<(ProtocolVersion, RawPacket)>> = LazyLock::new(|| {
    vec![
        (
            ProtocolVersion::V1_20_5,
            RawPacket::from_bytes(0x2f, &[0x00, 0x04]),
        ),
        (
            ProtocolVersion::V1_21,
            RawPacket::from_bytes(22, &[0xac, 0x02, 0, 0, 0]),
        ),
        (
            ProtocolVersion::V26_1,
            RawPacket::from_bytes(1, &[0xac, 0x02]),
        ),
        (
            ProtocolVersion::V1_21,
            RawPacket::from_bytes(37, &[0xac, 0x02, 0, 0]),
        ),
        (ProtocolVersion::V26_1, RawPacket::from_bytes(43, &[0x20])),
        (
            ProtocolVersion::V1_21,
            RawPacket::from_bytes(0x1c, &[0x42, 0xb4, 0, 0, 0, 0, 0, 0, 1]),
        ),
    ]
});

fn decode_fixtures() -> &'static [(ProtocolVersion, RawPacket)] {
    &DECODE_FIXTURES
}

fn decoded_packet_weight(packet: PacketRegistry) -> usize {
    match packet {
        PacketRegistry::ServerBoundSetHeldItem(packet) => packet.selected_slot() as usize,
        PacketRegistry::Interact(packet) => packet.target_entity_id() as usize,
        PacketRegistry::Attack(packet) => packet.target_entity_id() as usize,
        PacketRegistry::PlayerCommand(packet) => packet.entity_id() as usize,
        PacketRegistry::PlayerInput(packet) => usize::from(packet.shift().unwrap_or(false)),
        PacketRegistry::SetPlayerRotation(_) => 1,
        _ => 0,
    }
}

fn chat_plan() -> LobbyChatPlan {
    LobbyChatPlan {
        sender_session_id: LobbySessionId::new(1),
        sender_username: "BenchPlayer".to_string(),
        message: "Hello <red>world</red> & everyone".to_string(),
        format: "<white>&lt;{sender}&gt; {message}</white>".to_string(),
        recipients: vec![recipient(1, ProtocolVersion::V1_20_5)],
    }
}

fn private_message_plan() -> LobbyPrivateMessagePlan {
    LobbyPrivateMessagePlan {
        sender_session_id: LobbySessionId::new(1),
        recipient_session_id: LobbySessionId::new(2),
        sender_username: "Sender".to_string(),
        recipient_username: "Recipient".to_string(),
        message: "hello <gold>there</gold>".to_string(),
        sender_format: "<gray>[me -> {recipient}]</gray> <white>{message}</white>".to_string(),
        recipient_format: "<gray>[{sender} -> me]</gray> <white>{message}</white>".to_string(),
        sender_recipient: recipient(1, ProtocolVersion::V1_18_2),
        message_recipient: recipient(2, ProtocolVersion::V1_20_5),
    }
}

fn recipient(id: u64, version: ProtocolVersion) -> LobbyRecipient {
    LobbyRecipient {
        session_id: LobbySessionId::new(id),
        uuid: Uuid::from_u128(id as u128),
        entity_id: EntityId::new(id as i32),
        protocol_version: version,
    }
}

fn component_fixture() -> Component {
    parse_mini_message(
        "<gray>[Lobby]</gray> <white>Welcome, <green>BenchPlayer</green></white><newline/><yellow>Choose a server.</yellow>",
    )
    .expect("parse component fixture")
}

fn nbt_fixture() -> Value {
    let mut root = IndexMap::new();
    root.insert("name".to_string(), Value::String("PicoLobby".to_string()));
    root.insert("enabled".to_string(), Value::Byte(1));
    root.insert("spawn".to_string(), Value::IntArray(vec![0, 320, 0]));
    root.insert("samples".to_string(), Value::LongArray((0..64).collect()));

    let mut nested = IndexMap::new();
    nested.insert(
        "motd".to_string(),
        Value::String("Benchmark lobby".to_string()),
    );
    nested.insert("players".to_string(), Value::Int(42));
    nested.insert(
        "servers".to_string(),
        Value::List(vec![
            Value::String("survival".to_string()),
            Value::String("creative".to_string()),
            Value::String("minigames".to_string()),
        ]),
    );
    root.insert("lobby".to_string(), Value::Compound(nested));

    Value::Compound(root)
}

fn lobby_heavy_config_toml() -> String {
    let mut config = Config::default();
    config.lobby.enabled = true;
    config.lobby.servers = (0..16)
        .map(|index| LobbyServerEntry {
            id: format!("server-{index}"),
            display_name: format!("Server {index}"),
            server: format!("server-{index}"),
            item: "minecraft:paper".to_string(),
            lore: vec!["<gray>Click to connect.".to_string()],
            slot: None,
            enchanted: index % 2 == 0,
        })
        .collect();
    config.lobby.npcs = (0..16)
        .map(|index| LobbyNpcConfig {
            id: format!("npc-{index}"),
            destination: format!("server-{index}"),
            name: format!("Server {index}"),
            x: f64::from(index),
            y: 320.0,
            z: f64::from(index * 2),
            yaw: 180.0,
            pitch: 0.0,
            tab_list_remove_delay_ms:
                crate::configuration::lobby::DEFAULT_NPC_TAB_LIST_REMOVE_DELAY_MS,
            skin: None,
        })
        .collect();
    config.scoreboard.lines = (0..15)
        .map(|index| format!("<gray>Line {index}: <green>{{online}}</green>"))
        .collect();
    toml::to_string_pretty(&config).expect("serialize lobby-heavy config")
}

/// Versions reported by [`spawn_chunk_cache_report`].
pub const SPAWN_REPORT_VERSIONS: [ProtocolVersion; 6] = [
    ProtocolVersion::V1_8,
    ProtocolVersion::V1_12_2,
    ProtocolVersion::V1_16_4,
    ProtocolVersion::V1_17_1,
    ProtocolVersion::V1_18_2,
    ProtocolVersion::V26_3,
];

static SPAWN_WORLD: LazyLock<Arc<World>> = LazyLock::new(|| {
    let internal_mapping = blocks_report::load_internal_mapping().expect("load internal mapping");
    let path =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../data/schematics/spawn.schem");
    let schematic =
        Schematic::load_schematic_file(&path, &internal_mapping).expect("load spawn schematic");
    Arc::new(World::from_schematic(&schematic).expect("build world"))
});

/// Encodes (through `cache`) the chunk packets a client of `version` receives
/// when joining with the default config (overworld, spawn in chunk 0,0,
/// `data/schematics/spawn.schem`).
pub fn spawn_chunk_packets(
    cache: &ChunkPacketCache,
    version: ProtocolVersion,
    view_distance: i32,
) -> Arc<[RawPacket]> {
    let registries = PrecomputedRegistries::new(version);
    let biome_id = registries
        .get_biome_protocol_id(&Identifier::vanilla_unchecked("plains"))
        .unwrap_or(1);
    let biome_id = i32::try_from(biome_id).expect("biome id");
    let dimension_info = registries
        .get_dimension_info(RegistryDimension::Overworld)
        .unwrap_or_else(|_| dimension_info());
    let key = ChunkPacketCacheKey::new(
        version,
        view_distance,
        (0, 0),
        Dimension::Overworld,
        biome_id,
        &dimension_info,
    );
    cache
        .get_or_encode(key, version, || {
            CircularChunkPacketIterator::new(
                (0, 0),
                view_distance,
                Some(Arc::clone(&SPAWN_WORLD)),
                biome_id,
                &dimension_info,
                true,
                version,
            )
        })
        .expect("encode spawn chunks")
}

/// `(packet count, total bytes)` of [`spawn_chunk_packets`].
pub fn spawn_chunk_cache_bytes(version: ProtocolVersion, view_distance: i32) -> (usize, usize) {
    let packets = spawn_chunk_packets(&ChunkPacketCache::default(), version, view_distance);
    (packets.len(), cached_packet_bytes(&packets))
}

/// Table of [`spawn_chunk_cache_bytes`] for the representative versions at
/// view distances 2 and 8, plus the bytes a single cache holding every
/// supported version would reference vs. keep resident after interning.
pub fn spawn_chunk_cache_report() -> String {
    use std::fmt::Write;

    let mut report = String::from("version   vd  packets      bytes\n");
    for version in SPAWN_REPORT_VERSIONS {
        for view_distance in [2, 8] {
            let (count, bytes) = spawn_chunk_cache_bytes(version, view_distance);
            let _ = writeln!(
                report,
                "{:<9} {view_distance:>2} {count:>8} {bytes:>10}",
                version.to_string()
            );
        }
    }

    let all_versions: Vec<ProtocolVersion> = (0..=ProtocolVersion::latest().version_number())
        .filter_map(|number| ProtocolVersion::try_from(number).ok())
        .collect();
    for view_distances in [&[2][..], &[8], &[2, 8]] {
        let cache = ChunkPacketCache::default();
        let mut referenced = 0;
        for &version in &all_versions {
            for &view_distance in view_distances {
                referenced +=
                    cached_packet_bytes(&spawn_chunk_packets(&cache, version, view_distance));
            }
        }
        let _ = writeln!(
            report,
            "all {} versions, vd {view_distances:?}: {referenced} bytes referenced, {} resident",
            all_versions.len(),
            cache.resident_bytes()
        );
    }
    report
}

// ---------------------------------------------------------------------------
// Per-join / per-ping configuration-derived packet builds.
// ---------------------------------------------------------------------------

fn encoded_outbound_bytes(batch: Batch<PacketRegistry>, version: ProtocolVersion) -> usize {
    futures::executor::block_on(async move {
        let mut stream = batch.into_outbound_stream();
        let mut total = 0;
        while let Some(packet) = stream.next().await {
            total += match packet {
                OutboundPacket::Registry(packet) => packet
                    .encode_packet(version)
                    .expect("encode outbound packet")
                    .size(),
                OutboundPacket::Raw(packet) => packet.size(),
            };
        }
        total
    })
}

/// Registry data + tags + finish configuration sent in response to the
/// client's known-packs answer (1.21+), encoded as the network task would.
pub fn configuration_registry_packets(version: ProtocolVersion) -> usize {
    use crate::server::packet_handler::PacketHandler;
    use minecraft_packets::configuration::server_bound_known_packs_packet::ServerBoundKnownPacksPacket;

    let mut client_state = crate::server::client_state::ClientState::default();
    client_state.set_protocol_version(version);
    client_state.set_state(State::Configuration);
    let packet =
        <ServerBoundKnownPacksPacket as minecraft_protocol::prelude::DecodePacket>::decode(
            &mut minecraft_protocol::prelude::BinaryReader::new(&[0]),
            version,
        )
        .expect("decode empty known packs");
    let batch = packet
        .handle(&mut client_state, &JOIN_SERVER_STATE)
        .expect("known packs response");
    encoded_outbound_bytes(batch, version)
}

/// Registry codec packet path for 1.20.2 (no known-packs exchange).
pub fn configuration_login_acknowledged_v1_20_2() -> usize {
    use crate::server::packet_handler::PacketHandler;
    use minecraft_packets::login::login_acknowledged_packet::LoginAcknowledgedPacket;

    let version = ProtocolVersion::V1_20_2;
    let mut client_state = crate::server::client_state::ClientState::default();
    client_state.set_protocol_version(version);
    client_state.set_state(State::Login);
    let batch = LoginAcknowledgedPacket::default()
        .handle(&mut client_state, &JOIN_SERVER_STATE)
        .expect("login acknowledged");
    encoded_outbound_bytes(batch, version)
}

/// Full play-phase join (login packet, commands, welcome/action bar/tab list/
/// boss bar/title/scoreboard, chunk cache, hotbar items) for `version`.
pub fn join_play_packets(version: ProtocolVersion) -> usize {
    use crate::server::packet_handler::PacketHandler;
    use minecraft_packets::configuration::acknowledge_finish_configuration_packet::AcknowledgeConfigurationPacket;

    let server_state = &*JOIN_SERVER_STATE;
    let mut client_state = crate::server::client_state::ClientState::default();
    client_state.set_protocol_version(version);
    client_state.set_state(if version.supports_configuration_state() {
        State::Configuration
    } else {
        State::Login
    });
    client_state.set_game_profile(crate::server::game_profile::GameProfile::new(
        "BenchPlayer",
        Uuid::nil(),
        None,
    ));
    let batch = AcknowledgeConfigurationPacket {}
        .handle(&mut client_state, server_state)
        .expect("play join");
    let total = encoded_outbound_bytes(batch, version);
    server_state.unregister_lobby_session_with_leave_plan(client_state.lobby_session_id());
    total
}

/// Unauthenticated server-list status response (MOTD + favicon).
pub fn status_response(version: ProtocolVersion) -> usize {
    use crate::server::packet_handler::PacketHandler;
    use minecraft_packets::status::status_request_packet::StatusRequestPacket;

    let mut client_state = crate::server::client_state::ClientState::default();
    client_state.set_protocol_version(version);
    client_state.set_state(State::Status);
    let batch = StatusRequestPacket::default()
        .handle(&mut client_state, &JOIN_SERVER_STATE)
        .expect("status response");
    encoded_outbound_bytes(batch, version)
}

/// Builds the 27-slot selector menu state for `version` (each open/resync).
pub fn selector_menu_open(version: ProtocolVersion) -> usize {
    let state = JOIN_SERVER_STATE.selector_menu(1, version);
    state.slots.len() + state.slot_map.len()
}

static JOIN_SERVER_STATE: LazyLock<crate::server_state::ServerState> =
    LazyLock::new(join_server_state);

fn join_server_state() -> crate::server_state::ServerState {
    use crate::configuration::boss_bar::BossBarConfig;
    use crate::configuration::lobby::{
        SelectorFillerConfig, SelectorItemConfig, VisibilityToggleConfig,
    };
    use crate::configuration::scoreboard::{ScoreboardConfig, ScoreboardEnabledMode};
    use crate::server_state::LobbyDestination;

    let BossBarConfig::Enabled(boss_bar) = BossBarConfig::default() else {
        unreachable!("default boss bar config is the enabled variant");
    };
    let favicon =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../docs/public/favicon.png");

    let mut builder = crate::server_state::ServerState::builder();
    builder
        .view_distance(2)
        .max_players(100)
        .description_text("<gold><bold>PicoLobby</bold></gold> <gray>{online}/{max_players} online")
        .welcome_message("<green>Welcome to the lobby, <white>{player}</white>!")
        .set_lobby_enabled(true)
        .show_online_player_count(true)
        .set_reply_to_status(true);
    builder
        .action_bar("<yellow>Right-click the compass to pick a server")
        .expect("action bar");
    builder
        .tab_list(
            "<gold><bold>PicoLobby</bold></gold><newline><gray>{online} players online",
            "<gray>Hello <white>{player}</white>",
        )
        .expect("tab list");
    builder.boss_bar(boss_bar).expect("boss bar");
    builder
        .title("<gold>Welcome", "<gray>{player}", 10, 70, 20)
        .expect("title");
    builder
        .scoreboard(
            ScoreboardConfig {
                enabled: ScoreboardEnabledMode::Always,
                title: "<bold>PicoLobby</bold>".to_string(),
                update_interval_ms: 1000,
                lines: vec![
                    "<gray>Player: <white>{player}".to_string(),
                    "<green>{online}<dark_gray>/<green>{max_players}".to_string(),
                    "<gray>Server: <white>{server}".to_string(),
                ],
            },
            true,
        )
        .expect("scoreboard");
    builder.fav_icon(favicon).expect("favicon");
    builder
        .set_lobby_destinations(
            (0..16)
                .map(|index| {
                    LobbyDestination::new(
                        format!("server-{index}"),
                        format!("<green><bold>Server {index}</bold></green>"),
                        format!("server-{index}"),
                    )
                    .with_lore(vec![
                        "<gray>Click to connect.".to_string(),
                        "<dark_gray>A benchmark destination".to_string(),
                    ])
                })
                .collect(),
        )
        .expect("destinations")
        .set_lobby_selector(Some(SelectorItemConfig {
            slot: 4,
            item: "minecraft:compass".to_string(),
            display_name: Some("<gold>Server Selector".to_string()),
            lore: vec!["<gray>Right-click to open".to_string()],
            filler: Some(SelectorFillerConfig {
                item: "minecraft:gray_stained_glass_pane".to_string(),
                display_name: Some(String::new()),
                lore: vec![],
            }),
        }))
        .expect("selector")
        .set_lobby_visibility_toggle(Some(VisibilityToggleConfig {
            slot: 8,
            item: "minecraft:ender_eye".to_string(),
            display_name_on: Some("<green>Players: shown".to_string()),
            display_name_off: Some("<red>Players: hidden".to_string()),
            lore_on: vec!["<gray>Click to hide players".to_string()],
            lore_off: vec!["<gray>Click to show players".to_string()],
            message_on: None,
            message_off: None,
        }))
        .expect("visibility toggle");
    builder.build().expect("build join server state")
}

#[cfg(test)]
mod spawn_report_tests {
    /// `cargo test -p pico_lobby --features bench_support --lib spawn_chunk_cache_report -- --ignored --nocapture`
    #[test]
    #[ignore = "measurement helper: prints cached chunk bytes for the default spawn"]
    fn spawn_chunk_cache_report() {
        println!("{}", super::spawn_chunk_cache_report());
    }
}
