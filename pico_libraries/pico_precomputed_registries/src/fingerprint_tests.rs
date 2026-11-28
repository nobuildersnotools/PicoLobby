//! Regression fingerprints of every precomputed lookup for every protocol
//! version, recorded from the original string-keyed `phf` tables (at c7f0e64). They guard
//! the generated table layout: any change to a looked-up value fails here.
//!
//! The registry provider builds tags and registries from `HashMap`s, so their
//! order differs between builds; those fingerprints are order-insensitive.

use crate::PrecomputedRegistries;
use pico_registries::Identifier;
use pico_registries::registry_provider::{Dimension, RegistryProvider};
use protocol_version::protocol_version::ProtocolVersion;

/// FNV-1a, so fingerprints are stable across toolchains.
fn fnv<'a>(parts: impl IntoIterator<Item = &'a [u8]>) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for part in parts {
        for b in part.iter().chain(&[0xff]) {
            h ^= u64::from(*b);
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
    }
    h
}

/// Every item identifier that appears in any generated item registry.
fn all_item_identifiers() -> Vec<String> {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/generated");
    let mut names = std::collections::BTreeSet::new();
    for entry in std::fs::read_dir(root).unwrap() {
        let path = entry.unwrap().path().join("reports/registries.json");
        let Ok(content) = std::fs::read_to_string(path) else {
            continue;
        };
        let json: serde_json::Value = serde_json::from_str(&content).unwrap();
        if let Some(entries) = json["minecraft:item"]["entries"].as_object() {
            names.extend(entries.keys().cloned());
        }
    }
    names.into_iter().collect()
}

/// Every item lookup of a version, plus unknown / malformed identifiers.
fn item_fingerprint(version: ProtocolVersion, names: &[String]) -> u64 {
    let provider = PrecomputedRegistries::new(version);
    let rows: Vec<String> = names
        .iter()
        .map(String::as_str)
        .chain(["minecraft:not_an_item", "compass", ""])
        .map(|name| format!("{:?}", provider.resolve_item_id(name)))
        .collect();
    fnv(rows.iter().map(String::as_bytes))
}

/// Every non-item lookup of a version.
fn registry_fingerprint(version: ProtocolVersion) -> u64 {
    let provider = PrecomputedRegistries::new(version);
    let mut rows: Vec<String> = Vec::new();
    for biome in ["plains", "desert"] {
        rows.push(format!(
            "{:?}",
            provider.get_biome_protocol_id(&Identifier::vanilla_unchecked(biome))
        ));
    }
    for dimension in [Dimension::Overworld, Dimension::Nether, Dimension::End] {
        rows.push(format!(
            "{:?}",
            provider
                .get_dimension_codec_v1_16_2(dimension)
                .map_err(|e| e.to_string())
        ));
        rows.push(format!(
            "{:?}",
            provider.get_dimension_info(dimension).map(|info| (
                info.height,
                info.min_y,
                info.protocol_id,
                info.registry_key.to_string()
            ))
        ));
    }
    rows.push(format!(
        "{:?}",
        provider
            .get_registry_codec_v1_16()
            .map_err(|e| e.to_string())
    ));

    // Order-insensitive across registries and tags; entry order is kept.
    let mut unordered: Vec<String> = Vec::new();
    match provider.get_registry_data_v1_20_5() {
        Ok(data) => {
            for (id, entries) in data {
                let entries: Vec<String> = entries
                    .iter()
                    .map(|e| format!("{}={:?}", e.entry_id, e.nbt_bytes))
                    .collect();
                unordered.push(format!("data {id} {entries:?}"));
            }
        }
        Err(e) => rows.push(e.to_string()),
    }
    match provider.get_tagged_registries() {
        Ok(registries) => {
            for registry in registries {
                for tag in registry.tags {
                    unordered.push(format!(
                        "tag {} {} {:?}",
                        registry.registry_id, tag.identifier, tag.ids
                    ));
                }
            }
        }
        Err(e) => rows.push(e.to_string()),
    }
    unordered.sort();
    fnv(rows.iter().chain(&unordered).map(String::as_bytes))
}

/// `(version, item fingerprint, registry fingerprint)`.
const EXPECTED: &[(&str, u64, u64)] = &[
    ("V26_3", 0x4b0c_9022_e475_a9a2, 0xe297_1f08_f63b_dd81),
    ("V26_2", 0x0e3c_94e3_2af6_9fa1, 0xb510_3e6b_8e37_27b2),
    ("V26_1", 0x13e9_baeb_a0f1_794a, 0x1ed9_8810_15b7_3944),
    ("V1_21_11", 0x06e1_c183_bb15_7070, 0xc9bc_d9d4_dc20_c85f),
    ("V1_21_9", 0x11a0_83cf_5c3e_f7ef, 0xa094_c073_2b72_b82f),
    ("V1_21_7", 0x824e_d8e4_aec8_56d3, 0xa094_c073_2b72_b82f),
    ("V1_21_6", 0x1e63_8e29_6321_9c0d, 0xa094_c073_2b72_b82f),
    ("V1_21_5", 0xbc27_df70_fb23_612b, 0x1d93_714e_85f8_7bd5),
    ("V1_21_4", 0x5371_ef1a_4a4e_7768, 0xd334_a2ca_800d_14e9),
    ("V1_21_2", 0xa696_517f_617e_a61e, 0xfd1e_71d5_cf1e_e421),
    ("V1_21", 0x6be9_2d58_0c5b_a117, 0x12eb_05ef_a705_bef4),
    ("V1_20_5", 0xae28_ab73_5139_6b36, 0xdf93_5a03_5678_e6df),
    ("V1_20_3", 0x7805_14dd_07f8_007d, 0x6785_ec02_e73f_bebd),
    ("V1_20_2", 0xdc8a_6e5d_2b05_6e1f, 0x6785_ec02_e73f_bebd),
    ("V1_20", 0xdc8a_6e5d_2b05_6e1f, 0xa63a_8703_b74c_c325),
    ("V1_19_4", 0x0838_16ab_baaf_578f, 0x362d_6649_0a4c_0791),
    ("V1_19_3", 0x8fc0_842f_75a1_0b8c, 0x7079_fabf_5866_03a7),
    ("V1_19_1", 0x9b5c_86ce_01eb_1877, 0x7079_fabf_5866_03a7),
    ("V1_19", 0x9b5c_86ce_01eb_1877, 0x7079_fabf_5866_03a7),
    ("V1_18_2", 0xc80a_94b3_3280_b2ea, 0x6676_3ea5_8ba2_bc6e),
    ("V1_18", 0xc80a_94b3_3280_b2ea, 0x1edb_bc22_dbed_576a),
    ("V1_17_1", 0x8f8f_eb6f_d1e1_d317, 0x1edb_bc22_dbed_576a),
    ("V1_17", 0x8f8f_eb6f_d1e1_d317, 0x1edb_bc22_dbed_576a),
    ("V1_16_4", 0x3554_4573_02a5_96b1, 0x1edb_bc22_dbed_576a),
    ("V1_16_3", 0x3554_4573_02a5_96b1, 0x1edb_bc22_dbed_576a),
    ("V1_16_2", 0x3554_4573_02a5_96b1, 0x1edb_bc22_dbed_576a),
    ("V1_16_1", 0x3554_4573_02a5_96b1, 0xa6d1_f0d5_3cb2_9cb6),
    ("V1_16", 0x3554_4573_02a5_96b1, 0xa6d1_f0d5_3cb2_9cb6),
    ("V1_15_2", 0x37df_dba2_b154_a05b, 0x9b0d_43a9_47fa_5140),
    ("V1_15_1", 0x37df_dba2_b154_a05b, 0x9b0d_43a9_47fa_5140),
    ("V1_15", 0x37df_dba2_b154_a05b, 0x9b0d_43a9_47fa_5140),
    ("V1_14_4", 0x0eb3_2390_f1d0_45a1, 0x9b0d_43a9_47fa_5140),
    ("V1_14_3", 0x0eb3_2390_f1d0_45a1, 0x9b0d_43a9_47fa_5140),
    ("V1_14_2", 0x0eb3_2390_f1d0_45a1, 0x9b0d_43a9_47fa_5140),
    ("V1_14_1", 0x0eb3_2390_f1d0_45a1, 0x9b0d_43a9_47fa_5140),
    ("V1_14", 0x0eb3_2390_f1d0_45a1, 0x9b0d_43a9_47fa_5140),
    ("V1_13_2", 0xf527_bac1_9941_48a6, 0x9b0d_43a9_47fa_5140),
    ("V1_13_1", 0xf527_bac1_9941_48a6, 0x9b0d_43a9_47fa_5140),
    ("V1_13", 0x4e23_c8dc_eb22_dd18, 0x9b0d_43a9_47fa_5140),
    ("V1_12_2", 0x6de2_b75c_0f42_6d4f, 0x9b0d_43a9_47fa_5140),
    ("V1_12_1", 0x6de2_b75c_0f42_6d4f, 0x9b0d_43a9_47fa_5140),
    ("V1_12", 0x6de2_b75c_0f42_6d4f, 0x9b0d_43a9_47fa_5140),
    ("V1_11_1", 0x6de2_b75c_0f42_6d4f, 0x9b0d_43a9_47fa_5140),
    ("V1_11", 0x6de2_b75c_0f42_6d4f, 0x9b0d_43a9_47fa_5140),
    ("V1_10", 0x6de2_b75c_0f42_6d4f, 0x9b0d_43a9_47fa_5140),
    ("V1_9_3", 0x6de2_b75c_0f42_6d4f, 0x9b0d_43a9_47fa_5140),
    ("V1_9_2", 0x6de2_b75c_0f42_6d4f, 0x9b0d_43a9_47fa_5140),
    ("V1_9_1", 0x6de2_b75c_0f42_6d4f, 0x9b0d_43a9_47fa_5140),
    ("V1_9", 0x6de2_b75c_0f42_6d4f, 0x9b0d_43a9_47fa_5140),
    ("V1_8", 0x6de2_b75c_0f42_6d4f, 0x9b0d_43a9_47fa_5140),
    ("V1_7_6", 0x6de2_b75c_0f42_6d4f, 0x9b0d_43a9_47fa_5140),
    ("V1_7_2", 0x6de2_b75c_0f42_6d4f, 0x9b0d_43a9_47fa_5140),
    ("Any", 0x6de2_b75c_0f42_6d4f, 0x9b0d_43a9_47fa_5140),
    ("Unsupported", 0x6de2_b75c_0f42_6d4f, 0x9b0d_43a9_47fa_5140),
];

#[test]
fn lookups_match_recorded_fingerprints() {
    let names = all_item_identifiers();
    assert_eq!(EXPECTED.len(), ProtocolVersion::ALL_VERSION.len());
    for version in ProtocolVersion::ALL_VERSION {
        let name = format!("{version:?}");
        let (_, items, registries) = EXPECTED
            .iter()
            .find(|(v, _, _)| *v == name)
            .unwrap_or_else(|| panic!("no fingerprint for {name}"));
        assert_eq!(
            item_fingerprint(*version, &names),
            *items,
            "item ids changed for {name}"
        );
        assert_eq!(
            registry_fingerprint(*version),
            *registries,
            "registries changed for {name}"
        );
    }
}
