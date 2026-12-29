//! The service. It has the rights of the system, so it only does what needs them: it waits for the
//! background process of whoever is at the screen, and starts a helper for it. What is typed goes
//! straight to the helper. There is another pipe with a helper of its own for the picture.

use super::{super::wide, PICTURE_PIPE, PIPE, SERVICE, camera, check, helper, interrupt, session};
use crate::lock::Session;
use anyhow::Result;
use std::{
    env,
    ffi::c_void,
    fs::File,
    io, mem,
    os::windows::{
        ffi::OsStrExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::Path,
    process,
    ptr::{null, null_mut},
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicPtr, Ordering::SeqCst},
        mpsc::{Receiver, Sender, channel},
    },
    thread,
    time::{Duration, Instant},
};
use windows_sys::{
    Win32::{
        Foundation::{
            ERROR_ACCESS_DENIED, ERROR_CALL_NOT_IMPLEMENTED, ERROR_EXCEPTION_IN_SERVICE,
            ERROR_NO_DATA, ERROR_PIPE_CONNECTED, HANDLE, HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE,
            LocalFree, NO_ERROR, SetHandleInformation, WAIT_OBJECT_0,
        },
        Security::{
            Authorization::{
                ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
            },
            DuplicateTokenEx, SECURITY_ATTRIBUTES, SecurityIdentification, SetTokenInformation,
            TOKEN_ADJUST_DEFAULT, TOKEN_ADJUST_SESSIONID, TOKEN_ASSIGN_PRIMARY, TOKEN_DUPLICATE,
            TOKEN_QUERY, TokenPrimary, TokenSessionId,
        },
        Storage::FileSystem::{FILE_FLAG_FIRST_PIPE_INSTANCE, PIPE_ACCESS_DUPLEX},
        System::{
            JobObjects::{
                AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
                JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
                SetInformationJobObject, TerminateJobObject,
            },
            Pipes::{
                ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe,
                GetNamedPipeClientSessionId, PIPE_REJECT_REMOTE_CLIENTS,
            },
            RemoteDesktop::WTSGetActiveConsoleSessionId,
            Services::{
                RegisterServiceCtrlHandlerExW, SERVICE_ACCEPT_STOP, SERVICE_CONTROL_INTERROGATE,
                SERVICE_CONTROL_STOP, SERVICE_RUNNING, SERVICE_START_PENDING, SERVICE_STATUS,
                SERVICE_STATUS_CURRENT_STATE, SERVICE_STOP_PENDING, SERVICE_STOPPED,
                SERVICE_TABLE_ENTRYW, SERVICE_WIN32_OWN_PROCESS, SetServiceStatus,
                StartServiceCtrlDispatcherW,
            },
            Threading::{
                CREATE_NO_WINDOW, CREATE_SUSPENDED, CreateProcessAsUserW,
                DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT, GetCurrentProcess,
                InitializeProcThreadAttributeList, OpenProcessToken,
                PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROCESS_INFORMATION, ResumeThread,
                STARTF_USESTDHANDLES, STARTUPINFOEXW, TerminateProcess, UpdateProcThreadAttribute,
                WaitForSingleObject,
            },
        },
    },
    core::PWSTR,
};

/// Only the system and administrators may open the pipe, or make another one with its name.
const ACCESS: &str = "D:P(A;;GA;;;SY)(A;;GA;;;BA)";
/// One is for the helper, and one is free for the next connection.
const INSTANCES: u32 = 2;
/// How many bytes can wait in the pipe.
const ROOM: u32 = 4096;
/// How long the service from before may take to end.
const PATIENCE: Duration = Duration::from_secs(2);
const LOCK_SCREEN: &str = r"winsta0\winlogon";

static SERVERS: [Server<Windows>; 2] = [
    Server::new(Windows {
        pipe: PIPE,
        helper: helper::ARGUMENT,
    }),
    Server::new(Windows {
        pipe: PICTURE_PIPE,
        helper: camera::ARGUMENT,
    }),
];
static STATUS: AtomicPtr<c_void> = AtomicPtr::new(null_mut());
/// Ends the service: it was told to stop, or it cannot go on.
static END: OnceLock<Sender<io::Result<()>>> = OnceLock::new();

/// Only comes back once the service has stopped.
pub fn run() -> Result<()> {
    let mut name = wide(SERVICE);
    let table = [
        SERVICE_TABLE_ENTRYW {
            lpServiceName: name.as_mut_ptr(),
            lpServiceProc: Some(service_main),
        },
        SERVICE_TABLE_ENTRYW::default(),
    ];
    check(unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) })?;
    Ok(())
}

unsafe extern "system" fn service_main(_: u32, _: *mut PWSTR) {
    let (end, ended) = channel();
    let _ = END.set(end.clone());
    let name = wide(SERVICE);
    let status = unsafe { RegisterServiceCtrlHandlerExW(name.as_ptr(), Some(on_control), null()) };
    if status.is_null() {
        process::exit(1); // Nobody could stop it.
    }
    STATUS.store(status, SeqCst);
    let code = match work(end, &ended) {
        Ok(()) => NO_ERROR,
        Err(e) => e
            .raw_os_error()
            .map_or(ERROR_EXCEPTION_IN_SERVICE, |code| code as u32),
    };
    let _ = say(SERVICE_STOPPED, code);
}

fn work(end: Sender<io::Result<()>>, ended: &Receiver<io::Result<()>>) -> io::Result<()> {
    say(SERVICE_START_PENDING, NO_ERROR)?;
    run_all(&SERVERS, end, ended, || say(SERVICE_RUNNING, NO_ERROR))
}

/// Goes on until it is told to stop, or until one of them cannot go on. Then all helpers end.
fn run_all<S: System + Send>(
    servers: &'static [Server<S>],
    end: Sender<io::Result<()>>,
    ended: &Receiver<io::Result<()>>,
    say_so: impl FnOnce() -> io::Result<()>,
) -> io::Result<()> {
    let free: io::Result<Vec<_>> = servers.iter().map(Server::first_instance).collect();
    let mut result = Ok(());
    for (server, mut free) in servers.iter().zip(free?) {
        let end = end.clone();
        let spawned = thread::Builder::new().spawn(move || {
            let _ = end.send(server.serve(&mut free));
            mem::forget(free); // It still counts as running for a moment.
        });
        result = result.and(spawned.map(|_| ()));
    }
    // As long as it runs, the background process relies on nobody else having pipes with these
    // names.
    let mut result = result.and_then(|()| say_so());
    if result.is_ok() {
        result = ended.recv().unwrap_or(Ok(()));
    }
    servers.iter().for_each(Server::stop);
    result
}

fn say(state: SERVICE_STATUS_CURRENT_STATE, code: u32) -> io::Result<()> {
    let is_running = state == SERVICE_RUNNING;
    let status = SERVICE_STATUS {
        dwServiceType: SERVICE_WIN32_OWN_PROCESS,
        dwCurrentState: state,
        dwControlsAccepted: if is_running { SERVICE_ACCEPT_STOP } else { 0 },
        dwWin32ExitCode: code,
        dwServiceSpecificExitCode: 0,
        dwCheckPoint: 0,
        dwWaitHint: 10_000,
    };
    check(unsafe { SetServiceStatus(STATUS.load(SeqCst), &status) })
}

unsafe extern "system" fn on_control(control: u32, _: u32, _: *mut c_void, _: *mut c_void) -> u32 {
    match control {
        SERVICE_CONTROL_STOP => {
            let _ = say(SERVICE_STOP_PENDING, NO_ERROR);
            if let Some(end) = END.get() {
                let _ = end.send(Ok(()));
            }
            NO_ERROR
        }
        SERVICE_CONTROL_INTERROGATE => NO_ERROR,
        _ => ERROR_CALL_NOT_IMPLEMENTED,
    }
}

/// What the service needs from Windows. The one in the tests is not real.
pub(super) trait System: Sync {
    /// The name of the pipe, and who may open it.
    fn pipe(&self) -> (&str, &str);
    /// Whether a helper may run in the session of this client now.
    fn may_serve(&self, client: u32) -> bool;
    /// Only the helper has the connection after this.
    fn start(&self, session: u32, connection: File) -> io::Result<Helper>;
}

struct Windows {
    pipe: &'static str,
    /// Tells the program which of the helpers it is.
    helper: &'static str,
}

impl System for Windows {
    fn pipe(&self) -> (&str, &str) {
        (self.pipe, ACCESS)
    }

    fn may_serve(&self, client: u32) -> bool {
        let at_screen = unsafe { WTSGetActiveConsoleSessionId() };
        may_serve(client, at_screen, session(client))
    }

    fn start(&self, session: u32, connection: File) -> io::Result<Helper> {
        let token = own_token()?;
        let (what, size) = ((&raw const session).cast(), size_of_val(&session) as u32);
        let handle = token.as_raw_handle();
        check(unsafe { SetTokenInformation(handle, TokenSessionId, what, size) })?;
        let program = env::current_exe()?;
        let args = format!("{} {session}", self.helper);
        start(&program, LOCK_SCREEN, &token, &args, connection)
    }
}

fn may_serve(client: u32, at_screen: u32, state: Session) -> bool {
    client == at_screen && state == Session::Locked
}

/// The part that needs no rights.
pub(super) struct Server<S> {
    system: S,
    /// Held while one helper takes the place of another, so that `stop` does not miss any.
    helper: Mutex<Option<Helper>>,
}

impl<S: System> Server<S> {
    pub(super) const fn new(system: S) -> Self {
        Self {
            system,
            helper: Mutex::new(None),
        }
    }

    /// A service that was just stopped has its instance until its process has ended, so this waits
    /// a moment for the name.
    pub(super) fn first_instance(&self) -> io::Result<File> {
        let start = Instant::now();
        loop {
            match self.instance(true) {
                Err(e)
                    if e.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32)
                        && start.elapsed() < PATIENCE =>
                {
                    thread::sleep(PATIENCE / 40);
                }
                result => return result,
            }
        }
    }

    fn instance(&self, is_first: bool) -> io::Result<File> {
        let (name, access) = self.system.pipe();
        instance(name, access, is_first)
    }

    /// Goes on until something does not work. `free` is the instance for the next connection. It is
    /// only given away once there is another one. If there is no room for that, the client is hung
    /// up on, and tries again.
    pub(super) fn serve(&self, free: &mut File) -> io::Result<()> {
        loop {
            let client = wait_for_client(free)?;
            // If Windows does not answer, `stop` must not wait for that. So `helper` is free here.
            let session = client.filter(|session| self.system.may_serve(*session));
            let mut helper = self.helper.lock().unwrap();
            if let Some(session) = session
                // Two of them would press at the same time.
                && helper.as_ref().is_none_or(Helper::end)
                && let Ok(next) = self.instance(false)
            {
                let connection = mem::replace(free, next);
                // If it does not start, the connection is closed, and the client tries again.
                *helper = self.system.start(session, connection).ok();
            } else {
                check(unsafe { DisconnectNamedPipe(free.as_raw_handle()) })?;
            }
        }
    }

    /// Ends the helper. Nobody is served any more, also if `serve` still waits.
    fn stop(&self) {
        let helper = self.helper.lock().unwrap();
        helper.as_ref().map(Helper::end);
        mem::forget(helper);
    }
}

/// Gives the session of the client. `None` if that is not known, or if it is gone already.
pub(super) fn wait_for_client(pipe: &File) -> io::Result<Option<u32>> {
    let (pipe, mut session) = (pipe.as_raw_handle(), 0);
    if let Err(e) = check(unsafe { ConnectNamedPipe(pipe, null_mut()) }) {
        match e.raw_os_error().map(|code| code as u32) {
            Some(ERROR_PIPE_CONNECTED) => {} // It was faster.
            Some(ERROR_NO_DATA) => return Ok(None),
            _ => return Err(e),
        }
    }
    let is_known = unsafe { GetNamedPipeClientSessionId(pipe, &mut session) } != 0;
    Ok(is_known.then_some(session))
}

/// This end waits when it reads. The first one only works if nobody else has a pipe with this name.
pub(super) fn instance(name: &str, access: &str, is_first: bool) -> io::Result<File> {
    let (access, mut descriptor) = (wide(access), null_mut());
    check(unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            access.as_ptr(),
            SDDL_REVISION_1,
            &mut descriptor,
            null_mut(),
        )
    })?;
    let security = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor,
        bInheritHandle: 0,
    };
    let first = if is_first {
        FILE_FLAG_FIRST_PIPE_INSTANCE
    } else {
        0
    };
    unsafe {
        let pipe = CreateNamedPipeW(
            wide(name).as_ptr(),
            PIPE_ACCESS_DUPLEX | first,
            PIPE_REJECT_REMOTE_CLIENTS,
            INSTANCES,
            ROOM,
            ROOM,
            0,
            &security,
        );
        let error = io::Error::last_os_error();
        LocalFree(descriptor);
        if pipe == INVALID_HANDLE_VALUE {
            return Err(error);
        }
        Ok(File::from_raw_handle(pipe))
    }
}

pub(super) struct Helper {
    process: OwnedHandle,
    /// The one that waits for input.
    thread: OwnedHandle,
    /// The helper ends as soon as this is closed, also if the service crashes.
    job: OwnedHandle,
}

impl Helper {
    /// False if it is still there after about two seconds.
    fn end(&self) -> bool {
        interrupt(&self.thread); // It lets go of everything and ends, unless it hangs.
        unsafe {
            TerminateJobObject(self.job.as_raw_handle(), 1);
            WaitForSingleObject(self.process.as_raw_handle(), 1000) == WAIT_OBJECT_0
        }
    }
}

/// Starts the helper with this connection as its standard input. It gets nothing else.
fn start(
    program: &Path,
    desktop: &str,
    token: &OwnedHandle,
    args: &str,
    connection: File,
) -> io::Result<Helper> {
    make_inheritable(&connection)?;
    let job = job()?;
    let (process, thread) = create_process(program, desktop, token, args, &connection)?;
    // It has not done anything yet.
    let mut done =
        check(unsafe { AssignProcessToJobObject(job.as_raw_handle(), process.as_raw_handle()) });
    if done.is_ok() && unsafe { ResumeThread(thread.as_raw_handle()) } == u32::MAX {
        done = Err(io::Error::last_os_error());
    }
    if done.is_err() {
        unsafe {
            TerminateProcess(process.as_raw_handle(), 1);
            WaitForSingleObject(process.as_raw_handle(), 1000); // It still has the connection.
        }
    }
    done?;
    Ok(Helper {
        process,
        thread,
        job,
    })
}

/// Creates the helper, but does not let it run yet. Gives its process and its thread.
fn create_process(
    program: &Path,
    desktop: &str,
    token: &OwnedHandle,
    args: &str,
    connection: &File,
) -> io::Result<(OwnedHandle, OwnedHandle)> {
    let program: Vec<_> = program.as_os_str().encode_wide().chain([0]).collect();
    // The first word is only a name.
    let mut command = wide(&format!("unborder-lock {args}"));
    let mut desktop = wide(desktop);

    // It gets this handle and no others.
    let handles: [HANDLE; 1] = [connection.as_raw_handle()];
    let mut list = [0_u64; 16];
    let (list, mut size) = (list.as_mut_ptr().cast::<c_void>(), size_of_val(&list));
    let mut startup = STARTUPINFOEXW::default();
    startup.StartupInfo.cb = size_of_val(&startup) as u32;
    startup.StartupInfo.lpDesktop = desktop.as_mut_ptr();
    startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    startup.StartupInfo.hStdInput = handles[0];
    startup.lpAttributeList = list;
    let how = CREATE_NO_WINDOW | CREATE_SUSPENDED | EXTENDED_STARTUPINFO_PRESENT;
    let mut started = PROCESS_INFORMATION::default();
    unsafe {
        check(InitializeProcThreadAttributeList(list, 1, 0, &mut size))?;
        let what = PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize;
        let (value, size) = (handles.as_ptr().cast(), size_of_val(&handles));
        let done = UpdateProcThreadAttribute(list, 0, what, value, size, null_mut(), null());
        let done = check(done).and_then(|()| {
            check(CreateProcessAsUserW(
                token.as_raw_handle(),
                program.as_ptr(),
                command.as_mut_ptr(),
                null(),
                null(),
                1,
                how,
                null(),
                null(),
                &startup.StartupInfo,
                &mut started,
            ))
        });
        DeleteProcThreadAttributeList(list);
        done?;
        let process = OwnedHandle::from_raw_handle(started.hProcess);
        Ok((process, OwnedHandle::from_raw_handle(started.hThread)))
    }
}

fn make_inheritable(connection: &File) -> io::Result<()> {
    let (handle, flag) = (connection.as_raw_handle(), HANDLE_FLAG_INHERIT);
    check(unsafe { SetHandleInformation(handle, flag, flag) })
}

/// A copy of the rights of this program, for another process.
fn own_token() -> io::Result<OwnedHandle> {
    let (mut own, mut copy) = (null_mut(), null_mut());
    let access = TOKEN_QUERY
        | TOKEN_DUPLICATE
        | TOKEN_ASSIGN_PRIMARY
        | TOKEN_ADJUST_DEFAULT
        | TOKEN_ADJUST_SESSIONID;
    unsafe {
        let needed = TOKEN_QUERY | TOKEN_DUPLICATE;
        check(OpenProcessToken(GetCurrentProcess(), needed, &mut own))?;
        let own = OwnedHandle::from_raw_handle(own);
        let (own, level, kind) = (own.as_raw_handle(), SecurityIdentification, TokenPrimary);
        check(DuplicateTokenEx(
            own,
            access,
            null(),
            level,
            kind,
            &mut copy,
        ))?;
        Ok(OwnedHandle::from_raw_handle(copy))
    }
}

/// Ends the processes in it as soon as it is closed.
fn job() -> io::Result<OwnedHandle> {
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    let (what, size) = (
        JobObjectExtendedLimitInformation,
        size_of_val(&limits) as u32,
    );
    unsafe {
        let job = CreateJobObjectW(null(), null());
        if job.is_null() {
            return Err(io::Error::last_os_error());
        }
        let job = OwnedHandle::from_raw_handle(job);
        let limits = (&raw const limits).cast();
        check(SetInformationJobObject(
            job.as_raw_handle(),
            what,
            limits,
            size,
        ))?;
        Ok(job)
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::{
        super::{
            super::wide,
            helper::{own_session_id, own_thread},
            read_input,
            tests::{a_name, soon},
            waiting, write_input,
        },
        *,
    };
    use crate::{id::random_u64, platform::with_normal_rights, proto::Input};
    use std::{
        env,
        io::{ErrorKind, Write},
        sync::{
            Arc,
            atomic::{AtomicBool, AtomicU32, Ordering::SeqCst},
            mpsc::{Receiver, Sender, channel},
        },
        thread::{self, JoinHandle},
    };
    use windows_sys::Win32::{
        Foundation::GENERIC_ALL,
        System::StationsAndDesktops::{CloseDesktop, CreateDesktopW},
    };

    /// Everybody may open it.
    pub(in super::super) const OPEN: &str = "D:P(A;;GA;;;WD)";

    impl Helper {
        /// A thread that plays the helper.
        pub(in super::super) fn of(thread: JoinHandle<()>) -> Self {
            let thread = OwnedHandle::from(thread);
            Self {
                process: thread.try_clone().unwrap(),
                thread,
                job: job().unwrap(),
            }
        }
    }

    fn open(name: &str) -> io::Result<File> {
        File::options().read(true).write(true).open(name)
    }

    /// The service can be busy for a moment, but never for long.
    #[track_caller]
    fn connect(name: &str) -> File {
        let start = Instant::now();
        loop {
            match open(name) {
                Ok(client) => return client,
                Err(e) => assert!(start.elapsed() < Duration::from_secs(5), "{e}"),
            }
            thread::sleep(Duration::from_millis(1));
        }
    }

    fn is_hung_up(client: &File) -> bool {
        waiting(client).is_err()
    }

    /// A lock screen that is not real.
    struct Pretended {
        pipe: String,
        /// What it says to clients.
        may_serve: AtomicBool,
        /// The thread that has asked that.
        serving: Mutex<Option<OwnedHandle>>,
        starts: AtomicU32,
        /// What the helper does until it ends.
        helper: fn(File, &Receiver<()>),
        /// For a helper that does not listen to its connection.
        wait: Arc<Mutex<Receiver<()>>>,
    }

    impl System for Pretended {
        fn pipe(&self) -> (&str, &str) {
            (&self.pipe, OPEN)
        }

        fn may_serve(&self, client: u32) -> bool {
            assert_eq!(client, own_session_id().unwrap());
            *self.serving.lock().unwrap() = own_thread().ok();
            self.may_serve.load(SeqCst)
        }

        fn start(&self, _: u32, connection: File) -> io::Result<Helper> {
            self.starts.fetch_add(1, SeqCst);
            let (helper, wait) = (self.helper, self.wait.clone());
            let run = move || helper(connection, &wait.lock().unwrap());
            Ok(Helper::of(thread::Builder::new().spawn(run)?))
        }
    }

    /// No helper ever starts. Has the name of the pipe.
    struct Unusable(String);

    impl System for Unusable {
        fn pipe(&self) -> (&str, &str) {
            (&self.0, OPEN)
        }

        fn may_serve(&self, _: u32) -> bool {
            true
        }

        fn start(&self, _: u32, _: File) -> io::Result<Helper> {
            Err(ErrorKind::OutOfMemory.into())
        }
    }

    /// Reads until there is nothing more to come, as the real one does.
    fn usual(mut connection: File, _: &Receiver<()>) {
        while read_input(&mut connection).is_ok() {}
    }

    type Service = &'static Server<Pretended>;

    /// A service that runs, and what ends a helper that hangs.
    fn service(helper: fn(File, &Receiver<()>)) -> (Service, Sender<()>) {
        let (system, go) = pretended(helper);
        (running(system), go)
    }

    fn pretended(helper: fn(File, &Receiver<()>)) -> (Pretended, Sender<()>) {
        let (go, wait) = channel();
        let system = Pretended {
            pipe: a_name(),
            may_serve: true.into(),
            serving: Mutex::new(None),
            starts: 0.into(),
            helper,
            wait: Arc::new(Mutex::new(wait)),
        };
        (system, go)
    }

    type Running = JoinHandle<io::Result<()>>;

    /// Both parts of the service, and what tells it to stop.
    fn both() -> (Service, Service, Sender<io::Result<()>>, Running) {
        let servers = [0; 2].map(|_| Server::new(pretended(usual).0));
        let servers: &[_; 2] = Box::leak(Box::new(servers));
        let (end, ended) = channel();
        let stop = end.clone();
        let running = thread::spawn(move || run_all(servers, end, &ended, || Ok(())));
        (&servers[0], &servers[1], stop, running)
    }

    fn running<S: System + Send + 'static>(system: S) -> &'static Server<S> {
        let service: &Server<S> = Box::leak(Box::new(Server::new(system)));
        let mut free = service.first_instance().unwrap();
        thread::spawn(move || service.serve(&mut free));
        service
    }

    impl Server<Pretended> {
        #[track_caller]
        fn connect(&self) -> File {
            connect(&self.system.pipe)
        }

        fn starts(&self) -> u32 {
            self.system.starts.load(SeqCst)
        }
    }

    #[test]
    fn only_the_session_at_the_screen_is_served() {
        assert!(may_serve(1, 1, Session::Locked));
        for state in [Session::Unlocked, Session::Unknown] {
            assert!(!may_serve(1, 1, state), "{state:?}");
        }
        for state in [Session::Locked, Session::Unlocked, Session::Unknown] {
            assert!(!may_serve(2, 1, state), "{state:?}");
            assert!(!may_serve(0, u32::MAX, state), "nobody is at the screen");
        }
    }

    #[test]
    fn programs_with_normal_rights_cannot_use_the_lock_screen() {
        with_normal_rights(|| {
            let name = a_name();
            let _pipe = instance(&name, ACCESS, true)?;
            let refused = open(&name).unwrap_err();
            assert_eq!(refused.kind(), ErrorKind::PermissionDenied);
            // They cannot take part in it either.
            let refused = instance(&name, ACCESS, false).unwrap_err();
            assert_eq!(refused.kind(), ErrorKind::PermissionDenied);
            // It is really because of their rights.
            let name = a_name();
            let _pipe = instance(&name, OPEN, true)?;
            open(&name)?;
            Ok(())
        })
        .unwrap();
    }

    /// This computer counts as another one if it is asked over the network.
    #[test]
    fn other_computers_cannot_use_it() {
        let name = a_name();
        let _pipe = instance(&name, OPEN, true).unwrap();
        let from_outside = name.replace(r"\\.\", r"\\127.0.0.1\");
        assert_ne!(name, from_outside);
        assert!(open(&from_outside).is_err());
        open(&name).unwrap();
    }

    #[test]
    fn a_name_that_somebody_else_has_taken_is_not_used() {
        let name = a_name();
        let other = instance(&name, OPEN, false).unwrap();
        let refused = instance(&name, OPEN, true).unwrap_err();
        assert_eq!(refused.kind(), ErrorKind::PermissionDenied);
        drop(other);
        let _first = instance(&name, OPEN, true).unwrap();
        // One is for the helper, and one is free. There is never another one.
        let _second = instance(&name, OPEN, false).unwrap();
        assert!(instance(&name, OPEN, false).is_err());
    }

    #[test]
    fn whoever_is_refused_is_hung_up_on() {
        let (service, _go) = service(usual);
        service.system.may_serve.store(false, SeqCst);
        for _ in 0..3 {
            let client = service.connect();
            soon(|| is_hung_up(&client));
        }
        assert_eq!(service.starts(), 0);

        service.system.may_serve.store(true, SeqCst);
        let served = service.connect();
        soon(|| service.starts() == 1);
        // The helper stays for the one who has it.
        service.system.may_serve.store(false, SeqCst);
        let refused = service.connect();
        soon(|| is_hung_up(&refused));
        assert!(!is_hung_up(&served));
        assert_eq!(service.starts(), 1);
    }

    #[test]
    fn whoever_leaves_right_away_does_no_harm() {
        const LAST: Input = Input::Move { x: 3, y: 4 };
        static HEARD: AtomicBool = AtomicBool::new(false);
        let (service, _go) = service(|mut connection, _| {
            while let Ok(input) = read_input(&mut connection) {
                HEARD.fetch_or(input == LAST, SeqCst);
            }
        });
        for number in 0..200 {
            let mut client = service.connect();
            if number % 2 == 0 {
                let _ = client.write(&[1]);
            }
        }
        // Helpers of the others may still be starting. But only its own one hears this client.
        let starts = service.starts();
        let mut client = service.connect();
        write_input(&mut client, LAST).unwrap();
        soon(|| HEARD.load(SeqCst));
        assert!(service.starts() > starts);
        assert!(!is_hung_up(&client));
    }

    /// Something still has the end of the helper from before, so there is no room for another one.
    #[test]
    fn it_goes_on_if_it_cannot_make_the_next_instance() {
        static KEPT: Mutex<Vec<File>> = Mutex::new(Vec::new());
        let (service, _go) = service(|connection, wait| {
            KEPT.lock().unwrap().push(connection.try_clone().unwrap());
            usual(connection, wait);
        });
        let first = service.connect();
        soon(|| KEPT.lock().unwrap().len() == 1);
        for _ in 0..3 {
            let refused = service.connect();
            soon(|| is_hung_up(&refused));
        }
        assert!(!is_hung_up(&first), "its end is still open");
        assert_eq!(service.starts(), 1);
        KEPT.lock().unwrap().clear();
        let client = service.connect();
        soon(|| service.starts() == 2);
        assert!(!is_hung_up(&client));
    }

    /// The service may just have been stopped, and its process has not quite ended yet.
    #[test]
    fn the_first_instance_waits_a_moment_for_its_name() {
        let taken = || {
            let name = a_name();
            let other = instance(&name, OPEN, true).unwrap();
            (Server::new(Unusable(name)), other)
        };
        let (service, other) = taken();
        let leaving = thread::spawn(|| {
            thread::sleep(Duration::from_millis(300));
            drop(other);
        });
        service.first_instance().unwrap();
        leaving.join().unwrap();

        let (service, _other) = taken();
        let start = Instant::now();
        let refused = service.first_instance().unwrap_err();
        assert_eq!(refused.raw_os_error(), Some(ERROR_ACCESS_DENIED as i32));
        assert!(start.elapsed() > Duration::from_secs(1));
        assert!(start.elapsed() < Duration::from_secs(4));

        // Waiting does not help here.
        let start = Instant::now();
        let refused = Server::new(Unusable("not a pipe".into())).first_instance();
        assert!(refused.is_err());
        assert!(start.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn a_new_connection_ends_the_helper_from_before() {
        let (service, _go) = service(usual);
        let mut clients = vec![service.connect()];
        for number in 2..5 {
            soon(|| service.starts() == number - 1);
            let next = service.connect();
            soon(|| is_hung_up(clients.last().unwrap()));
            clients.push(next);
        }
        soon(|| service.starts() == 4);
        assert!(!is_hung_up(clients.last().unwrap()));
        // It has ended by itself, and somebody may come later.
        clients.clear();
        let client = service.connect();
        soon(|| service.starts() == 5);
        assert!(!is_hung_up(&client));
    }

    #[test]
    fn there_are_never_two_helpers() {
        let (service, go) = service(|_connection, wait| {
            let _ = wait.recv();
        });
        let first = service.connect();
        soon(|| service.starts() == 1);
        let second = service.connect();
        soon(|| is_hung_up(&second));
        assert!(!is_hung_up(&first), "it hangs, and nothing can end it");
        assert_eq!(service.starts(), 1);
        go.send(()).unwrap();
        soon(|| is_hung_up(&first));
        let third = service.connect();
        soon(|| service.starts() == 2);
        assert!(!is_hung_up(&third));
    }

    /// There is room for another connection then.
    #[test]
    fn there_are_not_two_if_the_first_has_let_go_of_its_connection() {
        let (service, go) = service(|connection, wait| {
            drop(connection);
            let _ = wait.recv();
        });
        let first = service.connect();
        soon(|| is_hung_up(&first));
        let second = service.connect();
        soon(|| is_hung_up(&second));
        assert_eq!(service.starts(), 1);
        go.send(()).unwrap();
        let _third = service.connect();
        soon(|| service.starts() == 2);
    }

    #[test]
    fn nothing_starts_after_it_has_stopped() {
        let (service, _go) = service(usual);
        let client = service.connect();
        soon(|| service.starts() == 1);
        service.stop();
        assert!(is_hung_up(&client));
        let _next = service.connect();
        thread::sleep(Duration::from_millis(200));
        assert_eq!(service.starts(), 1);
    }

    /// One presses keys and the other one captures the field, both for the same user.
    #[test]
    fn the_two_helpers_do_not_get_in_each_others_way() {
        let (keys, picture, stop, running) = both();
        let first = keys.connect();
        soon(|| keys.starts() == 1);
        for number in 1..4 {
            let client = picture.connect();
            soon(|| picture.starts() == number);
            assert!(!is_hung_up(&client));
        }
        assert!(!is_hung_up(&first));
        assert_eq!(keys.starts(), 1);

        let second = picture.connect();
        soon(|| picture.starts() == 4);
        assert!(!is_hung_up(&first) && !is_hung_up(&second));
        stop.send(Ok(())).unwrap();
        running.join().unwrap().unwrap();
        assert!(is_hung_up(&first) && is_hung_up(&second));
    }

    /// Windows only starts the service again if it has ended.
    #[test]
    fn it_ends_if_one_of_them_cannot_go_on() {
        for is_first in [true, false] {
            let (keys, picture, _stop, running) = both();
            let clients = [keys, picture].map(|service| {
                let client = service.connect();
                soon(|| service.starts() == 1);
                client
            });
            assert!(!running.is_finished());
            let broken = if is_first { keys } else { picture };
            interrupt(broken.system.serving.lock().unwrap().as_ref().unwrap());
            soon(|| running.is_finished());
            assert!(running.join().unwrap().is_err());
            assert!(clients.iter().all(is_hung_up));
        }
    }

    /// Whoever has the other name could get the PIN, or show something that is not real.
    #[test]
    fn it_does_not_run_with_only_one_of_its_pipes() {
        let (free, taken) = (a_name(), a_name());
        let _other = instance(&taken, OPEN, true).unwrap();
        let names = [free.clone(), taken];
        let servers: &[_; 2] = Box::leak(Box::new(names.map(|name| Server::new(Unusable(name)))));
        let (end, ended) = channel();
        let result = run_all(servers, end, &ended, || panic!("it runs"));
        assert!(result.is_err());
        assert!(open(&free).is_err());
    }

    #[test]
    fn a_helper_that_does_not_start_leaves_the_service_as_it_was() {
        let service = running(Unusable(a_name()));
        for _ in 0..3 {
            let client = connect(&service.system.0);
            soon(|| is_hung_up(&client));
        }
    }

    #[test]
    fn it_stops_even_if_windows_does_not_answer() {
        struct Silent(String, AtomicBool);
        impl System for Silent {
            fn pipe(&self) -> (&str, &str) {
                (&self.0, OPEN)
            }
            fn may_serve(&self, _: u32) -> bool {
                self.1.store(true, SeqCst);
                loop {
                    thread::park();
                }
            }
            fn start(&self, _: u32, _: File) -> io::Result<Helper> {
                unreachable!()
            }
        }
        let service = running(Silent(a_name(), false.into()));
        let _client = connect(&service.system.0);
        soon(|| service.system.1.load(SeqCst));
        let stopping = thread::spawn(|| service.stop());
        soon(|| stopping.is_finished());
    }

    /// `cmd.exe` plays the helper, because it reads from its standard input, too. It has no window,
    /// and is on a desktop that nobody sees.
    #[test]
    fn a_process_gets_only_the_connection_and_ends_with_the_service() {
        let desktop = format!("unborder-test-{:x}", random_u64());
        let handle = unsafe {
            CreateDesktopW(
                wide(&desktop).as_ptr(),
                null(),
                null(),
                0,
                GENERIC_ALL,
                null(),
            )
        };
        assert!(!handle.is_null());
        let desktop = format!(r"winsta0\{desktop}");
        let program = Path::new(&env::var("SystemRoot").unwrap()).join(r"System32\cmd.exe");
        let connected = || {
            let name = a_name();
            let pipe = instance(&name, OPEN, true).unwrap();
            let client = open(&name).unwrap();
            (pipe, client)
        };
        let started = || {
            let (pipe, client) = connected();
            let token = own_token().unwrap();
            let helper = start(&program, &desktop, &token, "--helper 77", pipe).unwrap();
            assert!(!is_hung_up(&client), "it has it");
            (helper, client)
        };

        // This one could be taken along by mistake.
        let (other, other_client) = connected();
        make_inheritable(&other).unwrap();
        let (helper, mut client) = started();
        drop(other);
        assert!(is_hung_up(&other_client), "it has more than the connection");
        client.write_all(b"exit\r\n").unwrap();
        soon(|| is_hung_up(&client));
        assert!(helper.end());

        // This never ends, and does not wait for anything that could be interrupted.
        let (helper, mut client) = started();
        client
            .write_all(b"for /l %i in (0,0,1) do @rem\r\n")
            .unwrap();
        thread::sleep(Duration::from_millis(300));
        assert!(helper.end());
        assert!(is_hung_up(&client), "it hangs");

        let (helper, client) = started();
        drop(helper);
        soon(|| is_hung_up(&client)); // The same happens if the service crashes.
        unsafe { CloseDesktop(handle) };
    }
}
