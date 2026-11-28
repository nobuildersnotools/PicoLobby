use crate::mini_message::{MiniMessageError, parse_mini_message, same_style};
use crate::prelude::Component;

/// A `MiniMessage` string parsed once, with `{placeholder}` tokens kept as
/// slots inside the parsed text leaves.
///
/// Rendering substitutes the placeholder values into the already-parsed text,
/// so values are always rendered literally: a value such as `<red>` or `&amp;`
/// is never interpreted as `MiniMessage` markup.
///
/// The rendered component has the same shape the parser would produce for the
/// substituted text: empty leaves are dropped and neighbouring leaves with an
/// identical style are merged.
#[derive(Debug, Clone, PartialEq)]
pub struct MiniMessageTemplate {
    leaves: Vec<TemplateLeaf>,
    /// The fully rendered component when the template contains no
    /// placeholder slot at all.
    static_component: Option<Component>,
}

#[derive(Debug, Clone, PartialEq)]
struct TemplateLeaf {
    /// Style carrier: `text` is empty and `extra` is always empty.
    style: Component,
    segments: Vec<Segment>,
}

#[derive(Debug, Clone, PartialEq)]
enum Segment {
    Literal(String),
    Placeholder(usize),
}

impl Default for MiniMessageTemplate {
    /// The empty template, identical to parsing `""`.
    fn default() -> Self {
        Self {
            leaves: Vec::new(),
            static_component: Some(Component::default()),
        }
    }
}

impl MiniMessageTemplate {
    /// Parses `input` once. `placeholders` lists the literal tokens (for
    /// example `"{player}"`) that become substitution slots; the index of a
    /// token in this slice is the index of its value in [`Self::render`].
    ///
    /// # Errors
    /// Returns an error if `input` is not valid `MiniMessage`.
    pub fn parse(input: &str, placeholders: &[&str]) -> Result<Self, MiniMessageError> {
        let parsed = parse_mini_message(input)?;
        let leaves: Vec<TemplateLeaf> = parsed
            .extra
            .iter()
            .map(|leaf| TemplateLeaf {
                style: Component {
                    text: String::new(),
                    extra: Vec::new(),
                    ..leaf.clone()
                },
                segments: split_segments(&leaf.text, placeholders),
            })
            .collect();
        let has_placeholders = leaves.iter().any(|leaf| {
            leaf.segments
                .iter()
                .any(|segment| matches!(segment, Segment::Placeholder(_)))
        });
        Ok(Self {
            leaves,
            static_component: (!has_placeholders).then_some(parsed),
        })
    }

    /// Returns `true` when rendering depends on placeholder values.
    pub const fn has_placeholders(&self) -> bool {
        self.static_component.is_none()
    }

    /// Returns the rendered component when the template has no placeholders.
    pub const fn as_static(&self) -> Option<&Component> {
        self.static_component.as_ref()
    }

    /// Renders the template, substituting `values[i]` for the `i`-th
    /// placeholder token passed to [`Self::parse`]. Missing values render as
    /// an empty string.
    pub fn render(&self, values: &[&str]) -> Component {
        if let Some(component) = &self.static_component {
            return component.clone();
        }

        let mut flat: Vec<Component> = Vec::with_capacity(self.leaves.len());
        for leaf in &self.leaves {
            let mut text = String::new();
            for segment in &leaf.segments {
                match segment {
                    Segment::Literal(literal) => text.push_str(literal),
                    Segment::Placeholder(index) => {
                        text.push_str(values.get(*index).copied().unwrap_or_default());
                    }
                }
            }
            if text.is_empty() {
                continue;
            }
            if let Some(last) = flat.last_mut()
                && same_style(last, &leaf.style)
            {
                last.text.push_str(&text);
                continue;
            }
            flat.push(Component {
                text,
                ..leaf.style.clone()
            });
        }

        if flat.is_empty() {
            Component::default()
        } else {
            Component {
                extra: flat,
                ..Component::default()
            }
        }
    }
}

/// Splits `text` into literal runs and placeholder slots in a single
/// left-to-right pass (the earliest, then longest, token wins at each point).
fn split_segments(text: &str, placeholders: &[&str]) -> Vec<Segment> {
    let mut segments = Vec::new();
    let mut literal_start = 0;
    let mut pos = 0;
    let bytes = text.as_bytes();

    while pos < bytes.len() {
        let matched = placeholders
            .iter()
            .enumerate()
            .filter(|(_, token)| !token.is_empty() && text[pos..].starts_with(**token))
            .max_by_key(|(_, token)| token.len());
        if let Some((index, token)) = matched {
            if literal_start < pos {
                segments.push(Segment::Literal(text[literal_start..pos].to_string()));
            }
            segments.push(Segment::Placeholder(index));
            pos += token.len();
            literal_start = pos;
        } else {
            // Advance by one full character so slicing stays on char boundaries.
            pos += text[pos..].chars().next().map_or(1, char::len_utf8);
        }
    }
    if literal_start < bytes.len() {
        segments.push(Segment::Literal(text[literal_start..].to_string()));
    }
    segments
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOKENS: [&str; 2] = ["{player}", "{online}"];

    /// The historical behaviour: substitute into the source, then parse.
    fn render_by_source_substitution(input: &str, values: &[&str]) -> Component {
        let mut source = input.to_string();
        for (token, value) in TOKENS.iter().zip(values) {
            source = source.replace(token, value);
        }
        parse_mini_message(&source).unwrap()
    }

    #[test]
    fn static_template_matches_parser_output() {
        let input = "<red><bold>Hello,</bold></red> <blue>world!</blue>";
        let template = MiniMessageTemplate::parse(input, &TOKENS).unwrap();
        assert!(!template.has_placeholders());
        assert_eq!(template.render(&[]), parse_mini_message(input).unwrap());
    }

    #[test]
    fn markup_free_values_match_source_substitution() {
        for input in [
            "Welcome {player}",
            "<gray>{player}</gray>",
            "<green>{online}<dark_gray>/<green>{online}",
            "<red>a</red>{player}<red>b</red>",
            "{player}{online}",
            "<bold>{player}</bold><bold>x</bold>",
            "{player}",
            "",
            "<gold>{unknown} {player}",
            "é{player}ü",
        ] {
            let template = MiniMessageTemplate::parse(input, &TOKENS).unwrap();
            for values in [["Steve", "3"], ["", ""], ["", "12"], ["Alex_1", ""]] {
                assert_eq!(
                    template.render(&values),
                    render_by_source_substitution(input, &values),
                    "input {input:?} values {values:?}"
                );
            }
        }
    }

    #[test]
    fn values_are_rendered_literally() {
        let template = MiniMessageTemplate::parse("<gray>Hi {player}!", &TOKENS).unwrap();
        let rendered = template.render(&["<red>Bob &amp; {online}", "5"]);
        assert_eq!(rendered.extra.len(), 1);
        assert_eq!(rendered.extra[0].text, "Hi <red>Bob &amp; {online}!");
        assert_eq!(rendered.extra[0].color.as_deref(), Some("gray"));
    }

    #[test]
    fn default_matches_empty_input() {
        assert_eq!(
            MiniMessageTemplate::default(),
            MiniMessageTemplate::parse("", &TOKENS).unwrap()
        );
    }

    #[test]
    fn invalid_template_is_rejected() {
        assert!(MiniMessageTemplate::parse("<nope>{player}", &TOKENS).is_err());
    }
}
