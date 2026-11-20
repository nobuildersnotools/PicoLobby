use crate::handlers::play::visibility_toggle::handle_visibility_toggle;
use crate::server::batch::Batch;
use crate::server::client_state::ClientState;
use crate::server::packet_handler::{PacketHandler, PacketHandlerError};
use crate::server::packet_registry::PacketRegistry;
use crate::server_state::ServerState;
use minecraft_packets::play::close_container_packet::CloseContainerPacket;
use minecraft_packets::play::legacy_use_item_packet::LegacyUseItemPacket;
use minecraft_packets::play::open_screen_packet::OpenScreenPacket;
use minecraft_packets::play::server_bound_set_held_item_packet::ServerBoundSetHeldItemPacket;
use minecraft_packets::play::set_container_content_packet::SetContainerContentPacket;
use minecraft_packets::play::use_item_packet::UseItemPacket;
use pico_text_component::prelude::Component;
use tracing::debug;

impl PacketHandler for ServerBoundSetHeldItemPacket {
    fn handle(
        &self,
        client_state: &mut ClientState,
        _server_state: &ServerState,
    ) -> Result<Batch<PacketRegistry>, PacketHandlerError> {
        client_state.set_selected_hotbar_slot(self.selected_slot());
        Ok(Batch::new())
    }
}

impl PacketHandler for UseItemPacket {
    fn handle(
        &self,
        client_state: &mut ClientState,
        server_state: &ServerState,
    ) -> Result<Batch<PacketRegistry>, PacketHandlerError> {
        if !self.is_main_hand() {
            return Ok(Batch::new());
        }

        if let Some(batch) = handle_visibility_toggle(client_state, server_state) {
            return Ok(batch);
        }

        Ok(open_selector_for_selected_slot(client_state, server_state))
    }
}

impl PacketHandler for LegacyUseItemPacket {
    fn handle(
        &self,
        client_state: &mut ClientState,
        server_state: &ServerState,
    ) -> Result<Batch<PacketRegistry>, PacketHandlerError> {
        if let Some(batch) = handle_visibility_toggle(client_state, server_state) {
            return Ok(batch);
        }

        Ok(open_selector_for_selected_slot(client_state, server_state))
    }
}

fn open_selector_for_selected_slot(
    client_state: &mut ClientState,
    server_state: &ServerState,
) -> Batch<PacketRegistry> {
    let Some(selector) = server_state.lobby_selector() else {
        return Batch::new();
    };

    if client_state.selected_hotbar_slot() != selector.hotbar_slot {
        return Batch::new();
    }

    let destinations = server_state.lobby_destinations();
    if destinations.is_empty() || !client_state.check_use_item_rate_limit() {
        return Batch::new();
    }

    debug!(
        "{} opened server selector via hotbar slot {}",
        client_state.get_username(),
        selector.hotbar_slot
    );

    let mut batch = Batch::new();
    let version = client_state.protocol_version();

    // Close any already-open selector window before opening a new one.
    if let Some(old) = client_state.take_open_selector() {
        let wid = old.window_id;
        batch.queue(move || {
            PacketRegistry::ClientBoundCloseContainer(CloseContainerPacket::new(wid))
        });
    }

    let window_id = client_state.allocate_window_id();
    let state = server_state.selector_menu(window_id, version);

    let title = selector
        .display_name()
        .cloned()
        .unwrap_or_else(|| Component::new("Server Selector"));

    let open_pkt = OpenScreenPacket::new(window_id, title);
    batch.queue(|| PacketRegistry::OpenScreen(open_pkt));

    let content_pkt =
        SetContainerContentPacket::new(window_id, state.state_id, state.slots.to_vec());
    batch.queue(|| PacketRegistry::SetContainerContent(content_pkt));

    client_state.set_open_selector(state);

    batch
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::configuration::lobby::SelectorItemConfig;
    use crate::server_state::LobbyDestination;
    use minecraft_protocol::prelude::ProtocolVersion;

    fn server_with_selector(slot: u8) -> ServerState {
        let mut builder = ServerState::builder();
        builder
            .set_lobby_enabled(true)
            .set_lobby_destinations(vec![LobbyDestination::new(
                "survival", "Survival", "survival",
            )])
            .unwrap()
            .set_lobby_selector(Some(SelectorItemConfig {
                slot,
                item: "minecraft:compass".to_string(),
                display_name: None,
                lore: vec![],
                filler: None,
            }))
            .unwrap();
        builder.build().unwrap()
    }

    fn client(slot: u8) -> ClientState {
        let mut client = ClientState::default();
        client.set_protocol_version(ProtocolVersion::V1_21);
        client.set_selected_hotbar_slot(slot);
        client
    }

    #[test]
    fn rapid_selector_opens_are_rate_limited() {
        // Every open logs a line and re-arms a selector click, which sends a
        // proxy connect request, so spam must be throttled.
        let server = server_with_selector(4);
        let mut client = client(4);

        let first = open_selector_for_selected_slot(&mut client, &server).into_vec();
        let second = open_selector_for_selected_slot(&mut client, &server).into_vec();

        assert!(!first.is_empty());
        assert!(second.is_empty(), "second open must be ignored");
    }
}
