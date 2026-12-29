//! The helper. It has the rights of the system in the session of the user, and presses on the lock
//! screen what may be pressed there. PINs pass through here, so it never writes anything down.

use super::{
    super::{input, rights::user_of_program, use_real_pixels},
    NO_DESKTOP, NO_FOLDER, NO_THREAD, NOT_LOCKED, NOT_SYSTEM, OTHER_SESSION, READY, check,
    interrupt, read_input, reason, session,
};
use crate::{
    lock::{Act, Desk, Fingers, Program, Session, Sight},
    proto::Input,
};
use anyhow::{Result, bail, ensure};
use std::{
    fs::File,
    io::{self, Read, Write},
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    process,
    ptr::null_mut,
    sync::atomic::{AtomicBool, Ordering::SeqCst},
    thread,
    time::Duration,
};
use windows_sys::Win32::{
    Foundation::{GENERIC_EXECUTE, GENERIC_READ, GENERIC_WRITE, HWND, POINT},
    Security::{IsWellKnownSid, TOKEN_USER, WinLocalSystemSid},
    Storage::FileSystem::{FILE_TYPE_PIPE, GetFileType, SYNCHRONIZE},
    System::{
        RemoteDesktop::ProcessIdToSessionId,
        StationsAndDesktops::{
            CloseDesktop, GetUserObjectInformationW, HDESK, OpenInputDesktop, SetThreadDesktop,
            UOI_NAME,
        },
        SystemInformation::GetSystemWindowsDirectoryW,
        Threading::{
            GetCurrentThreadId, OpenProcess, OpenThread, PROCESS_NAME_WIN32,
            PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW, THREAD_TERMINATE,
        },
    },
    UI::WindowsAndMessaging::{
        GA_ROOT, GetAncestor, GetCursorPos, GetForegroundWindow, GetWindowThreadProcessId,
        WindowFromPoint,
    },
};

/// The session comes after it.
pub const ARGUMENT: &str = "--helper";

/// So often it looks whether the computer is still locked.
pub(super) const LOOK: Duration = Duration::from_millis(50);

/// Only the service starts this.
pub fn run(session: &str) -> Result<()> {
    let connection = connection()?;
    use_real_pixels();
    serve(connection, session)
}

/// The connection is the standard input. If that is not even one, nobody can be told, and the
/// helper just ends.
pub(super) fn connection() -> Result<File> {
    let handle = io::stdin().as_raw_handle();
    let is_pipe = unsafe { GetFileType(handle) } == FILE_TYPE_PIPE;
    ensure!(is_pipe, "there is no connection");
    Ok(unsafe { File::from_raw_handle(handle) })
}

/// Says first whether it can press anything, or which check has failed.
fn serve(mut connection: File, session: &str) -> Result<()> {
    static IS_OVER: AtomicBool = AtomicBool::new(false);
    let windows = prepare(session, &IS_OVER);
    let answer = windows.as_ref().map_or_else(|failed| *failed, |_| READY);
    connection.write_all(&[answer])?;
    let Ok(mut windows) = windows else {
        bail!("{}", reason(answer));
    };
    obey(&mut windows, connection, &IS_OVER);
    Ok(())
}

/// An error is the number of the check that has failed.
fn prepare(session: &str, is_over: &'static AtomicBool) -> Result<Windows, u8> {
    let mut windows = begin(session, is_over)?;
    windows.follow().ok_or(NO_DESKTOP)?;
    Ok(windows)
}

/// What both helpers do first. From then on, this program ends soon after the computer is
/// unlocked, even if this thread hangs.
pub(super) fn begin(session: &str, is_over: &'static AtomicBool) -> Result<Windows, u8> {
    if !is_system().unwrap_or(false) {
        return Err(NOT_SYSTEM);
    }
    let windows = look(session)?;
    let hands = own_thread().map_err(|_| NO_THREAD)?;
    let session = windows.session;
    let watching = thread::Builder::new().spawn(move || {
        watch(|| is_locked(session), is_over, &hands);
        process::exit(1); // It hangs. Otherwise the process would have ended by now.
    });
    watching.map_err(|_| NO_THREAD)?;
    input::raise_thread_priority();
    Ok(windows)
}

/// The checks that need no rights.
fn look(session: &str) -> Result<Windows, u8> {
    let own = own_session_id().map_err(|_| OTHER_SESSION)?;
    if session.parse() != Ok(own) {
        return Err(OTHER_SESSION);
    }
    let windows = Windows::new(own).map_err(|_| NO_FOLDER)?;
    if !windows.is_locked() {
        return Err(NOT_LOCKED);
    }
    Ok(windows)
}

/// What the helper needs from Windows. The one in the tests is not real, and presses nothing.
pub(super) trait System {
    /// Moves this thread to the desktop that gets the input. It cannot see what is on any other
    /// one, and nothing that it presses arrives there. `None` if that is not possible now.
    fn follow(&mut self) -> Option<Desk>;
    /// What is on the desktop that this thread is on.
    fn sight(&self, desk: Desk) -> Sight;
    fn is_locked(&self) -> bool;
    /// False if it has not arrived.
    fn press(&self, act: Act) -> bool;
}

/// Presses what the connection says until that ends, or until it is over. Then it lets go of
/// everything.
pub(super) fn obey(system: &mut impl System, mut connection: impl Read, is_over: &AtomicBool) {
    let mut fingers = Fingers::default();
    while !is_over.load(SeqCst)
        && let Ok(input) = read_input(&mut connection)
    {
        for input in fingers.with_left_out(input) {
            let desk = system.follow().unwrap_or(Desk::Other);
            let act = fingers.act(input, || system.sight(desk), || system.is_locked());
            let is_up = matches!(
                input,
                Input::Key { down: false, .. } | Input::Button { down: false, .. }
            );
            if !system.press(act) && is_up {
                let_go_of(system, input);
            }
        }
    }
    for input in fingers.let_go() {
        let_go_of(system, input);
    }
}

/// The desktop can change at any time. Nothing may stay down because of that, so this tries again
/// for a moment. Everything else is just left out then.
fn let_go_of(system: &mut impl System, input: Input) {
    for _ in 0..10 {
        if system.follow().is_some() && system.press(Act::Do(input)) {
            return;
        }
        thread::sleep(Duration::from_millis(10));
    }
}

/// Waits until it is not locked any more, and then ends the thread that obeys. That one usually
/// waits for input.
pub(super) fn watch(is_locked: impl Fn() -> bool, is_over: &AtomicBool, hands: &OwnedHandle) {
    while is_locked() {
        thread::sleep(LOOK);
    }
    is_over.store(true, SeqCst);
    interrupt(hands);
}

fn is_locked(id: u32) -> bool {
    session(id) == Session::Locked
}

fn is_system() -> io::Result<bool> {
    let user = user_of_program()?;
    unsafe {
        let sid = user.as_ptr().cast::<TOKEN_USER>().read().User.Sid;
        Ok(IsWellKnownSid(sid, WinLocalSystemSid) != 0)
    }
}

pub(super) fn own_session_id() -> io::Result<u32> {
    let mut session = 0;
    check(unsafe { ProcessIdToSessionId(process::id(), &mut session) })?;
    Ok(session)
}

/// For `interrupt`.
pub(super) fn own_thread() -> io::Result<OwnedHandle> {
    unsafe {
        let thread = OpenThread(THREAD_TERMINATE | SYNCHRONIZE, 0, GetCurrentThreadId());
        if thread.is_null() {
            return Err(io::Error::last_os_error());
        }
        Ok(OwnedHandle::from_raw_handle(thread))
    }
}

pub(super) struct Windows {
    pub(super) session: u32,
    /// Where Windows is.
    folder: String,
    /// The one that this thread is on, and its name.
    desktop: Option<(Desktop, String)>,
}

impl Windows {
    pub(super) fn new(session: u32) -> io::Result<Self> {
        let mut folder = [0; 260];
        let len = unsafe { GetSystemWindowsDirectoryW(folder.as_mut_ptr(), folder.len() as u32) };
        if len == 0 || len as usize >= folder.len() {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            session,
            folder: String::from_utf16_lossy(&folder[..len as usize]),
            desktop: None,
        })
    }

    fn program_of(&self, window: HWND) -> Option<Program> {
        let (mut path, mut id) = ([0; 1024], 0);
        let (into, mut len) = (path.as_mut_ptr(), path.len() as u32);
        unsafe {
            GetWindowThreadProcessId(window, &mut id);
            let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, id);
            if process.is_null() {
                return None;
            }
            let process = OwnedHandle::from_raw_handle(process);
            let process = process.as_raw_handle();
            check(QueryFullProcessImageNameW(
                process,
                PROCESS_NAME_WIN32,
                into,
                &mut len,
            ))
            .ok()?;
        }
        program_at(
            &String::from_utf16_lossy(&path[..len as usize]),
            &self.folder,
        )
    }
}

impl System for Windows {
    fn follow(&mut self) -> Option<Desk> {
        let desktop = Desktop::with_input()?;
        let name = desktop.name()?;
        if self.desktop.as_ref().is_none_or(|(_, now)| *now != name) {
            check(unsafe { SetThreadDesktop(desktop.0) }).ok()?;
            self.desktop = Some((desktop, name.clone())); // Closes the one from before.
        }
        Some(desk_called(&name))
    }

    fn sight(&self, desk: Desk) -> Sight {
        let mut pointer = POINT::default();
        unsafe {
            let below = if GetCursorPos(&mut pointer) != 0 {
                GetAncestor(WindowFromPoint(pointer), GA_ROOT)
            } else {
                null_mut()
            };
            Sight {
                desk,
                front: self.program_of(GetForegroundWindow()),
                below: self.program_of(below),
            }
        }
    }

    fn is_locked(&self) -> bool {
        is_locked(self.session)
    }

    fn press(&self, act: Act) -> bool {
        match act {
            Act::Do(input) => input::press(input),
            Act::Tap(key) => input::tap(key),
            Act::Skip => true,
        }
    }
}

/// The desktop that gets the input, for a thread that does not follow it.
pub(super) fn desk_with_input() -> Option<Desk> {
    Some(desk_called(&Desktop::with_input()?.name()?))
}

fn desk_called(name: &str) -> Desk {
    match name.to_ascii_lowercase().as_str() {
        "winlogon" => Desk::SignIn,
        "default" => Desk::User,
        _ => Desk::Other,
    }
}

/// Only these two count, and only where Windows has them, because nobody else can change anything
/// there. Every program can have such a name.
fn program_at(path: &str, windows: &str) -> Option<Program> {
    let (path, windows) = (path.to_ascii_lowercase(), windows.to_ascii_lowercase());
    let inside = path.strip_prefix(&windows)?.strip_prefix('\\')?;
    match inside.split('\\').collect::<Vec<_>>()[..] {
        ["system32", "logonui.exe"] => Some(Program::LogonUi),
        ["systemapps", _, "lockapp.exe"] => Some(Program::LockApp),
        _ => None,
    }
}

struct Desktop(HDESK);

impl Desktop {
    /// The one that gets the input.
    fn with_input() -> Option<Self> {
        let access = GENERIC_READ | GENERIC_WRITE | GENERIC_EXECUTE;
        let desktop = unsafe { OpenInputDesktop(0, 0, access) };
        (!desktop.is_null()).then_some(Self(desktop))
    }

    fn name(&self) -> Option<String> {
        let (mut name, mut size) = ([0_u16; 128], 0);
        let (into, room) = (name.as_mut_ptr().cast(), size_of_val(&name) as u32);
        let done =
            unsafe { GetUserObjectInformationW(self.0.cast(), UOI_NAME, into, room, &mut size) };
        check(done).ok()?;
        let len = name.iter().position(|c| *c == 0)?;
        Some(String::from_utf16_lossy(&name[..len]))
    }
}

impl Drop for Desktop {
    fn drop(&mut self) {
        unsafe { CloseDesktop(self.0) };
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::{
        super::{
            service::{instance, tests::OPEN},
            session,
            tests::{a_name, can_be_below, soon},
            write_input,
        },
        *,
    };
    use crate::{
        lock::Session,
        proto::{Button, Key},
    };
    use std::{
        cell::{Cell, RefCell},
        collections::VecDeque,
        fs::File,
        io::Write,
        os::windows::io::AsHandle,
        sync::{
            Arc,
            atomic::{AtomicU32, Ordering::SeqCst},
        },
        thread,
        time::{Duration, Instant},
    };

    const SHIFT: u16 = 0x10;
    const FIVE: u16 = 0x35;
    const FIELD: Sight = sight(Desk::SignIn, Program::LogonUi);
    const CLOCK: Sight = sight(Desk::User, Program::LockApp);

    const fn sight(desk: Desk, program: Program) -> Sight {
        let program = Some(program);
        Sight {
            desk,
            front: program,
            below: program,
        }
    }

    const fn key(vk: u16, down: bool) -> Input {
        let (scan, extended) = (vk, false);
        Input::Key {
            key: Key { vk, scan, extended },
            down,
        }
    }

    const fn button(down: bool) -> Input {
        Input::Button {
            button: Button::Left,
            down,
        }
    }

    /// What `Pretended` has done.
    #[derive(Debug, PartialEq)]
    enum Did {
        Follow,
        Look,
        Ask,
        Press(Desk, Input),
    }

    /// A lock screen that is not real.
    struct Pretended {
        /// What is there when it follows the next times. The last one stays.
        next: VecDeque<Option<Sight>>,
        now: Option<Sight>,
        is_locked: bool,
        /// Whether pressing works the next times. After that, it does.
        works: RefCell<VecDeque<bool>>,
        did: RefCell<Vec<Did>>,
    }

    impl Pretended {
        fn new(sights: impl IntoIterator<Item = Option<Sight>>) -> Self {
            Self {
                next: sights.into_iter().collect(),
                now: None,
                is_locked: true,
                works: RefCell::default(),
                did: RefCell::default(),
            }
        }

        fn obey(&mut self, inputs: &[Input]) {
            obey(self, &pipe_with(inputs)[..], &AtomicBool::new(false));
        }

        /// Where something was pressed, and what.
        fn pressed(&self) -> Vec<(Desk, Input)> {
            let did = self.did.borrow();
            let pressed = did.iter().filter_map(|did| match did {
                Did::Press(desk, input) => Some((*desk, *input)),
                _ => None,
            });
            pressed.collect()
        }
    }

    impl System for Pretended {
        fn follow(&mut self) -> Option<Desk> {
            self.did.borrow_mut().push(Did::Follow);
            if let Some(next) = self.next.pop_front() {
                self.now = next;
            }
            self.now.map(|sight| sight.desk)
        }

        fn sight(&self, desk: Desk) -> Sight {
            self.did.borrow_mut().push(Did::Look);
            let nothing = Sight {
                desk,
                front: None,
                below: None,
            };
            self.now.unwrap_or(nothing)
        }

        fn is_locked(&self) -> bool {
            self.did.borrow_mut().push(Did::Ask);
            self.is_locked
        }

        fn press(&self, act: Act) -> bool {
            if act == Act::Skip {
                return true;
            }
            let works = self.works.borrow_mut().pop_front().unwrap_or(true);
            let Some(sight) = self.now.filter(|_| works) else {
                return false;
            };
            let press = |input| self.did.borrow_mut().push(Did::Press(sight.desk, input));
            press_each(act, press);
            true
        }
    }

    /// A tap is two inputs.
    pub(in super::super) fn press_each(act: Act, press: impl Fn(Input)) {
        match act {
            Act::Do(input) => press(input),
            Act::Tap(key) => {
                press(Input::Key { key, down: true });
                press(Input::Key { key, down: false });
            }
            Act::Skip => {}
        }
    }

    fn pipe_with(inputs: &[Input]) -> Vec<u8> {
        let mut pipe = Vec::new();
        for &input in inputs {
            write_input(&mut pipe, input).unwrap();
        }
        pipe
    }

    #[test]
    fn only_the_programs_of_windows_count() {
        let of = |path: &str| program_at(path, r"C:\Windows");
        let (logon_ui, lock_app) = (Some(Program::LogonUi), Some(Program::LockApp));
        assert_eq!(of(r"C:\Windows\System32\LogonUI.exe"), logon_ui);
        assert_eq!(of(r"c:\WINDOWS\system32\logonui.EXE"), logon_ui);
        let package = r"C:\Windows\SystemApps\Microsoft.LockApp_cw5n1h2txyewy";
        assert_eq!(of(&format!(r"{package}\LockApp.exe")), lock_app);
        assert_eq!(
            of(&format!(r"{package}\LOCKAPP.exe").to_lowercase()),
            lock_app
        );
        for path in [
            "",
            r"C:\Windows",
            r"C:\Windows\System32\consent.exe",
            r"C:\Windows\explorer.exe",
            r"C:\Users\x\LogonUI.exe",
            r"C:\Users\x\Windows\System32\LogonUI.exe",
            r"D:\Windows\System32\LogonUI.exe",
            r"C:\Windows2\System32\LogonUI.exe",
            r"C:\Windows\LogonUI.exe",
            r"C:\Windows\System32\LockApp.exe",
            r"C:\Windows\System32\x\LogonUI.exe",
            r"C:\Windows\System32\LogonUI.exe\x",
            // Everybody may write here.
            r"C:\Windows\Temp\LockApp.exe",
            r"C:\Windows\Temp\x\LockApp.exe",
            r"C:\Windows\SystemApps\LockApp.exe",
            r"C:\Windows\SystemApps\x\y\LockApp.exe",
            r"C:\Windows\SystemApps\x\LogonUI.exe",
        ] {
            assert_eq!(of(path), None, "{path}");
        }
    }

    #[test]
    fn it_ends_when_the_connection_does() {
        let mut screen = Pretended::new([Some(FIELD)]);
        screen.obey(&[key(SHIFT, true), key(FIVE, true)]);
        let expected = [
            key(SHIFT, true),
            key(FIVE, true),
            key(FIVE, false),
            key(SHIFT, false),
        ];
        assert_eq!(
            screen.pressed(),
            expected.map(|input| (Desk::SignIn, input))
        );
    }

    #[test]
    fn rubbish_ends_it_too() {
        let mut screen = Pretended::new([Some(FIELD)]);
        let mut pipe = pipe_with(&[button(true)]);
        pipe.extend([2, 200, 200]);
        pipe.extend(pipe_with(&[key(FIVE, true)]));
        obey(&mut screen, &pipe[..], &AtomicBool::new(false));
        let expected = [button(true), button(false)];
        assert_eq!(
            screen.pressed(),
            expected.map(|input| (Desk::SignIn, input))
        );
    }

    /// Whether it is locked is asked last. The desktop comes first, because everything else is only
    /// about the one that the thread is on.
    #[test]
    fn it_looks_right_before_each_press() {
        let mut screen = Pretended::new([Some(CLOCK), Some(FIELD)]);
        screen.obey(&[key(FIVE, true), key(FIVE, false), key(FIVE, true)]);
        let space = |down| Input::Key {
            key: crate::lock::SPACE,
            down,
        };
        let expected = [
            Did::Follow,
            Did::Look,
            Did::Ask,
            Did::Press(Desk::User, space(true)),
            Did::Press(Desk::User, space(false)),
            Did::Follow, // For letting go, but there is nothing to let go of.
            Did::Follow,
            Did::Look,
            Did::Ask,
            Did::Press(Desk::SignIn, key(FIVE, true)),
            Did::Press(Desk::SignIn, key(FIVE, false)),
        ];
        assert_eq!(*screen.did.borrow(), expected);
    }

    /// The same goes for Shift that was held on the clock, and is pressed before the next key.
    #[test]
    fn it_looks_before_what_was_left_out_too() {
        let mut screen = Pretended::new([Some(CLOCK), Some(FIELD)]);
        screen.obey(&[key(SHIFT, true), key(FIVE, true)]);
        let expected = [
            Did::Follow,
            Did::Look, // It does nothing on the clock, so nothing more is asked.
            Did::Follow,
            Did::Look,
            Did::Ask,
            Did::Press(Desk::SignIn, key(SHIFT, true)),
            Did::Follow,
            Did::Look,
            Did::Ask,
            Did::Press(Desk::SignIn, key(FIVE, true)),
            Did::Press(Desk::SignIn, key(FIVE, false)),
            Did::Follow,
            Did::Press(Desk::SignIn, key(SHIFT, false)),
        ];
        assert_eq!(*screen.did.borrow(), expected);
    }

    #[test]
    fn nothing_is_pressed_if_it_is_not_certain_where() {
        let inputs = [key(FIVE, true), key(SHIFT, true), button(true)];
        let mut nowhere = Pretended::new([None]);
        nowhere.obey(&inputs);
        assert_eq!(nowhere.pressed(), []);
        let mut unlocked = Pretended::new([Some(FIELD)]);
        unlocked.is_locked = false;
        unlocked.obey(&inputs);
        assert_eq!(unlocked.pressed(), []);
    }

    /// The desktop can change right before something is let go of, and then it does not arrive.
    #[test]
    fn letting_go_arrives_where_the_input_goes_then() {
        let expected = [
            (Desk::SignIn, key(SHIFT, true)),
            (Desk::User, key(SHIFT, false)),
        ];
        // The user does it, or it happens at the end, for example because of unlocking.
        for inputs in [
            &[key(SHIFT, true), key(SHIFT, false)][..],
            &[key(SHIFT, true)],
        ] {
            let mut screen = Pretended::new([Some(FIELD), Some(FIELD), None, Some(CLOCK)]);
            screen.works = RefCell::new([true, false].into());
            screen.obey(inputs);
            assert_eq!(screen.pressed(), expected);
        }
    }

    #[test]
    fn what_is_pressed_is_not_tried_again() {
        // It would have to look again before that.
        let mut screen = Pretended::new([Some(FIELD)]);
        screen.works = RefCell::new([false].into());
        screen.obey(&[key(FIVE, true)]);
        assert_eq!(screen.pressed(), []);
    }

    #[test]
    fn letting_go_does_not_take_forever() {
        let mut screen = Pretended::new([Some(FIELD), None]);
        let start = Instant::now();
        screen.obey(&[key(SHIFT, true)]);
        assert!(start.elapsed() < Duration::from_secs(1));
        assert_eq!(screen.pressed().len(), 1);
    }

    /// Somebody could send so much that there is always something to read.
    #[test]
    fn nothing_more_is_read_when_it_is_over() {
        let is_over = AtomicBool::new(false);
        let message = pipe_with(&[key(FIVE, true)]);
        let reads = Cell::new(0);
        let endless = std::iter::repeat_with(|| {
            reads.set(reads.get() + 1);
            assert!(reads.get() < 100, "it goes on");
            is_over.store(reads.get() == 3, SeqCst);
            message.clone()
        });
        let mut screen = Pretended::new([Some(FIELD)]);
        obey(&mut screen, Endless(endless, Vec::new()), &is_over);
        assert_eq!(reads.get(), 3);
        assert_eq!(screen.pressed().len(), 6);
    }

    /// Gives one message after the other.
    struct Endless<I>(I, Vec<u8>);

    impl<I: Iterator<Item = Vec<u8>>> Read for Endless<I> {
        fn read(&mut self, into: &mut [u8]) -> io::Result<usize> {
            if self.1.is_empty() {
                self.1 = self.0.next().unwrap();
            }
            let count = into.len().min(self.1.len());
            for (to, from) in into.iter_mut().zip(self.1.drain(..count)) {
                *to = from;
            }
            Ok(count)
        }
    }

    /// The client says nothing, or stops in the middle of a message.
    #[test]
    fn it_ends_when_the_computer_is_unlocked() {
        let takes = |sent: &[u8]| {
            let name = a_name();
            let pipe = instance(&name, OPEN, true).unwrap();
            let mut client = File::options().read(true).write(true).open(name).unwrap();
            client.write_all(sent).unwrap();
            let is_over = Arc::new(AtomicBool::new(false));
            let obeying = thread::spawn({
                let is_over = is_over.clone();
                move || {
                    let mut screen = Pretended::new([Some(FIELD)]);
                    obey(&mut screen, pipe, &is_over);
                    screen.pressed().len()
                }
            });
            client.sync_all().unwrap(); // Waits until all of it has been read.
            let asked = AtomicU32::new(0);
            let is_locked = || asked.fetch_add(1, SeqCst) < 3;
            let start = Instant::now();
            let hands = obeying.as_handle().try_clone_to_owned().unwrap();
            watch(is_locked, &is_over, &hands);
            // The process would end now, even if something is still down.
            let has_ended = obeying.is_finished();
            let took = start.elapsed();
            assert_eq!(asked.load(SeqCst), 4);
            assert!(is_over.load(SeqCst));
            soon(|| obeying.is_finished());
            assert_eq!(obeying.join().unwrap(), if sent.len() > 1 { 2 } else { 0 });
            if has_ended { took } else { Duration::MAX }
        };
        for sent in [&[][..], &[6], &pipe_with(&[key(SHIFT, true)])] {
            let limit = Duration::from_secs(1);
            assert!(can_be_below(limit, || takes(sent)), "{sent:?}");
        }
    }

    /// It says so, and nothing else.
    #[test]
    fn it_only_runs_with_the_rights_of_the_system() {
        let own = own_session_id().unwrap().to_string();
        for session in [&own, "", "x"] {
            let name = a_name();
            let pipe = instance(&name, OPEN, true).unwrap();
            let mut client = File::options().read(true).write(true).open(name).unwrap();
            // Nobody may press this.
            write_input(&mut client, key(FIVE, true)).unwrap();
            assert!(serve(pipe, session).is_err());
            let mut said = Vec::new();
            let _ = client.read_to_end(&mut said); // The end of a pipe can count as an error.
            assert_eq!(said, [NOT_SYSTEM], "{session}");
        }
    }

    /// Only looks. The computer may be locked while this runs.
    #[test]
    fn it_tells_which_check_has_failed() {
        let own = own_session_id().unwrap();
        for other in ["", "x", "-1", &(own + 1).to_string()] {
            assert_eq!(look(other).err(), Some(OTHER_SESSION), "{other}");
        }
        if session(own) == Session::Unlocked {
            assert_eq!(look(&own.to_string()).err(), Some(NOT_LOCKED));
        }
    }

    /// Only looks. The computer may be locked while this runs, and then nothing is certain.
    #[test]
    fn it_sees_the_desktop_of_the_user() {
        let own = own_session_id().unwrap();
        let mut windows = Windows::new(own).unwrap();
        let desk = windows.follow();
        let sight = windows.sight(desk.unwrap_or(Desk::Other));
        if session(own) == Session::Unlocked {
            assert_eq!(desk, Some(Desk::User));
            assert_eq!(desk_with_input(), Some(Desk::User));
            assert_eq!((sight.front, sight.below), (None, None));
            assert!(!windows.is_locked());
            // It is there already.
            assert_eq!(windows.follow(), Some(Desk::User));
        }
    }
}
