use minecraft_protocol::prelude::*;

#[derive(PacketOut)]
pub struct TransferPacket {
    // TODO should this be named PlayTransferPacket since there are also configuration phase transfers?
    pub host: String,
    pub port: VarInt,
    /// 26.4 appended a `Map<String, String>` of transfer properties; we always
    /// send it empty, which on the wire is just its VarInt entry count.
    #[protocol_version(min = V26_4)]
    property_count: VarInt,
}

impl TransferPacket {
    pub fn new(host: &str, port: &VarInt) -> Self {
        Self {
            host: host.to_owned(),
            port: port.clone(),
            property_count: VarInt::new(0),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transfer_gains_empty_properties_map_at_26_4() {
        let packet = TransferPacket::new("a", &VarInt::new(25565));
        let host_and_port = [1, b'a', 0xdd, 0xc7, 0x01];
        for (version, trailing) in [
            (ProtocolVersion::V26_3, &[][..]),
            (ProtocolVersion::V26_4, &[0][..]),
            (ProtocolVersion::V26_4_1, &[0][..]),
        ] {
            let mut writer = BinaryWriter::default();
            packet.encode(&mut writer, version).unwrap();
            assert_eq!(
                writer.as_slice(),
                [&host_and_port[..], trailing].concat(),
                "{version:?}"
            );
        }
    }
}
