//! The end of the pipe for pictures in the background process. It gets the field for the PIN from the
//! helper in `camera`, for `screen::camera`.

use super::{
    super::screen::{
        exchange::{Exchange, Turn},
        gpu::Gpu,
    },
    NO_FIELD, READY, Told,
    client::{self, Pipe, explain},
    reason, waiting,
};
use crate::{
    lock::Session,
    screen::{PointerImage, Size},
};
use anyhow::{Context, Error, Result, bail, ensure};
use std::{
    io::{self, Read},
    mem,
    os::windows::io::{FromRawHandle, OwnedHandle},
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, Ordering::SeqCst},
    },
    thread,
    time::{Duration, Instant},
};
use windows::Win32::Graphics::{
    Direct3D11::{D3D11_TEXTURE2D_DESC, ID3D11DeviceContext, ID3D11Texture2D},
    Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM,
};

/// How long the first helper of each lock may take to start. See `patience`.
const PATIENCE: Duration = Duration::from_secs(2);
/// So often it looks for something new.
const LOOK: Duration = Duration::from_millis(2);
/// How long a field may take to show something. One that is gone sooner was just closed. The helper
/// itself gives up after two seconds.
const AT_FIRST: Duration = Duration::from_secs(1);
/// How long the pipe of a helper that ends may outlast its texture.
const MOMENT: Duration = Duration::from_millis(500);
/// How long a message can be. An image of the pointer has one megabyte at most.
const MAX_TOLD: usize = 2 << 20;

// How lines in the log start.
const WORKS: &str = "the lock screen can be shown on other devices";
const UNUSABLE: &str = "the lock screen cannot be shown on other devices";

/// What there was so far in the lock with this number.
#[derive(Default)]
struct SoFar {
    lock: u64,
    /// What the log says already.
    lines: Vec<String>,
    /// How many helpers did not start in time.
    slow: u32,
}

/// What this needs from the computer. The one in the tests is not real.
trait System: Send + Sync {
    fn pipe(&self) -> &str;
    /// See `client::usable_service`.
    fn service(&self) -> Result<Option<u32>>;
    fn session(&self) -> Session;
    /// The number of the latest lock.
    fn lock(&self) -> u64;
    fn so_far(&self) -> &Mutex<SoFar>;
    fn log(&self, line: &str);
    /// See `PATIENCE` and `MOMENT`.
    fn patience(&self) -> Duration;
    fn moment(&self) -> Duration;
}

struct Windows;

impl System for Windows {
    fn pipe(&self) -> &str {
        super::PICTURE_PIPE
    }

    fn service(&self) -> Result<Option<u32>> {
        client::usable_service()
    }

    fn session(&self) -> Session {
        super::own_session()
    }

    fn lock(&self) -> u64 {
        client::lock_number()
    }

    fn so_far(&self) -> &Mutex<SoFar> {
        static SO_FAR: Mutex<SoFar> = Mutex::new(SoFar {
            lock: 0,
            lines: Vec::new(),
            slow: 0,
        });
        &SO_FAR
    }

    fn log(&self, line: &str) {
        crate::log!("{line}");
    }

    fn patience(&self) -> Duration {
        PATIENCE
    }

    fn moment(&self) -> Duration {
        MOMENT
    }
}

/// The field for the PIN. The helper captures it as long as this exists.
pub struct Picture {
    system: Arc<dyn System>,
    exchange: Exchange,
    context: ID3D11DeviceContext,
    inbox: Mutex<Inbox>,
    opened: Instant,
    /// Whether there was a picture.
    has_worked: AtomicBool,
}

#[derive(Debug, PartialEq)]
pub enum News {
    Nothing,
    Changed,
    Pointer(PointerImage),
    PointerVisible(bool),
}

impl Picture {
    /// `size` is how large the monitor is. Takes two seconds at most, but longer if that was not
    /// enough before in the same lock.
    pub fn open(gpu: &Gpu, size: Size) -> Result<Self> {
        Self::open_with(Arc::new(Windows), gpu, size)
    }

    fn open_with(system: Arc<dyn System>, gpu: &Gpu, size: Size) -> Result<Self> {
        let result = Self::connect(&system, gpu, size);
        if let Err(why) = &result {
            complain(&*system, why);
        }
        result?.context("there is nothing to show")
    }

    /// `None` if that is nothing to complain about: there is no service for this user, or the field
    /// is gone already.
    fn connect(system: &Arc<dyn System>, gpu: &Gpu, size: Size) -> Result<Option<Self>> {
        let until = Instant::now() + patience(&**system);
        let Some(service) = system.service()? else {
            return Ok(None);
        };
        let pipe = Pipe::of_service(system.pipe(), PATIENCE, service, || system.service())?;
        let mut inbox = Inbox {
            pipe,
            message: Vec::new(),
        };
        let answer = wait_for(&**system, until, || inbox.answer())?;
        if answer == NO_FIELD {
            return Ok(None);
        }
        ensure!(
            answer == READY,
            "the helper gives up: {} ({answer})",
            reason(answer)
        );
        let Message::Texture(handle) = wait_for(&**system, until, || inbox.next())? else {
            bail!("the helper says something else");
        };
        // The helper has put it into this process, for this only. So it is closed in any case.
        let handle = unsafe { OwnedHandle::from_raw_handle(handle as usize as _) };
        let exchange = Exchange::open(gpu, &handle).context("opening the picture")?;
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { exchange.texture.GetDesc(&mut desc) };
        // Otherwise copying does nothing, without an error.
        ensure!(
            (desc.Width, desc.Height) == size && desc.Format == DXGI_FORMAT_B8G8R8A8_UNORM,
            "the picture is of another kind"
        );
        Ok(Some(Self {
            system: system.clone(),
            exchange,
            context: gpu.context.clone(),
            inbox: Mutex::new(inbox),
            opened: Instant::now(),
            has_worked: AtomicBool::new(false),
        }))
    }

    /// Waits for something new. A picture has been copied to `into` by then. After an error, this
    /// does not work any more.
    pub fn next(&self, wait: Duration, into: &ID3D11Texture2D) -> Result<News> {
        let news = self.wait_for_news(wait, into);
        match &news {
            Ok(News::Changed) if !self.has_worked.swap(true, SeqCst) => {
                log_once(&*self.system, WORKS.into());
            }
            Err(why) if !self.was_closed(why) => complain(&*self.system, why),
            _ => {}
        }
        news
    }

    /// Whether this only means that the field is gone. Then there is nothing to complain about.
    fn was_closed(&self, why: &Error) -> bool {
        // Nothing but the pipe has errors of this kind.
        let has_ended = why.is::<io::Error>();
        has_ended && (self.has_worked.load(SeqCst) || self.opened.elapsed() <= AT_FIRST)
    }

    fn wait_for_news(&self, wait: Duration, into: &ID3D11Texture2D) -> Result<News> {
        let start = Instant::now();
        let mut inbox = self.inbox.lock().unwrap();
        loop {
            match self.copy_to(into) {
                Ok(true) => return Ok(News::Changed),
                Ok(false) => {}
                Err(why) => return Err(inbox.end(self.system.moment()).unwrap_or(why)),
            }
            // There is no other picture until this has been read. It also tells when the helper has
            // ended.
            match inbox.next()? {
                Some(Message::News(news)) => return Ok(news),
                // It only comes once. So this is any number, and may be a handle of something else in
                // this process.
                Some(Message::Texture(_)) => bail!("the helper says something else"),
                None => {}
            }
            let left = wait.saturating_sub(start.elapsed());
            if left.is_zero() {
                return Ok(News::Nothing);
            }
            thread::sleep(LOOK.min(left));
        }
    }

    /// False if there is no new picture.
    fn copy_to(&self, into: &ID3D11Texture2D) -> Result<bool> {
        // This must not wait. The encoders use the same device, and would come to a stop.
        if !self.exchange.take(Turn::Viewer, Duration::ZERO)? {
            return Ok(false);
        }
        unsafe { self.context.CopyResource(into, &self.exchange.texture) };
        self.exchange.give(Turn::Helper)?;
        Ok(true)
    }
}

/// Nothing if the computer is not locked any more. The helper and the service see that sooner than
/// this.
fn complain(system: &dyn System, why: &Error) {
    if system.session() == Session::Locked {
        log_once(system, format!("{UNUSABLE}: {why:#}"));
    }
}

/// Each line is there once for each lock, because this is tried again and again.
fn log_once(system: &dyn System, line: String) {
    let mut so_far = so_far(system);
    if !so_far.lines.contains(&line) {
        system.log(&line);
        so_far.lines.push(line);
    }
}

/// Starts anew with each lock.
fn so_far(system: &dyn System) -> MutexGuard<'_, SoFar> {
    let mut so_far = system.so_far().lock().unwrap();
    let lock = system.lock();
    if so_far.lock != lock {
        *so_far = SoFar {
            lock,
            ..SoFar::default()
        };
    }
    so_far
}

/// How long the next helper may take to start. If one was too slow, another one is not any faster.
/// So it gets more time, up to eight seconds. Otherwise all of them would be thrown away.
fn patience(system: &dyn System) -> Duration {
    system.patience() * (1 << so_far(system).slow.min(2))
}

/// For what the helper says at its start.
fn wait_for<T>(
    system: &dyn System,
    until: Instant,
    mut look: impl FnMut() -> Result<Option<T>>,
) -> Result<T> {
    loop {
        if let Some(found) = look()? {
            return Ok(found);
        }
        if Instant::now() >= until {
            so_far(system).slow += 1;
            bail!("the helper does not start");
        }
        thread::sleep(LOOK);
    }
}

/// What the helper has told, without anything that makes no sense.
enum Message {
    /// The number of its handle. Only the first one is for whoever reads this.
    Texture(u64),
    News(News),
}

/// Collects what comes through the pipe. The helper can have ended in the middle of a message, or
/// even have gone on with another one. So this believes nothing.
struct Inbox {
    pipe: Pipe,
    /// What has come of the next message, with its length.
    message: Vec<u8>,
}

impl Inbox {
    /// The first byte. See `READY`.
    fn answer(&mut self) -> Result<Option<u8>> {
        Ok(self.read_up_to(1)?.then(|| self.message.remove(0)))
    }

    /// Nothing as long as it is not complete.
    fn next(&mut self) -> Result<Option<Message>> {
        if !self.read_up_to(4)? {
            return Ok(None);
        }
        let len = u32::from_le_bytes(self.message[..4].try_into()?) as usize;
        ensure!(len <= MAX_TOLD, "too long");
        if !self.read_up_to(4 + len)? {
            return Ok(None);
        }
        understand(&mem::take(&mut self.message)[4..]).map(Some)
    }

    /// What is wrong with the pipe. When the texture does not work any more, the helper is usually
    /// about to end, and the pipe tells that a moment later.
    fn end(&mut self, moment: Duration) -> Option<Error> {
        let until = Instant::now() + moment;
        while Instant::now() < until {
            match self.next() {
                Err(why) => return Some(why),
                Ok(Some(_)) => {}
                Ok(None) => thread::sleep(LOOK),
            }
        }
        None
    }

    /// Whether so much of the message is there. An error if the helper has ended.
    fn read_up_to(&mut self, len: usize) -> Result<bool> {
        while self.message.len() < len {
            let count = waiting(&self.pipe.file).map_err(explain)? as usize;
            if count == 0 {
                return Ok(false);
            }
            let from = self.message.len();
            self.message.resize(len.min(from + count), 0);
            let read = self.pipe.file.read(&mut self.message[from..])?;
            self.message.truncate(from + read);
        }
        Ok(true)
    }
}

fn understand(message: &[u8]) -> Result<Message> {
    let (told, rest) = postcard::take_from_bytes(message)?;
    ensure!(rest.is_empty(), "more than one message");
    Ok(match told {
        // How large it is does not have to be believed.
        Told::Texture { handle, .. } => Message::Texture(handle),
        Told::Pointer { data, size, hot } => {
            let image = PointerImage { data, size, hot };
            ensure!(image.is_valid(), "invalid pointer");
            Message::News(News::Pointer(image))
        }
        Told::PointerVisible(is_visible) => Message::News(News::PointerVisible(is_visible)),
    })
}

#[cfg(test)]
pub(in super::super) mod tests {
    use super::{
        super::{
            super::screen::{exchange::tests::gpu, tests::SIZE},
            NO_PICTURE, NOT_SYSTEM,
            camera::tests::{FIELD, PROMPT, Pretended, assert_ends_soon, help, number_of},
            service::{self, Helper, instance, tests::OPEN, wait_for_client},
            tests::{LONG, a_name, can_be_below, soon},
            write_told,
        },
        *,
    };
    use std::{
        fs::File,
        io::{self, Write},
        os::windows::io::{AsRawHandle, IntoRawHandle},
        process,
        sync::{
            atomic::{AtomicU32, AtomicU64},
            mpsc,
        },
        thread::JoinHandle,
    };
    use windows::{
        Win32::Graphics::Dxgi::{
            Common::{DXGI_FORMAT, DXGI_FORMAT_R8G8B8A8_UNORM},
            DXGI_SHARED_RESOURCE_READ, DXGI_SHARED_RESOURCE_WRITE, IDXGIResource1,
        },
        core::{Interface, PCWSTR},
    };
    use windows_sys::Win32::Foundation::{CompareObjectHandles, ERROR_BROKEN_PIPE};

    const SECOND: Duration = Duration::from_secs(1);
    const SOON: Duration = Duration::from_millis(200);
    /// The length of a message with more than two megabytes, and of one with nothing.
    const TOO_LONG: &[u8] = &((2_u32 << 20) + 1).to_le_bytes();
    const NO_LENGTH: &[u8] = &[0; 4];

    /// What `System::service` says. Gets how often it was asked.
    type Answer = fn(u32) -> Result<Option<u32>>;

    /// A computer that is not real. Its service is this process.
    struct Computer {
        pipe: String,
        service: Answer,
        asked: AtomicU32,
        session: Mutex<Session>,
        lock: AtomicU64,
        so_far: Mutex<SoFar>,
        lines: Mutex<Vec<String>>,
        patience: Duration,
        moment: Duration,
    }

    impl System for Computer {
        fn pipe(&self) -> &str {
            &self.pipe
        }

        fn service(&self) -> Result<Option<u32>> {
            (self.service)(self.asked.fetch_add(1, SeqCst) + 1)
        }

        fn session(&self) -> Session {
            *self.session.lock().unwrap()
        }

        fn lock(&self) -> u64 {
            self.lock.load(SeqCst)
        }

        fn so_far(&self) -> &Mutex<SoFar> {
            &self.so_far
        }

        fn log(&self, line: &str) {
            self.lines.lock().unwrap().push(line.into());
        }

        fn patience(&self) -> Duration {
            self.patience
        }

        fn moment(&self) -> Duration {
            self.moment
        }
    }

    impl Computer {
        /// It waits as long as a busy computer may need.
        fn new() -> Arc<Self> {
            Self::with(|_| Ok(Some(process::id())))
        }

        fn with(service: Answer) -> Arc<Self> {
            Self::limited(service, LONG, LONG)
        }

        fn limited(service: Answer, patience: Duration, moment: Duration) -> Arc<Self> {
            Arc::new(Self {
                pipe: a_name(),
                service,
                asked: 0.into(),
                session: Mutex::new(Session::Locked),
                lock: 1.into(),
                so_far: Mutex::default(),
                lines: Mutex::default(),
                patience,
                moment,
            })
        }

        fn open(self: &Arc<Self>, gpu: &Gpu) -> Result<Picture> {
            Picture::open_with(self.clone(), gpu, SIZE)
        }

        /// What the log says since the last time.
        fn lines(&self) -> Vec<String> {
            std::mem::take(&mut *self.lines.lock().unwrap())
        }

        /// Plays the service and its helper for whoever connects next.
        fn other_end(&self, say: impl FnOnce(File) + Send + 'static) -> JoinHandle<()> {
            let pipe = instance(&self.pipe, OPEN, false).unwrap();
            thread::spawn(move || {
                wait_for_client(&pipe).unwrap();
                say(pipe);
            })
        }

        /// The same, but the pipe stays until that one has left.
        fn helper(&self, say: impl FnOnce(&mut File) + Send + 'static) -> JoinHandle<()> {
            self.other_end(|mut pipe| {
                say(&mut pipe);
                soon(|| waiting(&pipe).is_err());
            })
        }

        /// The same with a texture as it should be, and then this.
        fn good_helper(&self, gpu: &Arc<Gpu>, says: Vec<Vec<u8>>) -> JoinHandle<()> {
            let gpu = gpu.clone();
            self.helper(move |pipe| {
                let _exchange = begin(pipe, &gpu);
                for piece in says {
                    let _ = pipe.write_all(&piece); // It may have been refused already.
                    thread::sleep(Duration::from_millis(2));
                }
                soon(|| waiting(pipe).is_err());
            })
        }
    }

    /// The service with the real helper, on a lock screen that is not real. Threads play the
    /// processes.
    #[derive(Clone)]
    pub(in super::super::super) struct LockScreen {
        computer: Arc<Computer>,
        screen: Pretended,
        /// How many helpers there have been, and how many of them have ended.
        starts: Arc<AtomicU32>,
        ends: Arc<AtomicU32>,
    }

    impl service::System for LockScreen {
        fn pipe(&self) -> (&str, &str) {
            (&self.computer.pipe, OPEN)
        }

        fn may_serve(&self, _: u32) -> bool {
            true
        }

        fn start(&self, _: u32, connection: File) -> io::Result<Helper> {
            self.starts.fetch_add(1, SeqCst);
            let (screen, ends) = (self.screen.clone(), self.ends.clone());
            Ok(Helper::of(thread::spawn(move || {
                help(screen, connection);
                ends.fetch_add(1, SeqCst);
            })))
        }
    }

    impl LockScreen {
        /// It shows the field, with the first picture.
        pub(in super::super::super) fn new() -> Self {
            Self::on(Computer::new())
        }

        fn on(computer: Arc<Computer>) -> Self {
            let this = Self {
                computer,
                screen: Pretended::new(),
                starts: Arc::default(),
                ends: Arc::default(),
            };
            let service: &service::Server<_> =
                Box::leak(Box::new(service::Server::new(this.clone())));
            let mut free = service.first_instance().unwrap();
            thread::spawn(move || service.serve(&mut free));
            this
        }

        pub(in super::super::super) fn open(&self, gpu: &Gpu, size: Size) -> Result<Picture> {
            Picture::open_with(self.computer.clone(), gpu, size)
        }

        /// See `pattern`.
        pub(in super::super::super) fn show(&self, picture: usize) {
            self.screen.show(FIELD, picture);
        }

        /// The same, and waits until the helper has it.
        pub(in super::super::super) fn show_now(&self, picture: usize) {
            self.show(picture);
            soon(|| self.screen.screen().is_taken());
            thread::sleep(Duration::from_millis(50));
        }

        /// Something else is in front of the field, until it shows something again.
        pub(in super::super::super) fn prompt(&self) {
            self.screen.screen().now.0 = PROMPT;
        }

        pub(in super::super::super) fn set_pointer(&self, image: &PointerImage) {
            self.screen.screen().pointer = Some(image.clone());
        }

        pub(in super::super::super) fn unlock(&self) {
            self.screen.screen().now.1 = Session::Unlocked;
        }

        pub(in super::super::super) fn starts(&self) -> u32 {
            self.starts.load(SeqCst)
        }

        pub(in super::super::super) fn ends(&self) -> u32 {
            self.ends.load(SeqCst)
        }
    }

    /// It may never have been used, and then it would wait forever.
    #[track_caller]
    fn end(helper: JoinHandle<()>) {
        soon(|| helper.is_finished());
        helper.join().unwrap();
    }

    /// What a helper says that can capture the field. It has no picture yet.
    fn begin(pipe: &mut File, gpu: &Gpu) -> Exchange {
        let (exchange, handle) = Exchange::new(gpu, SIZE).unwrap();
        let handle = handle.into_raw_handle() as u64;
        pipe.write_all(&[READY]).unwrap();
        let texture = Told::Texture { handle, size: SIZE };
        pipe.write_all(&message(&texture)).unwrap();
        exchange
    }

    /// Any picture.
    fn hand_over(exchange: &Exchange) {
        assert!(exchange.take(Turn::Helper, LONG).unwrap());
        exchange.give(Turn::Viewer).unwrap();
    }

    fn message(told: &Told) -> Vec<u8> {
        let mut message = Vec::new();
        write_told(&mut message, told).unwrap();
        message
    }

    fn texture(gpu: &Gpu) -> ID3D11Texture2D {
        gpu.texture(SIZE, DXGI_FORMAT_B8G8R8A8_UNORM).unwrap()
    }

    pub(in super::super::super) fn pointer((w, h): Size) -> PointerImage {
        PointerImage {
            data: (0..w * h * 4).map(|i| (i % 251) as u8).collect(),
            size: (w, h),
            hot: (3, -4),
        }
    }

    fn told(PointerImage { data, size, hot }: PointerImage) -> Told {
        Told::Pointer { data, size, hot }
    }

    /// The number of the next picture.
    fn next_picture(picture: &Picture, gpu: &Gpu, into: &ID3D11Texture2D) -> Option<usize> {
        loop {
            match picture.next(LONG, into).unwrap() {
                News::Nothing => panic!("there is no picture"),
                News::Changed => return number_of(gpu, into),
                _ => {}
            }
        }
    }

    /// The helper has handed over the first picture. It still waits for somebody who looks.
    fn wait_for_the_first(picture: &Picture) {
        assert!(picture.exchange.take(Turn::Viewer, LONG).unwrap());
        picture.exchange.give(Turn::Viewer).unwrap();
    }

    /// Leaves out the first picture and what comes with it. There is nothing new after that.
    fn wait_until_quiet(picture: &Picture, into: &ID3D11Texture2D) {
        let mut missing = vec![News::Changed, News::PointerVisible(true)];
        while !missing.is_empty() {
            let news = picture.next(LONG, into).unwrap();
            assert_ne!(news, News::Nothing, "{missing:?} is missing");
            missing.retain(|other| *other != news);
        }
    }

    /// A handle that somebody else has to close.
    struct Given {
        handle: u64,
        copy: OwnedHandle,
    }

    impl Given {
        fn new(handle: OwnedHandle) -> Self {
            let copy = handle.try_clone().unwrap();
            let handle = handle.into_raw_handle() as u64;
            Self { handle, copy }
        }

        /// The number may belong to something else by now. That does not count.
        fn is_open(&self) -> bool {
            unsafe {
                CompareObjectHandles(self.handle as usize as _, self.copy.as_raw_handle()) != 0
            }
        }
    }

    fn no_texture() -> Given {
        Given::new(instance(&a_name(), OPEN, true).unwrap().into())
    }

    fn shared(gpu: &Gpu, size: Size, format: DXGI_FORMAT) -> Given {
        let texture = gpu.shareable(size, format).unwrap();
        let resource: IDXGIResource1 = texture.cast().unwrap();
        let access = DXGI_SHARED_RESOURCE_READ.0 | DXGI_SHARED_RESOURCE_WRITE.0;
        let handle = unsafe { resource.CreateSharedHandle(None, access, PCWSTR::null()) };
        Given::new(unsafe { OwnedHandle::from_raw_handle(handle.unwrap().0) })
    }

    #[test]
    fn pictures_arrive_in_the_texture_of_the_camera() {
        let Some(gpu) = gpu() else { return };
        let (screen, into) = (LockScreen::new(), texture(&gpu));
        let picture = screen.open(&gpu, SIZE).unwrap();
        assert_eq!(next_picture(&picture, &gpu, &into), Some(0));
        for number in [1, 2, 0] {
            screen.show(number);
            assert_eq!(next_picture(&picture, &gpu, &into), Some(number));
        }
        assert_eq!(screen.starts(), 1);
    }

    #[test]
    fn it_only_counts_as_shown_once_there_is_a_picture() {
        let (Some(here), Some(there)) = (gpu(), gpu()) else {
            return;
        };
        let (computer, into) = (Computer::new(), texture(&here));
        let (go, may_go) = mpsc::channel();
        let helper = computer.helper(move |pipe| {
            let exchange = begin(pipe, &there);
            let pointer = message(&Told::PointerVisible(true));
            pipe.write_all(&pointer).unwrap();
            // Until nobody looks any more.
            while may_go.recv().is_ok() {
                hand_over(&exchange);
            }
        });
        let picture = computer.open(&here).unwrap();
        let next = |wait| picture.next(wait, &into).unwrap();
        assert_eq!(next(LONG), News::PointerVisible(true));
        assert_eq!(next(SOON), News::Nothing);
        assert_eq!(computer.lines(), [""; 0]);
        for expected in [&[WORKS][..], &[]] {
            go.send(()).unwrap();
            assert_eq!(next(LONG), News::Changed);
            assert_eq!(computer.lines(), expected);
        }
        drop((go, picture));
        end(helper);
    }

    /// Nothing has moved since then.
    #[test]
    fn a_picture_from_before_is_there_at_once() {
        let Some(gpu) = gpu() else { return };
        let (screen, into) = (LockScreen::new(), texture(&gpu));
        let picture = screen.open(&gpu, SIZE).unwrap();
        wait_for_the_first(&picture);
        thread::sleep(SECOND);
        // Without waiting for anything.
        assert_eq!(picture.next(Duration::ZERO, &into).unwrap(), News::Changed);
        assert_eq!(number_of(&gpu, &into), Some(0));
    }

    #[test]
    fn nothing_new_takes_as_long_as_it_should() {
        let Some(gpu) = gpu() else { return };
        let (screen, into) = (LockScreen::new(), texture(&gpu));
        let picture = screen.open(&gpu, SIZE).unwrap();
        wait_until_quiet(&picture, &into);
        let takes = |wait| {
            let start = Instant::now();
            assert_eq!(picture.next(wait, &into).unwrap(), News::Nothing);
            let took = start.elapsed();
            assert!(took >= wait, "{took:?} instead of {wait:?}");
            took
        };
        assert!(can_be_below(SOON, || takes(SOON / 2)));
        assert!(can_be_below(SOON / 4, || takes(Duration::ZERO)));
    }

    /// See `Exchange::take`.
    #[test]
    fn others_can_use_the_graphics_card_meanwhile() {
        let Some(gpu) = gpu() else { return };
        let (screen, into) = (LockScreen::new(), texture(&gpu));
        let picture = screen.open(&gpu, SIZE).unwrap();
        wait_until_quiet(&picture, &into);
        let (from, to) = (texture(&gpu), texture(&gpu));
        thread::scope(|scope| {
            let waiting = scope.spawn(|| picture.next(LONG, &into).unwrap());
            for _ in 0..50 {
                unsafe {
                    gpu.context.CopyResource(&to, &from);
                    gpu.context.Flush();
                }
                thread::sleep(Duration::from_millis(5));
            }
            assert!(!waiting.is_finished(), "they had to wait for it");
            screen.show(1);
            assert_eq!(waiting.join().unwrap(), News::Changed);
        });
    }

    #[test]
    fn the_end_of_the_helper_is_noticed() {
        let Some(gpu) = gpu() else { return };
        let takes = |has_turn: bool| {
            let (screen, into) = (LockScreen::new(), texture(&gpu));
            let picture = screen.open(&gpu, SIZE).unwrap();
            wait_for_the_first(&picture);
            if !has_turn {
                // It only takes the turn back once the prompt is gone.
                screen.screen.screen().now.0 = PROMPT;
            }
            wait_until_quiet(&picture, &into);
            let unlocking = thread::spawn({
                let screen = screen.clone();
                move || {
                    thread::sleep(SOON);
                    screen.unlock();
                    Instant::now()
                }
            });
            assert!(picture.next(LONG, &into).is_err());
            let took = unlocking.join().unwrap().elapsed();
            // As far as this end knows, the computer is still locked. So the field was closed.
            assert_eq!(screen.computer.lines(), [WORKS], "{has_turn}");
            took
        };
        for has_turn in [true, false] {
            assert!(can_be_below(SECOND / 2, || takes(has_turn)), "{has_turn}");
        }
    }

    /// What a helper leaves first when it ends.
    #[derive(Clone, Copy, Debug)]
    enum Leaves {
        ThePipe,
        /// The usual order. It has the turn then, and the pipe follows a moment later.
        TheTexture,
        /// Something is wrong with the graphics card, but the helper is still there.
        OnlyTheTexture,
    }

    /// Either the field was closed, or there is something that the user should know.
    #[test]
    fn the_end_of_a_helper_is_only_a_reason_if_nothing_was_shown() {
        use Leaves::*;
        if gpu().is_none() {
            return;
        }
        let ended = explain(io::Error::from_raw_os_error(ERROR_BROKEN_PIPE as i32));
        let ended = &*format!("{UNUSABLE}: {ended:#}");
        let gone = &*format!("{UNUSABLE}: the other process is gone");
        let (locked, unlocked, unknown) = (Session::Locked, Session::Unlocked, Session::Unknown);
        thread::scope(|scope| {
            for (leaves, has_picture, is_soon, session, expected) in [
                (ThePipe, false, true, locked, vec![]),
                (TheTexture, false, true, locked, vec![]),
                (ThePipe, false, false, locked, vec![ended]),
                (TheTexture, false, false, locked, vec![ended]),
                (ThePipe, false, false, unlocked, vec![]),
                (TheTexture, false, false, unknown, vec![]),
                (ThePipe, true, false, locked, vec![WORKS]),
                (TheTexture, true, false, locked, vec![WORKS]),
                (OnlyTheTexture, false, true, locked, vec![gone]),
                (OnlyTheTexture, true, true, locked, vec![WORKS, gone]),
                (OnlyTheTexture, true, true, unlocked, vec![WORKS]),
            ] {
                scope.spawn(move || {
                    let what = format!("{leaves:?}, {has_picture}, {is_soon}, {session:?}");
                    let lines = lines_of_a_helper(leaves, has_picture, is_soon, session);
                    assert_eq!(lines, expected, "{what}");
                });
            }
        });
    }

    fn lines_of_a_helper(
        leaves: Leaves,
        has_picture: bool,
        is_soon: bool,
        session: Session,
    ) -> Vec<String> {
        let (here, there) = (gpu().unwrap(), gpu().unwrap());
        // This is how long it waits for the pipe to follow.
        let moment = match leaves {
            Leaves::OnlyTheTexture => MOMENT,
            _ => LONG,
        };
        let computer = Computer::limited(|_| Ok(Some(process::id())), LONG, moment);
        let into = texture(&here);
        let (leave, may_leave) = mpsc::channel();
        *computer.session.lock().unwrap() = session;
        let helper = computer.other_end(move |mut pipe| {
            let exchange = begin(&mut pipe, &there);
            if has_picture {
                hand_over(&exchange);
            }
            may_leave.recv().unwrap();
            if let Leaves::ThePipe = leaves {
                drop(pipe);
                thread::sleep(SOON);
                return;
            }
            assert!(exchange.take(Turn::Helper, LONG).unwrap());
            drop((exchange, there));
            if let Leaves::TheTexture = leaves {
                // It says something else before that.
                let last = message(&Told::PointerVisible(true));
                pipe.write_all(&last).unwrap();
                thread::sleep(SOON / 2);
            } else {
                soon(|| waiting(&pipe).is_err());
            }
        });
        let start = Instant::now();
        let mut picture = computer.open(&here).unwrap();
        assert!(picture.opened >= start);
        // It was opened just now, or a while ago, however long the rest of this takes.
        picture.opened = if is_soon {
            start + Duration::from_secs(3600)
        } else {
            start.checked_sub(AT_FIRST * 3 / 2).unwrap()
        };
        if has_picture {
            assert_eq!(picture.next(LONG, &into).unwrap(), News::Changed);
        }
        leave.send(()).unwrap();
        while picture.next(SECOND, &into).is_ok() {}
        drop(picture);
        end(helper);
        computer.lines()
    }

    /// The real one ends after two seconds then.
    #[test]
    fn a_helper_that_never_gets_a_picture_is_a_reason() {
        let Some(gpu) = gpu() else { return };
        let (screen, into) = (LockScreen::new(), texture(&gpu));
        screen.screen.screen().only_gives = Some(|| None);
        let picture = screen.open(&gpu, SIZE).unwrap();
        assert!(picture.next(LONG, &into).is_err());
        let lines = screen.computer.lines();
        assert_eq!(lines.len(), 1, "{lines:?}");
        let start = format!("{UNUSABLE}: the helper has ended");
        assert!(lines[0].starts_with(&start), "{lines:?}");
    }

    #[test]
    fn it_ends_when_nobody_looks_any_more() {
        let Some(gpu) = gpu() else { return };
        let (screen, into) = (LockScreen::new(), texture(&gpu));
        let picture = screen.open(&gpu, SIZE).unwrap();
        wait_until_quiet(&picture, &into);
        assert_eq!(screen.ends(), 0);
        drop(picture);
        assert_ends_soon(&screen.screen, || screen.ends() == 1);
    }

    #[test]
    fn messages_come_in_pieces() {
        let Some(here) = gpu() else { return };
        let (into, there) = (texture(&here), Arc::new(gpu().unwrap()));
        let image = pointer((128, 128));

        // The helper has to wait until all of it has been read.
        let screen = LockScreen::new();
        screen.set_pointer(&image);
        let picture = screen.open(&here, SIZE).unwrap();
        assert_eq!(next_picture(&picture, &here, &into), Some(0));
        let news = picture.next(LONG, &into).unwrap();
        assert!(news == News::Pointer(image.clone()));
        assert_eq!(
            picture.next(LONG, &into).unwrap(),
            News::PointerVisible(true)
        );
        screen.show(1);
        assert_eq!(next_picture(&picture, &here, &into), Some(1));

        // Even the length does. The last piece has the next message, too.
        let mut all = message(&told(image.clone()));
        all.extend(message(&Told::PointerVisible(false)));
        let (first, rest) = all.split_at(6);
        let pieces = first.chunks(1).chain(rest.chunks(3000));
        let computer = Computer::new();
        let helper = computer.good_helper(&there, pieces.map(Vec::from).collect());
        let picture = computer.open(&here).unwrap();
        let news = picture.next(LONG, &into).unwrap();
        assert!(news == News::Pointer(image));
        assert_eq!(
            picture.next(LONG, &into).unwrap(),
            News::PointerVisible(false)
        );
        assert_eq!(picture.next(SOON, &into).unwrap(), News::Nothing);
        drop(picture);
        end(helper);
    }

    #[test]
    fn rubbish_is_refused() {
        let Some(here) = gpu() else { return };
        let (into, there) = (texture(&here), Arc::new(gpu().unwrap()));
        let with_length = |bytes: &[u8]| [&(bytes.len() as u32).to_le_bytes(), bytes].concat();
        let changed = |change: fn(&mut PointerImage)| {
            let mut image = pointer((2, 2));
            change(&mut image);
            message(&told(image))
        };
        let given = no_texture();
        let (handle, size) = (given.handle, SIZE);
        let rubbish = [
            // It is refused before the rest comes.
            TOO_LONG.to_vec(),
            u32::MAX.to_le_bytes().to_vec(),
            NO_LENGTH.to_vec(),
            with_length(&[9, 9]),
            // Says that four gigabytes follow.
            with_length(&[1, 0xFF, 0xFF, 0xFF, 0xFF, 0x0F]),
            // One after the other would be fine.
            with_length(&[2, 1, 2, 0]),
            // The other device would refuse these, and hang up.
            changed(|image| image.data.truncate(15)),
            changed(|image| image.size = (1, 1)),
            changed(|image| (image.size, image.data) = ((0, 0), Vec::new())),
            changed(|image| image.size = (1 << 16, 1 << 16)),
            changed(|image| image.hot.1 = 1000),
            message(&Told::Texture { handle, size }),
        ];
        assert_eq!(rubbish[6].len(), message(&told(pointer((2, 2)))).len() - 1);
        for bytes in rubbish {
            let computer = Computer::new();
            let helper = computer.good_helper(&there, vec![bytes.clone()]);
            let picture = computer.open(&here).unwrap();
            // If it waited for the rest, there would be nothing new.
            assert!(picture.next(LONG, &into).is_err(), "{bytes:?}");
            drop(picture);
            end(helper);
            let lines = computer.lines();
            assert!(
                lines.len() == 1 && lines[0].starts_with(UNUSABLE),
                "{lines:?}"
            );
        }
        // There is only one texture. So this is any number, and may belong to something else here.
        assert!(given.is_open());
        drop(unsafe { OwnedHandle::from_raw_handle(given.handle as usize as _) });
        assert!(!given.is_open());
    }

    #[test]
    fn a_texture_that_does_not_fit_is_refused() {
        let Some(gpu) = gpu() else { return };
        let larger = (SIZE.0 + 8, SIZE.1);
        let good = DXGI_FORMAT_B8G8R8A8_UNORM;
        for (given, size) in [
            (no_texture(), SIZE),
            (shared(&gpu, larger, good), larger),
            (shared(&gpu, larger, good), SIZE),
            (shared(&gpu, SIZE, DXGI_FORMAT_R8G8B8A8_UNORM), SIZE),
        ] {
            let handle = given.handle;
            assert!(!opens(&gpu, &Told::Texture { handle, size }), "{size:?}");
            assert!(!given.is_open(), "{size:?}");
        }
        // It has to come first.
        assert!(!opens(&gpu, &Told::PointerVisible(true)));
        let given = shared(&gpu, SIZE, good);
        let (handle, size) = (given.handle, SIZE);
        assert!(opens(&gpu, &Told::Texture { handle, size }));
        assert!(!given.is_open());
    }

    /// Whether it works with a helper that says this first.
    fn opens(gpu: &Gpu, first: &Told) -> bool {
        let (computer, first) = (Computer::new(), message(first));
        let helper = computer.helper(move |pipe| {
            pipe.write_all(&[READY]).unwrap();
            pipe.write_all(&first).unwrap();
        });
        let start = Instant::now();
        let opens = computer.open(gpu).is_ok();
        assert!(start.elapsed() < LONG, "it waits");
        end(helper);
        opens
    }

    #[test]
    fn it_does_not_wait_for_long_for_a_helper() {
        let Some(gpu) = gpu() else { return };
        let gpu = &gpu;
        thread::scope(|scope| {
            for says in [&[][..], &[READY], &[READY, 1, 0]] {
                let takes = move || {
                    let computer = Computer::limited(|_| Ok(Some(process::id())), PATIENCE, MOMENT);
                    let helper = computer.helper(|pipe| pipe.write_all(says).unwrap());
                    let start = Instant::now();
                    assert!(computer.open(gpu).is_err());
                    let took = start.elapsed();
                    assert!(took >= PATIENCE, "{took:?}");
                    end(helper);
                    took
                };
                scope.spawn(move || assert!(can_be_below(PATIENCE * 5 / 4, takes)));
            }
        });
    }

    /// Nobody would ever see the field if each one was thrown away right before it is ready.
    #[test]
    fn a_slow_helper_gets_more_time_the_next_time() {
        let Some(gpu) = gpu() else { return };
        let computer = Computer::limited(|_| Ok(Some(process::id())), SECOND, LONG);
        let screen = LockScreen::on(computer.clone());
        screen.screen.screen().starting = SECOND * 3 / 2;
        let opens = || screen.open(&gpu, SIZE).is_ok();
        assert!(!opens());
        soon(opens); // `source` tries again, too.
        // The other computer shows an old picture meanwhile. So each lock starts with the usual time.
        computer.lock.store(2, SeqCst);
        assert!(!opens());
    }

    #[test]
    fn a_pipe_of_another_program_is_not_used() {
        let Some(gpu) = gpu() else { return };
        let answers: [Answer; 4] = [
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
        for (number, answer) in answers.into_iter().enumerate() {
            let computer = Computer::with(answer);
            let was_read = Arc::new(Mutex::new(None));
            let helper = computer.helper({
                let was_read = was_read.clone();
                move |pipe| {
                    // It is full then. There is only room for more once somebody has read something.
                    let _ = pipe.write_all(&[READY; 4096]);
                    *was_read.lock().unwrap() = Some(pipe.write_all(&[0]).is_ok());
                }
            });
            assert!(computer.open(&gpu).is_err());
            end(helper);
            assert_eq!(*was_read.lock().unwrap(), Some(false), "{number}");
            let lines = computer.lines();
            let why = match number {
                2 => "the service is not running",
                _ => "the pipe belongs to another program",
            };
            assert_eq!(lines, [format!("{UNUSABLE}: {why}")]);
        }
    }

    /// Whoever has not turned this on, or has no administrator rights, must not notice anything.
    #[test]
    fn without_the_service_nothing_happens() {
        let Some(gpu) = gpu() else { return };
        let computer = Computer::with(|_| Ok(None));
        let _pipe = instance(&computer.pipe, OPEN, true).unwrap();
        assert!(computer.open(&gpu).is_err());
        assert_eq!(computer.asked.load(SeqCst), 1);
        assert_eq!(computer.lines(), [""; 0]);
        // It is still free.
        File::options().read(true).open(&computer.pipe).unwrap();
    }

    #[test]
    fn each_reason_is_logged_once_for_each_lock() {
        let Some(here) = gpu() else { return };
        let (into, there) = (texture(&here), Arc::new(gpu().unwrap()));
        let computer = Computer::new();
        let fails = |answer: u8| {
            let helper = computer.helper(move |pipe| pipe.write_all(&[answer]).unwrap());
            assert!(computer.open(&here).is_err());
            end(helper);
        };
        // It can also go wrong once it has shown something.
        let breaks = |has_picture: bool, rubbish: &'static [u8]| {
            let there = there.clone();
            let helper = computer.helper(move |pipe| {
                let exchange = begin(pipe, &there);
                if has_picture {
                    hand_over(&exchange);
                }
                pipe.write_all(rubbish).unwrap();
                soon(|| waiting(pipe).is_err());
            });
            let picture = computer.open(&here).unwrap();
            if has_picture {
                assert_eq!(picture.next(LONG, &into).unwrap(), News::Changed);
            }
            assert!(picture.next(LONG, &into).is_err());
            drop(picture);
            end(helper);
        };
        let no_picture =
            format!("{UNUSABLE}: the helper gives up: it cannot capture the screen ({NO_PICTURE})");
        let no_rights = format!(
            "{UNUSABLE}: the helper gives up: it does not have the rights of the system \
             ({NOT_SYSTEM})"
        );
        let too_long = format!("{UNUSABLE}: too long");
        for lock in 1..4 {
            computer.lock.store(lock, SeqCst);
            fails(NO_PICTURE);
            fails(NOT_SYSTEM);
            breaks(true, TOO_LONG);
            fails(NO_PICTURE);
            breaks(true, TOO_LONG);
            breaks(false, NO_LENGTH);
            let lines = computer.lines();
            assert_eq!(lines[..4], [&no_picture, &no_rights, WORKS, &too_long]);
            assert_eq!(lines.len(), 5, "{lines:?}");
        }

        // The field is gone, or the computer was unlocked meanwhile.
        computer.lock.store(4, SeqCst);
        fails(NO_FIELD);
        for session in [Session::Unlocked, Session::Unknown] {
            *computer.session.lock().unwrap() = session;
            fails(NO_PICTURE);
            breaks(false, TOO_LONG);
        }
        assert_eq!(computer.lines(), [""; 0]);
    }
}
