use crate::server::batch::Batch;
use crate::server::client_state::ClientState;
use crate::server::packet_handler::{PacketHandler, PacketHandlerError};
use crate::server::packet_registry::PacketRegistry;
use crate::server_state::ServerState;
#[cfg(test)]
use minecraft_packets::status::data::status_response::StatusResponse;
use minecraft_packets::status::status_request_packet::StatusRequestPacket;
use minecraft_packets::status::status_response_packet::StatusResponsePacket;
use minecraft_protocol::prelude::ProtocolVersion;

impl PacketHandler for StatusRequestPacket {
    fn handle(
        &self,
        client_state: &mut ClientState,
        server_state: &ServerState,
    ) -> Result<Batch<PacketRegistry>, PacketHandlerError> {
        let mut batch = Batch::new();
        let client_protocol_version = client_state.protocol_version();
        let (version_string, version_number) =
            if client_protocol_version.is_any() || client_protocol_version.is_unsupported() {
                let oldest = ProtocolVersion::oldest().humanize();
                let latest = ProtocolVersion::latest().humanize();
                let version_string = format!("PicoLobby {oldest}-{latest}");
                (version_string, -1)
            } else {
                (
                    client_protocol_version.humanize().to_string(),
                    client_protocol_version.version_number(),
                )
            };

        let json = status_response_json(server_state, &version_string, version_number);
        let packet = StatusResponsePacket::from_json(json);
        batch.queue(|| PacketRegistry::StatusResponse(packet));
        Ok(batch)
    }
}

/// Builds the status response JSON, byte-identical to serializing a
/// [`StatusResponse`] (`version`, `players`, `description`, `favicon`,
/// `enforcesSecureChat`), but splicing in the MOTD and favicon that were
/// serialized once at load instead of re-rendering the MOTD and cloning +
/// re-escaping the base64 favicon on every ping.
fn status_response_json(
    server_state: &ServerState,
    version_name: &str,
    version_protocol: i32,
) -> String {
    use std::fmt::Write;

    // One lobby lock: the advertised count and the MOTD `{online}` share it.
    let online = server_state.online_players();
    let description = server_state.status_description_json(online);
    let fav_icon = server_state.status_fav_icon_json();
    let version_name = serde_json::to_string(version_name).unwrap_or_default();

    let mut json = String::with_capacity(
        128 + version_name.len() + description.len() + fav_icon.map_or(0, str::len),
    );
    json.push_str(r#"{"version":{"name":"#);
    json.push_str(&version_name);
    let _ = write!(
        json,
        r#","protocol":{version_protocol}}},"players":{{"max":{},"online":{}}},"description":"#,
        server_state.max_players(),
        server_state.server_list_online_players_from(online),
    );
    json.push_str(&description);
    if let Some(fav_icon) = fav_icon {
        json.push_str(r#","favicon":"#);
        json.push_str(fav_icon);
    }
    json.push_str(r#","enforcesSecureChat":false}"#);
    json
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::StreamExt;
    use minecraft_packets::handshaking::handshake_packet::HandshakePacket;

    fn client(server_state: &ServerState, protocol_version: i32) -> ClientState {
        let mut client_state = ClientState::default();
        let handshake_packet = HandshakePacket::localhost(protocol_version, 1);
        handshake_packet
            .handle(&mut client_state, server_state)
            .unwrap();
        client_state
    }

    fn server() -> ServerState {
        let mut server_state_builder = ServerState::builder();
        server_state_builder.set_reply_to_status(true);
        server_state_builder.set_allow_unsupported_versions(true);
        server_state_builder.build().unwrap()
    }

    /// The historical per-ping path: render the MOTD, clone the favicon and
    /// serialize a `StatusResponse`.
    fn uncached_status_json(server_state: &ServerState, name: &str, protocol: i32) -> String {
        let status_response = StatusResponse::new(
            name.to_string(),
            protocol,
            &server_state.motd(),
            server_state.server_list_online_players(),
            server_state.max_players(),
            server_state
                .status_fav_icon_json()
                .map(|json| serde_json::from_str::<String>(json).unwrap()),
        );
        StatusResponsePacket::from_status_response(&status_response)
            .json_response()
            .to_string()
    }

    #[test]
    fn spliced_status_json_matches_status_response_serialization() {
        let favicon =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../docs/public/favicon.png");
        for motd in [
            "",
            "A Minecraft Server",
            "<gold><bold>Pico\"Lobby\"</bold></gold> <gray>{online}/{max_players} on {server}",
            "<red>{player}</red>static",
        ] {
            for with_favicon in [false, true] {
                for show_count in [false, true] {
                    let mut builder = ServerState::builder();
                    builder
                        .description_text(motd)
                        .max_players(42)
                        .set_lobby_enabled(false)
                        .show_online_player_count(show_count);
                    if with_favicon {
                        builder.fav_icon(&favicon).unwrap();
                    }
                    let server_state = builder.build().unwrap();
                    server_state.increment();
                    server_state.increment();

                    for (name, protocol) in [("1.21.4", 769), ("PicoLobby 1.7.2-\"x\"", -1)] {
                        assert_eq!(
                            status_response_json(&server_state, name, protocol),
                            uncached_status_json(&server_state, name, protocol),
                            "motd {motd:?} favicon {with_favicon} show {show_count}"
                        );
                    }
                }
            }
        }
    }

    #[tokio::test]
    async fn test_should_respond_with_same_protocol_version_if_valid() {
        // Given
        let expected_protocol = 578;
        let server_state = server();
        let mut client_state = client(&server_state, expected_protocol);
        let status_request_packet = StatusRequestPacket::default();

        // When
        let batch = status_request_packet
            .handle(&mut client_state, &server_state)
            .unwrap();
        let mut batch = batch.into_stream();

        // Then
        let packet = batch.next().await.unwrap();
        assert!(matches!(
          packet,
          PacketRegistry::StatusResponse(ref status_packet)
           if status_packet.status_response().unwrap().version.protocol == expected_protocol
        ));
        assert!(batch.next().await.is_none());
    }

    #[tokio::test]
    async fn test_should_serialize_secure_chat_status_with_vanilla_field_name() {
        // Given
        let server_state = server();
        let mut client_state = client(&server_state, ProtocolVersion::V1_19_1.version_number());
        let status_request_packet = StatusRequestPacket::default();

        // When
        let batch = status_request_packet
            .handle(&mut client_state, &server_state)
            .unwrap();
        let mut batch = batch.into_stream();

        // Then
        let PacketRegistry::StatusResponse(status_packet) = batch.next().await.unwrap() else {
            panic!("expected status response packet");
        };
        assert!(
            status_packet
                .json_response()
                .contains("\"enforcesSecureChat\":false")
        );
        assert!(
            !status_packet
                .json_response()
                .contains("enforces_secure_chat")
        );
        assert!(batch.next().await.is_none());
    }

    #[tokio::test]
    async fn test_should_respond_with_any_version() {
        // Given
        let expected_protocol = -1;
        let server_state = server();
        let mut client_state = client(&server_state, expected_protocol);
        let status_request_packet = StatusRequestPacket::default();

        // When
        let batch = status_request_packet
            .handle(&mut client_state, &server_state)
            .unwrap();
        let mut batch = batch.into_stream();

        // Then
        let packet = batch.next().await.unwrap();
        assert!(matches!(
          packet,
          PacketRegistry::StatusResponse(ref status_packet)
           if status_packet.status_response().unwrap().version.protocol == expected_protocol
        ));
        assert!(batch.next().await.is_none());
    }

    #[tokio::test]
    async fn test_should_respond_with_latest_known_version_if_larger() {
        // Given
        let expected_protocol = i32::MAX;
        let server_state = server();
        let mut client_state = client(&server_state, expected_protocol);
        let status_request_packet = StatusRequestPacket::default();

        // When
        let batch = status_request_packet
            .handle(&mut client_state, &server_state)
            .unwrap();
        let mut batch = batch.into_stream();

        // Then
        let packet = batch.next().await.unwrap();
        assert!(matches!(
          packet,
          PacketRegistry::StatusResponse(ref status_packet)
           if status_packet.status_response().unwrap().version.protocol == ProtocolVersion::latest().version_number()
        ));
        assert!(batch.next().await.is_none());
    }

    #[tokio::test]
    async fn test_should_respond_with_oldest_known_version_if_smaller() {
        let test_values = [0, -3, i32::MIN];
        let server_state = server();

        for &expected_protocol in &test_values {
            // Given
            let mut client_state = client(&server_state, expected_protocol);
            let status_request_packet = StatusRequestPacket::default();

            // When
            let batch = status_request_packet
                .handle(&mut client_state, &server_state)
                .unwrap();
            let mut batch = batch.into_stream();

            // Then
            let packet = batch.next().await.unwrap();
            assert!(matches!(
                packet,
                PacketRegistry::StatusResponse(ref status_packet)
                    if status_packet.status_response().unwrap().version.protocol ==
                        ProtocolVersion::V1_7_2.version_number()
            ));
            assert!(batch.next().await.is_none());
        }
    }
}
