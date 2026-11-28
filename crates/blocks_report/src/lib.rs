use minecraft_protocol::prelude::{BinaryReader, BinaryReaderError, DecodePacket, ProtocolVersion};
use std::sync::LazyLock;
use std::sync::{Arc, Mutex};
use thiserror::Error;

pub use blocks_report_data::{
    block_state_builder::BlockStateLookup,
    internal_mapping::{InternalId, InternalMapping, StateData},
    report_mapping::{BlocksReportId, ReportIdMapping},
};

include!(concat!(env!("OUT_DIR"), "/get_blocks_reports.rs"));
include!(concat!(env!("OUT_DIR"), "/block_entity_lookup.rs"));

static INTERNAL_MAPPING_DATA: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/internal_mapping"));

static BLOCK_REPORT_ID_MAPPINGS: LazyLock<
    Mutex<std::collections::HashMap<ProtocolVersion, Arc<[BlocksReportId]>>>,
> = LazyLock::new(|| Mutex::new(std::collections::HashMap::new()));

#[derive(Debug, Error)]
pub enum BlockReportIdMappingError {
    #[error("Failed to read binary data: {0}")]
    BinaryReader(#[from] BinaryReaderError),
    #[error("Protocol version {0} is not supported")]
    UnsupportedVersion(ProtocolVersion),
}

pub fn load_internal_mapping() -> Result<InternalMapping, BinaryReaderError> {
    let mut reader = BinaryReader::new(INTERNAL_MAPPING_DATA);
    InternalMapping::decode(&mut reader, ProtocolVersion::latest())
}

pub fn get_block_report_id_mapping(
    protocol_version: ProtocolVersion,
) -> Result<Arc<[BlocksReportId]>, BlockReportIdMappingError> {
    let mut mappings = BLOCK_REPORT_ID_MAPPINGS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(mapping) = mappings.get(&protocol_version) {
        return Ok(Arc::clone(mapping));
    }

    let mapping: Arc<[BlocksReportId]> = get_blocks_reports(protocol_version)?.into_inner().into();
    mappings.insert(protocol_version, Arc::clone(&mapping));
    Ok(mapping)
}

pub fn get_block_id(
    report_mapping: &[BlocksReportId],
    internal_id: InternalId,
) -> Option<BlocksReportId> {
    report_mapping.get(internal_id as usize).copied()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Resolve a block-state string to the native block id for a protocol version,
    /// exercising the full schematic-string → InternalId → ViaVersion table path.
    fn native_id(state: &str, version: ProtocolVersion) -> BlocksReportId {
        let mapping = load_internal_mapping().expect("internal mapping");
        let lookup = BlockStateLookup::new(&mapping);
        let internal_id = lookup
            .parse_state_string(state)
            .expect("known block state")
            .internal_id();
        let report = get_block_report_id_mapping(version).expect("report mapping");
        get_block_id(&report, internal_id).expect("internal id in range")
    }

    #[test]
    fn pre_flattening_ids_are_block_id_times_16_plus_meta() {
        // 1.7-1.12 share the 1.12 numeric table: raw = block_id * 16 + metadata.
        assert_eq!(native_id("minecraft:air", ProtocolVersion::V1_12_2), 0);
        assert_eq!(native_id("minecraft:stone", ProtocolVersion::V1_12_2), 16); // 1<<4
        assert_eq!(native_id("minecraft:granite", ProtocolVersion::V1_12_2), 17); // 1<<4|1
        assert_eq!(native_id("minecraft:dirt", ProtocolVersion::V1_12_2), 48); // 3<<4
        assert_eq!(
            native_id("minecraft:white_wool", ProtocolVersion::V1_12_2),
            560
        ); // 35<<4
        assert_eq!(
            native_id("minecraft:red_wool", ProtocolVersion::V1_12_2),
            574
        ); // 35<<4|14
        assert_eq!(
            native_id("minecraft:white_concrete", ProtocolVersion::V1_12_2),
            4016 // 251<<4
        );
        // 1.7 uses the same table.
        assert_eq!(native_id("minecraft:stone", ProtocolVersion::V1_7_2), 16);
    }

    #[test]
    fn flattened_ids_match_each_version_natively() {
        // Stone is block-state id 1 across the flattened era; air is 0 everywhere.
        for version in [
            ProtocolVersion::V1_13,
            ProtocolVersion::V1_14,
            ProtocolVersion::V1_16,
            ProtocolVersion::V1_21,
            ProtocolVersion::V26_2,
            ProtocolVersion::V26_3,
        ] {
            assert_eq!(native_id("minecraft:air", version), 0, "air on {version:?}");
            assert_eq!(
                native_id("minecraft:stone", version),
                1,
                "stone on {version:?}"
            );
        }
    }

    #[test]
    fn anchor_version_maps_nearly_all_states() {
        // On the newest version (the resolution anchor) almost every InternalId
        // should resolve to a real native id; a low ratio means the canonical
        // identifier format drifted from the generator's.
        let mapping = load_internal_mapping().expect("internal mapping");
        let report = get_block_report_id_mapping(ProtocolVersion::V26_3).expect("report mapping");
        let (mut total, mut non_air) = (0u32, 0u32);
        for block in mapping.mapping.inner() {
            for state in block.states.inner() {
                total += 1;
                if report[state.state_data.internal_id() as usize] != 0 {
                    non_air += 1;
                }
            }
        }
        let ratio = f64::from(non_air) / f64::from(total);
        assert!(
            ratio > 0.97,
            "only {non_air}/{total} states mapped ({ratio:.3})"
        );
    }

    /// Blocks added after a client version must downgrade to the stand-in
    /// ViaVersion picks for them. These all used to resolve to air because the
    /// generator dropped the properties from Via's `name[` wildcard rewrites.
    #[test]
    fn newer_only_stairs_downgrade_instead_of_vanishing() {
        const STAIRS: [&str; 8] = [
            "minecraft:andesite_stairs",
            "minecraft:polished_andesite_stairs",
            "minecraft:granite_stairs",
            "minecraft:polished_granite_stairs",
            "minecraft:diorite_stairs",
            "minecraft:mossy_cobblestone_stairs",
            "minecraft:smooth_quartz_stairs",
            "minecraft:end_stone_brick_stairs",
        ];
        for version in [
            ProtocolVersion::V1_7_2,
            ProtocolVersion::V1_8,
            ProtocolVersion::V1_12_2,
            ProtocolVersion::V1_13,
            ProtocolVersion::V1_13_2,
            ProtocolVersion::V1_16,
        ] {
            for block in STAIRS {
                for state in [
                    format!("{block}[facing=east,half=bottom,shape=straight,waterlogged=false]"),
                    format!("{block}[facing=north,half=top,shape=inner_left,waterlogged=false]"),
                ] {
                    assert_ne!(
                        native_id(&state, version),
                        0,
                        "{state} became air on {version:?}"
                    );
                }
            }
        }
    }

    /// FNV-1a over a byte stream, stable across toolchains.
    fn fnv(h: &mut u64, bytes: &[u8]) {
        for b in bytes.iter().chain(&[0xff]) {
            *h ^= u64::from(*b);
            *h = h.wrapping_mul(0x0100_0000_01b3);
        }
    }

    /// Fingerprint of `(block, properties) -> native id` for every known state.
    /// Internal ids themselves are not stable across builds, so hash by name.
    fn block_mapping_fingerprint(version: ProtocolVersion) -> u64 {
        let mapping = load_internal_mapping().expect("internal mapping");
        let mut rows = Vec::new();
        match get_block_report_id_mapping(version) {
            Ok(report) => {
                for block in mapping.mapping.inner() {
                    for state in block.states.inner() {
                        let props: Vec<String> = state
                            .properties
                            .inner()
                            .iter()
                            .map(|p| format!("{}={}", p.name, p.value))
                            .collect();
                        let id = get_block_id(&report, state.state_data.internal_id());
                        rows.push(format!("{}[{}]={id:?}", block.name, props.join(",")));
                    }
                }
            }
            Err(e) => rows.push(e.to_string()),
        }
        rows.sort();
        let mut h = 0xcbf2_9ce4_8422_2325;
        for row in rows {
            fnv(&mut h, row.as_bytes());
        }
        h
    }

    /// Every block entity type in any generated registry, plus an unknown one.
    fn all_block_entity_names() -> Vec<String> {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/generated");
        let mut names = std::collections::BTreeSet::new();
        names.insert("minecraft:not_a_block_entity".to_string());
        for entry in std::fs::read_dir(root).unwrap() {
            let path = entry.unwrap().path().join("reports/registries.json");
            let Ok(content) = std::fs::read_to_string(path) else {
                continue;
            };
            let json: serde_json::Value = serde_json::from_str(&content).unwrap();
            if let Some(entries) = json["minecraft:block_entity_type"]["entries"].as_object() {
                names.extend(entries.keys().cloned());
            }
        }
        names.into_iter().collect()
    }

    fn block_entity_fingerprint(version: ProtocolVersion) -> u64 {
        let lookup = get_block_entity_lookup(version);
        let mut h = 0xcbf2_9ce4_8422_2325;
        for name in all_block_entity_names() {
            fnv(
                &mut h,
                format!("{:?}", lookup.get_type_id(&name)).as_bytes(),
            );
        }
        h
    }

    /// `(version, block mapping fingerprint, block entity fingerprint)`, recorded
    /// at c7f0e64, before the version tables were deduplicated.
    const EXPECTED: &[(&str, u64, u64)] = &[
        ("V26_3", 0x4270_3e7b_d9dd_aa6c, 0x3da4_3752_2b8a_25fe),
        ("V26_2", 0xc3ea_9ccd_705a_354a, 0x3da4_3752_2b8a_25fe),
        ("V26_1", 0x8ecb_af76_83b0_b480, 0x74d5_1e2b_6106_0404),
        ("V1_21_11", 0xc93a_c6c4_0394_7a9e, 0x74d5_1e2b_6106_0404),
        ("V1_21_9", 0xc93a_c6c4_0394_7a9e, 0x74d5_1e2b_6106_0404),
        ("V1_21_7", 0x9fac_fc66_bd44_a535, 0x2b79_3e19_e57f_cb83),
        ("V1_21_6", 0x9fac_fc66_bd44_a535, 0x2b79_3e19_e57f_cb83),
        ("V1_21_5", 0x4868_5889_0f36_074c, 0x2b79_3e19_e57f_cb83),
        ("V1_21_4", 0x82b3_526a_e1b2_239e, 0xd2a4_ffd4_5857_f15e),
        ("V1_21_2", 0x80e5_915a_18f4_c67d, 0xd2a4_ffd4_5857_f15e),
        ("V1_21", 0x0c40_b3bf_753d_c334, 0x0d95_6776_d333_48cb),
        ("V1_20_5", 0x0c40_b3bf_753d_c334, 0x0d95_6776_d333_48cb),
        ("V1_20_3", 0x3189_b3f7_10d2_1c99, 0x10fa_f58f_2c7a_4fc9),
        ("V1_20_2", 0xf7ff_3a4f_1a29_93bf, 0xbe1a_9ac4_253d_211e),
        ("V1_20", 0x2be2_57b7_1bec_5cf0, 0xbe1a_9ac4_253d_211e),
        ("V1_19_4", 0xbcee_ede7_6811_6f74, 0x1676_1895_8332_4acf),
        ("V1_19_3", 0x70e1_83c4_2306_5e69, 0x0041_9af3_f50b_96d4),
        ("V1_19_1", 0x8381_05b1_a6be_bbb6, 0xc8db_7b22_34da_500f),
        ("V1_19", 0x8381_05b1_a6be_bbb6, 0xc8db_7b22_34da_500f),
        ("V1_18_2", 0xf4b1_85bd_0d50_ebcd, 0x65ca_843c_b323_0584),
        ("V1_18", 0xf4b1_85bd_0d50_ebcd, 0x65ca_843c_b323_0584),
        ("V1_17_1", 0xf4b1_85bd_0d50_ebcd, 0x65ca_843c_b323_0584),
        ("V1_17", 0xf4b1_85bd_0d50_ebcd, 0x65ca_843c_b323_0584),
        ("V1_16_4", 0xeb93_1548_f0c6_3bfe, 0x4efe_a2af_406c_dbc3),
        ("V1_16_3", 0xeb93_1548_f0c6_3bfe, 0x4efe_a2af_406c_dbc3),
        ("V1_16_2", 0xeb93_1548_f0c6_3bfe, 0x4efe_a2af_406c_dbc3),
        ("V1_16_1", 0x92d9_de32_8061_6ecc, 0x4efe_a2af_406c_dbc3),
        ("V1_16", 0x92d9_de32_8061_6ecc, 0x4efe_a2af_406c_dbc3),
        ("V1_15_2", 0xb24e_c4cb_4ba4_769a, 0x3da4_3752_2b8a_25fe),
        ("V1_15_1", 0xb24e_c4cb_4ba4_769a, 0x3da4_3752_2b8a_25fe),
        ("V1_15", 0xb24e_c4cb_4ba4_769a, 0x3da4_3752_2b8a_25fe),
        ("V1_14_4", 0xe09d_cdef_4867_f687, 0x3da4_3752_2b8a_25fe),
        ("V1_14_3", 0xe09d_cdef_4867_f687, 0x3da4_3752_2b8a_25fe),
        ("V1_14_2", 0xe09d_cdef_4867_f687, 0x3da4_3752_2b8a_25fe),
        ("V1_14_1", 0xe09d_cdef_4867_f687, 0x3da4_3752_2b8a_25fe),
        ("V1_14", 0xe09d_cdef_4867_f687, 0x3da4_3752_2b8a_25fe),
        ("V1_13_2", 0xb1c0_7b2f_ec7b_def3, 0x3da4_3752_2b8a_25fe),
        ("V1_13_1", 0x691d_13e2_5050_ef13, 0x3da4_3752_2b8a_25fe),
        ("V1_13", 0x691d_13e2_5050_ef13, 0x3da4_3752_2b8a_25fe),
        ("V1_12_2", 0x2123_bfaf_2524_9091, 0x3da4_3752_2b8a_25fe),
        ("V1_12_1", 0x2123_bfaf_2524_9091, 0x3da4_3752_2b8a_25fe),
        ("V1_12", 0x2123_bfaf_2524_9091, 0x3da4_3752_2b8a_25fe),
        ("V1_11_1", 0x7109_cc67_e21f_444c, 0x3da4_3752_2b8a_25fe),
        ("V1_11", 0x7109_cc67_e21f_444c, 0x3da4_3752_2b8a_25fe),
        ("V1_10", 0x0400_4a49_2bc7_b23e, 0x3da4_3752_2b8a_25fe),
        ("V1_9_3", 0x0400_4a49_2bc7_b23e, 0x3da4_3752_2b8a_25fe),
        ("V1_9_2", 0x0400_4a49_2bc7_b23e, 0x3da4_3752_2b8a_25fe),
        ("V1_9_1", 0x0400_4a49_2bc7_b23e, 0x3da4_3752_2b8a_25fe),
        ("V1_9", 0x0400_4a49_2bc7_b23e, 0x3da4_3752_2b8a_25fe),
        ("V1_8", 0x2086_dba7_e061_8a08, 0x3da4_3752_2b8a_25fe),
        ("V1_7_6", 0x2086_dba7_e061_8a08, 0x3da4_3752_2b8a_25fe),
        ("V1_7_2", 0x2086_dba7_e061_8a08, 0x3da4_3752_2b8a_25fe),
        ("Any", 0x2146_360b_f6e6_422f, 0x3da4_3752_2b8a_25fe),
        ("Unsupported", 0x875d_e28a_afbd_4146, 0x3da4_3752_2b8a_25fe),
    ];

    #[test]
    fn lookups_match_recorded_fingerprints() {
        assert_eq!(EXPECTED.len(), ProtocolVersion::ALL_VERSION.len());
        for version in ProtocolVersion::ALL_VERSION {
            let name = format!("{version:?}");
            let (_, blocks, entities) = EXPECTED
                .iter()
                .find(|(v, _, _)| *v == name)
                .unwrap_or_else(|| panic!("no fingerprint for {name}"));
            assert_eq!(
                block_mapping_fingerprint(*version),
                *blocks,
                "block ids changed for {name}"
            );
            assert_eq!(
                block_entity_fingerprint(*version),
                *entities,
                "block entity ids changed for {name}"
            );
        }
    }

    #[test]
    fn every_supported_version_has_a_mapping() {
        // The V1_16 cross-version pivot is gone: each version resolves directly.
        for version in [
            ProtocolVersion::V1_7_2,
            ProtocolVersion::V1_8,
            ProtocolVersion::V1_13,
            ProtocolVersion::V1_15_2,
            ProtocolVersion::V1_20_2,
            ProtocolVersion::V26_2,
            ProtocolVersion::V26_3,
        ] {
            assert!(
                get_block_report_id_mapping(version).is_ok(),
                "missing mapping for {version:?}"
            );
        }
    }
}
