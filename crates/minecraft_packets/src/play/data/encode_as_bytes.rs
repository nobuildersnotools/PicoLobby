use minecraft_protocol::prelude::{
    BinaryWriter, BinaryWriterError, EncodePacket, ProtocolVersion, VarInt,
};

/// Writes the bytes produced by `encode_payload`, prefixed with their length
/// as a VarInt.
///
/// The VarInt's width depends on the payload size, so the payload is staged
/// in its own buffer sized by `capacity_hint` (avoiding regrowth) and then
/// copied once into `writer`.
pub fn encode_as_bytes(
    writer: &mut BinaryWriter,
    protocol_version: ProtocolVersion,
    capacity_hint: usize,
    encode_payload: impl FnOnce(&mut BinaryWriter) -> Result<(), BinaryWriterError>,
) -> Result<(), BinaryWriterError> {
    let mut payload_writer = BinaryWriter::with_capacity(capacity_hint);
    encode_payload(&mut payload_writer)?;

    VarInt::new(i32::try_from(payload_writer.len())?).encode(writer, protocol_version)?;
    writer.write_bytes(payload_writer.as_slice())?;
    Ok(())
}
