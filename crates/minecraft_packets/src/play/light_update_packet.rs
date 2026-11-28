use minecraft_protocol::prelude::*;
use pico_structures::prelude::LightSection;

use crate::play::data::light_data::{Light, LightLayer};

#[derive(PacketOut)]
pub struct LightUpdatePacket {
    chunk_x: VarInt,
    chunk_z: VarInt,

    #[protocol_version(min = V1_16, max = V1_17_1)]
    trust_edges: bool,

    #[protocol_version(min = V1_14, max = V1_17_1)]
    legacy_light_data: LegacyLightData,
}

impl LightUpdatePacket {
    pub fn new_void(chunk_x: i32, chunk_z: i32, dimension_height: i32) -> Self {
        Self {
            chunk_x: VarInt::new(chunk_x),
            chunk_z: VarInt::new(chunk_z),
            trust_edges: true,
            legacy_light_data: LegacyLightData::new_void(dimension_height),
        }
    }

    pub fn from_light_data(
        chunk_x: i32,
        chunk_z: i32,
        sky_light_sections: &[LightSection],
        block_light_sections: &[LightSection],
        dimension_height: i32,
        highest_block_section: Option<usize>,
    ) -> Self {
        Self {
            chunk_x: VarInt::new(chunk_x),
            chunk_z: VarInt::new(chunk_z),
            trust_edges: true,
            legacy_light_data: LegacyLightData::from_light_data(
                sky_light_sections,
                block_light_sections,
                dimension_height,
                highest_block_section,
            ),
        }
    }
}

struct LegacyLightData {
    sky_light_mask: VarInt,
    block_light_mask: VarInt,
    empty_sky_light_mask: VarInt,
    empty_block_light_mask: VarInt,
    sky_light_arrays: LengthPaddedVec<Light>,
    block_light_arrays: LengthPaddedVec<Light>,
}

impl EncodePacket for LegacyLightData {
    fn encode(
        &self,
        writer: &mut BinaryWriter,
        protocol_version: ProtocolVersion,
    ) -> Result<(), BinaryWriterError> {
        if protocol_version.between_inclusive(ProtocolVersion::V1_17, ProtocolVersion::V1_17_1) {
            // 1.17/1.17.1: masks changed to BitSet, arrays gained a count prefix
            let to_bitset = |varint: &VarInt| -> BitSet {
                let val = varint.inner();
                if val == 0 {
                    BitSet::default()
                } else {
                    BitSet::new(vec![val as i64])
                }
            };
            to_bitset(&self.sky_light_mask).encode(writer, protocol_version)?;
            to_bitset(&self.block_light_mask).encode(writer, protocol_version)?;
            to_bitset(&self.empty_sky_light_mask).encode(writer, protocol_version)?;
            to_bitset(&self.empty_block_light_mask).encode(writer, protocol_version)?;
            // 1.17 format: VarInt count then arrays
            self.sky_light_arrays.encode(writer, protocol_version)?;
            self.block_light_arrays.encode(writer, protocol_version)?;
        } else {
            // 1.16.x: VarInt masks; arrays have NO count prefix — ViaVersion reads
            // exactly popcount(mask) arrays directly, then adds the count when rewriting
            // to 1.17 format.
            self.sky_light_mask.encode(writer, protocol_version)?;
            self.block_light_mask.encode(writer, protocol_version)?;
            self.empty_sky_light_mask.encode(writer, protocol_version)?;
            self.empty_block_light_mask
                .encode(writer, protocol_version)?;
            for light in self.sky_light_arrays.inner() {
                light.encode(writer, protocol_version)?;
            }
            for light in self.block_light_arrays.inner() {
                light.encode(writer, protocol_version)?;
            }
        }
        Ok(())
    }
}

impl LegacyLightData {
    fn from_light_data(
        sky_light_sections: &[LightSection],
        block_light_sections: &[LightSection],
        dimension_height: i32,
        highest_block_section: Option<usize>,
    ) -> Self {
        Self::from_layers(
            LightLayer::sky(sky_light_sections, dimension_height, highest_block_section),
            LightLayer::block(block_light_sections, dimension_height),
        )
    }

    fn new_void(dimension_height: i32) -> Self {
        Self::from_layers(
            LightLayer::void_sky(),
            LightLayer::void_block(dimension_height),
        )
    }

    fn from_layers(sky: LightLayer, block: LightLayer) -> Self {
        // 1.14–1.17 worlds are at most 16 sections tall (18 light sections),
        // so every mask fits a VarInt.
        let var_int = |mask: u64| VarInt::new(mask as i32);
        Self {
            sky_light_mask: var_int(sky.mask),
            block_light_mask: var_int(block.mask),
            empty_sky_light_mask: var_int(sky.empty_mask),
            empty_block_light_mask: var_int(block.empty_mask),
            sky_light_arrays: LengthPaddedVec::new(sky.arrays),
            block_light_arrays: LengthPaddedVec::new(block.arrays),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pico_structures::prelude::uniform_light_section;

    /// 16 world sections: open sky everywhere except a shaded section 0, and
    /// one lit block light section at world section 2.
    fn lit_packet() -> LightUpdatePacket {
        let mut sky = vec![uniform_light_section(15); 16];
        sky[0] = vec![0x7F; 2048].into();
        let mut block = vec![uniform_light_section(0); 16];
        block[2] = vec![0x10; 2048].into();
        LightUpdatePacket::from_light_data(3, -2, &sky, &block, 256, None)
    }

    #[test]
    fn v1_16_light_update_uses_var_int_masks_and_no_array_count() {
        // 1.16.x has no count prefix on light arrays; ViaVersion reads popcount(mask)
        // arrays implicitly, then adds the count prefix when rewriting to 1.17 format.
        let mut bytes = BinaryWriter::default();

        lit_packet()
            .encode(&mut bytes, ProtocolVersion::V1_16_2)
            .unwrap();

        let bytes = bytes.into_inner();
        // chunk_x=3, chunk_z=-2, trust_edges=true
        assert_eq!(&[0x03, 0xFE, 0xFF, 0xFF, 0xFF, 0x0F, 0x01], &bytes[..7]);
        // sky_light_mask=0b11 (edge below + shaded section; open sky above is
        // implicit), block_light_mask=1<<3, empty_sky=0,
        // empty_block=0x3FFFF & !(1<<3) = 0x3FFF7
        assert_eq!(&[0x03, 0x08, 0x00, 0xF7, 0xFF, 0x0F], &bytes[7..13]);
        // No count prefix: 13 header bytes + 3 arrays * 2050 bytes each
        assert_eq!(13 + (3 * 2050), bytes.len());
    }

    #[test]
    fn void_light_update_sends_no_arrays() {
        let packet = LightUpdatePacket::new_void(3, -2, 256);
        let mut bytes = BinaryWriter::default();

        packet.encode(&mut bytes, ProtocolVersion::V1_16_2).unwrap();

        let bytes = bytes.into_inner();
        // No sky data (client treats it as open sky), all block light empty.
        assert_eq!(&[0x00, 0x00, 0x00, 0xFF, 0xFF, 0x0F], &bytes[7..]);
    }

    #[test]
    fn v1_14_light_update_has_no_trust_edges() {
        let mut bytes = BinaryWriter::default();

        lit_packet()
            .encode(&mut bytes, ProtocolVersion::V1_14_4)
            .unwrap();

        let bytes = bytes.into_inner();
        // chunk_x=3, chunk_z=-2, then masks immediately; no trust_edges field.
        assert_eq!(
            &[0x03, 0xFE, 0xFF, 0xFF, 0xFF, 0x0F, 0x03, 0x08],
            &bytes[..8]
        );
        assert_eq!(12 + (3 * 2050), bytes.len());
    }

    #[test]
    fn v1_17_light_update_uses_bitset_masks() {
        // 1.17 changed light masks from VarInt to BitSet (VarInt length + i64 array).
        let mut bytes = BinaryWriter::default();

        lit_packet()
            .encode(&mut bytes, ProtocolVersion::V1_17)
            .unwrap();

        let bytes = bytes.into_inner();
        // chunk_x=3, chunk_z=-2, trust_edges=true
        assert_eq!(&[0x03, 0xFE, 0xFF, 0xFF, 0xFF, 0x0F, 0x01], &bytes[..7]);
        // sky_light_mask as BitSet: VarInt(1)=0x01, then i64(0b11)
        assert_eq!(&[0x01, 0, 0, 0, 0, 0, 0, 0, 0x03], &bytes[7..16]);
        // block_light_mask: i64(1 << 3)
        assert_eq!(&[0x01, 0, 0, 0, 0, 0, 0, 0, 0x08], &bytes[16..25]);
        // empty_sky_light_mask as BitSet: VarInt(0)
        assert_eq!(0x00, bytes[25]);
        // empty_block_light_mask: i64(0x3FFF7)
        assert_eq!(&[0x01, 0, 0, 0, 0, 0, 0x03, 0xFF, 0xF7], &bytes[26..35]);
        // Arrays have a count prefix in 1.17 format.
        assert_eq!(35 + (1 + 2 * 2050) + (1 + 2050), bytes.len());
    }
}
