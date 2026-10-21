pub mod antispam;
pub mod boss_bar;
pub mod commands;
mod compression;
pub mod config;
pub mod connection_config;
mod env_placeholders;
pub mod fly_config;
mod forwarding;
mod game_mode_config;
pub mod lobby;
mod require_boolean;
pub mod scoreboard;
mod server_list;
pub mod tab_list;
pub mod title;
pub mod world_config;

pub use forwarding::TaggedForwarding;
