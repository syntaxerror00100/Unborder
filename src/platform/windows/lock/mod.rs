//! The way of input to the lock screen of this computer. Only the system can press anything there.
//! So the background process hands it to a service through a pipe, and that has a helper with
//! system rights in the session of the user. What may be pressed is decided in `crate::lock`.
//!
//! Only the system can capture the field for the PIN, too. For that, there are a second pipe and a
//! second helper, in `camera`. `picture` is the other end.

mod camera;
mod client;
mod helper;
pub(super) mod picture;
mod service;

pub use client::{locked, locked_since, unlocked};

use super::rights::check;
use crate::{lock::Session, proto::Input, screen::Size};
use anyhow::{Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{
    env,
    fs::File,
    io::{self, Read, Write},
    os::windows::io::{AsRawHandle, OwnedHandle},
    panic, process,
    ptr::null_mut,
};
use windows_sys::Win32::{
    Foundation::WAIT_OBJECT_0,
    System::{
        Diagnostics::Debug::{SEM_FAILCRITICALERRORS, SEM_NOGPFAULTERRORBOX, SetErrorMode},
        IO::CancelSynchronousIo,
        LibraryLoader::{LOAD_LIBRARY_SEARCH_SYSTEM32, SetDefaultDllDirectories},
        Pipes::PeekNamedPipe,
        RemoteDesktop::{
            WTS_CURRENT_SESSION, WTS_SESSIONSTATE_LOCK, WTS_SESSIONSTATE_UNLOCK, WTSActive,
            WTSFreeMemory, WTSGetActiveConsoleSessionId, WTSINFOEXW, WTSQuerySessionInformationW,
            WTSSessionInfoEx,
        },
        Threading::WaitForSingleObject,
    },
};

/// Only the service may have pipes with these names. This one is for keys.
pub const PIPE: &str = r"\\.\pipe\Unborder lock input";
pub const PICTURE_PIPE: &str = r"\\.\pipe\Unborder lock picture";
pub const SERVICE: &str = "UnborderLock";
/// Each helper first sends one byte: this one when it can do its work, or which of its checks has
/// failed. Nothing else ever comes back from the one that presses keys. The other one goes on with
/// `Told`.
pub const READY: u8 = 1;
pub const NOT_SYSTEM: u8 = 2;
pub const OTHER_SESSION: u8 = 3;
pub const NO_FOLDER: u8 = 4;
pub const NOT_LOCKED: u8 = 5;
pub const NO_DESKTOP: u8 = 6;
pub const NO_THREAD: u8 = 7;
pub const NO_FIELD: u8 = 8;
pub const NO_PICTURE: u8 = 9;
/// How long an input can be on the pipe, without the byte for its length.
const MAX_INPUT: usize = 64;

/// What the byte of a helper that is not ready means, for the log.
fn reason(answer: u8) -> &'static str {
    match answer {
        NOT_SYSTEM => "it does not have the rights of the system",
        OTHER_SESSION => "it is in another session",
        NO_FOLDER => "it does not find the folder of Windows",
        NOT_LOCKED => "it is not certain that the computer is locked",
        NO_DESKTOP => "it does not get to the desktop of the lock screen",
        NO_THREAD => "it cannot start another thread",
        NO_FIELD => "the field for the PIN is not there",
        NO_PICTURE => "it cannot capture the screen",
        _ => "nobody knows this number",
    }
}

/// What the helper for the picture says after `READY`. It does nothing else until all of it has been
/// read, so whoever waits for a picture has to read in between.
#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub enum Told {
    /// Comes once, before the first picture. The handle belongs to the background process already.
    Texture {
        handle: u64,
        size: Size,
    },
    /// See `PointerImage`.
    Pointer {
        data: Vec<u8>,
        size: Size,
        hot: (i32, i32),
    },
    PointerVisible(bool),
}

/// Comes first in `unborder-lock.exe`. If it crashes, Windows must not write what is in its memory
/// into a report, and must not show a message. A panic just ends it.
///
/// The manifest says where the libraries come from that it starts with. This is for those that are
/// loaded later.
pub fn prepare() -> Result<()> {
    unsafe { SetErrorMode(SEM_NOGPFAULTERRORBOX | SEM_FAILCRITICALERRORS) };
    panic::set_hook(Box::new(|_| process::exit(1)));
    check(unsafe { SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_SYSTEM32) })?;
    Ok(())
}

/// What `unborder-lock.exe` does. Without arguments it is the service.
pub fn run_lock_program() -> Result<()> {
    let args: Vec<_> = env::args().skip(1).collect();
    match &args[..] {
        [] => service::run(),
        [what, session] if what == helper::ARGUMENT => helper::run(session),
        [what, session] if what == camera::ARGUMENT => camera::run(session),
        _ => bail!("only the service starts this"),
    }
}

/// Whether the field for the PIN can be shown: this program has administrator rights, and the
/// service runs.
pub fn can_show() -> bool {
    matches!(client::usable_service(), Ok(Some(_)))
}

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

/// Four bytes for the length, the lowest first, and then what is told.
fn write_told(to: &mut impl Write, told: &Told) -> Result<()> {
    let message = postcard::to_stdvec(told)?;
    to.write_all(&(message.len() as u32).to_le_bytes())?;
    Ok(to.write_all(&message)?)
}

/// How many bytes can be read. An error if the other end is gone and there are none left.
fn waiting(pipe: &File) -> io::Result<u32> {
    let (pipe, none, mut count) = (pipe.as_raw_handle(), null_mut(), 0);
    check(unsafe { PeekNamedPipe(pipe, null_mut(), 0, none, &mut count, none) })?;
    Ok(count)
}

/// Ends the waiting of a thread for input, so that it can come to its end. Waits for that, but not
/// for much longer than a second.
fn interrupt(thread: &OwnedHandle) {
    let thread = thread.as_raw_handle();
    for _ in 0..100 {
        // It may just be doing something else, so once is not enough.
        unsafe { CancelSynchronousIo(thread) };
        if unsafe { WaitForSingleObject(thread, 10) } == WAIT_OBJECT_0 {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        id::random_u64,
        proto::{Button, Key},
    };
    use std::{
        os::windows::io::AsHandle,
        thread,
        time::{Duration, Instant},
    };

    /// For what has to come. A busy computer may take much longer for it than usual.
    pub(super) const LONG: Duration = Duration::from_secs(30);

    #[track_caller]
    pub(super) fn soon(what: impl Fn() -> bool) {
        let start = Instant::now();
        while !what() {
            assert!(start.elapsed() < LONG, "it takes too long");
            thread::sleep(Duration::from_millis(1));
        }
    }

    /// A busy computer can be late at any time, but not every time. So this only has to be quick once.
    pub(super) fn can_be_below(limit: Duration, mut takes: impl FnMut() -> Duration) -> bool {
        (0..10).any(|_| takes() < limit)
    }

    pub(super) fn a_name() -> String {
        format!(r"\\.\pipe\unborder-test-{:x}", random_u64())
    }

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

    /// It only waits for input a moment later, and nothing ever comes.
    #[test]
    fn a_thread_that_is_busy_can_be_interrupted() {
        let name = a_name();
        let mut pipe = service::instance(&name, service::tests::OPEN, true).unwrap();
        let _client = File::options().read(true).write(true).open(name).unwrap();
        let thread = thread::spawn(move || {
            thread::sleep(Duration::from_millis(100));
            read_input(&mut pipe).is_err()
        });
        interrupt(&thread.as_handle().try_clone_to_owned().unwrap());
        assert!(thread.is_finished());
        assert!(thread.join().unwrap());
    }

    /// Only asks. The computer may be locked while this runs.
    #[test]
    fn a_session_that_is_not_at_the_screen_is_unknown() {
        // The one of the services. Nobody can sign in there.
        assert_eq!(session(0), Session::Unknown);
        assert_eq!(session(123_456), Session::Unknown);
    }
}
