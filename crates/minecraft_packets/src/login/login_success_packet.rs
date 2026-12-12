use crate::login::Property;
use minecraft_protocol::prelude::*;

/// This packet was introduced in 1.21.2, previous versions uses the GameProfilePacket.
#[derive(PacketOut)]
pub struct LoginSuccessPacket {
    uuid: UuidAsString,
    username: String,
    #[protocol_version(min = V1_16)]
    properties: LengthPaddedVec<Property>,
    /// Introduced in 26.2 (protocol 776): a per-session UUID.
    #[protocol_version(min = V26_2)]
    session_id: UuidAsLongs,
    #[protocol_version(min = V26_4)]
    options: u8,
}

impl LoginSuccessPacket {
    pub fn new(uuid: Uuid, username: impl ToString) -> Self {
        Self {
            uuid: uuid.into(),
            username: username.to_string(),
            properties: LengthPaddedVec::default(),
            session_id: Uuid::new_v4().into(),
            options: 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn login_options_follow_session_id_since_26_4() {
        let packet = LoginSuccessPacket::new(Uuid::nil(), "Steve");
        let mut previous = BinaryWriter::default();
        let mut current = BinaryWriter::default();
        packet
            .encode(&mut previous, ProtocolVersion::V26_3)
            .unwrap();
        packet.encode(&mut current, ProtocolVersion::V26_4).unwrap();
        assert_eq!(
            current.as_slice().split_last(),
            Some((&0, previous.as_slice()))
        );
    }
}
