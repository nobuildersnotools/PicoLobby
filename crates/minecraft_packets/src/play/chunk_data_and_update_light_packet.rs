use crate::play::data::chunk_context::{VoidChunkContext, WorldContext};
use crate::play::data::chunk_data::ChunkData;
use crate::play::data::light_data::LightData;
use minecraft_protocol::prelude::*;

/// This packet is only mandatory for versions above 1.20.3,
/// thus the packet is only implemented to work on versions after 1.20.3.
/// The GameEventPacket must be sent before sending this one.
pub struct ChunkDataAndUpdateLightPacket {
    chunk_x: i32,
    chunk_z: i32,

    full_chunk: bool,

    /// If false, the client will recalculate lighting based on the old/new chunk data
    ignore_old_data: bool,

    chunk_data: ChunkData,

    /// If edges should be trusted for light updates.
    /// Up until 1.19.4 included
    trust_edges: bool,

    // TODO: Implement Update Light packet for versions prior to 1.18
    v1_18_light_data: LightData,
}

impl EncodePacket for ChunkDataAndUpdateLightPacket {
    fn encode(
        &self,
        writer: &mut BinaryWriter,
        protocol_version: ProtocolVersion,
    ) -> Result<(), BinaryWriterError> {
        self.chunk_x.encode(writer, protocol_version)?;
        self.chunk_z.encode(writer, protocol_version)?;

        // Up until 1.17.1: a bit per 16×16×16 section whose data is included,
        // least significant bit = bottom section. Derived from the chunk data
        // so the mask always matches the sections actually encoded.
        let primary_bit_mask = if protocol_version.is_before_inclusive(ProtocolVersion::V1_17_1) {
            self.chunk_data.section_mask(protocol_version)
        } else {
            0
        };

        if protocol_version.is_before_inclusive(ProtocolVersion::V1_15_2) {
            self.full_chunk.encode(writer, protocol_version)?;
            if protocol_version.is_before_inclusive(ProtocolVersion::V1_7_6) {
                (primary_bit_mask as u16).encode(writer, protocol_version)?;
                0u16.encode(writer, protocol_version)?;
            } else if protocol_version.is_before_inclusive(ProtocolVersion::V1_8) {
                (primary_bit_mask as u16).encode(writer, protocol_version)?;
            } else {
                VarInt::new(primary_bit_mask as i32).encode(writer, protocol_version)?;
            }
            self.chunk_data.encode(writer, protocol_version)?;
            return Ok(());
        }

        if protocol_version.is_before_inclusive(ProtocolVersion::V1_16_4) {
            self.full_chunk.encode(writer, protocol_version)?;
        }
        if protocol_version.is_before_inclusive(ProtocolVersion::V1_16_1) {
            self.ignore_old_data.encode(writer, protocol_version)?;
        }
        if protocol_version.between_inclusive(ProtocolVersion::V1_17, ProtocolVersion::V1_17_1) {
            LengthPaddedVec::new(vec![primary_bit_mask]).encode(writer, protocol_version)?;
        }
        if protocol_version.is_before_inclusive(ProtocolVersion::V1_16_4) {
            VarInt::new(primary_bit_mask as i32).encode(writer, protocol_version)?;
        }

        self.chunk_data.encode(writer, protocol_version)?;

        if protocol_version.between_inclusive(ProtocolVersion::V1_18, ProtocolVersion::V1_19_4) {
            self.trust_edges.encode(writer, protocol_version)?;
        }
        if protocol_version.is_after_inclusive(ProtocolVersion::V1_18) {
            self.v1_18_light_data.encode(writer, protocol_version)?;
        }

        Ok(())
    }
}

impl ChunkDataAndUpdateLightPacket {
    /// Index (bottom = 0) of the highest section that isn't entirely air.
    pub fn highest_non_air_section(&self) -> Option<usize> {
        self.chunk_data.highest_non_air_section()
    }

    pub fn void(context: VoidChunkContext) -> Self {
        Self::void_with_light_data(context, LightData::new_void(context.dimension_height))
    }

    pub fn void_for_protocol(context: VoidChunkContext, protocol_version: ProtocolVersion) -> Self {
        let light_data = if protocol_version.is_after_inclusive(ProtocolVersion::V1_18) {
            LightData::new_void(context.dimension_height)
        } else {
            LightData::default()
        };

        Self::void_with_light_data(context, light_data)
    }

    fn void_with_light_data(context: VoidChunkContext, light_data: LightData) -> Self {
        Self {
            chunk_x: context.chunk_x,
            chunk_z: context.chunk_z,
            full_chunk: true,
            ignore_old_data: false,
            chunk_data: ChunkData::void(context),
            trust_edges: true,
            v1_18_light_data: light_data,
        }
    }

    pub fn from_structure(
        chunk_context: VoidChunkContext,
        schematic_context: &WorldContext,
        protocol_version: ProtocolVersion,
    ) -> Self {
        let chunk_x = chunk_context.chunk_x;
        let chunk_z = chunk_context.chunk_z;
        let chunk_data =
            ChunkData::from_schematic(chunk_context, schematic_context, protocol_version);

        let light_data = if protocol_version.is_after_inclusive(ProtocolVersion::V1_18) {
            match (
                schematic_context
                    .world
                    .get_chunk_sky_light(chunk_x, chunk_z),
                schematic_context
                    .world
                    .get_chunk_block_light(chunk_x, chunk_z),
            ) {
                (Some(sky_light), Some(block_light)) => LightData::from_light_data(
                    sky_light,
                    block_light,
                    chunk_context.dimension_height,
                    chunk_data.highest_non_air_section(),
                ),
                _ => LightData::new_void(chunk_context.dimension_height),
            }
        } else {
            LightData::default()
        };

        Self {
            chunk_x,
            chunk_z,
            full_chunk: true,
            ignore_old_data: false,
            chunk_data,
            trust_edges: true,
            v1_18_light_data: light_data,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn void_packet() -> ChunkDataAndUpdateLightPacket {
        ChunkDataAndUpdateLightPacket::void(VoidChunkContext {
            chunk_x: 0,
            chunk_z: 0,
            biome_index: 1,
            dimension_height: 256,
            dimension_min_y: 0,
            has_sky_light: true,
        })
    }

    /// Sections 0 and 2 are stone; everything else is air.
    fn sparse_packet() -> ChunkDataAndUpdateLightPacket {
        let mut packet = void_packet();
        packet.chunk_data.fill_section(0, 1);
        packet.chunk_data.fill_section(2, 1);
        packet
    }

    #[test]
    fn v1_17_chunk_starts_with_section_bitset_then_heightmap() {
        for protocol_version in [ProtocolVersion::V1_17, ProtocolVersion::V1_17_1] {
            let mut writer = BinaryWriter::default();

            sparse_packet()
                .encode(&mut writer, protocol_version)
                .unwrap();

            let bytes = writer.into_inner();
            assert_eq!(
                0x01, bytes[8],
                "1.17 chunk section bitset must start immediately after chunk coordinates"
            );
            assert_eq!(
                &[0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x05],
                &bytes[9..17],
                "1.17 section bitset should only include the non-air sections"
            );
            assert_eq!(
                0x0A, bytes[17],
                "heightmap NBT root must follow the 1.17 section bitset"
            );
        }
    }

    #[test]
    fn v1_16_4_chunk_keeps_full_chunk_flag_before_primary_mask() {
        let mut writer = BinaryWriter::default();

        sparse_packet()
            .encode(&mut writer, ProtocolVersion::V1_16_4)
            .unwrap();

        let bytes = writer.into_inner();
        assert_eq!(0x01, bytes[8], "1.16.4 still includes full_chunk");
        assert_eq!(
            0x05, bytes[9],
            "1.16.4 primary mask should follow full_chunk"
        );
        assert_eq!(0x0A, bytes[10], "heightmap NBT root should follow the mask");
    }

    #[test]
    fn legacy_void_chunks_send_no_sections() {
        for protocol_version in [
            ProtocolVersion::V1_12_2,
            ProtocolVersion::V1_16_4,
            ProtocolVersion::V1_17_1,
        ] {
            let mut writer = BinaryWriter::default();
            void_packet().encode(&mut writer, protocol_version).unwrap();
            assert!(
                writer.len() < 8 * 1024,
                "void chunk for {protocol_version:?} is {} bytes",
                writer.len()
            );
        }
    }
}
