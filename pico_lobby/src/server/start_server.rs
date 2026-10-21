use crate::banner;
use crate::cli::Cli;
use crate::configuration::TaggedForwarding;
use crate::configuration::antispam::AntispamConfig;
use crate::configuration::boss_bar::BossBarConfig;
use crate::configuration::config::{Config, ConfigError, load_or_create};
use crate::configuration::floodgate::FloodgateConfig;
use crate::configuration::lobby::LobbyConfig;
use crate::configuration::tab_list::TabListMode;
use crate::configuration::title::TitleConfig;
use crate::configuration::world_config::boundaries::BoundariesConfig;
use crate::floodgate::FloodgateSettings;
use crate::handlers::play::fetch_minecraft_profile::resolve_npc_skin;
use crate::server::network::Server;
use crate::server::server_address::ServerAddress;
use crate::server_state::{LobbyDestination, ServerState, ServerStateBuilderError};
use minecraft_packets::login::Property;
use std::collections::HashMap;
use std::path::Path;
use std::process::ExitCode;
use tokio_util::sync::CancellationToken;
use tracing::{Level, debug, error};
use tracing_appender::non_blocking::WorkerGuard;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

pub async fn start_server(cli: &Cli, token: Option<&CancellationToken>) -> ExitCode {
    let _log_guard = enable_logging(cli);
    let Some(cfg) = load_configuration(&cli.config_path) else {
        return ExitCode::FAILURE;
    };

    let mut bind = ServerAddress::parse(&cfg.bind).unwrap_or_default();
    if let Some(port) = cli.port {
        bind.set_port(port);
    }
    let npc_skins = resolve_lobby_npc_skins(&cfg).await;

    match build_state(cfg, npc_skins) {
        Ok(server_state) => {
            if !cli.skip_banner {
                banner::display_banner();
            }
            Server::new(&bind, server_state).run(token).await;
            ExitCode::SUCCESS
        }
        Err(err) => {
            error!("Failed to start PicoLobby: {err}");
            ExitCode::FAILURE
        }
    }
}

fn load_configuration(config_path: &Path) -> Option<Config> {
    let cfg = load_or_create(config_path);
    match cfg {
        Err(ConfigError::TomlDeserialize(message, ..)) => {
            error!("Failed to load configuration: {}", message);
        }
        Err(ConfigError::Io(message, ..)) => {
            error!("Failed to load configuration: {}", message);
        }
        Err(ConfigError::EnvPlaceholder(var)) => {
            error!("Failed to load configuration: {}", var);
        }
        Err(ConfigError::TomlSerialize(message, ..)) => {
            error!("Failed to save default configuration file: {}", message);
        }
        Ok(cfg) => return Some(cfg),
    }
    None
}

/// Resolve the textures for every configured lobby NPC that declares a skin.
///
/// Resolution happens once at startup in the async context. Failures are logged
/// by [`resolve_npc_skin`] and yield `None`, so a bad skin never blocks startup.
async fn resolve_lobby_npc_skins(cfg: &Config) -> HashMap<String, Option<Property>> {
    if !cfg.lobby.enabled {
        return HashMap::new();
    }

    let mut skins = HashMap::new();
    for npc in &cfg.lobby.npcs {
        if let Some(skin) = &npc.skin {
            skins.insert(npc.id.clone(), resolve_npc_skin(&npc.id, skin).await);
        }
    }
    skins
}

fn build_state(
    cfg: Config,
    npc_skins: HashMap<String, Option<Property>>,
) -> Result<ServerState, ServerStateBuilderError> {
    let mut server_state_builder = ServerState::builder();
    let lobby_enabled = cfg.lobby.enabled;

    apply_world_and_visual_options(&mut server_state_builder, &cfg, lobby_enabled)?;
    apply_core_options(&mut server_state_builder, &cfg)?;
    if let FloodgateConfig::Enabled(ref config) = cfg.floodgate {
        let floodgate = FloodgateSettings::from_config(config)
            .map_err(|error| ServerStateBuilderError::Floodgate(error.to_string()))?;
        server_state_builder.floodgate(floodgate);
    }
    apply_forwarding(&mut server_state_builder, cfg.forwarding.into());

    if lobby_enabled {
        apply_lobby_options(&mut server_state_builder, cfg.lobby, npc_skins)?;
    } else {
        server_state_builder
            .set_lobby_enabled(false)
            .antispam(AntispamConfig::disabled());
    }

    server_state_builder.server_commands(cfg.commands);
    server_state_builder.build()
}

fn apply_forwarding(
    server_state_builder: &mut crate::server_state::ServerStateBuilder,
    forwarding: TaggedForwarding,
) {
    match forwarding {
        TaggedForwarding::None => {
            server_state_builder.disable_forwarding();
        }
        TaggedForwarding::Legacy => {
            debug!("Enabling legacy forwarding");
            server_state_builder.enable_legacy_forwarding();
        }
        TaggedForwarding::BungeeGuard { tokens } => {
            server_state_builder.enable_bungee_guard_forwarding(tokens);
        }
        TaggedForwarding::Modern { secret } => {
            debug!("Enabling modern forwarding");
            server_state_builder.enable_modern_forwarding(secret);
        }
    }
}

fn apply_world_and_visual_options(
    server_state_builder: &mut crate::server_state::ServerStateBuilder,
    cfg: &Config,
    lobby_enabled: bool,
) -> Result<(), ServerStateBuilderError> {
    if let BoundariesConfig::Enabled(ref boundaries) = cfg.world.boundaries {
        if cfg.world.spawn_position.1 < f64::from(boundaries.min_y) {
            return Err(ServerStateBuilderError::InvalidSpawnPosition);
        }
        server_state_builder.boundaries(boundaries.min_y, &boundaries.teleport_message)?;
    }

    if let TabListMode::Enabled(ref tab_list) = cfg.tab_list.mode {
        server_state_builder.tab_list(&tab_list.header, &tab_list.footer)?;
    }

    if let BossBarConfig::Enabled(ref boss_bar) = cfg.boss_bar {
        server_state_builder.boss_bar(boss_bar.clone())?;
    }

    if let TitleConfig::Enabled(ref title) = cfg.title {
        server_state_builder.title(
            &title.title,
            &title.subtitle,
            title.fade_in,
            title.stay,
            title.fade_out,
        )?;
    }

    server_state_builder.scoreboard(cfg.scoreboard.clone(), lobby_enabled)?;

    let server_icon = &cfg.server_list.server_icon;
    if std::fs::exists(server_icon)? {
        server_state_builder.fav_icon(server_icon)?;
    }
    Ok(())
}

fn apply_lobby_options(
    server_state_builder: &mut crate::server_state::ServerStateBuilder,
    lobby: LobbyConfig,
    npc_skins: HashMap<String, Option<Property>>,
) -> Result<(), ServerStateBuilderError> {
    let lobby_destinations = lobby
        .servers
        .into_iter()
        .map(|e| {
            LobbyDestination::new(e.id, e.display_name, e.server)
                .with_item(e.item)
                .with_lore(e.lore)
                .with_slot(e.slot)
                .with_enchanted(e.enchanted)
        })
        .collect::<Vec<_>>();

    server_state_builder
        .set_lobby_enabled(true)
        .antispam(lobby.antispam)
        .set_lobby_chat_format(lobby.chat_format)
        .set_lobby_private_messages(lobby.private_messages)
        .set_lobby_join_message(lobby.join_message)
        .set_lobby_leave_message(lobby.leave_message)
        .set_lobby_destinations(lobby_destinations)?
        .set_lobby_npcs(lobby.npcs, npc_skins)?
        .set_lobby_selector(lobby.selector)?
        .set_lobby_visibility_toggle(lobby.visibility_toggle)?;
    Ok(())
}

fn apply_core_options(
    server_state_builder: &mut crate::server_state::ServerStateBuilder,
    cfg: &Config,
) -> Result<(), ServerStateBuilderError> {
    server_state_builder
        .dimension(cfg.world.dimension.clone().into())
        .time_world(cfg.world.time.clone().into())
        .lock_time(cfg.world.experimental.lock_time)
        .description_text(&cfg.server_list.message_of_the_day)
        .welcome_message(&cfg.welcome_message)
        .action_bar(&cfg.action_bar)?
        .max_players(cfg.server_list.max_players)
        .show_online_player_count(cfg.server_list.show_online_player_count)
        .game_mode(cfg.default_game_mode.clone().into())
        .hardcore(cfg.hardcore)
        .spawn_position(cfg.world.spawn_position)
        .spawn_rotation(cfg.world.spawn_rotation)
        .view_distance(cfg.world.experimental.view_distance)
        .schematic(cfg.world.experimental.schematic_file.clone())
        .enable_compression(cfg.compression.threshold, cfg.compression.level)?
        .fetch_player_skins(cfg.fetch_player_skins)
        .reduced_debug_info(cfg.reduced_debug_info)
        .set_player_listed(cfg.tab_list.player_listed)
        .set_reply_to_status(cfg.server_list.reply_to_status)
        .set_allow_unsupported_versions(cfg.connection.allow_unsupported_versions)
        .keep_alive_interval_secs(cfg.connection.keep_alive_interval_seconds)
        .set_fly(&cfg.fly)
        .set_accept_transfers(cfg.accept_transfers);
    Ok(())
}

fn enable_logging(cli: &Cli) -> Option<WorkerGuard> {
    let log_level = match cli.verbose {
        0 => Level::INFO,
        1 => Level::DEBUG,
        _ => Level::TRACE,
    };

    let registry = tracing_subscriber::registry()
        .with(EnvFilter::from_default_env().add_directive(log_level.into()))
        .with(tracing_subscriber::fmt::layer().with_target(false));

    if let Some(log_path) = &cli.log_path {
        let file_appender = tracing_appender::rolling::daily(log_path, "picolobby.log");
        let (non_blocking, guard) = tracing_appender::non_blocking(file_appender);

        registry
            .with(
                tracing_subscriber::fmt::layer()
                    .with_target(false)
                    .with_ansi(false)
                    .with_writer(non_blocking),
            )
            .init();
        Some(guard)
    } else {
        registry.init();
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disabled_lobby_does_not_validate_lobby_destinations() {
        let mut cfg = Config::default();
        cfg.lobby.enabled = false;
        cfg.lobby.servers[0].server.clear();

        assert!(build_state(cfg, HashMap::new()).is_ok());
    }

    #[test]
    fn enabled_lobby_validates_lobby_destinations() {
        let mut cfg = Config::default();
        cfg.lobby.enabled = true;
        cfg.lobby.servers[0].server.clear();

        assert!(matches!(
            build_state(cfg, HashMap::new()),
            Err(ServerStateBuilderError::EmptyServerName(id)) if id == "survival"
        ));
    }
}
