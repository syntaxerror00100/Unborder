//! Device identity. A device *is* its public key: there are no accounts, names or
//! addresses to trust, so an id cannot be claimed without holding the private key.

use serde::{Deserialize, Deserializer, Serialize, Serializer, de::Error as _};
use std::fmt;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DeviceId(pub [u8; 32]);

impl DeviceId {
    pub fn from_slice(bytes: &[u8]) -> Option<Self> {
        bytes.try_into().ok().map(Self)
    }

    pub fn parse(text: &str) -> Option<Self> {
        decode_hex(text).and_then(|bytes| Self::from_slice(&bytes))
    }
}

impl fmt::Display for DeviceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&encode_hex(&self.0))
    }
}

/// Short form, for logs.
impl fmt::Debug for DeviceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&encode_hex(&self.0[..4]))
    }
}

impl Serialize for DeviceId {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for DeviceId {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let text = String::deserialize(d)?;
        Self::parse(&text).ok_or_else(|| D::Error::custom("invalid device id"))
    }
}

pub fn encode_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn decode_hex(text: &str) -> Option<Vec<u8>> {
    if !text.is_ascii() || !text.len().is_multiple_of(2) {
        return None;
    }
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).ok())
        .collect()
}

pub fn random<const N: usize>() -> [u8; N] {
    let mut bytes = [0; N];
    getrandom::fill(&mut bytes).expect("the operating system provides randomness");
    bytes
}

pub fn random_u64() -> u64 {
    u64::from_le_bytes(random())
}

/// Characters that nobody sees, and those that turn around the direction of a text. With them, two
/// names could look the same, and one could look like something else.
fn is_invisible(c: char) -> bool {
    matches!(
        c,
        '\u{AD}' | '\u{34F}' | '\u{61C}' | '\u{115F}' | '\u{1160}' | '\u{17B4}' | '\u{17B5}'
            | '\u{180B}'..='\u{180F}' | '\u{200B}'..='\u{200F}' | '\u{2028}'..='\u{202E}'
            | '\u{2060}'..='\u{206F}' | '\u{2800}' | '\u{3164}' | '\u{FE00}'..='\u{FE0F}'
            | '\u{FEFF}' | '\u{FFA0}' | '\u{FFF0}'..='\u{FFFB}' | '\u{E0000}'..='\u{E0FFF}'
    )
}

/// Messages put names in these. With them, one name could look like several, or like the rest of the
/// message.
const QUOTATION_MARKS: &str = "\"“”„‟«»ʺˮ״″‴‶‷⁗❝❞❠〃〝〞〟＂\u{1F676}\u{1F677}\u{1F678}";

/// Names arrive from the network and are shown to people, so keep them short and printable.
pub fn clean_name(name: &str) -> String {
    let name: String = name
        .chars()
        .filter(|c| c.is_whitespace() || !(c.is_control() || is_invisible(*c)))
        .map(|c| if QUOTATION_MARKS.contains(c) { '\'' } else { c })
        .collect();
    // Different kinds and numbers of spaces look the same, too.
    let name = name.split_whitespace().collect::<Vec<_>>().join(" ");
    let name: String = name.chars().take(40).collect();
    let name = name.trim_end().to_owned();
    if name.is_empty() {
        "Unnamed device".into()
    } else {
        name
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn id_round_trips_as_text() {
        let id = DeviceId(random());
        assert_eq!(DeviceId::parse(&id.to_string()), Some(id));
        assert_eq!(DeviceId::parse("abc"), None);
        assert_eq!(DeviceId::parse("ñandú"), None);
    }

    #[test]
    fn names_are_cleaned() {
        assert_eq!(clean_name(" Desk\n\u{7} "), "Desk");
        assert_eq!(clean_name("\n"), "Unnamed device");
        assert_eq!(clean_name("\u{202E}La\u{200B}ptop\u{FEFF}"), "Laptop");
        assert_eq!(clean_name("My\u{A0}\u{3000} PC\u{2028}"), "My PC");
        // Messages put names in quotation marks.
        assert_eq!(clean_name("a”, “b\" „c‟ «d» ❞e❝"), "a', 'b' 'c' 'd' 'e'");
        assert_eq!(clean_name("Büro – 事務所"), "Büro – 事務所");
        assert_eq!(clean_name(&"x".repeat(100)).len(), 40);
    }
}
