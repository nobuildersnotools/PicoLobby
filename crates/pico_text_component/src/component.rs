use minecraft_protocol::prelude::{BinaryWriter, BinaryWriterError, EncodePacket, ProtocolVersion};
use pico_nbt::Value;
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, PartialEq, Debug, Default, Clone)]
pub struct Component {
    #[serde(default)]
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    #[serde(skip_serializing_if = "is_false", default)]
    pub bold: bool,
    #[serde(skip_serializing_if = "is_false", default)]
    pub italic: bool,
    #[serde(skip_serializing_if = "is_false", default)]
    pub underlined: bool,
    #[serde(skip_serializing_if = "is_false", default)]
    pub strikethrough: bool,
    #[serde(skip_serializing_if = "is_false", default)]
    pub obfuscated: bool,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub extra: Vec<Component>,
}

const fn is_false(b: &bool) -> bool {
    !*b
}

impl Component {
    pub fn new<S>(content: S) -> Self
    where
        S: Into<String>,
    {
        Self {
            text: content.into(),
            ..Default::default()
        }
    }

    pub fn to_json(&self) -> String {
        serde_json::to_string(&self).unwrap_or_default()
    }

    pub fn to_nbt(&self) -> Value {
        self.to_nbt_direct()
    }

    fn to_nbt_direct(&self) -> Value {
        // Capacity: text + optional color + optional extra + optional formatting flags
        let cap = 1
            + usize::from(self.color.is_some())
            + usize::from(!self.extra.is_empty())
            + usize::from(self.bold)
            + usize::from(self.italic)
            + usize::from(self.underlined)
            + usize::from(self.strikethrough)
            + usize::from(self.obfuscated);
        let mut map = pico_nbt::IndexMap::with_capacity(cap);
        map.insert("text".to_string(), Value::String(self.text.clone()));
        if let Some(color) = &self.color {
            map.insert("color".to_string(), Value::String(color.clone()));
        }
        if self.bold {
            map.insert("bold".to_string(), Value::Byte(1));
        }
        if self.italic {
            map.insert("italic".to_string(), Value::Byte(1));
        }
        if self.underlined {
            map.insert("underlined".to_string(), Value::Byte(1));
        }
        if self.strikethrough {
            map.insert("strikethrough".to_string(), Value::Byte(1));
        }
        if self.obfuscated {
            map.insert("obfuscated".to_string(), Value::Byte(1));
        }
        if !self.extra.is_empty() {
            let list = self.extra.iter().map(Self::to_nbt_direct).collect();
            map.insert("extra".to_string(), Value::List(list));
        }
        Value::Compound(map)
    }

    pub fn to_legacy(&self) -> String {
        #[derive(Serialize)]
        struct TextComponent {
            #[serde(default)]
            text: String,
        }
        serde_json::to_string(&TextComponent {
            text: self.to_legacy_text(),
        })
        .unwrap_or_default()
    }

    pub fn to_legacy_text(&self) -> String {
        let cap = self.estimate_legacy_len();
        let mut s = String::with_capacity(cap);
        self.append_legacy_to(&mut s, true);
        s
    }

    fn estimate_legacy_len(&self) -> usize {
        let self_len = self.text.len() + 4;
        self.extra
            .iter()
            .fold(self_len, |acc, e| acc + e.text.len() + 4)
    }

    fn append_legacy_to(&self, s: &mut String, is_root: bool) {
        if !is_root {
            s.push('§');
            s.push('r');
        }

        if let Some(color) = &self.color {
            let color_letter = match color.as_str() {
                "black" => '0',
                "dark_blue" => '1',
                "dark_green" => '2',
                "dark_aqua" => '3',
                "dark_red" => '4',
                "dark_purple" => '5',
                "gold" => '6',
                "gray" => '7',
                "dark_gray" => '8',
                "blue" => '9',
                "green" => 'a',
                "aqua" => 'b',
                "red" => 'c',
                "light_purple" => 'd',
                "yellow" => 'e',
                "white" => 'f',
                _ => 'f',
            };
            s.push('§');
            s.push(color_letter);
        }

        if self.bold {
            s.push('§');
            s.push('l');
        }
        if self.italic {
            s.push('§');
            s.push('o');
        }
        if self.underlined {
            s.push('§');
            s.push('n');
        }
        if self.strikethrough {
            s.push('§');
            s.push('m');
        }
        if self.obfuscated {
            s.push('§');
            s.push('k');
        }

        s.push_str(&self.text);

        for extra in &self.extra {
            extra.append_legacy_to(s, false);
        }
    }
}

const NBT_TAG_END: u8 = 0;
const NBT_TAG_BYTE: u8 = 1;
const NBT_TAG_STRING: u8 = 8;
const NBT_TAG_LIST: u8 = 9;
const NBT_TAG_COMPOUND: u8 = 10;

impl Component {
    /// NBT strings are length-prefixed with a `u16`; mirrors the check done by
    /// `pico_nbt` so oversize strings fail before anything is written.
    fn nbt_strings_fit(&self) -> bool {
        self.text.len() <= usize::from(u16::MAX)
            && self
                .color
                .as_ref()
                .is_none_or(|color| color.len() <= usize::from(u16::MAX))
            && self.extra.iter().all(Self::nbt_strings_fit)
    }

    /// Writes the compound payload (named entries + `TAG_End`) in the same key
    /// order as [`Component::to_nbt`].
    fn write_nbt_compound_body(&self, writer: &mut BinaryWriter) -> Result<(), BinaryWriterError> {
        write_nbt_named_string(writer, "text", &self.text)?;
        if let Some(color) = &self.color {
            write_nbt_named_string(writer, "color", color)?;
        }
        for (enabled, name) in [
            (self.bold, "bold"),
            (self.italic, "italic"),
            (self.underlined, "underlined"),
            (self.strikethrough, "strikethrough"),
            (self.obfuscated, "obfuscated"),
        ] {
            if enabled {
                writer.write_bytes(&[NBT_TAG_BYTE])?;
                write_nbt_string(writer, name)?;
                writer.write_bytes(&[1])?;
            }
        }
        if !self.extra.is_empty() {
            writer.write_bytes(&[NBT_TAG_LIST])?;
            write_nbt_string(writer, "extra")?;
            let len = i32::try_from(self.extra.len())
                .map_err(|_| BinaryWriterError::UnsupportedOperation)?;
            writer.write_bytes(&[NBT_TAG_COMPOUND])?;
            writer.write_bytes(&len.to_be_bytes())?;
            for extra in &self.extra {
                extra.write_nbt_compound_body(writer)?;
            }
        }
        writer.write_bytes(&[NBT_TAG_END])?;
        Ok(())
    }
}

fn write_nbt_named_string(
    writer: &mut BinaryWriter,
    name: &str,
    value: &str,
) -> Result<(), BinaryWriterError> {
    writer.write_bytes(&[NBT_TAG_STRING])?;
    write_nbt_string(writer, name)?;
    write_nbt_string(writer, value)
}

fn write_nbt_string(writer: &mut BinaryWriter, value: &str) -> Result<(), BinaryWriterError> {
    let len = u16::try_from(value.len()).map_err(|_| BinaryWriterError::UnsupportedOperation)?;
    writer.write_bytes(&len.to_be_bytes())?;
    writer.write_bytes(value.as_bytes())?;
    Ok(())
}

impl EncodePacket for Component {
    fn encode(
        &self,
        writer: &mut BinaryWriter,
        protocol_version: ProtocolVersion,
    ) -> Result<(), BinaryWriterError> {
        if protocol_version.is_after_inclusive(ProtocolVersion::V1_20_3) {
            // Serialize straight to network NBT (nameless root compound, which
            // applies to every version >= 1.20.2) instead of building an
            // intermediate `pico_nbt::Value` tree that clones every string.
            // Output is byte-identical to `self.to_nbt().encode(..)`.
            if !self.nbt_strings_fit() {
                return Err(BinaryWriterError::UnsupportedOperation);
            }
            writer.write_bytes(&[NBT_TAG_COMPOUND])?;
            self.write_nbt_compound_body(writer)?;
        } else {
            self.to_json().encode(writer, protocol_version)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prelude::parse_mini_message;

    fn encode(component: &Component, version: ProtocolVersion) -> Vec<u8> {
        let mut writer = BinaryWriter::new();
        component.encode(&mut writer, version).unwrap();
        writer.into_inner()
    }

    fn encode_via_value(component: &Component, version: ProtocolVersion) -> Vec<u8> {
        let mut writer = BinaryWriter::new();
        component.to_nbt().encode(&mut writer, version).unwrap();
        writer.into_inner()
    }

    #[test]
    fn direct_nbt_encoding_matches_value_encoding() {
        let components = [
            Component::default(),
            Component::new("plain"),
            parse_mini_message(
                "<gray>[Lobby]</gray> <white>Welcome, <green><bold>Steve</bold></green></white><newline/><yellow><italic><underlined><st><obf>all</obf>",
            )
            .unwrap(),
            Component {
                text: "nested".to_string(),
                color: Some("red".to_string()),
                extra: vec![Component {
                    text: "inner".to_string(),
                    extra: vec![Component::new("deep")],
                    ..Component::default()
                }],
                ..Component::default()
            },
            Component::new("unicode \u{00a7} \u{1F600}"),
        ];
        for version in [
            ProtocolVersion::V1_20_3,
            ProtocolVersion::V1_21_5,
            ProtocolVersion::latest(),
        ] {
            for component in &components {
                assert_eq!(
                    encode(component, version),
                    encode_via_value(component, version),
                    "{component:?} on {version:?}"
                );
            }
        }
    }

    #[test]
    fn oversize_nbt_string_is_rejected_without_writing() {
        let component = Component::new("x".repeat(usize::from(u16::MAX) + 1));
        let mut writer = BinaryWriter::new();
        assert!(
            component
                .encode(&mut writer, ProtocolVersion::latest())
                .is_err()
        );
        assert!(writer.is_empty());
    }
}
