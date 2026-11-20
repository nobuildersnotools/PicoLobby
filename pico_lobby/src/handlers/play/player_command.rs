use crate::server::batch::Batch;
use crate::server::client_state::ClientState;
use crate::server::packet_handler::{PacketHandler, PacketHandlerError};
use crate::server::packet_registry::PacketRegistry;
use crate::server_state::ServerState;
use minecraft_packets::play::player_command_packet::PlayerCommandPacket;
use std::time::Duration;

/// Minimum interval between two crouch broadcasts from the same client. Each
/// broadcast fans out to every player's shared, lossy queue, so an unthrottled
/// toggle flood would push join/leave and chat packets out of those queues.
const METADATA_BROADCAST_MIN_INTERVAL: Duration = Duration::from_millis(100);

impl PacketHandler for PlayerCommandPacket {
    fn handle(
        &self,
        client_state: &mut ClientState,
        server_state: &ServerState,
    ) -> Result<Batch<PacketRegistry>, PacketHandlerError> {
        let Some(crouching) = self.crouching_change() else {
            return Ok(Batch::new());
        };

        if self.entity_id() != client_state.entity_id() {
            return Ok(Batch::new());
        }

        handle_crouch_change(client_state, server_state, crouching);
        Ok(Batch::new())
    }
}

/// Records a crouch change and broadcasts it, unless broadcasts are being
/// throttled; a throttled change is sent later by
/// [`flush_deferred_crouch_broadcast`].
pub fn handle_crouch_change(
    client_state: &mut ClientState,
    server_state: &ServerState,
    crouching: bool,
) {
    // The lobby state is always updated so newcomers see the current pose.
    let Some(plan) =
        server_state.update_lobby_crouching_with_metadata_plan(client_state, crouching)
    else {
        return;
    };
    if client_state.check_metadata_broadcast_rate_limit(METADATA_BROADCAST_MIN_INTERVAL) {
        client_state.set_metadata_broadcast_deferred(false);
        client_state.set_pending_metadata_plan(plan);
    } else {
        client_state.set_metadata_broadcast_deferred(true);
    }
}

/// Broadcasts the current crouch state if a change was throttled. Called on
/// movement, which clients send at least once a second, so observers never
/// keep a stale pose.
pub fn flush_deferred_crouch_broadcast(client_state: &mut ClientState, server_state: &ServerState) {
    if !client_state.metadata_broadcast_deferred()
        || !client_state.check_metadata_broadcast_rate_limit(METADATA_BROADCAST_MIN_INTERVAL)
    {
        return;
    }
    client_state.set_metadata_broadcast_deferred(false);
    if let Some(plan) = server_state.plan_lobby_metadata_broadcast(client_state) {
        client_state.set_pending_metadata_plan(plan);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::handlers::play::set_player_position_and_rotation::teleport_player_to_spawn_out_of_bounds;
    use crate::server::game_profile::GameProfile;
    use minecraft_protocol::prelude::{BinaryReader, DecodePacket, ProtocolVersion, Uuid, VarInt};

    const START_SNEAKING: i32 = 0;
    const STOP_SNEAKING: i32 = 1;

    fn lobby_server() -> ServerState {
        let mut builder = ServerState::builder();
        builder.set_lobby_enabled(true);
        builder.build().unwrap()
    }

    fn lobby_client(server: &ServerState, id: u128) -> ClientState {
        let mut client = ClientState::default();
        client.set_protocol_version(ProtocolVersion::V1_21);
        client.set_game_profile(GameProfile::new(
            &format!("Player{id}"),
            Uuid::from_u128(id),
            None,
        ));
        server.register_lobby_session(&mut client).unwrap();
        client
    }

    fn sneak(client: &ClientState, action: i32) -> PlayerCommandPacket {
        let mut data = VarInt::new(client.entity_id()).to_bytes().unwrap();
        data.extend(VarInt::new(action).to_bytes().unwrap());
        data.push(0);
        let mut reader = BinaryReader::new(&data);
        PlayerCommandPacket::decode(&mut reader, ProtocolVersion::V1_21).unwrap()
    }

    #[test]
    fn rapid_crouch_toggles_are_not_all_broadcast() {
        // Each broadcast fans out to every player's shared, lossy queue; an
        // unthrottled toggle flood pushes join/leave and chat packets out.
        let server = lobby_server();
        let _observer = lobby_client(&server, 1);
        let mut client = lobby_client(&server, 2);

        sneak(&client, START_SNEAKING)
            .handle(&mut client, &server)
            .unwrap();
        assert!(client.take_pending_metadata_plan().is_some());

        sneak(&client, STOP_SNEAKING)
            .handle(&mut client, &server)
            .unwrap();
        assert!(client.take_pending_metadata_plan().is_none());
    }

    #[test]
    fn throttled_crouch_state_is_sent_with_the_next_movement() {
        let server = lobby_server();
        let _observer = lobby_client(&server, 1);
        let mut client = lobby_client(&server, 2);

        sneak(&client, START_SNEAKING)
            .handle(&mut client, &server)
            .unwrap();
        client.take_pending_metadata_plan();
        sneak(&client, STOP_SNEAKING)
            .handle(&mut client, &server)
            .unwrap();
        client.take_pending_metadata_plan();

        std::thread::sleep(Duration::from_millis(150));
        teleport_player_to_spawn_out_of_bounds(&mut client, &server, (0.0, 0.0, 0.0), None)
            .unwrap();

        let plan = client
            .take_pending_metadata_plan()
            .expect("final crouch state must reach observers");
        assert!(!plan.crouching);
    }
}
