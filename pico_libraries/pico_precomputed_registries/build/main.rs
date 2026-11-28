use pico_registries::Identifier;
use pico_registries::registry_provider::{Dimension, RegistryProvider, RuntimeRegistryProvider};
use protocol_version::protocol_version::ProtocolVersion;
use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as FmtWrite;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::{env, fs};

/// Path of `ProtocolVersion` as seen from the generated module.
const PV: &str = "::protocol_version::protocol_version::ProtocolVersion";

/// Writes binary blobs to `OUT_DIR` once per unique content and returns the
/// name of a `static` that refers to it.
struct BlobWriter {
    out_dir: PathBuf,
    by_content: HashMap<Vec<u8>, String>,
    statics: String,
}

impl BlobWriter {
    fn new(out_dir: &str) -> Self {
        Self {
            out_dir: PathBuf::from(out_dir),
            by_content: HashMap::new(),
            statics: String::new(),
        }
    }

    fn save_blob(&mut self, data: &[u8]) -> anyhow::Result<String> {
        if let Some(name) = self.by_content.get(data) {
            return Ok(name.clone());
        }
        let index = self.by_content.len();
        let filename = format!("blob_{index}.bin");
        fs::write(self.out_dir.join(&filename), data)?;
        let name = format!("BLOB_{index}");
        writeln!(
            self.statics,
            "static {name}: &[u8] = include_bytes!(concat!(env!(\"OUT_DIR\"), \"/{filename}\"));"
        )?;
        self.by_content.insert(data.to_vec(), name.clone());
        Ok(name)
    }
}

/// Emits each unique literal once as a named `static` and returns its name.
struct StaticPool {
    prefix: &'static str,
    ty: &'static str,
    by_literal: HashMap<String, String>,
    statics: String,
}

impl StaticPool {
    fn new(prefix: &'static str, ty: &'static str) -> Self {
        Self {
            prefix,
            ty,
            by_literal: HashMap::new(),
            statics: String::new(),
        }
    }

    fn intern(&mut self, literal: String) -> anyhow::Result<String> {
        if let Some(name) = self.by_literal.get(&literal) {
            return Ok(name.clone());
        }
        let name = format!("{}_{}", self.prefix, self.by_literal.len());
        writeln!(self.statics, "static {name}: {} = {literal};", self.ty)?;
        self.by_literal.insert(literal, name.clone());
        Ok(name)
    }
}

/// Writes `pub fn {fn_name}(version) -> Option<{ret}>` as a `match` that groups
/// versions sharing the same value expression into one arm.
fn write_version_match(
    w: &mut impl Write,
    fn_name: &str,
    ret: &str,
    entries: &[(ProtocolVersion, String)],
) -> anyhow::Result<()> {
    // Group by value, keeping first-seen order for stable output.
    let mut groups: Vec<(&str, Vec<ProtocolVersion>)> = Vec::new();
    for (version, value) in entries {
        if let Some((_, versions)) = groups.iter_mut().find(|(v, _)| v == value) {
            versions.push(*version);
        } else {
            groups.push((value, vec![*version]));
        }
    }

    writeln!(
        w,
        "#[must_use]\npub fn {fn_name}(version: {PV}) -> Option<{ret}> {{\n    match version {{"
    )?;
    for (value, versions) in groups {
        let pattern: Vec<String> = versions.iter().map(|v| format!("{PV}::{v:?}")).collect();
        writeln!(w, "        {} => Some({value}),", pattern.join(" | "))?;
    }
    writeln!(w, "        _ => None,\n    }}\n}}\n")?;
    Ok(())
}

fn versions_with_registries() -> impl Iterator<Item = &'static ProtocolVersion> {
    ProtocolVersion::ALL_VERSION
        .iter()
        .filter(|v| v.has_registries())
}

#[allow(clippy::disallowed_macros)] // Cargo build-script directives use stdout.
fn main() -> anyhow::Result<()> {
    println!("cargo:rerun-if-changed=../../data/generated");
    println!("cargo:rerun-if-changed=build");
    let out_dir = env::var("OUT_DIR")?;
    let dest_path = Path::new(&out_dir).join("precomputed_registries.rs");
    let mut file = BufWriter::new(File::create(&dest_path)?);
    let mut blob_writer = BlobWriter::new(&out_dir);

    write_header(&mut file)?;
    build_biome_map(&mut file)?;
    build_dimension_codec_map(&mut file, &mut blob_writer)?;
    build_registry_codec_map(&mut file, &mut blob_writer)?;
    build_dimension_info_map(&mut file)?;
    build_registry_data_map(&mut file, &mut blob_writer)?;
    build_tagged_registries_map(&mut file)?;
    build_item_id_map(&mut file)?;
    file.write_all(blob_writer.statics.as_bytes())?;

    Ok(())
}

fn load_registry_provider(
    protocol_version: ProtocolVersion,
) -> anyhow::Result<RuntimeRegistryProvider> {
    let start_dir = env::var_os("CARGO_MANIFEST_DIR")
        .map(PathBuf::from)
        .ok_or_else(|| anyhow::anyhow!("Missing `CARGO_MANIFEST_DIR`"))?
        .join("../../data/generated");
    Ok(RuntimeRegistryProvider::new(&start_dir, protocol_version)?)
}

fn write_header(w: &mut impl Write) -> anyhow::Result<()> {
    writeln!(
        w,
        r"
pub struct StaticDimensionInfo {{
    pub height: i32,
    pub min_y: i32,
    pub protocol_id: u32,
    pub registry_key: &'static str,
}}

pub struct StaticRegistryDataEntry {{
    pub entry_id: &'static str,
    pub nbt_bytes: Option<&'static [u8]>,
}}

pub struct StaticTaggedRegistry {{
    pub registry_id: &'static str,
    pub tags: &'static [StaticRegistryTag],
}}

pub struct StaticRegistryTag {{
    pub identifier: &'static str,
    pub ids: &'static [u32],
}}
"
    )?;

    writeln!(w, "pub struct StaticDimensionInfos {{")?;
    for (field_name, _) in DIMENSIONS {
        writeln!(w, "    pub {field_name}: StaticDimensionInfo,")?;
    }
    writeln!(w, "}}\n")?;

    writeln!(w, "pub struct StaticDimensionCodecs {{")?;
    for (field_name, _) in DIMENSIONS {
        writeln!(w, "    pub {field_name}: &'static [u8],")?;
    }
    writeln!(w, "}}\n")?;

    Ok(())
}

fn build_biome_map(w: &mut impl Write) -> anyhow::Result<()> {
    let mut entries = Vec::new();
    let plains_id = Identifier::vanilla_unchecked("plains");

    for version in versions_with_registries() {
        let registry_provider = load_registry_provider(*version)?;
        if let Ok(id) = registry_provider.get_biome_protocol_id(&plains_id) {
            entries.push((*version, id.to_string()));
        }
    }

    write_version_match(w, "plains_biome_id", "u32", &entries)
}

const DIMENSIONS: &[(&str, Dimension)] = &[
    ("overworld", Dimension::Overworld),
    ("nether", Dimension::Nether),
    ("end", Dimension::End),
];

fn build_per_version_dim_map<F>(
    w: &mut impl Write,
    fn_name: &str,
    struct_type_name: &'static str,
    prefix: &'static str,
    mut value_generator: F,
) -> anyhow::Result<()>
where
    F: FnMut(ProtocolVersion, Dimension) -> anyhow::Result<String>,
{
    let mut pool = StaticPool::new(prefix, struct_type_name);
    let mut entries = Vec::new();

    for version in versions_with_registries() {
        let field_results: Result<Vec<_>, _> = DIMENSIONS
            .iter()
            .map(|(field_name, dim)| {
                value_generator(*version, *dim).map(|value| format!("{field_name}: {value}"))
            })
            .collect();

        if let Ok(fields) = field_results {
            let struct_lit = format!("{} {{ {} }}", struct_type_name, fields.join(", "));
            let name = pool.intern(struct_lit)?;
            entries.push((*version, format!("&{name}")));
        }
    }

    w.write_all(pool.statics.as_bytes())?;
    write_version_match(
        w,
        fn_name,
        &format!("&'static {struct_type_name}"),
        &entries,
    )
}

fn build_dimension_codec_map(w: &mut impl Write, bw: &mut BlobWriter) -> anyhow::Result<()> {
    build_per_version_dim_map(
        w,
        "dimension_codecs",
        "StaticDimensionCodecs",
        "DIMENSION_CODECS",
        |ver, dim| {
            let registry_provider = load_registry_provider(ver)?;
            let codec = registry_provider.get_dimension_codec_v1_16_2(dim)?;
            bw.save_blob(&codec)
        },
    )
}

fn build_dimension_info_map(w: &mut impl Write) -> anyhow::Result<()> {
    build_per_version_dim_map(
        w,
        "dimension_infos",
        "StaticDimensionInfos",
        "DIMENSION_INFOS",
        |ver, dim| {
            let registry_provider = load_registry_provider(ver)?;
            let info = registry_provider.get_dimension_info(dim)?;

            Ok(format!(
                "StaticDimensionInfo {{ height: {}, min_y: {}, protocol_id: {}, registry_key: {:?} }}",
                info.height,
                info.min_y,
                info.protocol_id,
                info.registry_key.to_string()
            ))
        },
    )
}

fn build_registry_codec_map(w: &mut impl Write, bw: &mut BlobWriter) -> anyhow::Result<()> {
    let mut entries = Vec::new();

    for version in versions_with_registries() {
        let registry_provider = load_registry_provider(*version)?;
        if let Ok(bytes) = registry_provider.get_registry_codec_v1_16() {
            entries.push((*version, bw.save_blob(&bytes)?));
        }
    }

    write_version_match(w, "registry_codec", "&'static [u8]", &entries)
}

fn build_registry_data_map(w: &mut impl Write, bw: &mut BlobWriter) -> anyhow::Result<()> {
    let mut entry_pool = StaticPool::new("REGISTRY_DATA_ENTRIES", "&[StaticRegistryDataEntry]");
    let mut version_pool =
        StaticPool::new("REGISTRY_DATA", "&[(&str, &[StaticRegistryDataEntry])]");
    let mut entries = Vec::new();

    for version in versions_with_registries() {
        let registry_provider = load_registry_provider(*version)?;
        if let Ok(data) = registry_provider.get_registry_data_v1_20_5() {
            let mut vec_str = String::new();
            write!(vec_str, "&[")?;

            for (ident, inner_entries) in data {
                let mut entries_str = String::new();
                write!(entries_str, "&[")?;
                for entry in inner_entries {
                    let nbt_code = match &entry.nbt_bytes {
                        Some(nbt_bytes) => format!("Some({})", bw.save_blob(nbt_bytes)?),
                        None => "None".to_string(),
                    };

                    write!(
                        entries_str,
                        "StaticRegistryDataEntry {{ entry_id: {:?}, nbt_bytes: {nbt_code} }},",
                        entry.entry_id.thing
                    )?;
                }
                write!(entries_str, "]")?;
                let entries_name = entry_pool.intern(entries_str)?;
                write!(vec_str, "({:?}, {entries_name}),", ident.thing)?;
            }
            write!(vec_str, "]")?;

            entries.push((*version, version_pool.intern(vec_str)?));
        }
    }

    w.write_all(entry_pool.statics.as_bytes())?;
    w.write_all(version_pool.statics.as_bytes())?;
    write_version_match(
        w,
        "registry_data",
        "&'static [(&'static str, &'static [StaticRegistryDataEntry])]",
        &entries,
    )
}

fn build_tagged_registries_map(w: &mut impl Write) -> anyhow::Result<()> {
    let mut ids_pool = StaticPool::new("TAG_IDS", "&[u32]");
    let mut tags_pool = StaticPool::new("TAGS", "&[StaticRegistryTag]");
    let mut version_pool = StaticPool::new("TAGGED_REGISTRIES", "&[StaticTaggedRegistry]");
    let mut entries = Vec::new();

    for version in versions_with_registries() {
        let registry_provider = load_registry_provider(*version)?;
        if let Ok(registries) = registry_provider.get_tagged_registries() {
            let mut vec_str = String::new();
            write!(vec_str, "&[")?;

            for reg in registries {
                let mut tags_str = String::new();
                write!(tags_str, "&[")?;
                for tag in reg.tags {
                    let ids_name = ids_pool.intern(format!("&{:?}", tag.ids))?;
                    write!(
                        tags_str,
                        "StaticRegistryTag {{ identifier: {:?}, ids: {ids_name} }},",
                        tag.identifier.thing
                    )?;
                }
                write!(tags_str, "]")?;
                let tags_name = tags_pool.intern(tags_str)?;
                write!(
                    vec_str,
                    "StaticTaggedRegistry {{ registry_id: {:?}, tags: {tags_name} }},",
                    reg.registry_id.thing
                )?;
            }
            write!(vec_str, "]")?;

            entries.push((*version, version_pool.intern(vec_str)?));
        }
    }

    w.write_all(ids_pool.statics.as_bytes())?;
    w.write_all(tags_pool.statics.as_bytes())?;
    w.write_all(version_pool.statics.as_bytes())?;
    write_version_match(
        w,
        "tagged_registries",
        "&'static [StaticTaggedRegistry]",
        &entries,
    )
}

/// Returns the base path to `data/generated/`.
fn generated_data_root() -> anyhow::Result<PathBuf> {
    let manifest_dir = env::var_os("CARGO_MANIFEST_DIR")
        .map(PathBuf::from)
        .ok_or_else(|| anyhow::anyhow!("Missing CARGO_MANIFEST_DIR"))?;
    Ok(manifest_dir.join("../../data/generated"))
}

/// Reads the item protocol IDs for `version` from
/// `data/generated/{version}/reports/registries.json`, or from `items.json` for
/// versions before 1.14 whose data generator has no registries report.
/// Returns `(identifier, protocol_id)` pairs, or nothing if neither report exists.
fn read_item_registry(
    generated_root: &Path,
    version: ProtocolVersion,
) -> anyhow::Result<Vec<(String, i32)>> {
    let reports = generated_root.join(format!("{version:?}")).join("reports");

    let registries_path = reports.join("registries.json");
    let items_path = reports.join("items.json");
    let entries = if registries_path.exists() {
        let json: serde_json::Value = serde_json::from_str(&fs::read_to_string(&registries_path)?)?;
        json.get("minecraft:item")
            .and_then(|r| r.get("entries"))
            .cloned()
    } else if items_path.exists() {
        Some(serde_json::from_str(&fs::read_to_string(&items_path)?)?)
    } else {
        None
    };

    let Some(serde_json::Value::Object(entries)) = entries else {
        return Ok(Vec::new());
    };

    let mut result = Vec::new();
    for (identifier, data) in entries {
        if let Some(id) = data.get("protocol_id").and_then(serde_json::Value::as_i64) {
            result.push((identifier, i32::try_from(id)?));
        }
    }
    Ok(result)
}

/// Emits `ITEM_INDEX` (identifier → row, deduplicated across versions) and
/// `item_id_column(version)` returning that version's `&[i16]` id column, where
/// `-1` marks an item absent from the version.
///
/// Only versions that have their own item report get a column;
/// `ITEM_ID_VERSIONS` lists them, newest first, so callers can map any other
/// version to the nearest older table.
fn build_item_id_map(w: &mut impl Write) -> anyhow::Result<()> {
    let generated_root = generated_data_root()?;

    let mut per_version: Vec<(ProtocolVersion, Vec<(String, i32)>)> = Vec::new();
    for version in ProtocolVersion::ALL_VERSION {
        let items = read_item_registry(&generated_root, *version)?;
        if !items.is_empty() {
            per_version.push((*version, items));
        }
    }

    // Deterministic row order: sorted identifiers.
    let mut rows: BTreeMap<&str, usize> = BTreeMap::new();
    for (_, items) in &per_version {
        for (identifier, _) in items {
            rows.insert(identifier, 0);
        }
    }
    for (row, slot) in rows.values_mut().enumerate() {
        *slot = row;
    }

    let mut index = phf_codegen::Map::new();
    let row_literals: Vec<(&str, String)> = rows
        .iter()
        .map(|(identifier, row)| (*identifier, row.to_string()))
        .collect();
    for (identifier, row) in &row_literals {
        index.entry(*identifier, row.as_str());
    }
    writeln!(
        w,
        "// {} distinct item identifiers\npub static ITEM_INDEX: phf::Map<&'static str, u16> = \n{};\n",
        rows.len(),
        index.build()
    )?;

    let mut pool = StaticPool::new("ITEM_IDS", "[i16; ITEM_COUNT]");
    let mut entries = Vec::new();
    for (version, items) in &per_version {
        let mut column = vec![-1_i16; rows.len()];
        for (identifier, id) in items {
            let id = i16::try_from(*id)
                .map_err(|_| anyhow::anyhow!("item id {id} of {identifier} overflows i16"))?;
            if id < 0 {
                anyhow::bail!("negative item id {id} for {identifier}");
            }
            if let Some(slot) = rows
                .get(identifier.as_str())
                .and_then(|row| column.get_mut(*row))
            {
                *slot = id;
            }
        }
        let name = pool.intern(format!("{column:?}"))?;
        entries.push((*version, format!("&{name}")));
    }

    let mut versions_with_items: Vec<ProtocolVersion> =
        per_version.iter().map(|(version, _)| *version).collect();
    versions_with_items.sort_by(|a, b| b.cmp(a));
    writeln!(
        w,
        "pub static ITEM_ID_VERSIONS: &[{PV}] = &[{}];\n",
        versions_with_items
            .iter()
            .map(|version| format!("{PV}::{version:?}"))
            .collect::<Vec<_>>()
            .join(", ")
    )?;

    writeln!(w, "const ITEM_COUNT: usize = {};", rows.len())?;
    w.write_all(pool.statics.as_bytes())?;
    write_version_match(w, "item_id_column", "&'static [i16]", &entries)
}
