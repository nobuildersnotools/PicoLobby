use blocks_report::BlocksReportId;
use minecraft_protocol::prelude::Coordinates;
use pico_structures::prelude::World;
use std::sync::Arc;

#[derive(Clone, Copy)]
pub struct VoidChunkContext {
    pub chunk_x: i32,
    pub chunk_z: i32,
    pub biome_index: i32,
    pub dimension_height: i32,
    pub dimension_min_y: i32,
    /// Whether the dimension has skylight. Pre-1.14 clients only read the
    /// inline sky light arrays in dimensions that have skylight.
    pub has_sky_light: bool,
}

pub struct WorldContext {
    pub world: Arc<World>,
    pub paste_origin: Coordinates,
    pub report_id_mapping: Arc<[BlocksReportId]>,
}
