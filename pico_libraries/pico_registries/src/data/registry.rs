use crate::data::registry_entry::RegistryEntry;
use crate::data::registry_entry_value::RegistryEntryValue;
use crate::data::registry_key::RegistryKey;
use crate::data::tag::Tag;
use crate::registry_keys::RegistryKeys;
use crate::reports::registries_report::RegistriesReport;
use pico_identifier::Identifier;
use pico_nbt::{Value, from_value};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::DirEntry;
use std::path::Path;
use walkdir::WalkDir;

#[derive(Deserialize)]
pub(super) struct NbtTagData {
    value: Vec<NbtTagEntry>,
}

#[derive(Deserialize)]
struct NbtTagEntry {
    identifier: Identifier,
    ids: Vec<u32>,
}

#[derive(Debug, Serialize)]
pub struct Registry {
    entries: HashMap<Identifier, RegistryEntry>,
    key: RegistryKey,
    /// Name of the tag mapped to the tag
    tags: HashMap<Identifier, Tag>,
}

impl Registry {
    pub(super) fn from_nbt(
        registry_key: &RegistryKeys,
        data: Value,
        tag_data: Option<NbtTagData>,
    ) -> crate::Result<Self> {
        let key = RegistryKey::of_registry(registry_key.id());
        let mut entries = HashMap::new();
        let mut identifiers = HashMap::new();
        // Keep each element as the original Value. Deserializing Value through
        // serde's untagged enum can turn byte arrays into strings, numeric
        // arrays into lists, and narrow numeric tags to different types.
        let Value::Compound(mut registry) = data else {
            return Err(crate::Error::Nbt);
        };
        let Some(Value::List(raw_entries)) = registry.swap_remove("value") else {
            return Err(crate::Error::Nbt);
        };
        for raw_entry in raw_entries {
            let Value::Compound(mut fields) = raw_entry else {
                return Err(crate::Error::Nbt);
            };
            let name: Identifier =
                from_value(fields.swap_remove("name").ok_or(crate::Error::Nbt)?)?;
            let id: u32 = from_value(fields.swap_remove("id").ok_or(crate::Error::Nbt)?)?;
            let element = fields.swap_remove("element").ok_or(crate::Error::Nbt)?;
            let value = if *registry_key == RegistryKeys::DimensionType {
                RegistryEntryValue::DimensionType(from_value(element.clone())?)
            } else {
                RegistryEntryValue::Other
            };
            identifiers.insert(id, name.clone());
            let entry_key = RegistryKey::new(registry_key.id(), name.clone());
            entries.insert(
                name,
                RegistryEntry::new(value, Some(element), entry_key, id),
            );
        }
        let tags = tags_from_nbt(tag_data, &identifiers)?;
        Ok(Self { entries, key, tags })
    }

    /// Gets a registry entry
    ///
    /// # Errors
    /// Return an error if the entry is not found
    pub fn get(&self, registry_ref: &Identifier) -> crate::Result<&RegistryEntry> {
        self.entries
            .get(registry_ref)
            .ok_or(crate::Error::UnknownRegistryEntry)
    }

    #[must_use]
    pub fn try_get(&self, registry_ref: &Identifier) -> Option<&RegistryEntry> {
        self.entries.get(registry_ref)
    }

    /// Load the registry from a directory
    ///
    /// # Errors
    /// Returns an error if it fails to load a registry
    pub fn load(registry_keys: &RegistryKeys, resource_path: &Path) -> crate::Result<Self> {
        let entries = Self::load_entries(registry_keys, resource_path)?;
        let tags = Self::load_tags(registry_keys, resource_path)?;
        let key = RegistryKey::of_registry(registry_keys.id());
        Ok(Self { entries, key, tags })
    }

    /// Builds a tag-only registry from the generated registries report and the
    /// tags captured in `tags.nbt`, whose IDs are already protocol IDs.
    ///
    /// # Errors
    /// Returns an error if the report is missing the registry or a tag refers to
    /// an unknown protocol ID.
    pub(super) fn from_report_and_nbt_tags(
        registry_keys: &RegistryKeys,
        resource_path: &Path,
        tag_data: Option<NbtTagData>,
    ) -> crate::Result<Self> {
        let entries = Self::load_report_entries(registry_keys, &resource_path.join("data"))?;
        let identifiers: HashMap<u32, Identifier> = entries
            .iter()
            .map(|(identifier, entry)| (entry.get_protocol_id(), identifier.clone()))
            .collect();
        let tags = tags_from_nbt(tag_data, &identifiers)?;
        let key = RegistryKey::of_registry(registry_keys.id());
        Ok(Self { entries, key, tags })
    }

    /// Whether this registry holds any entry.
    #[must_use]
    pub fn has_entries(&self) -> bool {
        !self.entries.is_empty()
    }

    #[must_use]
    pub fn get_entries(&self) -> Vec<&RegistryEntry> {
        let mut entries = self.entries.values().collect::<Vec<_>>();
        entries.sort_by_key(|entry| entry.get_protocol_id());
        entries
    }

    #[must_use]
    pub const fn get_registry_key(&self) -> &RegistryKey {
        &self.key
    }

    #[must_use]
    pub fn get_tag_identifiers(&self) -> Vec<&Identifier> {
        self.tags.keys().collect()
    }

    /// Get a tag
    ///
    /// # Errors
    /// Returns an error if the tag is not found
    pub fn get_tag(&self, identifier: &Identifier) -> crate::Result<&Tag> {
        self.tags
            .get(identifier)
            .ok_or(crate::Error::UnknownTagEntry)
    }

    fn load_entries(
        registry_keys: &RegistryKeys,
        resource_path: &Path,
    ) -> crate::Result<HashMap<Identifier, RegistryEntry>> {
        let id = registry_keys.id();
        let sub_path = format!("{}/{}", id.namespace, id.thing);
        let path = resource_path.join(sub_path);
        let read_dir = match std::fs::read_dir(&path) {
            Ok(read_dir) => read_dir,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Self::load_report_entries(registry_keys, resource_path);
            }
            Err(err) => return Err(err.into()),
        };

        let mut entries: Vec<_> = read_dir.collect::<Result<Vec<_>, _>>()?;

        entries.sort_by_key(DirEntry::file_name);

        let mut protocol_id = 0;
        entries
            .into_iter()
            .map(|dir_entry| -> crate::Result<(Identifier, RegistryEntry)> {
                let path = dir_entry.path();
                let json_str = std::fs::read_to_string(&path)?;
                let file_name = path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .ok_or_else(file_stem_error)?;
                let registry_key_value = Identifier::new(&id.namespace, file_name)?;
                let registry_key = RegistryKey::new(id.clone(), registry_key_value.clone());
                let value = match registry_keys {
                    RegistryKeys::DimensionType => {
                        let dimension_type = serde_json::from_str(&json_str)?;
                        RegistryEntryValue::DimensionType(dimension_type)
                    }
                    _ => RegistryEntryValue::Other,
                };
                let json_data = serde_json::from_str(&json_str)?;

                let nbt_value = pico_nbt::json_to_nbt(json_data)?;

                let entry = RegistryEntry::new(value, Some(nbt_value), registry_key, protocol_id);
                protocol_id += 1;
                Ok((registry_key_value, entry))
            })
            .collect()
    }

    fn load_report_entries(
        registry_keys: &RegistryKeys,
        resource_path: &Path,
    ) -> crate::Result<HashMap<Identifier, RegistryEntry>> {
        let Some(resource_root) = resource_path.parent() else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "registry resource root has no parent",
            )
            .into());
        };
        let registry_id = registry_keys.id();
        let report = RegistriesReport::from_resource_path(resource_root)?;
        let report_registry = report
            .registries
            .get(&registry_id)
            .ok_or(crate::Error::UnknownRegistry)?;

        Ok(report_registry
            .entries
            .iter()
            .map(|(identifier, report_entry)| {
                let registry_key = RegistryKey::new(registry_id.clone(), identifier.clone());
                let entry = RegistryEntry::new(
                    RegistryEntryValue::Other,
                    None,
                    registry_key,
                    report_entry.protocol_id,
                );
                (identifier.clone(), entry)
            })
            .collect())
    }

    fn load_tags(
        registry_keys: &RegistryKeys,
        resource_path: &Path,
    ) -> crate::Result<HashMap<Identifier, Tag>> {
        let tag_group_path = resource_path
            .join(registry_keys.id().namespace)
            .join(registry_keys.get_tag_path());

        WalkDir::new(&tag_group_path)
            .into_iter()
            .filter_map(Result::ok)
            .filter(|e| {
                e.file_type().is_file()
                    && e.path().extension().and_then(|e| e.to_str()) == Some("json")
            })
            .map(|dir_entry| -> crate::Result<(Identifier, Tag)> {
                let path = dir_entry.path();
                let json_str = std::fs::read_to_string(path)?;
                let tag = serde_json::from_str::<Tag>(&json_str)?;
                // TODO: Find a cleaner way to make this conversion from path to identifier
                let file_no_ext = path.strip_prefix(&tag_group_path)?.with_extension("");
                let file_stem = file_no_ext.to_str().ok_or_else(file_stem_error)?;
                // Handle \ on Windows which should become / in the tag identifier
                let file_stem = file_stem.replace('\\', "/");
                let tag_identifier = Identifier::new(&registry_keys.id().namespace, file_stem)?;
                Ok((tag_identifier, tag))
            })
            .collect()
    }
}

fn file_stem_error() -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        "failed to convert file stem to string",
    )
}

/// Resolves the protocol IDs of `tags.nbt` entries back to identifiers.
fn tags_from_nbt(
    tag_data: Option<NbtTagData>,
    identifiers: &HashMap<u32, Identifier>,
) -> crate::Result<HashMap<Identifier, Tag>> {
    let mut tags = HashMap::new();
    if let Some(tag_data) = tag_data {
        for tag in tag_data.value {
            let values = tag
                .ids
                .iter()
                .map(|id| {
                    identifiers
                        .get(id)
                        .cloned()
                        .ok_or(crate::Error::UnknownRegistryEntry)
                })
                .collect::<crate::Result<Vec<_>>>()?;
            tags.insert(tag.identifier, Tag::new(values));
        }
    }
    Ok(tags)
}
