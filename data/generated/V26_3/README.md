# Minecraft Java 26.3 data

Protocol 777. Reports and the registry/tag NBT files are copied from
[Quozul/PicoLimbo](https://github.com/Quozul/PicoLimbo/tree/51135def3b1d58a2a4798bbcfcaf079c4755f113/data_generator/data/V26_3)
(commit `51135def3b1d58a2a4798bbcfcaf079c4755f113`, MIT license).

The three JSON reports live in `reports/` to match PicoLobby's existing build
layout. `registries.nbt` and `tags.nbt` retain upstream's original bytes.
The registry loader reads these nameless NBT files instead of a `data/` JSON
directory. Build-time generation still embeds the registry payloads; the server
needs no data files at runtime.

These NBT files are not network captures from a vanilla server. Upstream's
`data_generator convert` builds them from the same JSON data-generator output
as the other versions, so they carry the same NBT number types that JSON
conversion produces (for example, `dimension_type` `height` is a short and
`min_y` a byte). PicoLobby's emit-time normalization in
`pico_registries/src/registry_provider/shared.rs` still applies to this
version. Upstream also writes only the registries it treats as mandatory, so
check `registry_keys.rs` against the file when refreshing it.

To refresh from a reviewed upstream revision, copy `blocks.json`, `packets.json`,
and `registries.json` from `data_generator/data/V26_3/` into `reports/`, and copy
`registries.nbt` and `tags.nbt` into this directory. Update the source revision
above. These NBT captures are not produced by the older `data/src/generate.ts`
JSON generator.

Block translation tables are generated separately from ViaVersion/Mappings:
run `node src/generate_via_block_mappings.ts` from `data/`. The 26.3 anchor also
adds translations for new block states to the older versions' tables.
