//! The end of the pipe in the background process. As long as the computer is locked, a thread keeps
//! up the connection to the helper, and `HANDS` gives it the input.

use super::{
    super::{input, is_elevated, power, wide},
    READY, check, reason, waiting, write_input,
};
use crate::{
    lock::{Hands, Session},
    proto::Input,
};
use anyhow::{Context, Error, Result, ensure};
use std::{
    cell::RefCell,
    collections::HashSet,
    fs::File,
    io::{self, ErrorKind, Read, Write},
    os::windows::{fs::OpenOptionsExt, io::AsRawHandle},
    ptr::null,
    sync::{
        Condvar, Mutex, MutexGuard,
        mpsc::{RecvTimeoutError, channel},
    },
    thread,
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::{
        ERROR_ACCESS_DENIED, ERROR_BROKEN_PIPE, ERROR_NO_DATA, ERROR_PIPE_NOT_CONNECTED,
        ERROR_SERVICE_DOES_NOT_EXIST,
    },
    Storage::FileSystem::{SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT},
    System::{
        Pipes::{GetNamedPipeServerProcessId, PIPE_NOWAIT, SetNamedPipeHandleState},
        Services::{
            CloseServiceHandle, OpenSCManagerW, OpenServiceW, QueryServiceStatusEx, SC_HANDLE,
            SC_MANAGER_CONNECT, SC_STATUS_PROCESS_INFO, SERVICE_QUERY_STATUS, SERVICE_RUNNING,
            SERVICE_STATUS_PROCESS,
        },
    },
};

/// So often it tries again after a second. From then on it waits for longer.
const QUICK_TRIES: u32 = 5;

// How lines in the log start. The README tells users to look for these.
const WORKS: &str = "the lock screen can be used from other devices";
const UNUSABLE: &str = "the lock screen cannot be used from other devices";
const BROKE: &str = "the lock screen could be used from other devices until the connection broke";

static CLIENT: Client<Windows> = Client::new(Windows);

/// The computer was locked. Connects, and tries again as long as it is locked.
pub fn locked() {
    CLIENT.locked();
}

pub fn unlocked() {
    CLIENT.unlocked();
}

/// Since when the computer is locked, as far as there was a message about it. Nothing if it is not,
/// or if there is no service for this user.
pub fn locked_since() -> Option<Instant> {
    CLIENT.locked_since()
}

/// The number of the latest lock. The next one has another number.
pub(super) fn lock_number() -> u64 {
    CLIENT.lock.lock().unwrap().number
}

/// The process of the service. `None` if there is none that this program could use, because only
/// administrators can.
pub(super) fn usable_service() -> Result<Option<u32>> {
    if is_elevated() {
        process_of(super::SERVICE)
    } else {
        Ok(None)
    }
}

/// What this needs from the computer. The one in the tests is not real, so that nothing is pressed
/// there and no real service is asked.
trait System: Sync + 'static {
    /// All times are based on this.
    const SECOND: Duration;

    fn pipe(&self) -> &str;
    fn hands(&self) -> &Mutex<Hands>;
    fn press(&self, input: Input);
    fn session(&self) -> Session;
    /// Runs this on a thread of its own.
    fn start(&self, thread: impl FnOnce() + Send + 'static) -> io::Result<()>;
    /// Whether this program has administrator rights.
    fn is_elevated(&self) -> bool;
    /// The process that the system runs for the service. `None` if there is no such service, and an
    /// error if it does not run.
    fn service(&self) -> Result<Option<u32>>;
    /// Keeps the computer awake for others, see `power::stay_reachable`.
    fn stay_reachable(&self, is_wanted: impl Fn() -> bool + Send + 'static);
    fn log(&self, line: &str);
}

struct Windows;

impl System for Windows {
    const SECOND: Duration = Duration::from_secs(1);

    fn pipe(&self) -> &str {
        super::PIPE
    }

    fn hands(&self) -> &Mutex<Hands> {
        &input::HANDS
    }

    fn press(&self, input: Input) {
        input::press(input);
    }

    fn session(&self) -> Session {
        super::own_session()
    }

    fn start(&self, thread: impl FnOnce() + Send + 'static) -> io::Result<()> {
        let run = || {
            input::raise_thread_priority();
            thread();
        };
        thread::Builder::new()
            .name("lock-screen".into())
            .spawn(run)?;
        Ok(())
    }

    fn is_elevated(&self) -> bool {
        is_elevated()
    }

    fn service(&self) -> Result<Option<u32>> {
        process_of(super::SERVICE)
    }

    fn stay_reachable(&self, is_wanted: impl Fn() -> bool + Send + 'static) {
        power::stay_reachable(is_wanted);
    }

    fn log(&self, line: &str) {
        crate::log!("{line}");
    }
}

struct Client<S> {
    system: S,
    /// Held while `HANDS` is changed, so that a thread cannot do that once its lock is over.
    lock: Mutex<Lock>,
    changed: Condvar,
}

/// The latest time that the computer was locked.
struct Lock {
    /// Each has a thread of its own. The one from the time before may still be about to end.
    number: u64,
    /// It still has that thread: as far as is known, the computer has not been unlocked since then,
    /// and there is a service for this user.
    lasts: bool,
    /// When the latest message about it has come.
    since: Option<Instant>,
}

impl Lock {
    /// Whether this is still the lock with this number.
    fn is_still(&self, number: u64) -> bool {
        self.lasts && self.number == number
    }
}

impl<S: System> Client<S> {
    const fn new(system: S) -> Self {
        Self {
            system,
            lock: Mutex::new(Lock {
                number: 0,
                lasts: false,
                since: None,
            }),
            changed: Condvar::new(),
        }
    }

    fn locked(&'static self) {
        let mut lock = self.lock.lock().unwrap();
        confirm_lock(&mut self.system.hands().lock().unwrap());
        // Also if it still lasts, because the message about unlocking may have got lost.
        lock.since = Some(Instant::now());
        if lock.lasts {
            return;
        }
        lock.number += 1;
        lock.lasts = true;
        let watch = Watch {
            client: self,
            number: lock.number,
            tries: 0,
            asked: None,
            has_worked: false,
            logged: HashSet::new(),
        };
        if let Err(e) = self.system.start(|| watch.run()) {
            lock.lasts = false;
            self.system.log(&format!("starting a thread: {e}"));
        }
    }

    fn locked_since(&self) -> Option<Instant> {
        let lock = self.lock.lock().unwrap();
        lock.since.filter(|_| lock.lasts)
    }

    fn unlocked(&self) {
        self.end(self.lock.lock().unwrap(), unlock);
    }

    /// `how` gets what lets go of the things that are owed.
    fn end(&self, mut lock: MutexGuard<Lock>, how: impl FnOnce(&mut Hands, &dyn Fn(Input))) {
        lock.lasts = false;
        let owed = RefCell::new(Vec::new());
        let later = |input| owed.borrow_mut().push(input);
        how(&mut self.system.hands().lock().unwrap(), &later);
        drop(lock);
        self.changed.notify_all();
        // This can be the thread of the window. While it presses, the system may already give it the
        // next message about the lock, and that would wait forever for what is held here.
        for input in owed.into_inner() {
            self.system.press(input);
        }
    }
}

fn confirm_lock(hands: &mut Hands) {
    // Locking never presses anything, and nothing may be pressed while the caller holds both.
    hands.set_session(Session::Locked, Instant::now(), |_| {});
}

fn unlock(hands: &mut Hands, press: &dyn Fn(Input)) {
    hands.set_session(Session::Unlocked, Instant::now(), press);
    hands.set_helper(None);
}

/// Looks after one lock, on a thread of its own.
struct Watch<S: System> {
    client: &'static Client<S>,
    number: u64,
    /// How often it has tried to connect, since the last connection that has lasted.
    tries: u32,
    /// When the system was asked the last time whether the computer is locked.
    asked: Option<Instant>,
    /// There was a helper for this lock. The log says so, and staying awake has been asked for.
    has_worked: bool,
    /// What the log says about why it does not work. Each only once, because two that take turns
    /// would fill the log over night.
    logged: HashSet<String>,
}

impl<S: System> Watch<S> {
    fn run(mut self) {
        let system = &self.client.system;
        loop {
            self.tries += 1;
            // The message about unlocking must have got lost. Before that, this answer may just come
            // late: right after locking, the system can still say that it is unlocked.
            if !self.is_early() && system.session() == Session::Unlocked {
                return self.end(unlock);
            }
            let (what, error) = match self.find_helper() {
                Ok(None) => return,
                Ok(Some(helper)) => match self.serve(helper) {
                    Ok(()) => return,
                    Err(error) => (BROKE, error),
                },
                Err(error) => (UNUSABLE, error),
            };
            if !self.change_hands(|hands| hands.set_helper(None)) {
                return;
            }
            self.complain(what, &error);
            if !self.wait(S::SECOND * if self.is_early() { 1 } else { 30 }) {
                return;
            }
        }
    }

    fn is_early(&self) -> bool {
        self.tries <= QUICK_TRIES
    }

    /// Writes to the log why it does not work.
    fn complain(&mut self, what: &str, error: &Error) {
        // The helper also ends when the computer is unlocked, and sees that sooner than the message
        // about it comes.
        if self.has_worked && self.client.system.session() != Session::Locked {
            return;
        }
        let line = format!("{what}: {error:#}");
        // A connection can break in many ways, and one of them says enough.
        let about = if what == BROKE { what } else { &line };
        if self.logged.insert(about.into()) {
            self.client.system.log(&line);
        }
    }

    /// Connects, and waits until the helper can press keys. `None` if there is nothing more to do:
    /// the computer was unlocked, or there is no such service for this user.
    fn find_helper(&mut self) -> Result<Option<Pipe>> {
        let Some(mut pipe) = self.connect()? else {
            return Ok(None);
        };
        let start = Instant::now();
        while waiting(&pipe.file).map_err(explain)? == 0 {
            ensure!(start.elapsed() < 5 * S::SECOND, "the helper does not start");
            if !self.wait(S::SECOND / 50) {
                return Ok(None);
            }
        }
        let mut answer = [0];
        pipe.file.read_exact(&mut answer)?;
        let [answer] = answer;
        ensure!(
            answer == READY,
            "the helper gives up: {} ({answer})",
            reason(answer)
        );
        Ok(Some(pipe))
    }

    /// Gives the helper the input until the computer is unlocked, or the connection breaks.
    fn serve(&mut self, mut pipe: Pipe) -> Result<()> {
        let (sender, receiver) = channel();
        if !self.change_hands(|hands| hands.set_helper(Some(sender))) {
            return Ok(());
        }
        if !self.has_worked {
            self.client.system.log(WORKS);
            self.has_worked = true;
            // Nobody can use it any more once this computer has gone to sleep.
            let (client, number) = (self.client, self.number);
            let is_wanted = move || client.lock.lock().unwrap().is_still(number);
            client.system.stay_reachable(is_wanted);
        }
        let start = Instant::now();
        loop {
            let next = receiver.recv_timeout(S::SECOND / 10);
            if !self.goes_on() {
                return Ok(());
            }
            // Not sooner, so that a helper that crashes again and again is not started all the time.
            if start.elapsed() > 60 * S::SECOND {
                self.tries = 0;
            }
            match next {
                Ok(input) => write_input(&mut pipe, input).map_err(explain)?,
                // As long as there is something to read, this does not tell that it is closed.
                Err(RecvTimeoutError::Timeout) => {
                    let count = waiting(&pipe.file).map_err(explain)?;
                    ensure!(count == 0, "the helper says something else");
                }
                Err(RecvTimeoutError::Disconnected) => return Ok(()),
            }
        }
    }

    /// `None` if there is nothing to connect to, or no reason to do so any more.
    fn connect(&mut self) -> Result<Option<Pipe>> {
        let system = &self.client.system;
        // Only administrators can ever open the pipe. This goes by our own rights and never by a
        // pipe that refuses: any program can make one, and a PIN would go to the desktop then.
        let service = if system.is_elevated() {
            system.service()?
        } else {
            None
        };
        let Some(service) = service else {
            // Nobody has turned this on for this user, so nobody may notice anything of it.
            self.end(|hands, press| hands.forget_lock(press));
            return Ok(None);
        };
        // A connection for a lock that is over would end the helper of the next one.
        if !self.goes_on() {
            return Ok(None);
        }
        let (name, patience) = (system.pipe(), 2 * S::SECOND);
        Pipe::of_service(name, patience, service, || system.service()).map(Some)
    }

    /// Whether this lock lasts. `HANDS` believes the system each time that it says something else,
    /// also if it is wrong. So it hears about once a second that the computer is still locked.
    fn goes_on(&mut self) -> bool {
        if self.asked.is_none_or(|at| at.elapsed() >= S::SECOND) {
            self.asked = Some(Instant::now());
            if self.client.system.session() == Session::Locked {
                return self.change_hands(confirm_lock);
            }
        }
        self.is_about(&self.client.lock.lock().unwrap())
    }

    /// False as soon as this lock is over.
    fn wait(&mut self, time: Duration) -> bool {
        let start = Instant::now();
        while self.goes_on() {
            let left = time.saturating_sub(start.elapsed());
            if left.is_zero() {
                return true;
            }
            let lock = self.client.lock.lock().unwrap();
            let is_same = |lock: &mut Lock| self.is_about(lock);
            let (changed, left) = (&self.client.changed, left.min(S::SECOND));
            let _ = changed.wait_timeout_while(lock, left, is_same);
        }
        false
    }

    /// Does nothing and says false if this lock is over. There may be a new one already.
    fn change_hands(&self, change: impl FnOnce(&mut Hands)) -> bool {
        let lock = self.client.lock.lock().unwrap();
        let lasts = self.is_about(&lock);
        if lasts {
            change(&mut self.client.system.hands().lock().unwrap());
        }
        lasts
    }

    /// Does nothing if this lock is over already.
    fn end(&self, how: impl FnOnce(&mut Hands, &dyn Fn(Input))) {
        let lock = self.client.lock.lock().unwrap();
        if self.is_about(&lock) {
            self.client.end(lock, how);
        }
    }

    fn is_about(&self, lock: &Lock) -> bool {
        lock.is_still(self.number)
    }
}

/// Neither reading nor writing ever waits for long, whatever is at the other end.
pub(super) struct Pipe {
    pub(super) file: File,
    /// How long it may be full.
    patience: Duration,
}

impl Pipe {
    /// One of the pipes of the service. A moment ago, the process of the service was `service`, and
    /// `now` says which one it is now. Nothing may be read or written before this is certain.
    pub(super) fn of_service(
        name: &str,
        patience: Duration,
        service: u32,
        now: impl FnOnce() -> Result<Option<u32>>,
    ) -> Result<Self> {
        let pipe = Self::open(name, patience)
            .map_err(explain)
            .context("opening the pipe")?;
        // The service may have ended before that, and another program may have made a pipe with this
        // name. It can even have got the same number for its process. But as long as its pipe is
        // open, the service cannot make one, and does not run.
        let server = pipe.server().map_err(explain)?;
        ensure!(
            server == service && now()? == Some(service),
            "the pipe belongs to another program"
        );
        Ok(pipe)
    }

    fn open(name: &str, patience: Duration) -> io::Result<Self> {
        // The other end can find out who this is, but not act in our name.
        let file = File::options()
            .read(true)
            .write(true)
            .security_qos_flags(SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION)
            .open(name)?;
        let (handle, mode) = (file.as_raw_handle(), PIPE_NOWAIT);
        check(unsafe { SetNamedPipeHandleState(handle, &mode, null(), null()) })?;
        Ok(Self { file, patience })
    }

    /// The process that has made it.
    fn server(&self) -> io::Result<u32> {
        let mut id = 0;
        check(unsafe { GetNamedPipeServerProcessId(self.file.as_raw_handle(), &mut id) })?;
        Ok(id)
    }
}

impl Write for Pipe {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let start = Instant::now();
        loop {
            match self.file.write(bytes)? {
                0 if start.elapsed() > self.patience => {
                    let what = "the helper does not take anything";
                    return Err(io::Error::new(ErrorKind::TimedOut, what));
                }
                0 => thread::sleep(self.patience / 100), // It is full.
                count => return Ok(count),
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Adds what an error of the pipe usually means. Windows only says what has happened to the pipe.
pub(super) fn explain(error: io::Error) -> Error {
    let meaning = match error.raw_os_error().map(|code| code as u32) {
        Some(ERROR_PIPE_NOT_CONNECTED) => "refused by the service",
        Some(ERROR_BROKEN_PIPE | ERROR_NO_DATA) => "the helper has ended, or could not be started",
        Some(ERROR_ACCESS_DENIED) => "no rights for it",
        _ => return error.into(),
    };
    Error::new(error).context(meaning)
}

/// For `System::service`.
fn process_of(service: &str) -> Result<Option<u32>> {
    let (local, usual) = (null(), null());
    let manager = unsafe { OpenSCManagerW(local, usual, SC_MANAGER_CONNECT) };
    let manager = Handle::new(manager).context("asking for the service")?;
    let name = wide(service);
    let service = unsafe { OpenServiceW(manager.0, name.as_ptr(), SERVICE_QUERY_STATUS) };
    let service = match Handle::new(service) {
        Err(e) if e.raw_os_error() == Some(ERROR_SERVICE_DOES_NOT_EXIST as i32) => return Ok(None),
        service => service.context("asking for the service")?,
    };
    let mut status = SERVICE_STATUS_PROCESS::default();
    let (into, room, mut size) = ((&raw mut status).cast(), size_of_val(&status) as u32, 0);
    let what = SC_STATUS_PROCESS_INFO;
    check(unsafe { QueryServiceStatusEx(service.0, what, into, room, &mut size) })
        .context("asking for the service")?;
    process_in(&status).map(Some)
}

/// While it starts, it may not have its pipe yet, and somebody else could have one with that name.
fn process_in(status: &SERVICE_STATUS_PROCESS) -> Result<u32> {
    let is_running = status.dwCurrentState == SERVICE_RUNNING;
    ensure!(is_running, "the service is not running");
    Ok(status.dwProcessId)
}

/// Of the service manager or a service.
struct Handle(SC_HANDLE);

impl Handle {
    fn new(handle: SC_HANDLE) -> io::Result<Self> {
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(handle))
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        unsafe { CloseServiceHandle(self.0) };
    }
}

#[cfg(test)]
mod tests {
    use super::{
        super::{
            NO_DESKTOP, NO_FOLDER, NO_THREAD, NOT_LOCKED, NOT_SYSTEM, OTHER_SESSION, helper,
            read_input,
            service::{self, Helper},
            tests::{a_name, soon},
        },
        *,
    };
    use crate::{
        id::random_u64,
        lock::{Act, Desk, Program, Sight},
        proto::{Button, Key},
    };
    use anyhow::bail;
    use std::{
        cell::Cell,
        os::windows::io::{AsHandle, FromRawHandle},
        process,
        ptr::null_mut,
        sync::{
            Arc,
            atomic::{AtomicBool, AtomicU32, Ordering::SeqCst},
        },
    };
    use windows_sys::Win32::{
        Foundation::{CloseHandle, ERROR_PIPE_LISTENING, GetLastError, INVALID_HANDLE_VALUE},
        Security::{
            GetTokenInformation, RevertToSelf, SecurityIdentification, TOKEN_QUERY,
            TokenImpersonationLevel,
        },
        Storage::FileSystem::PIPE_ACCESS_DUPLEX,
        System::{
            Pipes::{
                ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe,
                ImpersonateNamedPipeClient, PIPE_REJECT_REMOTE_CLIENTS, PIPE_UNLIMITED_INSTANCES,
            },
            Services::{SERVICE_START_PENDING, SERVICE_STOP_PENDING, SERVICE_STOPPED},
            Threading::{GetCurrentThread, OpenThreadToken},
        },
    };

    const SECOND: Duration = Pretended::SECOND;
    const NOT_RUNNING: &str =
        "the lock screen cannot be used from other devices: the service is not running";

    const SHIFT: u16 = 0x10;
    const WIN: u16 = 0x5B;
    const FIVE: u16 = 0x35;
    const MOVE: Input = Input::Move { x: 3, y: 4 };
    const WHEEL: Input = Input::Wheel { dx: 0, dy: 120 };

    const fn key(vk: u16, down: bool) -> Input {
        let (scan, extended) = (vk, false);
        Input::Key {
            key: Key { vk, scan, extended },
            down,
        }
    }

    /// What `System::service` says.
    type Answer = Result<Option<u32>>;

    /// A computer that is not real.
    struct Pretended {
        pipe: String,
        hands: Mutex<Hands>,
        /// What has got to the desktop.
        desktop: Mutex<Vec<Input>>,
        session: Mutex<Session>,
        /// Says what it knows about the service. Gets how often it was asked.
        service: Box<dyn Fn(u32) -> Answer + Send + Sync>,
        asked: AtomicU32,
        /// What each call of `stay_reachable` was given.
        wishes: Mutex<Vec<Box<dyn Fn() -> bool + Send>>>,
        lines: Mutex<Vec<String>>,
        has_threads: AtomicBool,
        is_elevated: AtomicBool,
    }

    impl System for Pretended {
        const SECOND: Duration = Duration::from_millis(100);

        fn pipe(&self) -> &str {
            &self.pipe
        }

        fn hands(&self) -> &Mutex<Hands> {
            &self.hands
        }

        fn press(&self, input: Input) {
            // The real one can lead to the next message for the window.
            assert!(self.hands.try_lock().is_ok(), "it would wait for itself");
            self.desktop.lock().unwrap().push(input);
        }

        fn session(&self) -> Session {
            *self.session.lock().unwrap()
        }

        fn start(&self, thread: impl FnOnce() + Send + 'static) -> io::Result<()> {
            if !self.has_threads.load(SeqCst) {
                return Err(ErrorKind::OutOfMemory.into());
            }
            thread::spawn(thread);
            Ok(())
        }

        fn is_elevated(&self) -> bool {
            self.is_elevated.load(SeqCst)
        }

        fn service(&self) -> Answer {
            (self.service)(self.asked.fetch_add(1, SeqCst) + 1)
        }

        fn stay_reachable(&self, is_wanted: impl Fn() -> bool + Send + 'static) {
            // The real one asks right away, so the lock of the client must not be held here. It is
            // asked on another thread, so that this fails and does not wait for itself.
            let (sender, receiver) = channel();
            thread::spawn(move || {
                is_wanted();
                let _ = sender.send(is_wanted);
            });
            let answered = receiver.recv_timeout(Duration::from_secs(5));
            let is_wanted = answered.expect("it would wait for itself");
            self.wishes.lock().unwrap().push(Box::new(is_wanted));
        }

        fn log(&self, line: &str) {
            self.lines.lock().unwrap().push(line.into());
        }
    }

    type Computer = &'static Client<Pretended>;

    fn computer(service: impl Fn(u32) -> Answer + Send + Sync + 'static) -> Computer {
        Box::leak(Box::new(Client::new(Pretended {
            pipe: a_name(),
            hands: Mutex::new(Hands::new()),
            desktop: Mutex::default(),
            session: Mutex::new(Session::Locked),
            service: Box::new(service),
            asked: AtomicU32::new(0),
            wishes: Mutex::default(),
            lines: Mutex::default(),
            has_threads: AtomicBool::new(true),
            is_elevated: AtomicBool::new(true),
        })))
    }

    /// Its service is this process.
    fn computer_with_service() -> Computer {
        computer(|_| Ok(Some(process::id())))
    }

    impl Client<Pretended> {
        /// From another device, while the system says this about the session.
        fn put(&self, input: Input, session: Session) {
            let here = |input| self.system.desktop.lock().unwrap().push(input);
            let mut hands = self.system.hands.lock().unwrap();
            hands.put(input, || session, Instant::now(), here);
        }

        /// The same, but the system must not be asked.
        fn put_unasked(&self, input: Input) {
            let here = |input| self.system.desktop.lock().unwrap().push(input);
            let mut hands = self.system.hands.lock().unwrap();
            hands.put(input, || panic!("asked"), Instant::now(), here);
        }

        fn type_five(&self) {
            self.put(key(FIVE, true), Session::Locked);
            self.put(key(FIVE, false), Session::Locked);
        }

        /// What has got to the desktop since the last time.
        fn here(&self) -> Vec<Input> {
            std::mem::take(&mut *self.system.desktop.lock().unwrap())
        }

        /// Without one, the pointer is moved here.
        fn has_helper(&self) -> bool {
            let is_here = Cell::new(false);
            let mut hands = self.system.hands.lock().unwrap();
            let asked = || panic!("asked");
            hands.put(MOVE, asked, Instant::now(), |_| is_here.set(true));
            !is_here.get()
        }

        fn is_locked(&self) -> bool {
            is_locked(&mut self.system.hands.lock().unwrap())
        }

        fn asked(&self) -> u32 {
            self.system.asked.load(SeqCst)
        }

        fn lines(&self) -> Vec<String> {
            self.system.lines.lock().unwrap().clone()
        }

        /// How often it was asked to stay reachable.
        fn wishes(&self) -> usize {
            self.system.wishes.lock().unwrap().len()
        }

        /// What the call with this number, from zero on, says now.
        fn is_wanted(&self, call: usize) -> bool {
            (self.system.wishes.lock().unwrap()[call])()
        }
    }

    /// Whether `Hands` believes that. If not, the wheel gets here after such a long rest.
    fn is_locked(hands: &mut Hands) -> bool {
        let is_here = Cell::new(false);
        let later = Instant::now() + Duration::from_secs(3600);
        hands.put(WHEEL, || Session::Unknown, later, |_| is_here.set(true));
        !is_here.get()
    }

    /// The service and its helper. It never waits for the other end, so that no test hangs.
    struct Server(File);

    impl Server {
        fn new(computer: Computer) -> Self {
            let (name, how) = (wide(&computer.system.pipe), PIPE_ACCESS_DUPLEX);
            let mode = PIPE_NOWAIT | PIPE_REJECT_REMOTE_CLIENTS;
            let (many, room) = (PIPE_UNLIMITED_INSTANCES, 4096);
            unsafe {
                let pipe = CreateNamedPipeW(name.as_ptr(), how, mode, many, room, room, 0, null());
                assert_ne!(pipe, INVALID_HANDLE_VALUE);
                Self(File::from_raw_handle(pipe))
            }
        }

        /// Has a helper right after the computer was locked.
        fn ready(computer: Computer) -> Self {
            let mut server = Self::new(computer);
            computer.locked();
            soon(|| server.was_used());
            server.say(READY);
            soon(|| computer.has_helper());
            // What this has asked with. Nothing else is on its way after that.
            soon(|| waiting(&server.0).unwrap() > 0);
            assert_eq!(read_input(&mut server.0).unwrap(), MOVE);
            server
        }

        fn state(&self) -> u32 {
            unsafe {
                assert_eq!(ConnectNamedPipe(self.0.as_raw_handle(), null_mut()), 0);
                GetLastError()
            }
        }

        fn was_used(&self) -> bool {
            self.state() != ERROR_PIPE_LISTENING
        }

        /// The other end was there and is gone.
        fn is_left(&self) -> bool {
            self.state() == ERROR_NO_DATA
        }

        /// The other end may be gone already.
        fn say(&mut self, byte: u8) {
            let _ = self.0.write(&[byte]);
        }

        fn bytes(&mut self) -> Vec<u8> {
            let mut bytes = Vec::new();
            let _ = self.0.read_to_end(&mut bytes);
            bytes
        }

        /// The next input that does not come from `has_helper`.
        fn next(&mut self) -> Input {
            loop {
                soon(|| waiting(&self.0).unwrap() > 0);
                let input = read_input(&mut self.0).unwrap();
                if input != MOVE {
                    return input;
                }
            }
        }

        /// Somebody types until the other end has gone. Nothing of it may arrive.
        #[track_caller]
        fn assert_gets_nothing(&mut self, computer: Computer) {
            let start = Instant::now();
            while !self.is_left() && start.elapsed() < 20 * SECOND {
                computer.type_five();
                thread::sleep(Duration::from_millis(1));
            }
            assert!(self.bytes().is_empty());
            assert!(self.is_left());
            assert!(!computer.has_helper());
            assert_eq!(computer.here(), []);
            assert_eq!(computer.wishes(), 0, "there was no helper");
        }
    }

    #[test]
    fn a_pipe_of_another_program_gets_nothing() {
        let answers: [fn(u32) -> Answer; 4] = [
            |_| Ok(Some(process::id() + 1)),
            // The service was there, but has ended before the pipe was opened. Another program has
            // taken its name, and even its number.
            |asked| Ok(Some(process::id() + asked - 1)),
            |asked| match asked {
                1 => Ok(Some(process::id())),
                _ => bail!("the service is not running"),
            },
            |asked| Ok((asked == 1).then(process::id)),
        ];
        for answer in answers {
            let computer = computer(answer);
            let mut server = Server::new(computer);
            computer.locked();
            soon(|| server.was_used());
            server.say(READY);
            server.assert_gets_nothing(computer);
            computer.unlocked();
        }
    }

    #[test]
    fn the_right_pipe_gets_the_input() {
        let computer = computer_with_service();
        let mut server = Server::new(computer);
        computer.locked();
        soon(|| server.was_used());
        computer.type_five();
        thread::sleep(SECOND);
        assert!(!computer.has_helper(), "it is not ready");
        assert!(server.bytes().is_empty());

        server.say(READY);
        soon(|| computer.has_helper());
        let click = |down| Input::Button {
            button: Button::Left,
            down,
        };
        let digits = (0x30..0x3A).flat_map(|vk| [key(vk, true), key(vk, false)]);
        let sent: Vec<_> = digits.chain([click(true), click(false), WHEEL]).collect();
        for &input in &sent {
            computer.put(input, Session::Locked);
        }
        for &input in &sent {
            assert_eq!(server.next(), input);
        }
        assert_eq!(computer.here(), []);

        computer.unlocked();
        soon(|| server.is_left());
        assert!(!computer.has_helper());
    }

    #[test]
    fn it_stays_reachable_once_for_each_lock_from_its_first_helper_on() {
        let computer = computer_with_service();
        let mut server = Server::new(computer);
        computer.locked();
        soon(|| server.was_used());
        thread::sleep(SECOND);
        assert_eq!(computer.wishes(), 0, "there is no helper yet");
        server.say(READY);
        soon(|| computer.wishes() == 1);
        assert!(computer.is_wanted(0));

        // Another helper for the same lock. Once it has got something, it would have asked again.
        drop(server);
        let _server = Server::ready(computer);
        assert_eq!(computer.wishes(), 1);
        computer.unlocked();
        assert!(!computer.is_wanted(0));

        let _server = Server::ready(computer);
        assert_eq!(computer.wishes(), 2);
        assert!(computer.is_wanted(1));
        assert!(!computer.is_wanted(0), "that lock is over");
        computer.unlocked();
        assert!(!computer.is_wanted(1));
    }

    /// Nobody could, because it gets nothing, but it would be the way to administrator rights.
    #[test]
    fn the_other_end_cannot_act_in_our_name() {
        let computer = computer_with_service();
        let mut server = Server::ready(computer);
        computer.type_five();
        server.next();
        let (mut token, mut level, mut size) = (null_mut(), -1, 0);
        unsafe {
            assert_ne!(ImpersonateNamedPipeClient(server.0.as_raw_handle()), 0);
            let opened = OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, 1, &mut token);
            assert_ne!(RevertToSelf(), 0);
            assert_ne!(opened, 0);
            let (what, into) = (TokenImpersonationLevel, (&raw mut level).cast());
            let room = size_of_val(&level) as u32;
            assert_ne!(GetTokenInformation(token, what, into, room, &mut size), 0);
            CloseHandle(token);
        }
        assert_eq!(level, SecurityIdentification);
        computer.unlocked();
    }

    #[test]
    fn a_closed_pipe_is_noticed() {
        // What nobody has read would hide that it is closed.
        for has_more_to_say in [false, true] {
            let computer = computer_with_service();
            let mut server = Server::ready(computer);
            if has_more_to_say {
                server.say(READY);
            }
            drop(server);
            // Asking whether there is a helper sends something, and that would be noticed, too.
            thread::sleep(Duration::from_secs(1));
            assert!(!computer.has_helper());
            computer.unlocked();
        }
    }

    #[test]
    fn a_helper_that_is_not_ready_gets_nothing() {
        for answer in [None, Some(READY + 1)] {
            let computer = computer_with_service();
            let mut server = Server::new(computer);
            computer.locked();
            soon(|| server.was_used());
            if let Some(answer) = answer {
                server.say(answer);
            }
            server.assert_gets_nothing(computer);
            computer.unlocked();
        }
    }

    #[test]
    fn a_service_that_does_not_run_is_left_alone() {
        let computer = computer(|_| bail!("the service is not running"));
        let server = Server::new(computer);
        computer.locked();
        soon(|| computer.asked() >= 3);
        assert!(!server.was_used());
        assert_eq!(computer.lines(), [NOT_RUNNING]);
        assert_eq!(computer.wishes(), 0);
        // It may only be updated just now. So nothing gets to the desktop.
        computer.type_five();
        assert!(computer.is_locked());
        assert_eq!(computer.here(), []);
        computer.unlocked();
    }

    /// Whoever has not turned this on must not notice anything.
    #[test]
    fn without_the_service_everything_is_as_before() {
        let (go, wait) = channel::<()>();
        let wait = Mutex::new(wait);
        let computer = computer(move |asked| {
            if asked == 1 {
                let _ = wait.lock().unwrap().recv(); // Until the other end is dropped.
            }
            Ok((asked > 2).then(process::id))
        });
        let server = Server::new(computer);
        computer.put(key(WIN, true), Session::Unlocked);
        computer.locked();
        soon(|| computer.asked() == 1);
        assert!(computer.is_locked(), "until it is known that there is none");
        computer.put(key(WIN, false), Session::Locked);
        assert_eq!(computer.here(), [key(WIN, true)]);
        drop(go);
        soon(|| !computer.system.desktop.lock().unwrap().is_empty());
        assert_eq!(computer.here(), [key(WIN, false)]);

        // Not the left button, because that comes up once more when the computer is locked again.
        let click = |down| Input::Button {
            button: Button::Right,
            down,
        };
        let sent = [
            key(FIVE, true),
            key(FIVE, false),
            click(true),
            click(false),
            WHEEL,
        ];
        let assert_all_arrive = || {
            for input in sent {
                computer.put_unasked(input);
            }
            assert_eq!(computer.here(), sent);
        };
        assert_all_arrive();
        thread::sleep(2 * SECOND);
        assert_eq!(computer.asked(), 1);
        // Being told twice does not change that.
        computer.locked();
        soon(|| computer.asked() == 2);
        soon(|| !computer.is_locked());
        assert_all_arrive();
        computer.unlocked();
        assert_all_arrive();
        assert!(!server.was_used());
        assert!(computer.lines().is_empty());
        assert_eq!(computer.wishes(), 0);

        // The next lock starts over, and there is a service now.
        drop(server);
        let mut server = Server::ready(computer);
        computer.type_five();
        assert_eq!(server.next(), key(FIVE, true));
        assert_eq!(computer.here(), []);
        computer.unlocked();
    }

    /// They can never open the pipe. So for them it is as if there was no service.
    #[test]
    fn without_administrator_rights_everything_is_as_before() {
        let computer = computer_with_service();
        computer.system.is_elevated.store(false, SeqCst);
        let server = Server::new(computer);
        computer.put(key(WIN, true), Session::Unlocked);
        computer.locked();
        soon(|| !computer.is_locked());
        let sent = [
            key(WIN, false),
            key(FIVE, true),
            key(FIVE, false),
            WHEEL,
            MOVE,
        ];
        let assert_all_arrive = || {
            for input in sent {
                computer.put_unasked(input);
            }
            assert_eq!(computer.here(), sent);
        };
        assert_eq!(computer.here(), [key(WIN, true)]);
        assert_all_arrive();
        thread::sleep(2 * SECOND);
        computer.unlocked();
        assert_all_arrive();
        assert_eq!(computer.asked(), 0);
        assert!(!server.was_used());
        assert!(computer.lines().is_empty());
        assert_eq!(computer.wishes(), 0);
    }

    /// Another program can make a pipe that nobody may open. If that counted as having no rights,
    /// it would see the PIN on the desktop.
    #[test]
    fn a_pipe_that_refuses_changes_nothing() {
        let computer = computer_with_service();
        let _pipe = service::instance(&computer.system.pipe, "D:P", true).unwrap();
        computer.locked();
        soon(|| computer.asked() >= 3);
        assert!(computer.is_locked());
        computer.type_five();
        assert_eq!(computer.here(), []);
        computer.unlocked();
    }

    #[test]
    fn a_thread_that_did_not_start_can_start_later() {
        let computer = computer_with_service();
        computer.system.has_threads.store(false, SeqCst);
        computer.locked();
        assert!(computer.is_locked());
        assert_eq!(computer.lines().len(), 1);
        computer.system.has_threads.store(true, SeqCst);
        Server::ready(computer);
        computer.unlocked();
    }

    /// Takes a pretended minute.
    #[test]
    fn a_connection_that_has_lasted_is_a_new_start() {
        for lasts in [false, true] {
            let computer = computer(|asked| match asked {
                // Asked twice for the connection.
                6 | 7 => Ok(Some(process::id())),
                _ => bail!("the service is not running"),
            });
            let server = Server::ready(computer);
            if lasts {
                thread::sleep(61 * SECOND);
            }
            drop(server);
            thread::sleep(10 * SECOND);
            // Every second again, or only after half a minute.
            assert_eq!(computer.asked() > 9, lasts);
            assert_eq!(computer.asked() == 7, !lasts);
            computer.unlocked();
        }
    }

    #[test]
    fn unlocking_lets_go_of_what_is_owed() {
        let computer = computer_with_service();
        computer.put(key(WIN, true), Session::Unlocked);
        let mut server = Server::ready(computer);
        computer.put(key(WIN, false), Session::Locked);
        assert_eq!(server.next(), key(WIN, false));
        assert_eq!(computer.here(), [key(WIN, true)]);
        computer.unlocked();
        assert_eq!(computer.here(), [key(WIN, false)]);
    }

    /// The message about unlocking has got lost. Before that, it may only be a late answer.
    #[test]
    fn the_system_is_believed_from_the_sixth_try_on() {
        let computer = computer(|_| bail!("the service is not running"));
        computer.put(key(WIN, true), Session::Unlocked);
        computer.locked();
        computer.put(key(WIN, false), Session::Locked);
        assert_eq!(computer.here(), [key(WIN, true)]);
        *computer.system.session.lock().unwrap() = Session::Unlocked;
        soon(|| !computer.system.desktop.lock().unwrap().is_empty());
        assert_eq!(computer.here(), [key(WIN, false)]);
        assert_eq!(computer.asked(), 5);
        thread::sleep(2 * SECOND);
        assert_eq!(computer.asked(), 5, "it has ended");
        computer.locked();
        soon(|| computer.asked() > 5);
        computer.unlocked();
    }

    #[test]
    fn a_wrong_answer_does_not_last() {
        let with_helper = computer_with_service();
        let _server = Server::ready(with_helper);
        let without = computer(|_| bail!("the service is not running"));
        without.locked();
        // It waits for longer from now on.
        soon(|| without.asked() == 6);
        for computer in [with_helper, without] {
            let start = Instant::now();
            {
                let mut hands = computer.system.hands.lock().unwrap();
                hands.put(WHEEL, || Session::Unlocked, start, |_| {});
                assert!(!is_locked(&mut hands));
            }
            soon(|| computer.is_locked());
            assert!(start.elapsed() < 15 * SECOND);
            computer.unlocked();
        }
    }

    #[test]
    fn locking_again_right_away_works() {
        let computer = computer_with_service();
        let first = Server::ready(computer);
        computer.unlocked();
        computer.locked();
        assert!(!computer.has_helper(), "it is for the lock before");
        let mut second = Server::ready(computer);
        soon(|| first.is_left());
        // Being told twice makes no second connection.
        let third = Server::new(computer);
        computer.locked();
        thread::sleep(2 * SECOND);
        assert!(!third.was_used());
        computer.type_five();
        assert_eq!(second.next(), key(FIVE, true));
        assert_eq!(second.next(), key(FIVE, false));
        computer.unlocked();
    }

    #[test]
    fn it_knows_since_when_it_is_locked() {
        let computer = computer_with_service();
        assert_eq!(computer.locked_since(), None);
        let start = Instant::now();
        let _server = Server::ready(computer);
        let first = computer.locked_since().unwrap();
        assert!(first >= start);
        // The message about unlocking may have got lost in between.
        let later = Instant::now();
        computer.locked();
        assert!(computer.locked_since().unwrap() >= later);
        computer.unlocked();
        assert_eq!(computer.locked_since(), None);
        let without_service = super::tests::computer(|_| Ok(None));
        without_service.locked();
        soon(|| without_service.locked_since().is_none() && without_service.asked() > 0);
    }

    #[test]
    fn an_old_thread_leaves_the_next_lock_alone() {
        let answers: [fn() -> Answer; 3] = [
            || Ok(Some(process::id())),
            || Ok(None),
            || bail!("the service is not running"),
        ];
        for answer in answers {
            let (go, wait) = channel::<()>();
            let wait = Mutex::new(wait);
            let computer = computer(move |asked| {
                if asked == 1 {
                    let _ = wait.lock().unwrap().recv(); // Until the other end is dropped.
                    return answer();
                }
                Ok(Some(process::id()))
            });
            computer.locked();
            soon(|| computer.asked() == 1);
            computer.unlocked();
            let mut server = Server::ready(computer);
            // A new connection would end the helper from before.
            let unused = Server::new(computer);
            drop(go);
            thread::sleep(3 * SECOND);
            assert!(!unused.was_used());
            assert!(computer.has_helper());
            computer.type_five();
            assert_eq!(server.next(), key(FIVE, true));
            assert_eq!(computer.lines(), [WORKS]);
            computer.unlocked();
        }
    }

    /// The helper hangs.
    #[test]
    fn a_full_pipe_keeps_nobody_waiting() {
        let computer = computer_with_service();
        let server = Server::ready(computer);
        let start = Instant::now();
        for _ in 0..2000 {
            computer.put(WHEEL, Session::Locked);
        }
        assert!(start.elapsed() < Duration::from_secs(1));
        soon(|| server.is_left());
        soon(|| !computer.has_helper());
        assert_eq!(
            computer.lines()[1],
            format!("{BROKE}: the helper does not take anything")
        );
        computer.unlocked();
        drop(server);
        let mut next = Server::ready(computer);
        computer.type_five();
        assert_eq!(next.next(), key(FIVE, true));
        computer.unlocked();
    }

    #[test]
    fn the_log_tells_once_for_each_lock_that_it_works() {
        let computer = computer_with_service();
        for lock in 1..3 {
            drop(Server::ready(computer));
            let _second = Server::ready(computer);
            computer.unlocked();
            let lines = computer.lines();
            assert_eq!(lines.iter().filter(|line| *line == WORKS).count(), lock);
        }
    }

    /// Two that take turns would fill the log over night. And one that is over soon, as right after
    /// locking, must not hide another one that lasts.
    #[test]
    fn the_log_has_each_reason_once_for_each_lock() {
        let computer = computer(|asked| match asked % 3 {
            1 => bail!("the service is not running"),
            _ => bail!("reason {}", asked % 3),
        });
        let expected = [
            NOT_RUNNING,
            "the lock screen cannot be used from other devices: reason 2",
            "the lock screen cannot be used from other devices: reason 0",
        ];
        computer.locked();
        soon(|| computer.asked() == 6);
        assert_eq!(computer.lines(), expected);
        computer.unlocked();
        // Every second again for the next one.
        computer.locked();
        soon(|| computer.asked() == 12);
        assert_eq!(computer.lines().len(), 6);
        assert_eq!(computer.lines()[3..], expected);
        computer.unlocked();
    }

    #[test]
    fn the_log_tells_why_the_helper_gives_up() {
        let mut texts = HashSet::new();
        for (number, words) in [
            (NOT_SYSTEM, "rights of the system"),
            (OTHER_SESSION, "another session"),
            (NO_FOLDER, "folder of Windows"),
            (NOT_LOCKED, "locked"),
            (NO_DESKTOP, "desktop"),
            (NO_THREAD, "thread"),
            (200, "nobody knows"),
        ] {
            let computer = computer_with_service();
            let mut server = Server::new(computer);
            computer.locked();
            soon(|| server.was_used());
            server.say(number);
            soon(|| !computer.lines().is_empty());
            computer.unlocked();
            let line = computer.lines().remove(0);
            let start = "the lock screen cannot be used from other devices: the helper gives up: ";
            assert!(line.starts_with(start), "{line}");
            assert!(line.contains(words), "{line}");
            let text = line.strip_suffix(&format!(" ({number})"));
            texts.insert(text.expect(&line).to_owned());
        }
        assert_eq!(texts.len(), 7);
    }

    /// Windows only says what has happened to the pipe.
    #[test]
    fn the_log_tells_what_an_error_of_the_pipe_means() {
        let says = |computer: Computer, words: &str| {
            soon(|| !computer.lines().is_empty());
            computer.unlocked();
            let lines = computer.lines();
            assert!(lines[0].contains(words), "{lines:?}");
            assert!(lines[0].contains("os error"), "{lines:?}");
        };
        let hung_up = computer_with_service();
        let server = Server::new(hung_up);
        hung_up.locked();
        soon(|| server.was_used());
        check(unsafe { DisconnectNamedPipe(server.0.as_raw_handle()) }).unwrap();
        says(hung_up, "refused by the service");

        let ended = computer_with_service();
        let server = Server::new(ended);
        ended.locked();
        soon(|| server.was_used());
        drop(server);
        says(ended, "the helper has ended");

        let closed = computer_with_service();
        let _pipe = service::instance(&closed.system.pipe, "D:P", true).unwrap();
        closed.locked();
        says(closed, "opening the pipe: no rights for it");
        // The service manager can say the same, but that is not about the pipe.
        let denied = || io::Error::from_raw_os_error(ERROR_ACCESS_DENIED as i32);
        let other = computer(move |_| Err(denied()).context("asking for the service"));
        other.locked();
        says(other, "asking for the service: ");
        assert!(!other.lines()[0].contains("no rights"));
    }

    /// Such as one that crashes at each first key.
    #[test]
    fn the_log_tells_once_for_each_lock_that_a_connection_has_ended() {
        let computer = computer_with_service();
        for lock in 1..3 {
            for number in 0..3 {
                let mut server = Server::ready(computer);
                match number {
                    0 => drop(server),      // It has ended.
                    1 => server.say(READY), // Another error, also about the connection.
                    _ => check(unsafe { DisconnectNamedPipe(server.0.as_raw_handle()) }).unwrap(),
                }
                // Asking sends something, and then the byte would not be noticed.
                thread::sleep(SECOND / 2);
                soon(|| !computer.has_helper());
            }
            let lines = computer.lines();
            let broke: Vec<_> = lines.iter().filter(|l| l.starts_with(BROKE)).collect();
            assert_eq!(broke.len(), lock, "{lines:?}");
            assert!(
                broke[lock - 1].contains("the helper has ended"),
                "{lines:?}"
            );
            computer.unlocked();
        }
    }

    /// The system does not take a key any more that is written then, and has other words for it.
    #[test]
    fn a_key_for_a_helper_that_has_ended_gives_the_same_reason() {
        let computer = computer_with_service();
        let server = Server::ready(computer);
        drop(server);
        soon(|| {
            computer.type_five();
            computer.lines().len() > 1
        });
        assert!(computer.lines()[1].starts_with(BROKE));
        assert!(computer.lines()[1].contains("the helper has ended"));
        assert_eq!(computer.here(), []);
        computer.unlocked();
    }

    /// The helper sees that sooner than the message about it comes. After that, the service refuses
    /// the next connection.
    #[test]
    fn unlocking_is_no_reason_to_complain() {
        for session in [Session::Unlocked, Session::Unknown] {
            let computer = computer(|asked| {
                ensure!(asked <= 2, "the service is not running");
                Ok(Some(process::id()))
            });
            let server = Server::ready(computer);
            *computer.system.session.lock().unwrap() = session;
            drop(server);
            soon(|| computer.asked() > 3);
            computer.unlocked();
            assert_eq!(computer.lines(), [WORKS], "{session:?}");
        }
    }

    /// Maybe that is just why it does not work. A log that says nothing would mean something else.
    #[test]
    fn as_long_as_it_has_not_worked_it_is_no_matter_what_the_system_says() {
        for session in [Session::Unlocked, Session::Unknown] {
            let computer = computer(|_| bail!("the service is not running"));
            *computer.system.session.lock().unwrap() = session;
            computer.locked();
            soon(|| computer.asked() > 1);
            computer.unlocked();
            assert_eq!(computer.lines(), [NOT_RUNNING], "{session:?}");
        }
    }

    /// Nobody would find out otherwise that the service has ended meanwhile.
    #[test]
    fn a_new_reason_after_it_has_worked_is_in_the_log() {
        let computer = computer(|asked| {
            ensure!(asked <= 2, "the service is not running");
            Ok(Some(process::id()))
        });
        drop(Server::ready(computer));
        soon(|| computer.asked() > 4);
        computer.unlocked();
        let lines = computer.lines();
        assert_eq!(lines.len(), 3, "{lines:?}");
        assert_eq!((&lines[0][..], &lines[2][..]), (WORKS, NOT_RUNNING));
    }

    /// This one runs on every computer.
    #[test]
    fn the_system_knows_the_process_of_a_service() {
        assert!(process_of("RpcSs").unwrap().is_some_and(|id| id != 0));
        let name = format!("UnborderTest{:x}", random_u64());
        assert_eq!(process_of(&name).unwrap(), None);
    }

    #[test]
    fn only_a_service_that_runs_counts() {
        let answer = |state| {
            let mut status = SERVICE_STATUS_PROCESS::default();
            (status.dwCurrentState, status.dwProcessId) = (state, 7);
            process_in(&status).ok()
        };
        assert_eq!(answer(SERVICE_RUNNING), Some(7));
        for state in [SERVICE_START_PENDING, SERVICE_STOP_PENDING, SERVICE_STOPPED] {
            assert_eq!(answer(state), None, "{state}");
        }
    }

    // ----------------------------------------------------------------------------------
    // With the real service and the real helper

    /// Both work on a lock screen that is not real. Threads play the processes.
    #[derive(Clone)]
    struct LockScreen {
        computer: Computer,
        /// Which helper this is, from one on.
        number: u32,
        /// What each of them has pressed, without moving.
        pressed: Arc<Mutex<Vec<(u32, Input)>>>,
        starts: Arc<AtomicU32>,
    }

    impl LockScreen {
        fn is_locked(&self) -> bool {
            self.computer.system.session() == Session::Locked
        }

        fn pressed_by(&self, number: u32) -> Vec<Input> {
            let pressed = self.pressed.lock().unwrap();
            let by_it = pressed.iter().filter(|(by, _)| *by == number);
            by_it.map(|(_, input)| *input).collect()
        }
    }

    impl service::System for LockScreen {
        fn pipe(&self) -> (&str, &str) {
            (&self.computer.system.pipe, service::tests::OPEN)
        }

        fn may_serve(&self, _: u32) -> bool {
            self.is_locked()
        }

        fn start(&self, _: u32, mut connection: File) -> io::Result<Helper> {
            let mut screen = self.clone();
            screen.number = self.starts.fetch_add(1, SeqCst) + 1;
            let is_over = Arc::new(AtomicBool::new(false));
            let hands = thread::spawn({
                let (mut screen, is_over) = (screen.clone(), is_over.clone());
                move || {
                    connection.write_all(&[READY]).unwrap();
                    helper::obey(&mut screen, connection, &is_over);
                }
            });
            let handle = hands.as_handle().try_clone_to_owned()?;
            thread::spawn(move || helper::watch(|| screen.is_locked(), &is_over, &handle));
            Ok(Helper::of(hands))
        }
    }

    impl helper::System for LockScreen {
        fn follow(&mut self) -> Option<Desk> {
            Some(Desk::SignIn)
        }

        fn sight(&self, desk: Desk) -> Sight {
            let program = Some(Program::LogonUi);
            Sight {
                desk,
                front: program,
                below: program,
            }
        }

        fn is_locked(&self) -> bool {
            LockScreen::is_locked(self)
        }

        fn press(&self, act: Act) -> bool {
            helper::tests::press_each(act, |input| {
                if input != MOVE {
                    self.pressed.lock().unwrap().push((self.number, input));
                }
            });
            true
        }
    }

    #[test]
    fn both_ends_work_together() {
        let computer = computer_with_service();
        let set_session = |to| *computer.system.session.lock().unwrap() = to;
        let screen = LockScreen {
            computer,
            number: 0,
            pressed: Arc::default(),
            starts: Arc::default(),
        };
        let service: &service::Server<_> =
            Box::leak(Box::new(service::Server::new(screen.clone())));
        let mut free = service.first_instance().unwrap();
        thread::spawn(move || service.serve(&mut free));
        let starts = || screen.starts.load(SeqCst);

        computer.locked();
        soon(|| computer.has_helper());
        let digits = (0x30..0x3A).flat_map(|vk| [key(vk, true), key(vk, false)]);
        let mut sent: Vec<_> = [key(SHIFT, true), WHEEL]
            .into_iter()
            .chain(digits)
            .collect();
        for &input in &sent {
            computer.put(input, Session::Locked);
        }
        soon(|| screen.pressed_by(1).len() == sent.len());
        assert_eq!(screen.pressed_by(1), sent);

        // Unlocking ends it, and it lets go of what is still down.
        set_session(Session::Unlocked);
        sent.push(key(SHIFT, false));
        soon(|| screen.pressed_by(1).len() == sent.len());
        assert_eq!(screen.pressed_by(1), sent);
        soon(|| !computer.has_helper());
        assert_eq!(computer.lines(), [WORKS], "the message comes later");
        computer.unlocked();
        assert!(!computer.has_helper());

        // The next lock gets a new one.
        set_session(Session::Locked);
        computer.locked();
        soon(|| computer.has_helper());
        computer.type_five();
        let five = [key(FIVE, true), key(FIVE, false)];
        soon(|| screen.pressed_by(2).len() == 2);
        assert_eq!(screen.pressed_by(2), five);
        assert_eq!(starts(), 2);

        // Somebody else connects, and that ends it. Then it is the other way round.
        let name = &computer.system.pipe;
        let open = || File::options().read(true).write(true).open(name);
        let mut other = open().unwrap();
        soon(|| starts() == 3);
        write_input(&mut other, key(SHIFT, true)).unwrap();
        soon(|| screen.pressed_by(3) == [key(SHIFT, true)]);
        soon(|| starts() == 4);
        assert_eq!(screen.pressed_by(3), [key(SHIFT, true), key(SHIFT, false)]);
        soon(|| computer.has_helper());
        computer.type_five();
        soon(|| screen.pressed_by(4).len() == 2);
        assert_eq!(screen.pressed_by(4), five);
        assert_eq!(screen.pressed_by(2), five);
        assert_eq!(computer.here(), []);
        computer.unlocked();
    }
}
