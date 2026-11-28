use crate::handlers::configuration::build_scoreboard_update_packets_from_rendered;
use crate::server::batch::OutboundPacket;
use crate::server::client_data::ClientData;
use crate::server::lobby_chat::{
    chat_component_for_plan, chat_packet_for_version, lifecycle_message_component_for_plan,
    private_message_packets_for_plan,
};
use crate::server::lobby_visibility::{
    delayed_npc_tab_list_remove_batches_for_join, join_visibility_packets_for_existing,
    join_visibility_packets_for_newcomer, leave_visibility_packets,
    metadata_visibility_packets_inline, movement_sync_packets_inline,
    movement_visibility_packets_inline, npc_spawn_packets_for_join,
    swing_visibility_packets_inline,
};
use crate::server::packet_handler::{PacketHandler, PacketHandlerError};
use crate::server::packet_registry::{
    PacketRegistry, PacketRegistryDecodeError, PacketRegistryEncodeError,
};
use crate::server::server_address::ServerAddress;
use crate::server::shutdown_signal::shutdown_signal;
use crate::server_state::{
    LobbyChatPlan, LobbyMetadataPlan, LobbyMovementPlan, LobbyNpcSpawnPlan,
    LobbyPrivateMessagePlan, LobbySessionId, LobbySwingPlan, RenderedScoreboard, ServerState,
};
use futures::StreamExt;
use minecraft_packets::login::login_disconnect_packet::LoginDisconnectPacket;
use minecraft_packets::play::client_bound_keep_alive_packet::ClientBoundKeepAlivePacket;
use minecraft_packets::play::disconnect_packet::DisconnectPacket;
use minecraft_protocol::prelude::{ProtocolVersion, State};
use net::packet_stream::PacketStreamError;
use net::raw_packet::RawPacket;
use std::collections::HashMap;
use std::future::pending;
use std::iter::once;
use std::num::TryFromIntError;
use std::sync::Arc;
use thiserror::Error;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;
use tokio::sync::mpsc;
use tokio::sync::mpsc::error::TrySendError;
use tokio::time::{Duration, Instant, Interval};
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, trace, warn};

// Broadcasts are best-effort and are dropped when a client cannot keep up.
// Keep enough room for a normal burst while bounding the number of queued raw
// packets retained for a client that cannot keep up.
const LOBBY_BROADCAST_QUEUE_CAPACITY: usize = 64;

/// Coarse ceiling on simultaneously handled connections. This is a safety net
/// against connection-count floods (only reachable if the backend port is not
/// firewalled to the proxy); the primary control is network isolation. Raise it
/// if a deployment legitimately exceeds this many concurrent connections.
const MAX_CONCURRENT_CONNECTIONS: usize = 1000;

/// Disconnect a client that sends no inbound packet for this long. Mirrors
/// vanilla's keep-alive timeout and reaps slowloris/half-open connections that
/// would otherwise hold a task and socket forever (clients answer the server's
/// keep-alive within this window, which counts as inbound activity).
const CLIENT_IDLE_TIMEOUT: Duration = Duration::from_secs(30);

pub struct Server {
    state: Arc<ServerState>,
    listen_address: ServerAddress,
    connection_limiter: Arc<Semaphore>,
}

impl Server {
    pub fn new(listen_address: &ServerAddress, state: ServerState) -> Self {
        Self {
            state: Arc::new(state),
            listen_address: listen_address.clone(),
            connection_limiter: Arc::new(Semaphore::new(MAX_CONCURRENT_CONNECTIONS)),
        }
    }

    pub async fn run(self, token: Option<&CancellationToken>) {
        let listener = match TcpListener::bind(self.listen_address.tuple()).await {
            Ok(sock) => sock,
            Err(err) => {
                error!("Failed to bind to {}: {}", self.listen_address, err);
                std::process::exit(1);
            }
        };

        info!("Listening on: {}", self.listen_address);
        tokio::spawn(scoreboard_broadcast_task(Arc::clone(&self.state)));
        self.accept(&listener, token).await;
    }

    pub async fn accept(self, listener: &TcpListener, token: Option<&CancellationToken>) {
        loop {
            tokio::select! {
                 accept_result = listener.accept() => {
                    match accept_result {
                        Ok((socket, addr)) => {
                            let Ok(permit) =
                                Arc::clone(&self.connection_limiter).try_acquire_owned()
                            else {
                                warn!(
                                    "Connection limit ({}) reached; rejecting {}",
                                    MAX_CONCURRENT_CONNECTIONS, addr
                                );
                                continue;
                            };
                            debug!("Accepted connection from {}", addr);
                            // Disable Nagle: lobby traffic is latency-sensitive and small.
                            let _ = socket.set_nodelay(true);
                            let state_clone = Arc::clone(&self.state);
                            tokio::spawn(async move {
                                // Hold the permit for the lifetime of the connection.
                                let _permit = permit;
                                handle_client(socket, state_clone).await;
                            });
                        }
                        Err(e) => {
                            error!("Failed to accept a connection: {:?}", e);
                        }
                    }
                },

                 () = shutdown_signal(token) => {
                    info!("Shutdown signal received, shutting down gracefully.");
                    break;
                }
            }
        }
    }
}

#[derive(Debug, Error)]
pub enum PacketProcessingError {
    #[error("Client disconnected")]
    Disconnected,

    #[error("Packet not found version={0} state={1} packet_id={2}")]
    DecodePacketError(i32, State, u8),

    #[error("{0}")]
    Custom(String),
}

impl From<PacketHandlerError> for PacketProcessingError {
    fn from(e: PacketHandlerError) -> Self {
        match e {
            PacketHandlerError::Custom(reason) => Self::Custom(reason),
            PacketHandlerError::InvalidState(reason, should_warn) => {
                if should_warn {
                    warn!("{reason}");
                } else {
                    debug!("{reason}");
                }
                Self::Disconnected
            }
        }
    }
}

impl From<PacketRegistryDecodeError> for PacketProcessingError {
    fn from(e: PacketRegistryDecodeError) -> Self {
        match e {
            PacketRegistryDecodeError::NoCorrespondingPacket(version, state, packet_id) => {
                Self::DecodePacketError(version, state, packet_id)
            }
            _ => Self::Custom(e.to_string()),
        }
    }
}

impl From<PacketRegistryEncodeError> for PacketProcessingError {
    fn from(e: PacketRegistryEncodeError) -> Self {
        Self::Custom(e.to_string())
    }
}

impl From<TryFromIntError> for PacketProcessingError {
    fn from(e: TryFromIntError) -> Self {
        Self::Custom(e.to_string())
    }
}

impl From<PacketStreamError> for PacketProcessingError {
    fn from(value: PacketStreamError) -> Self {
        match value {
            PacketStreamError::Io(ref e)
                if e.kind() == std::io::ErrorKind::UnexpectedEof
                    || e.kind() == std::io::ErrorKind::ConnectionReset
                    || e.kind() == std::io::ErrorKind::TimedOut =>
            {
                Self::Disconnected
            }
            _ => Self::Custom(value.to_string()),
        }
    }
}

async fn process_packet(
    client_data: &ClientData,
    server_state: &Arc<ServerState>,
    raw_packet: RawPacket,
    was_in_play_state: &mut bool,
    broadcast_tx: &mpsc::Sender<RawPacket>,
) -> Result<(), PacketProcessingError> {
    let mut client_state = client_data.client().await;
    let protocol_version = client_state.protocol_version();
    let state = client_state.state();
    let decoded_packet = PacketRegistry::decode_packet(protocol_version, state, raw_packet)?;

    let batch = {
        let server_state_guard: &ServerState = server_state;
        decoded_packet.handle(&mut client_state, server_state_guard)?
    };

    let protocol_version = client_state.protocol_version();
    let state = client_state.state();

    let first_play_packet = !*was_in_play_state && state == State::Play;
    let mut join_session_id: Option<LobbySessionId> = None;

    if first_play_packet {
        *was_in_play_state = true;
        {
            let server_state_guard: &ServerState = server_state;
            if server_state_guard.lobby_enabled() {
                if let Some(session_id) = client_state.lobby_session_id() {
                    server_state_guard.set_lobby_broadcast_sender(
                        session_id,
                        broadcast_tx.clone(),
                        protocol_version,
                        client_state.players_visible(),
                    );
                    join_session_id = Some(session_id);
                }
            } else {
                server_state_guard.increment();
            }
        }
        let username = client_state.get_username();
        let entity_id = client_state.entity_id();
        debug!(
            "{} joined using version {} with entity id {}",
            username,
            protocol_version.humanize(),
            entity_id
        );
        info!("{} joined the game with entity id {}", username, entity_id);
    }

    let mut stream = batch.into_outbound_stream();
    while let Some(pending_packet) = stream.next().await {
        let pending_packet = match pending_packet {
            OutboundPacket::Registry(packet) => packet,
            OutboundPacket::Raw(raw_packet) => {
                client_data.queue_packet(&raw_packet).await?;
                continue;
            }
        };
        let enable_compression = matches!(pending_packet, PacketRegistry::SetCompression(..));
        let raw_packet = pending_packet.encode_packet(protocol_version)?;
        // Queued frames keep their order, so the SetCompression frame is already
        // framed uncompressed before compression is switched on below.
        client_data.queue_packet(&raw_packet).await?;
        if enable_compression
            && let Some(compression_settings) = server_state.compression_settings()
        {
            let mut packet_stream = client_data.stream().await;
            packet_stream
                .set_compression(compression_settings.threshold, compression_settings.level);
        }
    }

    client_data.flush().await?;

    let pending_metadata_plan = client_state.take_pending_metadata_plan();
    let pending_movement_plan = client_state.take_pending_movement_plan();
    let pending_swing_plan = client_state.take_pending_swing_plan();
    let pending_chat_plan = client_state.take_pending_chat_plan();
    let pending_private_message_plan = client_state.take_pending_private_message_plan();

    if let Some(reason) = client_state.should_kick() {
        drop(client_state);
        kick_client(client_data, reason.clone())
            .await
            .map_err(|_| PacketProcessingError::Disconnected)?;
        return Err(PacketProcessingError::Disconnected);
    }

    drop(client_state);

    broadcast_pending_plans(
        server_state,
        pending_metadata_plan,
        pending_movement_plan,
        pending_swing_plan,
        pending_chat_plan,
        pending_private_message_plan,
    );

    if let Some(session_id) = join_session_id {
        send_join_visibility(
            client_data,
            server_state,
            session_id,
            protocol_version,
            broadcast_tx,
        )
        .await?;
        broadcast_join_message(server_state, session_id);
    }

    client_data
        .enable_keep_alive_if_needed(async { server_state.keep_alive_interval() })
        .await;

    Ok(())
}

fn broadcast_pending_plans(
    server_state: &Arc<ServerState>,
    metadata: Option<LobbyMetadataPlan>,
    movement: Option<LobbyMovementPlan>,
    swing: Option<LobbySwingPlan>,
    chat: Option<LobbyChatPlan>,
    private_message: Option<LobbyPrivateMessagePlan>,
) {
    if let Some(plan) = metadata {
        broadcast_metadata(&plan, server_state);
    }
    if let Some(plan) = movement {
        broadcast_movement(&plan, server_state);
    }
    if let Some(plan) = swing {
        broadcast_swing(&plan, server_state);
    }
    if let Some(plan) = chat {
        broadcast_chat(&plan, server_state);
    }
    if let Some(plan) = private_message {
        broadcast_private_message(&plan, server_state);
    }
}

fn broadcast_join_message(server_state: &Arc<ServerState>, session_id: LobbySessionId) {
    let server_state_guard: &ServerState = server_state;
    let Some(plan) = server_state_guard.plan_lobby_join_message(session_id) else {
        return;
    };
    broadcast_lifecycle_message_with_guard(server_state_guard, &plan);
}

async fn send_join_visibility(
    client_data: &ClientData,
    server_state: &Arc<ServerState>,
    session_id: LobbySessionId,
    newcomer_version: ProtocolVersion,
    broadcast_tx: &mpsc::Sender<RawPacket>,
) -> Result<(), PacketProcessingError> {
    let server_state_guard: &ServerState = server_state;
    let Some(join_plan) = server_state_guard.plan_lobby_join(session_id) else {
        return Ok(());
    };
    let npc_spawn_plan = server_state_guard.plan_lobby_npc_spawn();

    let newcomer_packets = join_visibility_packets_for_newcomer(&join_plan, newcomer_version);
    let newcomer_packet_count = newcomer_packets.len();
    for packet in newcomer_packets {
        match packet.encode_packet(newcomer_version) {
            Ok(raw_packet) => client_data.queue_packet(&raw_packet).await?,
            Err(err) => {
                warn!(
                    "Failed to encode join visibility packet for newcomer version {}: {}",
                    newcomer_version.humanize(),
                    err
                );
            }
        }
    }

    if let Some(npc_spawn_plan) = npc_spawn_plan {
        for packet in npc_spawn_packets_for_join(&npc_spawn_plan, newcomer_version) {
            match packet.encode_packet(newcomer_version) {
                Ok(raw_packet) => client_data.queue_packet(&raw_packet).await?,
                Err(err) => {
                    warn!(
                        "Failed to encode NPC spawn packet for newcomer version {}: {}",
                        newcomer_version.humanize(),
                        err
                    );
                }
            }
        }

        schedule_delayed_npc_tab_list_removal(broadcast_tx, &npc_spawn_plan, newcomer_version);
    }
    client_data.flush().await?;

    let buckets =
        server_state.bucket_lobby_broadcast_senders_by_version(&join_plan.existing_recipients);
    let broadcast_count = queue_version_bucketed_packets(&buckets, "join visibility", |version| {
        join_visibility_packets_for_existing(&join_plan, version)
    });

    debug!(
        "Join visibility: sent {} packets to newcomer ({} existing players), broadcast {} packets to {} existing clients for entity id {}",
        newcomer_packet_count,
        join_plan.existing_sessions.len(),
        broadcast_count,
        join_plan.existing_recipients.len(),
        join_plan.new_session.entity_id.get(),
    );

    Ok(())
}

fn schedule_delayed_npc_tab_list_removal(
    broadcast_tx: &mpsc::Sender<RawPacket>,
    npc_spawn_plan: &LobbyNpcSpawnPlan,
    newcomer_version: ProtocolVersion,
) {
    for batch in delayed_npc_tab_list_remove_batches_for_join(npc_spawn_plan, newcomer_version) {
        let raw_packets = batch
            .packets
            .into_iter()
            .filter_map(|packet| match packet.encode_packet(newcomer_version) {
                Ok(raw_packet) => Some(raw_packet),
                Err(err) => {
                    warn!(
                        "Failed to encode delayed NPC tab-list removal packet for newcomer version {}: {}",
                        newcomer_version.humanize(),
                        err
                    );
                    None
                }
            })
            .collect::<Vec<_>>();
        if raw_packets.is_empty() {
            continue;
        }

        let broadcast_tx = broadcast_tx.clone();
        tokio::spawn(async move {
            tokio::time::sleep(batch.delay).await;
            for raw_packet in raw_packets {
                queue_broadcast_packet(&broadcast_tx, raw_packet, "NPC tab-list removal");
            }
        });
    }
}

fn broadcast_movement(plan: &LobbyMovementPlan, server_state: &Arc<ServerState>) {
    let buckets = server_state.lobby_visible_broadcast_buckets();
    for bucket in buckets.iter() {
        let version = bucket.protocol_version;
        let packets = if plan.absolute_sync {
            movement_sync_packets_inline(version, plan.moving_entity_id, plan.current_position)
        } else {
            movement_visibility_packets_inline(
                version,
                plan.moving_entity_id,
                plan.previous_position,
                plan.current_position,
            )
        };
        for packet in packets {
            let raw_packet = match packet.encode_packet(version) {
                Ok(raw_packet) => raw_packet,
                Err(err) => {
                    warn!(
                        "Failed to encode movement broadcast packet for version {}: {}",
                        version.humanize(),
                        err
                    );
                    continue;
                }
            };
            for target in &bucket.targets {
                if target.session_id != plan.moving_session_id {
                    queue_broadcast_packet(&target.sender, raw_packet.clone(), "movement");
                }
            }
        }
    }
}

fn broadcast_metadata(plan: &LobbyMetadataPlan, server_state: &Arc<ServerState>) {
    if plan.recipients.is_empty() {
        return;
    }

    let server_state_guard: &ServerState = server_state;
    let buckets = server_state_guard.bucket_lobby_broadcast_senders_by_version(&plan.recipients);

    queue_version_bucketed_packets(&buckets, "metadata", |_| {
        metadata_visibility_packets_inline(plan)
    });
}

fn broadcast_swing(plan: &LobbySwingPlan, server_state: &Arc<ServerState>) {
    if plan.recipients.is_empty() {
        return;
    }

    let server_state_guard: &ServerState = server_state;
    let buckets = server_state_guard.bucket_lobby_broadcast_senders_by_version(&plan.recipients);

    queue_version_bucketed_packets(&buckets, "swing", |version| {
        swing_visibility_packets_inline(plan.swinging_entity_id, version)
    });
}

fn broadcast_chat(plan: &LobbyChatPlan, server_state: &Arc<ServerState>) {
    if plan.recipients.is_empty() {
        return;
    }

    let server_state_guard: &ServerState = server_state;
    let buckets = server_state_guard.bucket_lobby_broadcast_senders_by_version(&plan.recipients);

    let component = chat_component_for_plan(plan);
    queue_version_bucketed_packets(&buckets, "chat", |version| {
        once(chat_packet_for_version(version, &component))
    });
}

fn broadcast_private_message(plan: &LobbyPrivateMessagePlan, server_state: &Arc<ServerState>) {
    let packets = private_message_packets_for_plan(plan);
    if packets.is_empty() {
        return;
    }

    let recipients = packets
        .iter()
        .map(|(recipient, _)| recipient.clone())
        .collect::<Vec<_>>();
    let server_state_guard: &ServerState = server_state;
    let senders = server_state_guard.collect_lobby_broadcast_senders(&recipients);

    for (recipient, packet) in packets {
        if let Some(sender) = senders.get(&recipient.session_id) {
            match packet.encode_packet(recipient.protocol_version) {
                Ok(raw_packet) => {
                    queue_broadcast_packet(sender, raw_packet, "private message");
                }
                Err(err) => {
                    warn!(
                        "Failed to encode private-message packet for session {:?} version {}: {}",
                        recipient.session_id,
                        recipient.protocol_version.humanize(),
                        err
                    );
                }
            }
        }
    }
}

fn broadcast_lifecycle_message_with_guard(
    server_state: &ServerState,
    plan: &crate::server_state::LobbyLifecycleMessagePlan,
) {
    if plan.recipients.is_empty() {
        return;
    }

    let buckets = server_state.bucket_lobby_broadcast_senders_by_version(&plan.recipients);
    let component = lifecycle_message_component_for_plan(plan);

    queue_version_bucketed_packets(&buckets, "lifecycle message", |version| {
        once(chat_packet_for_version(version, &component))
    });
}

fn queue_version_bucketed_packets<F, I>(
    buckets: &HashMap<ProtocolVersion, Vec<mpsc::Sender<RawPacket>>>,
    context: &str,
    build_packets: F,
) -> usize
where
    F: Fn(ProtocolVersion) -> I,
    I: IntoIterator<Item = PacketRegistry>,
{
    let mut queued = 0usize;
    for (version, bucket_senders) in buckets {
        let version = *version;
        for packet in build_packets(version) {
            match packet.encode_packet(version) {
                Ok(raw_packet) => {
                    for sender in bucket_senders {
                        queue_broadcast_packet(sender, raw_packet.clone(), context);
                    }
                    queued += bucket_senders.len();
                }
                Err(err) => {
                    warn!(
                        "Failed to encode {context} broadcast packet for version {}: {}",
                        version.humanize(),
                        err
                    );
                }
            }
        }
    }
    queued
}

fn queue_broadcast_packet(sender: &mpsc::Sender<RawPacket>, raw_packet: RawPacket, context: &str) {
    match sender.try_send(raw_packet) {
        Ok(()) => {}
        Err(TrySendError::Full(_)) => {
            trace!("Dropped lobby {context} packet for a client with a full broadcast queue");
        }
        Err(TrySendError::Closed(_)) => {
            trace!("Dropped lobby {context} packet for a closed broadcast queue");
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn read(
    client_data: &ClientData,
    server_state: &Arc<ServerState>,
    was_in_play_state: &mut bool,
    broadcast_tx: &mpsc::Sender<RawPacket>,
    broadcast_rx: &mut mpsc::Receiver<RawPacket>,
    scoreboard_interval: &mut Option<Interval>,
    last_scoreboard_render: &mut Option<RenderedScoreboard>,
    idle_deadline: &mut Instant,
) -> Result<(), PacketProcessingError> {
    tokio::select! {
        result = client_data.read_packet() => {
            let raw_packet = result?;
            // Any inbound packet (including keep-alive responses) is liveness.
            *idle_deadline = Instant::now() + CLIENT_IDLE_TIMEOUT;
            process_packet(client_data, server_state, raw_packet, was_in_play_state, broadcast_tx).await?;
        }
        () = tokio::time::sleep_until(*idle_deadline) => {
            debug!("Disconnecting idle client after {:?} without inbound packets", CLIENT_IDLE_TIMEOUT);
            return Err(PacketProcessingError::Disconnected);
        }
        () = client_data.keep_alive_tick() => {
            send_keep_alive(client_data).await?;
        }
        () = scoreboard_interval_tick(scoreboard_interval) => {
            refresh_scoreboard(client_data, server_state, last_scoreboard_render).await?;
        }
        Some(raw_packet) = broadcast_rx.recv() => {
            write_broadcast_burst(client_data, raw_packet, broadcast_rx).await?;
        }
    }
    Ok(())
}

/// Upper bound on broadcast packets coalesced into one socket write, so a busy
/// lobby cannot starve this connection's inbound reads.
const MAX_BROADCAST_BURST: usize = 256;

/// Writes `first` plus whatever else is already waiting in the broadcast queue
/// with a single flush, instead of one syscall per broadcast packet.
async fn write_broadcast_burst(
    client_data: &ClientData,
    first: RawPacket,
    broadcast_rx: &mut mpsc::Receiver<RawPacket>,
) -> Result<(), PacketStreamError> {
    let mut stream = client_data.stream().await;
    let burst = async {
        stream.queue_packet(&first).await?;
        for _ in 1..MAX_BROADCAST_BURST {
            let Ok(raw_packet) = broadcast_rx.try_recv() else {
                break;
            };
            stream.queue_packet(&raw_packet).await?;
        }
        stream.flush().await
    };
    crate::server::client_data::with_write_timeout(burst).await
}

fn configured_scoreboard_interval(server_state: &Arc<ServerState>) -> Option<Interval> {
    let (interval, lobby_enabled) = {
        let server_state_guard: &ServerState = server_state;
        (
            server_state_guard.scoreboard()?.update_interval(),
            server_state_guard.lobby_enabled(),
        )
    };
    if lobby_enabled {
        return None;
    }
    let mut interval = tokio::time::interval(interval.max(Duration::from_millis(50)));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    Some(interval)
}

async fn scoreboard_broadcast_task(server_state: Arc<ServerState>) {
    let (tick_duration, enabled) = {
        let guard: &ServerState = &server_state;
        let Some(scoreboard) = guard.scoreboard() else {
            return;
        };
        (scoreboard.update_interval(), guard.lobby_enabled())
    };
    if !enabled {
        return;
    }
    let mut interval = tokio::time::interval(tick_duration.max(Duration::from_millis(50)));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    let mut last_renders: std::collections::HashMap<LobbySessionId, RenderedScoreboard> =
        std::collections::HashMap::new();
    let mut last_population: Option<(u32, u32)> = None;

    loop {
        interval.tick().await;
        let guard: &ServerState = &server_state;
        let Some(scoreboard) = guard.scoreboard() else {
            continue;
        };
        let sessions = guard.lobby_scoreboard_sessions();
        if sessions.is_empty() {
            last_renders.clear();
            last_population = None;
            continue;
        }
        let online = guard.online_players();
        let max_players = guard.max_players();

        // Scoreboard inputs are static between joins/leaves: usernames and
        // protocol versions do not change during a session, while the online
        // count changes only when the session set changes. Avoid reparsing all
        // MiniMessage lines and re-encoding unchanged packets on idle ticks.
        let population_unchanged = last_population == Some((online, max_players))
            && last_renders.len() == sessions.len()
            && sessions
                .iter()
                .all(|session| last_renders.contains_key(&session.session_id));
        if population_unchanged {
            continue;
        }

        let recipients: Vec<_> = sessions
            .iter()
            .map(crate::server_state::ScoreboardSessionSnapshot::to_recipient)
            .collect();
        let senders = guard.collect_lobby_broadcast_senders(&recipients);

        let mut next_renders = std::collections::HashMap::with_capacity(sessions.len());

        for snap in &sessions {
            let placeholders = crate::server_state::ScoreboardPlaceholders {
                player: &snap.username,
                online,
                max_players,
                server: "lobby",
            };
            let rendered = match scoreboard.render(&placeholders) {
                Ok(r) => r,
                Err(err) => {
                    warn!(
                        "Failed to render scoreboard for session {:?}: {}",
                        snap.session_id, err
                    );
                    continue;
                }
            };
            let changed = last_renders.get(&snap.session_id) != Some(&rendered);
            if changed && let Some(sender) = senders.get(&snap.session_id) {
                let packets = build_scoreboard_update_packets_from_rendered(
                    rendered.clone(),
                    snap.protocol_version,
                );
                for packet in packets {
                    match packet.encode_packet(snap.protocol_version) {
                        Ok(raw) => {
                            queue_broadcast_packet(sender, raw, "scoreboard");
                        }
                        Err(err) => {
                            warn!(
                                "Failed to encode scoreboard packet for session {:?} version {}: {}",
                                snap.session_id,
                                snap.protocol_version.humanize(),
                                err
                            );
                        }
                    }
                }
            }
            next_renders.insert(snap.session_id, rendered);
        }
        last_renders = next_renders;
        last_population = Some((online, max_players));
    }
}

async fn scoreboard_interval_tick(interval: &mut Option<Interval>) {
    if let Some(interval) = interval {
        interval.tick().await;
    } else {
        pending::<()>().await;
    }
}

async fn refresh_scoreboard(
    client_data: &ClientData,
    server_state: &Arc<ServerState>,
    last_scoreboard_render: &mut Option<RenderedScoreboard>,
) -> Result<(), PacketProcessingError> {
    let client_state = client_data.client().await;
    if client_state.state() != State::Play {
        return Ok(());
    }
    let protocol_version = client_state.protocol_version();
    let server_state_guard: &ServerState = server_state;
    let Some(scoreboard) = server_state_guard.scoreboard() else {
        return Ok(());
    };
    let username = client_state.get_username();
    let placeholders = crate::server_state::ScoreboardPlaceholders {
        player: &username,
        online: server_state_guard.online_players(),
        max_players: server_state_guard.max_players(),
        server: "lobby",
    };
    let rendered = scoreboard
        .render(&placeholders)
        .map_err(|err| PacketProcessingError::Custom(err.to_string()))?;
    if last_scoreboard_render.is_none() {
        *last_scoreboard_render = Some(rendered);
        return Ok(());
    }
    if last_scoreboard_render.as_ref() == Some(&rendered) {
        return Ok(());
    }
    let packets = build_scoreboard_update_packets_from_rendered(rendered.clone(), protocol_version);
    *last_scoreboard_render = Some(rendered);
    drop(client_state);

    let raw_packets = packets
        .into_iter()
        .map(|packet| packet.encode_packet(protocol_version))
        .collect::<Result<Vec<_>, _>>()?;
    client_data.write_packets(raw_packets).await?;
    Ok(())
}

async fn handle_client(socket: TcpStream, server_state: Arc<ServerState>) {
    let (broadcast_tx, mut broadcast_rx) =
        mpsc::channel::<RawPacket>(LOBBY_BROADCAST_QUEUE_CAPACITY);
    let client_data = ClientData::new(socket);
    let mut was_in_play_state = false;
    let mut scoreboard_interval = configured_scoreboard_interval(&server_state);
    let mut last_scoreboard_render = None;
    let mut idle_deadline = Instant::now() + CLIENT_IDLE_TIMEOUT;

    loop {
        match read(
            &client_data,
            &server_state,
            &mut was_in_play_state,
            &broadcast_tx,
            &mut broadcast_rx,
            &mut scoreboard_interval,
            &mut last_scoreboard_render,
            &mut idle_deadline,
        )
        .await
        {
            Ok(()) => {}
            Err(PacketProcessingError::Disconnected) => {
                debug!("Client disconnected");
                break;
            }
            Err(PacketProcessingError::Custom(e)) => {
                debug!("Error processing packet: {}", e);
            }
            Err(PacketProcessingError::DecodePacketError(version, state, packet_id)) => {
                trace!(
                    "Unknown packet received: version={version} state={state} packet_id={packet_id}"
                );
            }
        }
    }

    let _ = client_data.shutdown().await;

    let client_state = client_data.client().await;
    let username = client_state.get_username();
    let lobby_session_id = client_state.lobby_session_id();
    drop(client_state);

    {
        let server_state_guard: &ServerState = &server_state;
        if server_state_guard.lobby_enabled() {
            // Always unregister so a session registered during the configuration
            // phase (configuration.rs registers before the play transition) is
            // never leaked if the client dropped before its first play packet.
            // Only fan out a departure when the player actually entered play and
            // was therefore announced to others; a session that never reached play
            // was never made visible, so there is nothing to retract.
            if let Some(plan) =
                server_state_guard.unregister_lobby_session_with_leave_plan(lobby_session_id)
                && was_in_play_state
            {
                let buckets =
                    server_state_guard.bucket_lobby_broadcast_senders_by_version(&plan.recipients);
                let sent =
                    queue_version_bucketed_packets(&buckets, "leave visibility", |version| {
                        leave_visibility_packets(
                            version,
                            plan.departed_uuid,
                            &plan.departed_username,
                            plan.departed_entity_id,
                        )
                    });
                debug!(
                    "Sent {} lobby leave visibility packets across {} recipients for entity id {}",
                    sent,
                    plan.recipients.len(),
                    plan.departed_entity_id.get()
                );
                if let Some(message_plan) = server_state_guard.plan_lobby_leave_message(&plan) {
                    broadcast_lifecycle_message_with_guard(server_state_guard, &message_plan);
                }
            }
        } else if was_in_play_state {
            server_state_guard.decrement();
        }
    }
    if was_in_play_state {
        info!("{} left the game", username);
    }
}

async fn kick_client(
    client_data: &ClientData,
    reason: String,
) -> Result<(), PacketProcessingError> {
    let (protocol_version, state) = {
        let state = client_data.client().await;
        (state.protocol_version(), state.state())
    };
    let packet = match state {
        State::Login => {
            debug!("Login disconnect");
            PacketRegistry::LoginDisconnect(LoginDisconnectPacket::text(reason))
        }
        State::Configuration => {
            debug!("Configuration disconnect");
            PacketRegistry::ConfigurationDisconnect(DisconnectPacket::text(reason))
        }
        State::Play => {
            debug!("Play disconnect");
            PacketRegistry::PlayDisconnect(DisconnectPacket::text(reason))
        }
        _ => {
            debug!("A user was disconnected from a state where no packet can be sent");
            return Err(PacketProcessingError::Disconnected);
        }
    };
    if let Ok(raw_packet) = packet.encode_packet(protocol_version) {
        client_data.write_packet(raw_packet).await?;
        client_data.shutdown().await?;
    }

    Ok(())
}

async fn send_keep_alive(client_data: &ClientData) -> Result<(), PacketProcessingError> {
    let (protocol_version, state) = {
        let client = client_data.client().await;
        (client.protocol_version(), client.state())
    };

    if state == State::Play {
        let packet = PacketRegistry::ClientBoundKeepAlive(ClientBoundKeepAlivePacket::random()?);
        let raw_packet = packet.encode_packet(protocol_version)?;
        client_data.write_packet(raw_packet).await?;
    }

    Ok(())
}
