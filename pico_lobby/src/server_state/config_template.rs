use crate::server_state::ConfigPlaceholders;
use pico_text_component::prelude::{Component, MiniMessageError, MiniMessageTemplate};

/// Placeholder tokens understood by configuration templates, in the order
/// their values are passed to [`MiniMessageTemplate::render`].
const CONFIG_PLACEHOLDER_TOKENS: [&str; 4] = ["{player}", "{online}", "{max_players}", "{server}"];

/// A configured `MiniMessage` template (welcome message, MOTD, tab list,
/// boss bar, titles, action bar, scoreboard lines) parsed once at load.
///
/// Placeholder values are substituted into the parsed text, so they are always
/// rendered literally (a player named `<red>x` is not interpreted as markup).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ConfigTemplate {
    template: MiniMessageTemplate,
}

impl ConfigTemplate {
    /// Parses `source` as a template.
    ///
    /// # Errors
    /// Returns an error if `source` is not valid `MiniMessage`.
    pub fn parse(source: &str) -> Result<Self, MiniMessageError> {
        Ok(Self {
            template: MiniMessageTemplate::parse(source, &CONFIG_PLACEHOLDER_TOKENS)?,
        })
    }

    /// The rendered component when the template has no placeholders.
    pub const fn as_static(&self) -> Option<&Component> {
        self.template.as_static()
    }

    pub fn render(&self, placeholders: &ConfigPlaceholders<'_>) -> Component {
        if let Some(component) = self.template.as_static() {
            return component.clone();
        }
        let online = placeholders.online.to_string();
        let max_players = placeholders.max_players.to_string();
        self.template.render(&[
            placeholders.player,
            &online,
            &max_players,
            placeholders.server,
        ])
    }
}
