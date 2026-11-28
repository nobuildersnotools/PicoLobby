use minecraft_protocol::prelude::*;
use pico_structures::prelude::{LightSection, is_uniform_light, uniform_light_section};
use std::sync::Arc;

#[derive(PacketOut, Default)]
pub struct LightData {
    sky_light_mask: BitSet,
    block_light_mask: BitSet,
    empty_sky_light_mask: BitSet,
    empty_block_light_mask: BitSet,
    sky_light_arrays: LengthPaddedVec<Light>,
    block_light_arrays: LengthPaddedVec<Light>,
}

#[derive(Default, Clone)]
pub struct Light {
    /// Length of the following array is always 2048
    /// There is 1 array for each bit set to true in the light mask, starting with the lowest value. Half a byte per light value. Indexed ((y<<8) | (z<<4) | x) / 2 If there's a remainder, masked 0xF0 else 0x0F.
    /// Shares the world's section allocation; nothing is copied until encode.
    block_light_array: LightSection,
}

impl EncodePacket for Light {
    fn encode(
        &self,
        writer: &mut BinaryWriter,
        protocol_version: ProtocolVersion,
    ) -> Result<(), BinaryWriterError> {
        VarInt::new(i32::try_from(self.block_light_array.len())?)
            .encode(writer, protocol_version)?;
        writer.write_bytes(&self.block_light_array)?;
        Ok(())
    }
}

/// One light layer (sky or block) of a chunk column as sent on the wire: a
/// bit per light section (one below the world, one per world section, one
/// above) in either `mask` (an array follows) or `empty_mask` (all zero).
/// Sections in neither mask are left for the client to infer, like vanilla.
#[derive(Default)]
pub(crate) struct LightLayer {
    pub mask: u64,
    pub empty_mask: u64,
    pub arrays: Vec<Light>,
}

impl LightLayer {
    /// Block light: all-dark sections only set their `empty_mask` bit, the
    /// way vanilla sends existing-but-empty block light layers.
    pub fn block(sections: &[LightSection], dimension_height: i32) -> Self {
        let mut layer = Self::default();
        for (index, section) in light_column(sections, dimension_height, 0).enumerate() {
            layer.push(index, section);
        }
        layer
    }

    /// Sky light, sent like a vanilla server: every section up to the one
    /// above the highest non-air world section (`highest_block_section`, a
    /// world section index), and up to the highest section that isn't fully
    /// lit. The fully-lit open sky above that is omitted from both masks:
    /// clients (1.14+) resolve sky light for a section without data by looking
    /// upwards, and read 15 above the highest section that has data.
    pub fn sky(
        sections: &[LightSection],
        dimension_height: i32,
        highest_block_section: Option<usize>,
    ) -> Self {
        let column: Vec<LightSection> = light_column(sections, dimension_height, 15).collect();
        let shaded = column
            .iter()
            .rposition(|section| !is_uniform_light(section, 15))
            .map_or(0, |top| top + 1);
        // World section `i` is light section `i + 1`; include the one above.
        let above_blocks = highest_block_section.map_or(0, |section| section + 3);
        let sent = shaded.max(above_blocks).min(column.len());

        let mut layer = Self::default();
        for (index, section) in column.into_iter().take(sent).enumerate() {
            layer.push(index, section);
        }
        layer
    }

    pub fn void_sky() -> Self {
        Self::default()
    }

    pub fn void_block(dimension_height: i32) -> Self {
        Self {
            empty_mask: all_sections_mask(dimension_height),
            ..Self::default()
        }
    }

    fn push(&mut self, index: usize, section: LightSection) {
        if is_uniform_light(&section, 0) {
            self.empty_mask |= 1 << index;
        } else {
            self.mask |= 1 << index;
            self.arrays.push(Light {
                block_light_array: section,
            });
        }
    }
}

/// Number of light sections for a dimension: one per world section plus one
/// below and one above.
pub(crate) const fn total_light_sections(dimension_height: i32) -> usize {
    (dimension_height / 16 + 2) as usize
}

fn all_sections_mask(dimension_height: i32) -> u64 {
    (1u64 << total_light_sections(dimension_height)) - 1
}

/// The world's light sections for a column, laid out per light section: the
/// `edge` level below the world, one entry per `sections` (truncated to the
/// dimension height), then `edge` up to and including the section above.
fn light_column(
    sections: &[LightSection],
    dimension_height: i32,
    edge: u8,
) -> impl Iterator<Item = LightSection> + '_ {
    let total = total_light_sections(dimension_height);
    let edge_section = uniform_light_section(edge);
    std::iter::once(Arc::clone(&edge_section))
        .chain(sections.iter().take(total - 2).cloned())
        .chain(std::iter::repeat(edge_section))
        .take(total)
}

fn bit_set(mask: u64) -> BitSet {
    if mask == 0 {
        BitSet::default()
    } else {
        BitSet::new(vec![mask as i64])
    }
}

impl LightData {
    /// `highest_block_section`: index of the highest world section that
    /// isn't entirely air, if any (see [`LightLayer::sky`]).
    pub fn from_light_data(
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

    pub fn new_void(dimension_height: i32) -> Self {
        Self::from_layers(
            LightLayer::void_sky(),
            LightLayer::void_block(dimension_height),
        )
    }

    fn from_layers(sky: LightLayer, block: LightLayer) -> Self {
        Self {
            sky_light_mask: bit_set(sky.mask),
            block_light_mask: bit_set(block.mask),
            empty_sky_light_mask: bit_set(sky.empty_mask),
            empty_block_light_mask: bit_set(block.empty_mask),
            sky_light_arrays: LengthPaddedVec::new(sky.arrays),
            block_light_arrays: LengthPaddedVec::new(block.arrays),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn section(byte: u8) -> LightSection {
        vec![byte; 2048].into()
    }

    #[test]
    fn sky_layer_omits_fully_lit_sections_above_the_terrain() {
        // World sections 0..16: section 0 partly shaded, the rest open sky.
        let mut sky = vec![uniform_light_section(15); 16];
        sky[0] = section(0x7F);

        let layer = LightLayer::sky(&sky, 256, None);

        // Light section 0 (below the world, full sky edge) and 1 (shaded)
        // carry arrays; everything above is implicit full sky.
        assert_eq!(layer.mask, 0b11);
        assert_eq!(layer.empty_mask, 0);
        assert_eq!(layer.arrays.len(), 2);
    }

    #[test]
    fn sky_layer_covers_the_section_above_the_highest_blocks() {
        // Fully lit everywhere, but world section 3 has blocks (e.g. glass):
        // light sections 0..=5 are sent like vanilla, the rest is implicit.
        let sky = vec![uniform_light_section(15); 16];

        let layer = LightLayer::sky(&sky, 256, Some(3));

        assert_eq!(layer.mask, 0b11_1111);
        assert_eq!(layer.arrays.len(), 6);
        assert_eq!(LightLayer::sky(&sky, 256, Some(15)).arrays.len(), 18);
    }

    #[test]
    fn sky_layer_marks_dark_sections_as_empty() {
        let mut sky = vec![uniform_light_section(15); 16];
        sky[0] = uniform_light_section(0);
        sky[1] = section(0x7F);

        let layer = LightLayer::sky(&sky, 256, None);

        assert_eq!(layer.mask, 0b101);
        assert_eq!(layer.empty_mask, 0b010);
        assert_eq!(layer.arrays.len(), 2);
    }

    #[test]
    fn block_layer_sends_only_lit_sections() {
        let mut block = vec![uniform_light_section(0); 16];
        block[3] = section(0x10);

        let layer = LightLayer::block(&block, 256);

        assert_eq!(layer.mask, 1 << 4);
        assert_eq!(layer.empty_mask, ((1 << 18) - 1) & !(1 << 4));
        assert_eq!(layer.arrays.len(), 1);
    }

    #[test]
    fn light_column_is_truncated_to_dimension_height() {
        let sky = vec![section(0x7F); 40];
        let layer = LightLayer::sky(&sky, 256, None);
        assert_eq!(layer.arrays.len(), 17, "edge below + 16 world sections");
    }

    #[test]
    fn void_light_data_has_no_arrays() {
        let mut writer = BinaryWriter::default();
        LightData::new_void(384)
            .encode(&mut writer, ProtocolVersion::V1_20_5)
            .unwrap();
        // sky mask (empty), block mask (empty), empty sky mask (empty),
        // empty block mask (1 long), sky arrays (0), block arrays (0).
        assert_eq!(
            writer.into_inner(),
            [0, 0, 0, 1, 0, 0, 0, 0, 0x03, 0xFF, 0xFF, 0xFF, 0, 0]
        );
    }
}
