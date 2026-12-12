use pico_registries::Identifier;
use pico_registries::registry_provider::RegistryDataEntry;
use pico_registries::registry_provider::RegistryProvider;
use pico_registries::registry_provider::{Dimension, DimensionInfo};
use pico_registries::registry_provider::{RegistryTag, TaggedRegistry};
use pico_registries::{Error, Result};
use protocol_version::protocol_version::ProtocolVersion;
use std::borrow::Cow;

#[allow(clippy::unreadable_literal, clippy::missing_const_for_fn)]
mod precomputed {
    include!(concat!(env!("OUT_DIR"), "/precomputed_registries.rs"));
}

pub struct PrecomputedRegistries {
    protocol_version: ProtocolVersion,
}

impl PrecomputedRegistries {
    #[must_use]
    pub const fn new(protocol_version: ProtocolVersion) -> Self {
        Self { protocol_version }
    }

    /// Returns the numeric protocol item ID for the given `identifier`
    /// (e.g. `"minecraft:compass"`) at this version, or `None` if the item is
    /// not in the item table for this version.
    ///
    /// Tables come from Mojang's data generator reports (`registries.json`, or
    /// `items.json` before 1.14). A version without its own table uses the
    /// nearest older one, so every version whose item IDs differ from its
    /// predecessor must have a report in `data/generated/` (see
    /// `data/src/generate_item_registries.ts`).
    #[must_use]
    pub fn resolve_item_id(&self, identifier: &str) -> Option<i32> {
        let version = self.protocol_version;
        let source = precomputed::ITEM_ID_VERSIONS
            .iter()
            .find(|candidate| version.is_after_inclusive(**candidate))?;
        let column = precomputed::item_id_column(*source)?;
        let row = *precomputed::ITEM_INDEX.get(identifier)?;
        let item_id = *column.get(usize::from(row))?;
        (item_id >= 0).then_some(i32::from(item_id))
    }
}

impl RegistryProvider for PrecomputedRegistries {
    fn get_biome_protocol_id(&self, biome_identifier: &Identifier) -> Result<u32> {
        // Same as `biome_identifier.to_string() == "minecraft:plains"`, without allocating.
        let is_plains = "minecraft:plains"
            .strip_prefix(biome_identifier.namespace.as_str())
            .and_then(|rest| rest.strip_prefix(':'))
            == Some(biome_identifier.thing.as_str());
        if !is_plains {
            return Err(Error::UnsupportedBiome);
        }

        precomputed::plains_biome_id(self.protocol_version).ok_or(Error::BiomeIdUnsupportedVersion)
    }

    fn get_dimension_codec_v1_16_2(&self, dimension: Dimension) -> Result<Cow<'static, [u8]>> {
        let codecs = precomputed::dimension_codecs(self.protocol_version)
            .ok_or(Error::DimensionCodecUnsupportedVersion)?;

        let slice = match dimension {
            Dimension::Overworld => codecs.overworld,
            Dimension::Nether => codecs.nether,
            Dimension::End => codecs.end,
        };

        Ok(Cow::Borrowed(slice))
    }

    fn get_registry_codec_v1_16(&self) -> Result<Cow<'static, [u8]>> {
        precomputed::registry_codec(self.protocol_version)
            .map(Cow::Borrowed)
            .ok_or(Error::RegistryCodecUnsupportedVersion)
    }

    fn get_dimension_info(&self, dimension_identifier: Dimension) -> Result<DimensionInfo> {
        let codecs = precomputed::dimension_infos(self.protocol_version)
            .ok_or(Error::DimensionInfoUnsupportedVersion)?;

        let info = match dimension_identifier {
            Dimension::Overworld => &codecs.overworld,
            Dimension::Nether => &codecs.nether,
            Dimension::End => &codecs.end,
        };

        Ok(DimensionInfo {
            height: info.height,
            min_y: info.min_y,
            protocol_id: info.protocol_id,
            registry_key: Identifier::try_from(info.registry_key)?,
        })
    }

    fn get_registry_data_v1_20_5(&self) -> Result<Vec<(Identifier, Vec<RegistryDataEntry>)>> {
        let static_data = precomputed::registry_data(self.protocol_version)
            .ok_or(Error::RegistryDataUnsupportedVersion)?;

        let result = static_data
            .iter()
            .map(|(id_str, entries)| {
                let ident = Identifier::vanilla_unchecked(*id_str);
                let entries_vec = entries
                    .iter()
                    .map(|e| RegistryDataEntry {
                        entry_id: Identifier::vanilla_unchecked(e.entry_id),
                        nbt_bytes: e.nbt_bytes.map(Cow::Borrowed),
                    })
                    .collect();
                (ident, entries_vec)
            })
            .collect();

        Ok(result)
    }

    fn get_tagged_registries(&self) -> Result<Vec<TaggedRegistry>> {
        let static_data = precomputed::tagged_registries(self.protocol_version)
            .ok_or(Error::TaggedRegistriesUnsupportedVersion)?;

        let result = static_data
            .iter()
            .map(|reg| TaggedRegistry {
                registry_id: Identifier::vanilla_unchecked(reg.registry_id),
                tags: reg
                    .tags
                    .iter()
                    .map(|t| RegistryTag {
                        identifier: Identifier::vanilla_unchecked(t.identifier),
                        ids: Cow::Borrowed(t.ids),
                    })
                    .collect(),
            })
            .collect();

        Ok(result)
    }
}

#[cfg(test)]
mod fingerprint_tests;

#[cfg(test)]
#[allow(clippy::disallowed_macros)]
mod tests {
    use super::*;

    #[test]
    fn minecraft_26_4_sends_dispense_behavior_and_static_registry_tags() {
        let provider = PrecomputedRegistries::new(ProtocolVersion::V26_4);
        let data = provider.get_registry_data_v1_20_5().unwrap();
        let tags = provider.get_tagged_registries().unwrap();
        assert!(
            data.iter()
                .any(|(id, entries)| id.thing == "dispense_behavior" && !entries.is_empty())
        );
        for name in ["entity_type", "item"] {
            assert!(!data.iter().any(|(id, _)| id.thing == name));
            assert!(
                tags.iter()
                    .any(|registry| registry.registry_id.thing == name
                        && registry.tags.iter().any(|tag| !tag.ids.is_empty()))
            );
        }
    }

    #[test]
    fn bundled_payloads_match_runtime_registry_data() {
        for version in [ProtocolVersion::V26_3, ProtocolVersion::V26_4] {
            check_bundled_payloads(version);
        }
    }

    fn check_bundled_payloads(version: ProtocolVersion) {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/generated");
        let runtime =
            pico_registries::registry_provider::RuntimeRegistryProvider::new(&root, version)
                .unwrap()
                .get_registry_data_v1_20_5()
                .unwrap();
        let bundled = PrecomputedRegistries::new(version)
            .get_registry_data_v1_20_5()
            .unwrap();
        assert_eq!(runtime.len(), bundled.len());
        for ((runtime_id, runtime_entries), (bundled_id, bundled_entries)) in
            runtime.iter().zip(&bundled)
        {
            assert_eq!(runtime_id, bundled_id);
            assert_eq!(runtime_entries.len(), bundled_entries.len());
            for (runtime_entry, bundled_entry) in runtime_entries.iter().zip(bundled_entries) {
                assert_eq!(runtime_entry.entry_id, bundled_entry.entry_id);
                assert_eq!(
                    runtime_entry.nbt_bytes, bundled_entry.nbt_bytes,
                    "bundled NBT changed for {runtime_id}/{}",
                    runtime_entry.entry_id
                );
            }
        }
    }

    #[test]
    fn minecraft_26_3_registries_and_dimensions_are_complete() {
        let provider = PrecomputedRegistries::new(ProtocolVersion::V26_3);
        assert_eq!(provider.resolve_item_id("minecraft:compass"), Some(1151));
        assert_eq!(
            provider.resolve_item_id("minecraft:player_head"),
            Some(1386)
        );
        let registries = provider.get_registry_data_v1_20_5().unwrap();
        for name in [
            "block_transformer",
            "decorated_pot_pattern",
            "instrument",
            "timeline",
        ] {
            let (_, entries) = registries.iter().find(|(id, _)| id.thing == name).unwrap();
            assert!(!entries.is_empty(), "missing {name} entries");
            assert!(entries.iter().all(|entry| entry.nbt_bytes.is_some()));
        }
        assert!(!registries.iter().any(|(id, _)| id.thing == "block"));
        for dimension in [Dimension::Overworld, Dimension::Nether, Dimension::End] {
            let info = provider.get_dimension_info(dimension).unwrap();
            assert!(info.height > 0);
            assert_eq!(info.registry_key, dimension.identifier());
        }
        assert!(
            provider
                .get_biome_protocol_id(&Identifier::vanilla_unchecked("plains"))
                .is_ok()
        );
        let tags = provider.get_tagged_registries().unwrap();
        assert!(
            tags.iter()
                .any(|registry| registry.registry_id.thing == "timeline"
                    && !registry.tags.is_empty())
        );
    }

    #[test]
    fn item_ids_come_from_each_versions_own_report() {
        let cases = [
            (ProtocolVersion::V1_13, "minecraft:compass", 562),
            (ProtocolVersion::V1_14_4, "minecraft:compass", 621),
            (ProtocolVersion::V1_15_2, "minecraft:compass", 621),
            (ProtocolVersion::V1_19_4, "minecraft:compass", 884),
            (ProtocolVersion::V1_21_6, "minecraft:compass", 989),
            (
                ProtocolVersion::V1_21_7,
                "minecraft:music_disc_lava_chicken",
                1256,
            ),
        ];
        for (version, identifier, expected) in cases {
            assert_eq!(
                PrecomputedRegistries::new(version).resolve_item_id(identifier),
                Some(expected),
                "{identifier} on {version:?}"
            );
        }
    }

    #[test]
    fn item_ids_use_nearest_older_table() {
        assert_eq!(
            PrecomputedRegistries::new(ProtocolVersion::V1_14_1)
                .resolve_item_id("minecraft:compass"),
            PrecomputedRegistries::new(ProtocolVersion::V1_14).resolve_item_id("minecraft:compass"),
        );
        assert!(
            PrecomputedRegistries::new(ProtocolVersion::V1_12_2)
                .resolve_item_id("minecraft:compass")
                .is_none(),
            "pre-1.13 clients use the legacy item table instead"
        );
    }

    #[test]
    fn block_tags_are_sent_without_block_registry_data() {
        // Ladder and vine protocol IDs from each version's blocks report.
        for (version, ladder, vine) in [
            (ProtocolVersion::V26_2, 221, 366),
            (ProtocolVersion::V26_3, 266, 416),
            (ProtocolVersion::V26_4, 266, 420),
        ] {
            let provider = PrecomputedRegistries::new(version);
            let tagged = provider.get_tagged_registries().unwrap();
            let block = tagged
                .iter()
                .find(|registry| registry.registry_id.to_string() == "minecraft:block")
                .unwrap_or_else(|| panic!("{version:?} should send block tags"));
            let climbable = block
                .tags
                .iter()
                .find(|tag| tag.identifier.to_string() == "minecraft:climbable")
                .expect("climbable tag should be present");
            assert!(climbable.ids.contains(&ladder) && climbable.ids.contains(&vine));

            assert!(
                provider
                    .get_registry_data_v1_20_5()
                    .unwrap()
                    .iter()
                    .all(|(registry_id, _)| registry_id.to_string() != "minecraft:block"),
                "{version:?} must not send minecraft:block as Registry Data"
            );
        }
    }
}
