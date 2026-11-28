use crate::play::data::chunk_context::{VoidChunkContext, WorldContext};
use crate::play::data::chunk_section::ChunkSection;
use crate::play::data::encode_as_bytes::encode_as_bytes;
use crate::play::data::palette_container::PaletteContainer;
use blocks_report::{BlockEntityTypeLookup, get_block_entity_lookup};
use flate2::Compression;
use flate2::write::ZlibEncoder;
use minecraft_protocol::prelude::*;
use pico_nbt::{IndexMap, Value};
use std::collections::HashMap;
use std::io::Write;

fn height_maps(protocol_version: ProtocolVersion) -> Value {
    // The MOTION_BLOCKING heightmap stores 256 entries of 9 bits each. Prior to
    // 1.16 these are packed as an uninterrupted bit stream where entries may span
    // long boundaries, using exactly ceil(256 * 9 / 64) = 36 longs. From 1.16 on,
    // entries no longer span longs (7 per long, one padding bit each), needing
    // ceil(256 / 7) = 37 longs. Sending 37 longs to a 1.14/1.15 client makes its
    // BitStorage copy past the end of its 36-long backing array.
    let long_count = if protocol_version.is_before_inclusive(ProtocolVersion::V1_15_2) {
        36
    } else {
        37
    };
    let mut compound = IndexMap::new();
    compound.insert(
        "MOTION_BLOCKING".to_string(),
        Value::LongArray(vec![0; long_count]),
    );
    Value::Compound(compound)
}

pub struct ChunkData {
    v1_21_5_height_maps: LengthPaddedVec<HeightMap>,

    /// Biome IDs, ordered by x then z then y, in 4×4×4 blocks.
    /// Up until 1.17.1 included
    v1_16_2_biomes: LengthPaddedVec<VarInt>,

    /// This array is always of length 1024
    biomes: Vec<i32>,

    /// Every section of the column, bottom to top. 1.18+ clients get all of
    /// them; older clients only get those in [`Self::section_mask`].
    sections: Vec<ChunkSection>,

    // 1.17 and below
    block_entities: LengthPaddedVec<Value>,

    // 1.18+
    v1_18_block_entities: LengthPaddedVec<ChunkBlockEntity>,

    /// Pre-1.14 only: whether sections carry inline sky light arrays.
    has_sky_light: bool,
}

impl EncodePacket for ChunkData {
    fn encode(
        &self,
        writer: &mut BinaryWriter,
        protocol_version: ProtocolVersion,
    ) -> Result<(), BinaryWriterError> {
        if protocol_version.is_before_inclusive(ProtocolVersion::V1_15_2) {
            self.encode_pre_v1_16(writer, protocol_version)?;
            return Ok(());
        }

        if protocol_version.is_before_inclusive(ProtocolVersion::V1_21_4) {
            height_maps(protocol_version).encode(writer, protocol_version)?;
        } else {
            self.v1_21_5_height_maps.encode(writer, protocol_version)?;
        }

        if protocol_version.between_inclusive(ProtocolVersion::V1_16_2, ProtocolVersion::V1_17_1) {
            self.v1_16_2_biomes.encode(writer, protocol_version)?;
        }

        if protocol_version.is_before_inclusive(ProtocolVersion::V1_16_1) {
            self.biomes.encode(writer, protocol_version)?;
        }

        let sections = if protocol_version.is_after_inclusive(ProtocolVersion::V1_18) {
            self.sections.iter().collect()
        } else {
            self.sent_sections(protocol_version)
        };
        encode_as_bytes(writer, protocol_version, sections.len() * 1024, |payload| {
            sections
                .iter()
                .try_for_each(|section| section.encode(payload, protocol_version))
        })?;

        if protocol_version.is_before_inclusive(ProtocolVersion::V1_17_1) {
            self.block_entities.encode(writer, protocol_version)?;
        } else {
            self.v1_18_block_entities.encode(writer, protocol_version)?;
        }

        Ok(())
    }
}

impl ChunkData {
    /// Sections sent to pre-1.18 clients, as a bit per section (bottom = bit
    /// 0): every section that isn't entirely air. Clients treat missing
    /// sections as air with sky light derived from the height map, like a
    /// vanilla server's empty sections. Before 1.9 a full chunk with an empty
    /// mask means "unload this chunk", so those clients always get at least
    /// the bottom section.
    pub fn section_mask(&self, protocol_version: ProtocolVersion) -> u64 {
        let mask = self
            .sections
            .iter()
            .take(64)
            .enumerate()
            .filter(|(_, section)| !is_single_block_section(section, 0))
            .fold(0u64, |mask, (index, _)| mask | (1 << index));

        if mask == 0
            && !self.sections.is_empty()
            && protocol_version.is_before_inclusive(ProtocolVersion::V1_8)
        {
            1
        } else {
            mask
        }
    }

    /// Index (bottom = 0) of the highest section that isn't entirely air.
    pub fn highest_non_air_section(&self) -> Option<usize> {
        self.sections
            .iter()
            .rposition(|section| !is_single_block_section(section, 0))
    }

    /// Fills section `index` with the native block id `id` (0 = air).
    #[cfg(test)]
    pub(crate) fn fill_section(&mut self, index: usize, id: i32) {
        let section = &mut self.sections[index];
        section.block_states = PaletteContainer::single_valued(id);
        section.block_count = if id == 0 { 0 } else { 4096 };
    }

    fn sent_sections(&self, protocol_version: ProtocolVersion) -> Vec<&ChunkSection> {
        let mask = self.section_mask(protocol_version);
        self.sections
            .iter()
            .take(64)
            .enumerate()
            .filter(|(index, _)| mask & (1 << index) != 0)
            .map(|(_, section)| section)
            .collect()
    }

    pub fn void(context: VoidChunkContext) -> Self {
        let section_count = context.dimension_height / ChunkSection::SECTION_SIZE;

        Self {
            v1_21_5_height_maps: LengthPaddedVec::new(vec![HeightMap {
                height_map_type: VarInt::new(4), // Motionblock type
                data: LengthPaddedVec::new(vec![0; 37]),
            }]),
            v1_16_2_biomes: LengthPaddedVec::new(vec![VarInt::new(context.biome_index); 1024]),
            biomes: vec![context.biome_index; 1024],
            sections: vec![ChunkSection::void(context.biome_index); section_count as usize],
            block_entities: LengthPaddedVec::default(),
            v1_18_block_entities: LengthPaddedVec::default(),
            has_sky_light: context.has_sky_light,
        }
    }

    pub fn from_schematic(
        chunk_context: VoidChunkContext,
        schematic_context: &WorldContext,
        protocol_version: ProtocolVersion,
    ) -> Self {
        let mut data = Vec::new();
        let negative_section_count =
            chunk_context.dimension_min_y.abs() / ChunkSection::SECTION_SIZE;
        let positive_section_count =
            chunk_context.dimension_height / ChunkSection::SECTION_SIZE - negative_section_count;

        for section_y in -negative_section_count..positive_section_count {
            let coordinates =
                Coordinates::new(chunk_context.chunk_x, section_y, chunk_context.chunk_z);
            let section = ChunkSection::from_schematic(
                schematic_context,
                coordinates,
                chunk_context.biome_index,
            );
            data.push(section);
        }

        let block_entity_lookup = get_block_entity_lookup(protocol_version);

        // Process block entities for this chunk
        let (block_entities_legacy, block_entities) = Self::collect_chunk_block_entities(
            &chunk_context,
            schematic_context,
            &block_entity_lookup,
            protocol_version,
        );

        Self {
            v1_21_5_height_maps: LengthPaddedVec::new(vec![HeightMap {
                height_map_type: VarInt::new(4), // Motionblock type
                data: LengthPaddedVec::new(vec![0; 37]),
            }]),
            v1_16_2_biomes: LengthPaddedVec::new(vec![
                VarInt::new(chunk_context.biome_index);
                1024
            ]),
            biomes: vec![chunk_context.biome_index; 1024],
            sections: data,
            block_entities: LengthPaddedVec::new(block_entities_legacy),
            v1_18_block_entities: LengthPaddedVec::new(block_entities),
            has_sky_light: chunk_context.has_sky_light,
        }
    }

    fn collect_chunk_block_entities(
        chunk_context: &VoidChunkContext,
        schematic_context: &WorldContext,
        block_entity_lookup: &BlockEntityTypeLookup,
        protocol_version: ProtocolVersion,
    ) -> (Vec<Value>, Vec<ChunkBlockEntity>) {
        let mut block_entities = Vec::new();
        let mut v1_18_block_entities = Vec::new();

        // Get pre-computed block entities for this chunk
        let Some(entities) = schematic_context
            .world
            .get_chunk_block_entities(chunk_context.chunk_x, chunk_context.chunk_z)
        else {
            return (block_entities, v1_18_block_entities);
        };

        // Iterate through all block entities
        for entity_data in entities {
            let Some(protocol_id) =
                block_entity_lookup.get_type_id(&entity_data.get_block_entity_type().to_string())
            else {
                continue;
            };

            let Ok(nbt) = entity_data.to_nbt(protocol_version) else {
                continue;
            };

            let coordinates = entity_data.get_position() + schematic_context.paste_origin;

            if protocol_version.is_after_inclusive(ProtocolVersion::V1_18) {
                v1_18_block_entities.push(ChunkBlockEntity::new(
                    coordinates.x(),
                    coordinates.y(),
                    coordinates.z(),
                    VarInt::new(protocol_id),
                    nbt,
                ));
            } else if let Value::Compound(mut fields) = nbt {
                fields.insert(
                    "id".into(),
                    entity_data.block_entity_type.to_string().into(),
                );
                fields.insert("x".into(), Value::Int(coordinates.x()));
                fields.insert("y".into(), Value::Int(coordinates.y()));
                fields.insert("z".into(), Value::Int(coordinates.z()));
                block_entities.push(Value::Compound(fields));
            }
        }

        (block_entities, v1_18_block_entities)
    }

    fn encode_pre_v1_16(
        &self,
        writer: &mut BinaryWriter,
        protocol_version: ProtocolVersion,
    ) -> Result<(), BinaryWriterError> {
        if protocol_version.is_after_inclusive(ProtocolVersion::V1_14) {
            height_maps(protocol_version).encode(writer, protocol_version)?;
        }

        if protocol_version.is_after_inclusive(ProtocolVersion::V1_15) {
            self.biomes.encode(writer, protocol_version)?;
        }

        let sections = self.sent_sections(protocol_version);
        let mut payload_writer = BinaryWriter::default();
        encode_pre_v1_16_sections(
            &sections,
            &mut payload_writer,
            protocol_version,
            self.has_sky_light,
        )?;

        if protocol_version.between_inclusive(ProtocolVersion::V1_13, ProtocolVersion::V1_14_4) {
            // 1.13–1.14: 256 biome integers (one per column, z * 16 | x), appended
            // to the chunk data. Before 1.13 these were single bytes; 1.15 moved to
            // a 1024-int 3D array encoded ahead of the section data instead.
            for biome_id in self.biomes.iter().take(256) {
                biome_id.encode(&mut payload_writer, protocol_version)?;
            }
        } else if protocol_version.is_before_inclusive(ProtocolVersion::V1_12_2) {
            let biome_id = self.biomes.first().copied().unwrap_or(1).clamp(0, 255) as u8;
            payload_writer.write_bytes(&vec![biome_id; 256])?;
        }

        if protocol_version.is_before_inclusive(ProtocolVersion::V1_7_6) {
            let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
            encoder.write_all(payload_writer.as_slice())?;
            let compressed = encoder.finish()?;
            i32::try_from(compressed.len())?.encode(writer, protocol_version)?;
            writer.write_bytes(&compressed)?;
        } else {
            VarInt::new(i32::try_from(payload_writer.len())?).encode(writer, protocol_version)?;
            writer.write_bytes(payload_writer.as_slice())?;
        }

        if protocol_version.is_after_inclusive(ProtocolVersion::V1_9_3) {
            self.block_entities.encode(writer, protocol_version)?;
        }

        Ok(())
    }
}

fn encode_pre_v1_16_sections(
    sections: &[&ChunkSection],
    writer: &mut BinaryWriter,
    protocol_version: ProtocolVersion,
    has_sky_light: bool,
) -> Result<(), BinaryWriterError> {
    // 1.7 and 1.8 group each array type across all sent sections; later
    // versions write each section in full.
    if protocol_version == ProtocolVersion::V1_8 {
        return encode_v1_8_sections(sections, writer, has_sky_light);
    }
    if protocol_version.is_before_inclusive(ProtocolVersion::V1_7_6) {
        return encode_pre_flattening_sections(sections, writer, has_sky_light);
    }
    for section in sections {
        encode_pre_v1_16_section(section, writer, protocol_version, has_sky_light)?;
    }
    Ok(())
}

fn encode_pre_v1_16_section(
    section: &ChunkSection,
    writer: &mut BinaryWriter,
    protocol_version: ProtocolVersion,
    has_sky_light: bool,
) -> Result<(), BinaryWriterError> {
    if protocol_version == ProtocolVersion::V1_8 {
        return encode_v1_8_sections(&[section], writer, has_sky_light);
    }

    if protocol_version.is_before_inclusive(ProtocolVersion::V1_7_6) {
        return encode_pre_flattening_sections(&[section], writer, has_sky_light);
    }

    if protocol_version.is_before_inclusive(ProtocolVersion::V1_12_2) {
        encode_v1_9_to_v1_12_section(section, writer, protocol_version, has_sky_light)?;
        return Ok(());
    }

    if protocol_version.is_after_inclusive(ProtocolVersion::V1_14) {
        section.block_count.encode(writer, protocol_version)?;
        encode_flattened_section_blocks(section, writer, protocol_version)?;
        return Ok(());
    }

    encode_flattened_section_blocks(section, writer, protocol_version)?;
    write_legacy_section_light(writer, has_sky_light)
}

/// Inline per-section light used before 1.14: block light, then sky light only
/// in dimensions that have skylight.
const NO_BLOCK_LIGHT: [u8; 2048] = [0; 2048];
const FULL_SKY_LIGHT: [u8; 2048] = [0xFF; 2048];

fn write_legacy_section_light(
    writer: &mut BinaryWriter,
    has_sky_light: bool,
) -> Result<(), BinaryWriterError> {
    writer.write_bytes(&NO_BLOCK_LIGHT)?;
    if has_sky_light {
        writer.write_bytes(&FULL_SKY_LIGHT)?;
    }
    Ok(())
}

fn encode_flattened_section_blocks(
    section: &ChunkSection,
    writer: &mut BinaryWriter,
    protocol_version: ProtocolVersion,
) -> Result<(), BinaryWriterError> {
    let (palette, palette_indices) = section_palette(section);

    let bits_per_block = bits_needed(palette.len()).clamp(4, 8) as u8;
    bits_per_block.encode(writer, protocol_version)?;
    VarInt::new(i32::try_from(palette.len())?).encode(writer, protocol_version)?;
    for id in palette {
        VarInt::new(i32::try_from(id)?).encode(writer, protocol_version)?;
    }

    let data = pack_compact(palette_indices.into_iter(), bits_per_block);
    VarInt::new(i32::try_from(data.len())?).encode(writer, protocol_version)?;
    for word in data {
        word.encode(writer, protocol_version)?;
    }

    Ok(())
}

fn encode_v1_8_sections(
    sections: &[&ChunkSection],
    writer: &mut BinaryWriter,
    has_sky_light: bool,
) -> Result<(), BinaryWriterError> {
    const EMPTY_BLOCK_STATES: [u8; 8192] = [0; 8192];

    for section in sections {
        if is_single_block_section(section, 0) {
            writer.write_bytes(&EMPTY_BLOCK_STATES)?;
        } else {
            for state in legacy_block_states(section) {
                write_v1_8_block_state(writer, state)?;
            }
        }
    }
    for _ in sections {
        writer.write_bytes(&NO_BLOCK_LIGHT)?;
    }
    if has_sky_light {
        for _ in sections {
            writer.write_bytes(&FULL_SKY_LIGHT)?;
        }
    }

    Ok(())
}

fn is_single_block_section(section: &ChunkSection, expected_id: i32) -> bool {
    matches!(
        &section.block_states,
        PaletteContainer::SingleValued { value, .. } if value.inner() == expected_id
    )
}

fn write_v1_8_block_state(writer: &mut BinaryWriter, state: u16) -> Result<(), BinaryWriterError> {
    writer.write_bytes(&state.to_le_bytes())?;
    Ok(())
}

/// 1.7: block id arrays for every sent section, then metadata nibbles, then
/// block light, then sky light (no "add" arrays are sent).
fn encode_pre_flattening_sections(
    sections: &[&ChunkSection],
    writer: &mut BinaryWriter,
    has_sky_light: bool,
) -> Result<(), BinaryWriterError> {
    let states: Vec<Vec<u16>> = sections
        .iter()
        .map(|section| legacy_block_states(section))
        .collect();

    for section_states in &states {
        let block_ids: Vec<u8> = section_states
            .iter()
            .map(|state| (state >> 4) as u8)
            .collect();
        writer.write_bytes(&block_ids)?;
    }
    for section_states in &states {
        let metas: Vec<u8> = section_states
            .iter()
            .map(|state| (state & 0xF) as u8)
            .collect();
        writer.write_bytes(&pack_nibbles(&metas))?;
    }
    for _ in sections {
        writer.write_bytes(&NO_BLOCK_LIGHT)?;
    }
    if has_sky_light {
        for _ in sections {
            writer.write_bytes(&FULL_SKY_LIGHT)?;
        }
    }
    Ok(())
}

fn encode_v1_9_to_v1_12_section(
    section: &ChunkSection,
    writer: &mut BinaryWriter,
    protocol_version: ProtocolVersion,
    has_sky_light: bool,
) -> Result<(), BinaryWriterError> {
    // The section already holds this version's native pre-Flattening ids
    // (block_id << 4 | metadata), so they can be paletted directly.
    let (palette, palette_indices) = section_palette(section);

    let bits_per_block = bits_needed(palette.len()).clamp(4, 8) as u8;
    bits_per_block.encode(writer, protocol_version)?;
    VarInt::new(i32::try_from(palette.len())?).encode(writer, protocol_version)?;
    for id in &palette {
        VarInt::new(i32::try_from(*id)?).encode(writer, protocol_version)?;
    }

    let data = pack_compact(palette_indices.into_iter(), bits_per_block);
    VarInt::new(i32::try_from(data.len())?).encode(writer, protocol_version)?;
    for word in data {
        word.encode(writer, protocol_version)?;
    }

    write_legacy_section_light(writer, has_sky_light)
}

/// The section's per-version native block ids as `u16`. For pre-Flattening
/// targets these are already `block_id << 4 | metadata`, so no remap is needed.
fn legacy_block_states(section: &ChunkSection) -> Vec<u16> {
    section_block_ids(section)
        .into_iter()
        .map(|sid| sid as u16)
        .collect()
}

fn pack_nibbles(values: &[u8]) -> Vec<u8> {
    values
        .chunks(2)
        .map(|pair| (pair[0] & 0xF) | (pair.get(1).copied().unwrap_or(0) << 4))
        .collect()
}

fn section_block_ids(section: &ChunkSection) -> Vec<u32> {
    match &section.block_states {
        PaletteContainer::SingleValued { value, .. } => vec![value.inner() as u32; 4096],
        PaletteContainer::Indirect {
            bits_per_entry,
            palette,
            data,
        } => {
            let indices = unpack_padded(data, *bits_per_entry, 4096);
            indices
                .into_iter()
                .map(|index| {
                    palette
                        .inner()
                        .get(index as usize)
                        .map_or(0, |value| value.inner() as u32)
                })
                .collect()
        }
        PaletteContainer::Direct {
            bits_per_entry,
            data,
        } => unpack_padded(data.inner(), *bits_per_entry, 4096),
    }
}

/// A deduplicated palette of the section's native ids, alongside each block's
/// index into that palette.
///
/// Indirect sections reuse their existing palette, merging entries that map
/// to the same native id (e.g. blocks a version doesn't know becoming air),
/// so no per-block palette search is needed.
fn section_palette(section: &ChunkSection) -> (Vec<u32>, Vec<u32>) {
    match &section.block_states {
        PaletteContainer::SingleValued { value, .. } => (vec![value.inner() as u32], vec![0; 4096]),
        PaletteContainer::Indirect {
            bits_per_entry,
            palette,
            data,
        } => {
            let mut deduplicated = Vec::with_capacity(palette.inner().len());
            let remap: Vec<u32> = palette
                .inner()
                .iter()
                .map(|value| palette_index(&mut deduplicated, value.inner() as u32))
                .collect();
            let indices = unpack_padded(data, *bits_per_entry, 4096)
                .into_iter()
                .map(|index| {
                    remap
                        .get(index as usize)
                        .copied()
                        .unwrap_or_else(|| palette_index(&mut deduplicated, 0))
                })
                .collect();
            (deduplicated, indices)
        }
        PaletteContainer::Direct { .. } => {
            let mut palette = Vec::new();
            let mut lookup = HashMap::new();
            let indices = section_block_ids(section)
                .into_iter()
                .map(|id| {
                    *lookup.entry(id).or_insert_with(|| {
                        palette.push(id);
                        (palette.len() - 1) as u32
                    })
                })
                .collect();
            (palette, indices)
        }
    }
}

/// Index of `id` in a small `palette`, appending it if missing.
fn palette_index(palette: &mut Vec<u32>, id: u32) -> u32 {
    let index = palette
        .iter()
        .position(|&entry| entry == id)
        .unwrap_or_else(|| {
            palette.push(id);
            palette.len() - 1
        });
    index as u32
}

fn unpack_padded(data: &[u64], bits_per_entry: u8, entry_count: usize) -> Vec<u32> {
    let entries_per_long = 64 / usize::from(bits_per_entry);
    let mask = (1u64 << bits_per_entry) - 1;
    let mut values = Vec::with_capacity(entry_count);

    for word in data {
        for index in 0..entries_per_long {
            if values.len() == entry_count {
                return values;
            }
            values.push(((word >> (index * usize::from(bits_per_entry))) & mask) as u32);
        }
    }

    values.resize(entry_count, 0);
    values
}

fn pack_compact(entries: impl Iterator<Item = u32>, bits_per_entry: u8) -> Vec<u64> {
    let mask = (1u64 << bits_per_entry) - 1;
    let mut data = vec![0u64; (4096 * usize::from(bits_per_entry)).div_ceil(64)];

    for (index, entry) in entries.enumerate() {
        let bit_index = index * usize::from(bits_per_entry);
        let start_long = bit_index / 64;
        let start_offset = bit_index % 64;
        data[start_long] |= ((u64::from(entry)) & mask) << start_offset;

        let end_offset = start_offset + usize::from(bits_per_entry);
        if end_offset > 64 {
            data[start_long + 1] |= ((u64::from(entry)) & mask) >> (64 - start_offset);
        }
    }

    data
}

fn bits_needed(n: usize) -> usize {
    if n <= 1 {
        1
    } else {
        (n - 1).ilog2() as usize + 1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 16-section chunk whose bottom sections are filled with the given
    /// native block ids (0 = air); the remaining sections are air.
    fn chunk_with_sections(ids: &[i32]) -> ChunkData {
        let mut chunk_data = ChunkData::void(VoidChunkContext {
            chunk_x: 0,
            chunk_z: 0,
            biome_index: 1,
            dimension_height: 256,
            dimension_min_y: 0,
            has_sky_light: true,
        });
        for (index, &id) in ids.iter().enumerate() {
            chunk_data.fill_section(index, id);
        }
        chunk_data
    }

    #[test]
    fn v1_14_and_v1_15_sections_include_block_count_without_inline_light() {
        for protocol_version in [ProtocolVersion::V1_14_4, ProtocolVersion::V1_15_2] {
            let section = ChunkSection::void(1);
            let mut writer = BinaryWriter::default();

            encode_pre_v1_16_section(&section, &mut writer, protocol_version, true).unwrap();

            let bytes = writer.into_inner();
            assert_eq!(
                bytes.len(),
                2055,
                "unexpected section size for {protocol_version:?}"
            );
            assert_eq!(
                &[0x00, 0x00, 0x04, 0x01, 0x00, 0x80, 0x02],
                &bytes[..7],
                "1.14+ sections must start with non-air count before palette data"
            );
            assert!(
                bytes[7..].iter().all(|byte| *byte == 0),
                "1.14+ chunk sections should not contain inline block/sky light data"
            );
        }
    }

    #[test]
    fn legacy_sections_only_carry_sky_light_in_dimensions_with_sky() {
        let section = ChunkSection::void(1);
        let encoded_len = |version, has_sky_light| {
            let mut writer = BinaryWriter::default();
            encode_pre_v1_16_section(&section, &mut writer, version, has_sky_light).unwrap();
            writer.into_inner().len()
        };

        for version in [
            ProtocolVersion::V1_7_6,
            ProtocolVersion::V1_8,
            ProtocolVersion::V1_9,
            ProtocolVersion::V1_12_2,
            ProtocolVersion::V1_13,
            ProtocolVersion::V1_13_2,
        ] {
            assert_eq!(
                encoded_len(version, true) - encoded_len(version, false),
                2048,
                "{version:?} must drop exactly one sky light array per section"
            );
        }
        for version in [ProtocolVersion::V1_14, ProtocolVersion::V1_15_2] {
            assert_eq!(encoded_len(version, true), encoded_len(version, false));
        }
    }

    #[test]
    fn v1_14_full_chunk_payload_encodes_biomes_as_ints() {
        // One non-air section at the bottom; the 15 air sections are skipped.
        let chunk_data = chunk_with_sections(&[1]);
        let mut writer = BinaryWriter::default();

        chunk_data
            .encode_pre_v1_16(&mut writer, ProtocolVersion::V1_14_4)
            .unwrap();

        let bytes = writer.into_inner();
        let expected_payload_len = 2055 + (256 * 4);
        assert_eq!(&bytes[0..5], &[0x0A, 0x00, 0x00, 0x0C, 0x00]);
        // VarInt(3079)
        let payload_len_offset = bytes
            .windows(2)
            .rposition(|window| window == [0x87, 0x18])
            .expect("missing 1.14 chunk payload length");
        let payload_offset = payload_len_offset + 2;
        assert_eq!(bytes.len(), payload_offset + expected_payload_len + 1);
        assert_eq!(
            &bytes[payload_offset + 2055..payload_offset + 2055 + 4],
            &[0, 0, 0, 1]
        );
    }

    #[test]
    fn only_non_air_sections_are_in_the_legacy_mask() {
        let chunk_data = chunk_with_sections(&[1, 0, 9]);
        for version in [
            ProtocolVersion::V1_7_6,
            ProtocolVersion::V1_8,
            ProtocolVersion::V1_12_2,
            ProtocolVersion::V1_16_4,
            ProtocolVersion::V1_17_1,
        ] {
            assert_eq!(chunk_data.section_mask(version), 0b101, "{version:?}");
        }
    }

    #[test]
    fn void_chunks_keep_one_section_only_where_an_empty_mask_unloads() {
        let chunk_data = chunk_with_sections(&[]);
        for version in [ProtocolVersion::V1_7_6, ProtocolVersion::V1_8] {
            assert_eq!(chunk_data.section_mask(version), 1, "{version:?}");
        }
        for version in [
            ProtocolVersion::V1_9,
            ProtocolVersion::V1_12_2,
            ProtocolVersion::V1_14_4,
            ProtocolVersion::V1_17_1,
        ] {
            assert_eq!(chunk_data.section_mask(version), 0, "{version:?}");
        }
    }

    #[test]
    fn v1_7_sections_group_each_array_type() {
        // Two sent sections: ids for both, then metadata, block light, sky light.
        let chunk_data = chunk_with_sections(&[1 << 4, 2 << 4 | 3]);
        let mut writer = BinaryWriter::default();
        encode_pre_v1_16_sections(
            &chunk_data.sent_sections(ProtocolVersion::V1_7_6),
            &mut writer,
            ProtocolVersion::V1_7_6,
            true,
        )
        .unwrap();

        let bytes = writer.into_inner();
        assert_eq!(bytes.len(), 2 * 10240);
        assert!(bytes[..4096].iter().all(|&b| b == 1));
        assert!(bytes[4096..8192].iter().all(|&b| b == 2));
        assert!(bytes[8192..10240].iter().all(|&b| b == 0));
        assert!(bytes[10240..12288].iter().all(|&b| b == 0x33));
        assert!(bytes[12288..16384].iter().all(|&b| b == 0));
        assert!(bytes[16384..].iter().all(|&b| b == 0xFF));
    }

    #[test]
    fn v1_9_to_v1_13_void_section_uses_palette_format_with_inline_light() {
        // 1.9–1.13: palette format with inline block and sky light, no block count.
        // Total: bpe(1) + palette_len(1) + air_entry(1) + data_len(2) +
        //        256 longs(2048) + block_light(2048) + sky_light(2048) = 6149 bytes.
        for version in [ProtocolVersion::V1_12_2, ProtocolVersion::V1_13_2] {
            let section = ChunkSection::void(1);
            let mut writer = BinaryWriter::default();
            encode_pre_v1_16_section(&section, &mut writer, version, true).unwrap();
            let bytes = writer.into_inner();

            assert_eq!(bytes.len(), 6149, "wrong section size for {version:?}");
            // bpe=4, palette=[1, 0 (air)], data_len=256
            assert_eq!(
                &bytes[..5],
                &[0x04, 0x01, 0x00, 0x80, 0x02],
                "palette header for {version:?}"
            );
            assert!(
                bytes[5..2053].iter().all(|&b| b == 0),
                "block data must be air for {version:?}"
            );
            assert!(
                bytes[2053..4101].iter().all(|&b| b == 0),
                "block light must be dark for {version:?}"
            );
            assert!(
                bytes[4101..].iter().all(|&b| b == 0xFF),
                "sky light must be bright for {version:?}"
            );
        }
    }

    #[test]
    fn v1_8_void_section_encodes_to_packed_state_format() {
        let section = ChunkSection::void(1);
        let mut writer = BinaryWriter::default();

        encode_pre_v1_16_section(&section, &mut writer, ProtocolVersion::V1_8, true).unwrap();

        let bytes = writer.into_inner();
        assert_eq!(
            bytes.len(),
            12288,
            "1.8 section data must use packed state entries plus block and sky light"
        );
        assert!(
            bytes[..8192].iter().all(|&b| b == 0),
            "void section: all packed block states must be air"
        );
        assert!(
            bytes[8192..10240].iter().all(|&b| b == 0),
            "void section: block light must be dark"
        );
        assert!(
            bytes[10240..].iter().all(|&b| b == 0xFF),
            "void section: sky light must be fully bright"
        );
    }

    #[test]
    fn v1_8_block_states_are_little_endian() {
        let mut writer = BinaryWriter::default();

        write_v1_8_block_state(&mut writer, 0x0123).unwrap();

        assert_eq!(writer.into_inner(), [0x23, 0x01]);
    }

    #[test]
    fn pre_v1_8_void_section_keeps_separate_id_and_metadata_arrays() {
        let section = ChunkSection::void(1);
        let mut writer = BinaryWriter::default();

        encode_pre_v1_16_section(&section, &mut writer, ProtocolVersion::V1_7_6, true).unwrap();

        let bytes = writer.into_inner();
        assert_eq!(
            bytes.len(),
            10240,
            "1.7 section data must use separate ID and metadata arrays"
        );
        assert!(
            bytes[..4096].iter().all(|&b| b == 0),
            "void section: all block IDs must be air"
        );
        assert!(
            bytes[4096..6144].iter().all(|&b| b == 0),
            "void section: all metadata must be zero"
        );
        assert!(
            bytes[6144..8192].iter().all(|&b| b == 0),
            "void section: block light must be dark"
        );
        assert!(
            bytes[8192..].iter().all(|&b| b == 0xFF),
            "void section: sky light must be fully bright"
        );
    }

    #[test]
    fn v1_8_full_chunk_payload_uses_packed_state_arrays_then_light() {
        // A void chunk still sends its bottom section to 1.8 (an empty mask
        // would unload the chunk).
        let chunk_data = ChunkData::void(VoidChunkContext {
            chunk_x: 0,
            chunk_z: 0,
            biome_index: 1,
            dimension_height: 256,
            dimension_min_y: 0,
            has_sky_light: true,
        });
        let mut writer = BinaryWriter::default();

        chunk_data
            .encode_pre_v1_16(&mut writer, ProtocolVersion::V1_8)
            .unwrap();

        let bytes = writer.into_inner();
        let payload_len = 8192 + 2048 + 2048 + 256;
        assert_eq!(&bytes[0..2], &[0x80, 0x62]);
        assert_eq!(bytes.len(), 2 + payload_len);

        let payload = &bytes[2..];
        assert!(
            payload[..8192].iter().all(|&byte| byte == 0),
            "void 1.8 block state arrays must be air"
        );
        assert!(
            payload[8192..8192 + 2048].iter().all(|&byte| byte == 0),
            "void 1.8 block light arrays must be dark"
        );
        assert!(
            payload[8192 + 2048..8192 + 4096]
                .iter()
                .all(|&byte| byte == 0xFF),
            "void 1.8 sky light arrays must be fully bright"
        );
        assert_eq!(payload[payload_len - 256], 1);
    }

    #[test]
    fn v1_8_groups_block_states_then_light_across_sections() {
        let chunk_data = chunk_with_sections(&[0, 1 << 4, 0, 2 << 4]);
        let mut writer = BinaryWriter::default();

        chunk_data
            .encode_pre_v1_16(&mut writer, ProtocolVersion::V1_8)
            .unwrap();

        let bytes = writer.into_inner();
        let payload = &bytes[3..];
        assert_eq!(payload.len(), 2 * (8192 + 4096) + 256);
        assert_eq!(&payload[..2], &[0x10, 0x00]);
        assert_eq!(&payload[8192..8194], &[0x20, 0x00]);
        assert!(payload[2 * 8192..2 * 8192 + 4096].iter().all(|&b| b == 0));
        assert!(
            payload[2 * 8192 + 4096..2 * 8192 + 8192]
                .iter()
                .all(|&b| b == 0xFF)
        );
    }

    #[test]
    fn pack_nibbles_pairs_low_then_high() {
        let values = vec![0x3u8, 0xAu8, 0x1u8, 0x5u8];
        let nibbles = pack_nibbles(&values);
        assert_eq!(nibbles.len(), 2);
        assert_eq!(nibbles[0], 0x3 | (0xA << 4));
        assert_eq!(nibbles[1], 0x1 | (0x5 << 4));
    }

    #[test]
    fn motion_blocking_heightmap_length_matches_packing_format() {
        // Pre-1.16 clients pack the heightmap as a spanning bit stream (36 longs);
        // 1.16+ clients pad each long (37 longs). A length mismatch makes the
        // client BitStorage copy out of bounds.
        for (version, expected_longs) in [
            (ProtocolVersion::V1_14_4, 36usize),
            (ProtocolVersion::V1_15_2, 36),
            (ProtocolVersion::V1_16, 37),
        ] {
            match height_maps(version) {
                Value::Compound(compound) => match compound.get("MOTION_BLOCKING") {
                    Some(Value::LongArray(data)) => assert_eq!(
                        data.len(),
                        expected_longs,
                        "wrong MOTION_BLOCKING long count for {version:?}"
                    ),
                    other => panic!("MOTION_BLOCKING must be a long array, got {other:?}"),
                },
                other => panic!("heightmaps must be a compound, got {other:?}"),
            }
        }
    }

    #[test]
    fn v1_13_full_chunk_payload_encodes_biomes_as_ints() {
        // 1.13 changed the trailing biome array from 256 bytes to 256 ints. Sending
        // bytes leaves the client reading past the end of the chunk data buffer.
        let chunk_data = chunk_with_sections(&[1]);
        let mut writer = BinaryWriter::default();

        chunk_data
            .encode_pre_v1_16(&mut writer, ProtocolVersion::V1_13_2)
            .unwrap();

        let bytes = writer.into_inner();
        let expected_payload_len = 6149 + (256 * 4);
        // VarInt(7173)
        assert_eq!(&bytes[0..2], &[0x85, 0x38]);
        assert_eq!(bytes.len(), 2 + expected_payload_len + 1);
        assert_eq!(
            &bytes[2 + 6149..2 + 6149 + 4],
            &[0, 0, 0, 1],
            "first biome must be encoded as a big-endian int"
        );
    }
}

#[derive(PacketOut)]
struct HeightMap {
    /// 1: WORLD_SURFACE
    /// All blocks other than air, cave air and void air. To determine if a beacon beam is obstructed.
    /// 4: MOTION_BLOCKING
    /// "Solid" blocks, except bamboo saplings and cacti; fluids. To determine where to display rain and snow.
    /// 5: MOTION_BLOCKING_NO_LEAVES
    /// Same as MOTION_BLOCKING, excluding leaf blocks.
    height_map_type: VarInt,
    data: LengthPaddedVec<i64>,
}

#[derive(PacketOut)]
pub struct ChunkBlockEntity {
    /// Packed XZ coordinates within the chunk section (X: 4 bits, Z: 4 bits)
    /// Calculated as: ((x & 15) << 4) | (z & 15)
    packed_xz: u8,
    /// Y coordinate within the chunk section (0-15 for normal sections)
    y: i16,
    /// Type of block entity (VarInt registry ID)
    block_entity_type: VarInt,
    /// NBT data for the block entity
    data: Value,
}

impl ChunkBlockEntity {
    /// Creates a new BlockEntity from world coordinates and NBT data
    pub fn new(
        world_x: i32,
        world_y: i32,
        world_z: i32,
        block_entity_type: VarInt,
        data: Value,
    ) -> Self {
        // Pack X and Z coordinates (each only needs 4 bits since chunk is 16x16)
        let chunk_x = (world_x & 15) as u8;
        let chunk_z = (world_z & 15) as u8;
        let packed_xz = (chunk_x << 4) | chunk_z;

        Self {
            packed_xz,
            y: world_y as i16,
            block_entity_type,
            data,
        }
    }
}
