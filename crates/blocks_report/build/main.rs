pub mod block_entity_loader;
pub mod blocks_report_loader;
pub mod internal_mapping;
mod light;
pub mod via_mapping;

use crate::block_entity_loader::load_block_entity_data;
use crate::blocks_report_loader::{BlocksReport, load_block_data};
use crate::internal_mapping::build_internal_id_mapping;
use crate::via_mapping::build_via_report_mappings;
use minecraft_protocol::prelude::{BinaryWriter, EncodePacket};
use proc_macro2::{Ident, Span};
use protocol_version::protocol_version::ProtocolVersion;
use quote::quote;
use std::collections::HashMap;
use std::path::Path;
use std::{env, fs};

fn main() -> anyhow::Result<()> {
    let out_dir = env::var("OUT_DIR")?;
    let out_path = Path::new(&out_dir);

    // Rebuild when the committed source data changes (Mojang reports + Via tables).
    let generated_dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .map(|root| root.join("data").join("generated"));
    if let Some(generated) = generated_dir {
        println!(
            "cargo:rerun-if-changed={}",
            generated.join("Any/via").display()
        );
        println!("cargo:rerun-if-changed={}", generated.display());
    }

    // 1. Load all blocks reports
    let blocks_reports: Vec<BlocksReport> = load_block_data()?;

    // 2. Create internal mapping
    let internal_mapping = build_internal_id_mapping(&blocks_reports);

    // 3. Serialize internal mapping
    let save_path = out_path.join("internal_mapping");
    fs::write(&save_path, encode(&internal_mapping)?)?;

    // 4. Create per-version report mappings (InternalId → native block id) from the
    //    committed ViaVersion-derived tables under data/generated/Any/via.
    //    Versions with identical tables share one embedded blob.
    let mut blob_by_content: HashMap<Vec<u8>, usize> = HashMap::new();
    let mut blob_versions: Vec<Vec<Ident>> = Vec::new();
    for mapping in build_via_report_mappings(&internal_mapping)? {
        let bytes = encode(&mapping.mapping)?;
        let next = blob_versions.len();
        let index = *blob_by_content.entry(bytes.clone()).or_insert(next);
        if index == next {
            fs::write(out_path.join(format!("version_mapping_{index}")), &bytes)?;
            blob_versions.push(Vec::new());
        }
        let version_ident = Ident::new(&mapping.protocol_version.to_string(), Span::call_site());
        blob_versions[index].push(version_ident);
    }

    let mapping_arms = blob_versions.iter().enumerate().map(|(index, versions)| {
        let file_path_str = out_path
            .join(format!("version_mapping_{index}"))
            .to_str()
            .unwrap()
            .to_string();
        quote! {
            #(ProtocolVersion::#versions)|* => include_bytes!(#file_path_str),
        }
    });

    let generated_code = quote! {
        pub fn get_blocks_reports(protocol_version: minecraft_protocol::prelude::ProtocolVersion) -> Result<ReportIdMapping, BlockReportIdMappingError> {
            let bytes: &'static [u8] = match protocol_version {
                #(#mapping_arms)*
                _ => return Err(BlockReportIdMappingError::UnsupportedVersion(protocol_version)),
            };
            let mut reader = minecraft_protocol::prelude::BinaryReader::new(bytes);
            Ok(ReportIdMapping::decode(&mut reader, minecraft_protocol::prelude::ProtocolVersion::latest())?)
        }
    };

    let dest_path = out_path.join("get_blocks_reports.rs");
    fs::write(&dest_path, generated_code.to_string())?;

    // 5. Load block entity type data
    let block_entity_reports = load_block_entity_data()?;

    // 6. Generate block entity lookup code: one name-sorted static table per
    //    unique content, so a lookup is a binary search with no allocation.
    type Table = Vec<(String, i32)>;
    let mut table_by_content: HashMap<Table, usize> = HashMap::new();
    let mut tables: Vec<(Table, Vec<Ident>)> = Vec::new();
    let mut entity_version_idents = Vec::new();

    for report in block_entity_reports {
        let version_ident = Ident::new(&report.protocol_version.to_string(), Span::call_site());
        entity_version_idents.push(version_ident.clone());

        let mut entries: Table = report.type_map.into_iter().collect();
        entries.sort();
        let next = tables.len();
        let index = *table_by_content.entry(entries.clone()).or_insert(next);
        if index == next {
            tables.push((entries, Vec::new()));
        }
        tables[index].1.push(version_ident);
    }

    let table_name =
        |index: usize| Ident::new(&format!("BLOCK_ENTITY_TYPES_{index}"), Span::call_site());
    let table_statics = tables.iter().enumerate().map(|(index, (entries, _))| {
        let name = table_name(index);
        let rows = entries.iter().map(|(name, id)| quote! { (#name, #id) });
        quote! {
            static #name: &[(&str, i32)] = &[#(#rows),*];
        }
    });
    let entity_arms = tables.iter().enumerate().map(|(index, (_, versions))| {
        let name = table_name(index);
        quote! {
            #(ProtocolVersion::#versions)|* => #name,
        }
    });

    let entity_lookup_code = quote! {
        #(#table_statics)*

        /// Block entity type ids of one protocol version, sorted by name.
        #[derive(Clone, Copy, Debug)]
        pub struct BlockEntityTypeLookup {
            type_map: &'static [(&'static str, i32)],
        }

        impl BlockEntityTypeLookup {
            pub fn get_type_id(&self, block_entity_name: &str) -> Option<i32> {
                self.type_map
                    .binary_search_by(|(name, _)| (*name).cmp(block_entity_name))
                    .ok()
                    .and_then(|index| self.type_map.get(index))
                    .map(|(_, id)| *id)
            }
        }

        pub fn get_block_entity_lookup(protocol_version: minecraft_protocol::prelude::ProtocolVersion) -> BlockEntityTypeLookup {
            use minecraft_protocol::prelude::ProtocolVersion;

            // Find closest version that has data to the requested version. Older
            // versions fall back to the newest table; `latest()` may share another
            // version's data and so have no table of its own.
            let available = [#(ProtocolVersion::#entity_version_idents),*];
            let closest = available.iter().rev().find(|&&v| v <= protocol_version).copied()
                .or_else(|| available.last().copied())
                .unwrap_or(ProtocolVersion::latest());

            let type_map: &'static [(&'static str, i32)] = match closest {
                #(#entity_arms)*
                _ => &[],
            };
            BlockEntityTypeLookup { type_map }
        }
    };

    let entity_dest_path = out_path.join("block_entity_lookup.rs");
    fs::write(&entity_dest_path, entity_lookup_code.to_string())?;

    Ok(())
}

fn encode<T: EncodePacket>(element: &T) -> anyhow::Result<Vec<u8>> {
    let mut writer = BinaryWriter::new();
    element.encode(&mut writer, ProtocolVersion::latest())?;
    Ok(writer.into_inner())
}
