//! Everything devices say to each other. All of it travels inside an encrypted link.

use crate::{geometry::Desktop, layout::Layout};
use serde::{Deserialize, Serialize};

/// Bump when a change would confuse an older version.
pub const VERSION: u16 = 2;

/// First message on every link.
#[derive(Debug, Serialize, Deserialize)]
pub struct Hello {
    pub version: u16,
    pub name: String,
    /// Where the sender accepts connections itself.
    pub port: u16,
    pub purpose: Purpose,
}

/// Input and bulk data use separate connections so a large file never delays the pointer.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub enum Purpose {
    Control { session: u64 },
    Bulk { session: u64 },
    Pair,
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub enum Reply {
    Welcome {
        name: String,
    },
    /// The device has no pairing with us (any more).
    NotPaired,
    /// Not now: pairing is switched off or already in progress.
    Refused,
    WrongVersion,
}

/// Pairing: commit, nonce, reveal, then both people confirm. See `secure::pairing_code`.
#[derive(Debug, Serialize, Deserialize)]
pub enum PairMsg {
    Commit([u8; 32]),
    Nonce([u8; 32]),
    Reveal([u8; 32]),
    Accept,
    Decline,
    /// The pairing is stored, so it is safe to connect.
    Saved,
}

/// Keys are sent as set-1 scan codes plus the sender's virtual-key code as a hint.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Key {
    pub vk: u16,
    pub scan: u16,
    pub extended: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Button {
    Left,
    Right,
    Middle,
    Back,
    Forward,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub enum Input {
    Move { x: i32, y: i32 },
    Button { button: Button, down: bool },
    Wheel { dx: i16, dy: i16 },
    Key { key: Key, down: bool },
}

/// Messages on the control link.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Msg {
    Input(Input),
    /// The sender's pointer arrives on this device.
    Enter {
        x: i32,
        y: i32,
    },
    /// The sender's pointer has left; release anything still held down.
    Leave,
    Ping {
        sent: u64,
    },
    Pong {
        sent: u64,
    },
    Screens(Desktop),
    Layout(Layout),
    Clipboard(ClipOffer),
    Lock,
    Unpair,
    Name(String),
    /// Follows `Enter`: the pointer brings files along. Their names and contents can be
    /// fetched like those of a clipboard offer, once they are dropped.
    Drag {
        token: u64,
        x: i32,
        y: i32,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ClipKind {
    Text,
    Html,
    Rtf,
    Png,
    Bitmap,
    Files,
}

/// Says what can be pasted. Short text is included; everything else is fetched only when
/// something is actually pasted.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ClipOffer {
    /// Unique per copy, so a relayed offer is recognised and never loops.
    pub token: u64,
    pub kinds: Vec<ClipKind>,
    pub text: Option<String>,
    /// Came from a password manager or similar, which asked to keep it on its own device.
    pub sensitive: bool,
}

impl ClipOffer {
    /// What other devices may know about it. If it is private, only that something was
    /// copied, so that they do not go on offering what was copied before.
    pub fn without_private(mut self) -> Self {
        if self.sensitive {
            self.kinds.clear();
            self.text = None;
        }
        self
    }
}

/// Messages on the bulk link. `id` names one transfer; several can be interleaved.
#[derive(Debug, Serialize, Deserialize)]
pub enum Bulk {
    /// Ask for clipboard contents that were offered.
    Pull {
        id: u64,
        token: u64,
        kind: ClipKind,
    },
    Start {
        id: u64,
        label: String,
        total: u64,
    },
    Folder {
        id: u64,
        path: String,
    },
    /// `modified` is seconds since 1970, or 0 when unknown.
    File {
        id: u64,
        path: String,
        size: u64,
        modified: u64,
    },
    Data {
        id: u64,
        bytes: Vec<u8>,
    },
    Done {
        id: u64,
    },
    /// From either side: the transfer failed or was cancelled.
    Stop {
        id: u64,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn private_contents_are_not_offered() {
        let offer = |sensitive| ClipOffer {
            token: 1,
            kinds: vec![ClipKind::Text, ClipKind::Html],
            text: Some("hunter2".into()),
            sensitive,
        };
        assert_eq!(offer(false).without_private(), offer(false));
        let private = offer(true).without_private();
        assert!(private.kinds.is_empty() && private.text.is_none());
    }
}
