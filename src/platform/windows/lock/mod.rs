//! The way of input to the lock screen of this computer. Only the system can press anything there.
//! So the background process hands it to a service through a pipe, and that has a helper with
//! system rights in the session of the user. What may be pressed is decided in `crate::lock`.

mod client;

pub use client::{locked, unlocked};

use crate::{lock::Session, proto::Input};
use anyhow::{Result, ensure};
use std::{
    fs::File,
    io::{self, Read, Write},
    os::windows::io::AsRawHandle,
    ptr::null_mut,
};
use windows_sys::{
    Win32::System::{
        Pipes::PeekNamedPipe,
        RemoteDesktop::{
            WTS_CURRENT_SESSION, WTS_SESSIONSTATE_LOCK, WTS_SESSIONSTATE_UNLOCK, WTSActive,
            WTSFreeMemory, WTSGetActiveConsoleSessionId, WTSINFOEXW, WTSQuerySessionInformationW,
            WTSSessionInfoEx,
        },
    },
    core::BOOL,
};

/// Only the service may have a pipe with this name.
pub const PIPE: &str = r"\\.\pipe\Unborder lock input";
pub const SERVICE: &str = "UnborderLock";
/// The helper sends this one byte when it can press keys. Nothing else ever comes back.
pub const READY: u8 = 1;
/// How long an input can be on the pipe, without the byte for its length.
const MAX_INPUT: usize = 64;

/// Whether this session is locked. `Unknown` unless it is the one at the screen.
pub fn session(id: u32) -> Session {
    if unsafe { WTSGetActiveConsoleSessionId() } != id {
        return Session::Unknown;
    }
    state_of(id)
}

/// The same for the session of this program, but without asking who is at the screen.
pub fn own_session() -> Session {
    state_of(WTS_CURRENT_SESSION)
}

fn state_of(session: u32) -> Session {
    let (mut info, mut size, what) = (null_mut(), 0, WTSSessionInfoEx);
    unsafe {
        if WTSQuerySessionInformationW(null_mut(), session, what, &mut info, &mut size) == 0 {
            return Session::Unknown;
        }
        let mut state = Session::Unknown;
        if size as usize >= size_of::<WTSINFOEXW>() {
            let info = info.cast::<WTSINFOEXW>().read_unaligned();
            let level = info.Data.WTSInfoExLevel1;
            if info.Level == 1 && level.SessionState == WTSActive {
                state = match level.SessionFlags as u32 {
                    WTS_SESSIONSTATE_LOCK => Session::Locked,
                    WTS_SESSIONSTATE_UNLOCK => Session::Unlocked,
                    _ => Session::Unknown,
                };
            }
        }
        WTSFreeMemory(info.cast());
        state
    }
}

/// One byte for the length, and then the input.
pub fn write_input(to: &mut impl Write, input: Input) -> io::Result<()> {
    let mut message = [0; 1 + MAX_INPUT];
    let written = postcard::to_slice(&input, &mut message[1..]).map_err(io::Error::other)?;
    let len = written.len();
    message[0] = len as u8;
    to.write_all(&message[..=len])
}

pub fn read_input(from: &mut impl Read) -> Result<Input> {
    let mut len = [0];
    from.read_exact(&mut len)?;
    let mut message = [0; MAX_INPUT];
    let len = len[0] as usize;
    ensure!((1..=MAX_INPUT).contains(&len), "impossible length");
    from.read_exact(&mut message[..len])?;
    let (input, rest) = postcard::take_from_bytes(&message[..len])?;
    ensure!(rest.is_empty(), "more than one input");
    Ok(input)
}

/// How many bytes can be read. An error if the other end is gone and there are none left.
fn waiting(pipe: &File) -> io::Result<u32> {
    let (pipe, none, mut count) = (pipe.as_raw_handle(), null_mut(), 0);
    check(unsafe { PeekNamedPipe(pipe, null_mut(), 0, none, &mut count, none) })?;
    Ok(count)
}

fn check(done: BOOL) -> io::Result<()> {
    if done == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::{Button, Key};

    #[test]
    fn inputs_survive_the_way() {
        let key = |vk, scan, extended, down| {
            let key = Key { vk, scan, extended };
            Input::Key { key, down }
        };
        let button = |button, down| Input::Button { button, down };
        let mut inputs = vec![
            Input::Move { x: 3, y: -4 },
            Input::Move {
                x: i32::MIN,
                y: i32::MAX,
            },
            Input::Wheel { dx: 0, dy: -120 },
            Input::Wheel {
                dx: i16::MAX,
                dy: i16::MIN,
            },
            key(0x31, 2, false, true),
            key(u16::MAX, u16::MAX, true, false),
        ];
        for which in [
            Button::Left,
            Button::Right,
            Button::Middle,
            Button::Back,
            Button::Forward,
        ] {
            inputs.extend([button(which, true), button(which, false)]);
        }
        let mut pipe = Vec::new();
        for &input in &inputs {
            write_input(&mut pipe, input).unwrap();
        }
        let mut rest = &pipe[..];
        for &input in &inputs {
            assert_eq!(read_input(&mut rest).unwrap(), input);
        }
        assert!(rest.is_empty());
        assert!(read_input(&mut rest).is_err(), "it has ended");
    }

    #[test]
    fn rubbish_is_not_taken_for_input() {
        let mut good = Vec::new();
        write_input(&mut good, Input::Move { x: 3, y: 4 }).unwrap();
        assert!(read_input(&mut &good[..]).is_ok());
        // Longer than it says, or not finished.
        let mut longer = good.clone();
        longer[0] += 1;
        longer.push(0);
        let shorter = good[..good.len() - 1].to_vec();
        // The same input, but with more after it than there may be.
        let mut too_long = good.clone();
        too_long[0] = 65;
        too_long.resize(66, 0);
        for bytes in [vec![0], vec![2, 200, 200], longer, shorter, too_long] {
            assert!(read_input(&mut &bytes[..]).is_err(), "{bytes:?}");
        }
        // It gives up before it waits for what may never come.
        for len in [0, 65, 255] {
            let mut rest = &[len, 0, 6, 8][..];
            assert!(read_input(&mut rest).is_err());
            assert_eq!(rest.len(), 3, "{len}");
        }
    }

    /// Only asks. The computer may be locked while this runs.
    #[test]
    fn a_session_that_is_not_at_the_screen_is_unknown() {
        // The one of the services. Nobody can sign in there.
        assert_eq!(session(0), Session::Unknown);
        assert_eq!(session(123_456), Session::Unknown);
    }
}
