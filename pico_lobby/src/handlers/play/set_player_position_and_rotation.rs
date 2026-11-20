use crate::handlers::configuration::send_message;
use crate::handlers::play::player_command::flush_deferred_crouch_broadcast;
use crate::server::batch::Batch;
use crate::server::client_state::ClientState;
use crate::server::packet_handler::{PacketHandler, PacketHandlerError};
use crate::server::packet_registry::PacketRegistry;
use crate::server_state::{Boundaries, ServerState};
use minecraft_packets::play::set_player_position_and_rotation_packet::SetPlayerPositionAndRotationPacket;
use minecraft_packets::play::synchronize_player_position_packet::SynchronizePlayerPositionPacket;
use std::time::Duration;

const FALL_SPEED: f64 = 3.8855;
const MOVEMENT_BROADCAST_MIN_INTERVAL: Duration = Duration::from_millis(50);
const MIN_POSITION_DELTA_SQUARED: f64 = 0.0001;
const MIN_ROTATION_DELTA: f32 = 1.0;
/// Vanilla's world-border coordinate limits; no lobby is anywhere near them.
const MAX_HORIZONTAL_COORDINATE: f64 = 3.0e7;
const MAX_VERTICAL_COORDINATE: f64 = 2.0e7;
const INVALID_MOVEMENT_KICK_MESSAGE: &str = "Invalid move player packet received";

impl PacketHandler for SetPlayerPositionAndRotationPacket {
    fn handle(
        &self,
        client_state: &mut ClientState,
        server_state: &ServerState,
    ) -> Result<Batch<PacketRegistry>, PacketHandlerError> {
        teleport_player_to_spawn_out_of_bounds(
            client_state,
            server_state,
            (self.x, self.feet_y, self.z),
            Some((self.yaw, self.pitch)),
        )
    }
}

pub fn teleport_player_to_spawn_out_of_bounds(
    client_state: &mut ClientState,
    server_state: &ServerState,
    position: (f64, f64, f64),
    rotation: Option<(f32, f32)>,
) -> Result<Batch<PacketRegistry>, PacketHandlerError> {
    let mut batch = Batch::new();
    // Positions are relayed to every observer, so reject values a legitimate
    // client never sends (as vanilla does) before touching any state.
    if !is_valid_movement(position, rotation) {
        client_state.kick(INVALID_MOVEMENT_KICK_MESSAGE);
        return Ok(batch);
    }
    flush_deferred_crouch_broadcast(client_state, server_state);
    let previous_position = client_state.get_y_position();
    let old_position = client_state.position();
    let old_rotation = client_state.rotation();
    client_state.set_position(position);
    if let Some(rotation) = rotation {
        client_state.set_rotation(rotation);
    }
    // When not broadcasting, session.position intentionally stays at the last-broadcast
    // position. Movement packets to observers are relative deltas applied on top of
    // the entity position the observer currently holds, so the delta base must match
    // that last-broadcast position — not any intermediate un-broadcast position.
    // client_state.position() is always updated above and is used for boundary checks.

    if let Some(Boundaries {
        teleport_message,
        min_y,
    }) = server_state.boundaries()
    {
        let feet_y = position.1;

        if feet_y < f64::from(*min_y) {
            let difference = (previous_position - feet_y).abs();

            if previous_position >= f64::from(*min_y) && difference <= FALL_SPEED {
                // The lobby position is still at the last-broadcast position (y_broadcast).
                // teleport_player_to_spawn updates it to spawn via
                // update_lobby_position_with_movement_plan, producing a plan from y_broadcast
                // to spawn. Observers receive this and track the entity to spawn — they never
                // see the below-min-y position.
                teleport_player_to_spawn(client_state, server_state, &mut batch);

                if let Some(content) = teleport_message {
                    let username = client_state.get_username();
                    let placeholders = server_state.config_placeholders(&username);
                    let content = ServerState::render_config_component(content, &placeholders)
                        .map_err(|err| PacketHandlerError::custom(&err.to_string()))?;
                    send_message(&mut batch, &content, client_state.protocol_version());
                }
            }
            // Whether or not the one-shot teleport fired, suppress the movement broadcast for
            // all below-min-y packets. Latency packets that arrive after the teleport still
            // report positions below min-y; broadcasting those would push observers below the
            // world and corrupt the lobby position base used for future relative deltas.
            return Ok(batch);
        }
    }

    if should_broadcast_movement(
        old_position,
        old_rotation,
        position,
        client_state.rotation(),
        rotation.is_some(),
    ) && client_state.check_movement_broadcast_rate_limit(MOVEMENT_BROADCAST_MIN_INTERVAL)
        && let Some(plan) = server_state.update_lobby_position_with_movement_plan(client_state)
    {
        client_state.set_pending_movement_plan(plan);
    }
    Ok(batch)
}

fn is_valid_movement(position: (f64, f64, f64), rotation: Option<(f32, f32)>) -> bool {
    let (x, y, z) = position;
    let position_valid = x.is_finite()
        && y.is_finite()
        && z.is_finite()
        && x.abs() <= MAX_HORIZONTAL_COORDINATE
        && z.abs() <= MAX_HORIZONTAL_COORDINATE
        && y.abs() <= MAX_VERTICAL_COORDINATE;
    let rotation_valid = rotation.is_none_or(|(yaw, pitch)| yaw.is_finite() && pitch.is_finite());
    position_valid && rotation_valid
}

fn should_broadcast_movement(
    old_position: (f64, f64, f64),
    old_rotation: (f32, f32),
    new_position: (f64, f64, f64),
    new_rotation: (f32, f32),
    includes_rotation: bool,
) -> bool {
    let dx = old_position.0 - new_position.0;
    let dy = old_position.1 - new_position.1;
    let dz = old_position.2 - new_position.2;
    let moved = dx.mul_add(dx, dy.mul_add(dy, dz * dz)) >= MIN_POSITION_DELTA_SQUARED;
    let rotated = includes_rotation
        && ((old_rotation.0 - new_rotation.0).abs() >= MIN_ROTATION_DELTA
            || (old_rotation.1 - new_rotation.1).abs() >= MIN_ROTATION_DELTA);
    moved || rotated
}

pub fn teleport_player_to_spawn(
    client_state: &mut ClientState,
    server_state: &ServerState,
    batch: &mut Batch<PacketRegistry>,
) {
    let (x, y, z) = server_state.spawn_position();
    let (yaw, pitch) = server_state.spawn_rotation();
    let packet = SynchronizePlayerPositionPacket::new(x, y, z, yaw, pitch);
    batch.queue(|| PacketRegistry::SynchronizePlayerPosition(packet));

    client_state.set_position((x, y, z));
    client_state.set_rotation((yaw, pitch));
    // Use with_movement_plan so observers receive a movement/teleport packet to spawn.
    // The plan's previous_position is the lobby's last-broadcast position (y_broadcast),
    // which is what observers currently have, so the delta is applied correctly.
    if let Some(plan) = server_state.update_lobby_position_with_movement_plan(client_state) {
        client_state.set_pending_movement_plan(plan);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::StreamExt;
    use minecraft_protocol::prelude::{ProtocolVersion, State};

    fn server_state_with_min_y(min_y: i32, message: Option<String>) -> ServerState {
        let mut builder = ServerState::builder();
        builder.spawn_position((0.0, 100.0, 0.0));
        if let Some(content) = message {
            builder.boundaries(min_y, content).unwrap();
        } else {
            builder.boundaries(min_y, "").unwrap();
        }

        builder.build().unwrap()
    }

    fn client_state() -> ClientState {
        let mut cs = ClientState::default();
        cs.set_protocol_version(ProtocolVersion::V1_20_5);
        cs.set_state(State::Play);
        cs
    }

    #[tokio::test]
    async fn test_should_teleport_and_message_player() {
        // Given
        let mut client_state = client_state();
        let server_state = server_state_with_min_y(0, Some("Direct teleport test".to_string()));

        // When
        let batch = teleport_player_to_spawn_out_of_bounds(
            &mut client_state,
            &server_state,
            (0.0, -1.0, 0.0),
            None,
        )
        .unwrap();
        let mut batch = batch.into_stream();

        // Then
        assert!(matches!(
            batch.next().await.unwrap(),
            PacketRegistry::SynchronizePlayerPosition(_)
        ));
        assert!(matches!(
            batch.next().await.unwrap(),
            PacketRegistry::SystemChatMessage(_) | PacketRegistry::LegacyChatMessage(_)
        ));
        assert!(batch.next().await.is_none());
    }

    #[tokio::test]
    async fn test_should_teleport_player() {
        // Given
        let mut client_state = client_state();
        let server_state = server_state_with_min_y(0, None);

        // When
        let batch = teleport_player_to_spawn_out_of_bounds(
            &mut client_state,
            &server_state,
            (0.0, -1.0, 0.0),
            None,
        )
        .unwrap();
        let mut batch = batch.into_stream();

        // Then
        assert!(matches!(
            batch.next().await.unwrap(),
            PacketRegistry::SynchronizePlayerPosition(_)
        ));
        assert!(batch.next().await.is_none());
    }

    #[tokio::test]
    async fn test_should_do_nothing() {
        // Given
        let mut client_state = client_state();
        let server_state = server_state_with_min_y(0, None);

        // When
        let batch = teleport_player_to_spawn_out_of_bounds(
            &mut client_state,
            &server_state,
            (0.0, 10.0, 0.0),
            None,
        )
        .unwrap();
        let mut batch = batch.into_stream();

        // Then
        assert!(batch.next().await.is_none());
    }

    #[tokio::test]
    async fn test_should_teleport_once_two_packets() {
        // Given
        const STARTING_POSITION: f64 = 1.0;
        let mut client_state = client_state();
        client_state.set_position((0.0, STARTING_POSITION, 0.0));
        let server_state = server_state_with_min_y(0, None);

        // When
        let mut stream1 = teleport_player_to_spawn_out_of_bounds(
            &mut client_state,
            &server_state,
            (0.0, STARTING_POSITION, 0.0),
            None,
        )
        .unwrap()
        .into_stream();

        let mut stream2 = teleport_player_to_spawn_out_of_bounds(
            &mut client_state,
            &server_state,
            (0.0, STARTING_POSITION - FALL_SPEED, 0.0),
            None,
        )
        .unwrap()
        .into_stream();

        let subsequent_streams = (2..=10).map(|i| {
            teleport_player_to_spawn_out_of_bounds(
                &mut client_state,
                &server_state,
                (
                    0.0,
                    FALL_SPEED.mul_add(-f64::from(i), STARTING_POSITION),
                    0.0,
                ),
                None,
            )
            .unwrap()
            .into_stream()
        });

        // Then
        assert!(
            stream1.next().await.is_none(),
            "First packet should do nothing"
        );

        assert!(
            matches!(
                stream2.next().await.unwrap(),
                PacketRegistry::SynchronizePlayerPosition(_)
            ),
            "Second packet should trigger a teleport"
        );
        assert!(stream2.next().await.is_none());

        for (i, mut stream) in subsequent_streams.enumerate() {
            assert!(
                stream.next().await.is_none(),
                "Subsequent packet #{} should not trigger another teleport",
                i + 3
            );
        }
    }

    fn lobby_client(server_state: &ServerState) -> ClientState {
        let mut cs = client_state();
        cs.set_game_profile(crate::server::game_profile::GameProfile::new(
            "Steve",
            minecraft_protocol::prelude::Uuid::from_u128(1),
            None,
        ));
        cs.set_position((0.0, 64.0, 0.0));
        server_state.register_lobby_session(&mut cs).unwrap();
        cs
    }

    fn lobby_server_state() -> ServerState {
        let mut builder = ServerState::builder();
        builder.set_lobby_enabled(true);
        builder.build().unwrap()
    }

    #[test]
    fn invalid_positions_are_rejected_and_never_broadcast() {
        // These would otherwise be relayed to every observer (NaN entities,
        // overflowing deltas, or players far outside any world).
        let positions = [
            (f64::NAN, 64.0, 0.0),
            (0.0, f64::NAN, 0.0),
            (0.0, 64.0, f64::INFINITY),
            (f64::NEG_INFINITY, 64.0, 0.0),
            (1.0e300, 64.0, 0.0),
            (0.0, 64.0, -3.1e7),
            (0.0, 2.1e7, 0.0),
        ];
        for position in positions {
            let server_state = lobby_server_state();
            let mut cs = lobby_client(&server_state);

            teleport_player_to_spawn_out_of_bounds(
                &mut cs,
                &server_state,
                position,
                Some((90.0, 0.0)),
            )
            .unwrap();

            assert!(
                cs.take_pending_movement_plan().is_none(),
                "{position:?} was broadcast"
            );
            assert!(cs.should_kick().is_some(), "{position:?} was accepted");
            assert_eq!(cs.position(), (0.0, 64.0, 0.0));
        }
    }

    #[test]
    fn invalid_rotations_are_rejected() {
        for rotation in [(f32::NAN, 0.0), (0.0, f32::INFINITY)] {
            let server_state = lobby_server_state();
            let mut cs = lobby_client(&server_state);

            teleport_player_to_spawn_out_of_bounds(
                &mut cs,
                &server_state,
                (1.0, 64.0, 1.0),
                Some(rotation),
            )
            .unwrap();

            assert!(cs.take_pending_movement_plan().is_none());
            assert!(cs.should_kick().is_some(), "{rotation:?} was accepted");
        }
    }

    #[test]
    fn valid_movement_is_still_broadcast() {
        let server_state = lobby_server_state();
        let mut cs = lobby_client(&server_state);

        teleport_player_to_spawn_out_of_bounds(
            &mut cs,
            &server_state,
            (1.0, 64.0, 1.0),
            Some((90.0, 0.0)),
        )
        .unwrap();

        assert!(cs.take_pending_movement_plan().is_some());
        assert!(cs.should_kick().is_none());
    }
}
