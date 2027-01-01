//! Everything devices say to each other. All of it travels inside an encrypted link.

use crate::{
    geometry::{Desktop, Screen},
    layout::Layout,
    screen::Size,
};
use serde::{Deserialize, Serialize};
use std::net::IpAddr;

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

/// Comes right after `Hello` in the same message: where the sender has looked for the other device.
/// That one knows whether it is there, or somebody in between who passes everything on. Versions
/// before 1.0.1 do not send it, and do not see it.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Dialled {
    pub at: IpAddr,
    /// It has to be there itself. Otherwise, a router may be in between that the user knows about.
    pub directly: bool,
}

/// Comes right after `Reply::Welcome` in the same message: whether the sender is where the other one
/// has looked for it. Versions before 1.0.1 do not send it, and do not see it.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Checked(pub bool);

/// Input, bulk data and pictures of screens use separate connections, so that neither a large
/// file nor a busy screen delays the pointer.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub enum Purpose {
    Control {
        session: u64,
    },
    Bulk {
        session: u64,
    },
    Pair,
    /// Older versions do not know this one and hang up. Everything else works with them, so it
    /// is no reason to change `VERSION`.
    Video {
        session: u64,
    },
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

/// Messages on the video link. The first ones come from the device that shows the screen of the
/// other one, and the rest from the device whose screen it is.
#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub enum Video {
    /// Get everything ready, so that `Play` can start right away. Pictures larger than this are
    /// of no use.
    Prepare(Size),
    /// Send the screen from now on, starting with a complete picture. The number comes back with
    /// every picture. Those with an older one were on their way for too long to be shown.
    ///
    /// Repeated with the same number now and then while somebody may be looking at the monitors of
    /// the other device, so that the screen stays on although nobody is using this one.
    Play {
        room: Size,
        visit: u64,
    },
    Pause,
    /// A picture has been dealt with. Only a few are sent ahead of this, so that a slow network
    /// leads to fewer pictures instead of late ones.
    Taken,

    /// A piece of the next `Picture` or `Pointer`.
    Part(Vec<u8>),
    /// The parts so far are one H.264 picture of this monitor.
    Picture {
        size: Size,
        screen: Screen,
        visit: u64,
    },
    /// The parts so far are the image of the pointer.
    Pointer {
        size: Size,
        hot: (i32, i32),
    },
    PointerVisible(bool),
    /// The screen cannot be captured for the moment. Sent once more if it is locked, because then
    /// it will take longer.
    Interrupted,
    Failed(String),
    /// Showing its screen is not allowed on that device.
    Refused,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn older_versions_understand_everything_but_video() {
        // They number the purposes in this order.
        let number = |purpose: Purpose| postcard::to_stdvec(&purpose).unwrap()[0];
        assert_eq!(number(Purpose::Control { session: 1 }), 0);
        assert_eq!(number(Purpose::Bulk { session: 1 }), 1);
        assert_eq!(number(Purpose::Pair), 2);
        assert_eq!(number(Purpose::Video { session: 1 }), 3);
    }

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
