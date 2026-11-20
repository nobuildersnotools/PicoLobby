use crate::handlers::play::player_command::handle_crouch_change;
use crate::server::batch::Batch;
use crate::server::client_state::ClientState;
use crate::server::packet_handler::{PacketHandler, PacketHandlerError};
use crate::server::packet_registry::PacketRegistry;
use crate::server_state::ServerState;
use minecraft_packets::play::player_input_packet::PlayerInputPacket;

impl PacketHandler for PlayerInputPacket {
    fn handle(
        &self,
        client_state: &mut ClientState,
        server_state: &ServerState,
    ) -> Result<Batch<PacketRegistry>, PacketHandlerError> {
        let Some(shift) = self.shift() else {
            return Ok(Batch::new());
        };

        handle_crouch_change(client_state, server_state, shift);
        Ok(Batch::new())
    }
}
