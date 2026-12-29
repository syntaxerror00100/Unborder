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
use anyhow::{Context, Result, bail, ensure};
use std::{
    io::Read,
    mem,
    os::windows::io::{FromRawHandle, OwnedHandle},
    sync::Mutex,
    thread,
    time::{Duration, Instant},
};
use windows::Win32::Graphics::{
    Direct3D11::{D3D11_TEXTURE2D_DESC, ID3D11DeviceContext, ID3D11Texture2D},
    Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM,
};

/// How long the helper may take to start.
const PATIENCE: Duration = Duration::from_secs(2);
/// So often it looks for something new.
const LOOK: Duration = Duration::from_millis(2);
/// How long a message can be. An image of the pointer has one megabyte at most.
const MAX_TOLD: usize = 2 << 20;

// How lines in the log start.
const WORKS: &str = "the lock screen can be shown on other devices";
const UNUSABLE: &str = "the lock screen cannot be shown on other devices";

/// What the log says already about the lock with this number.
struct Logged {
    lock: u64,
    lines: Vec<String>,
}

/// What this needs from the computer. The one in the tests is not real.
trait System {
    fn pipe(&self) -> &str;
    /// See `client::usable_service`.
    fn service(&self) -> Result<Option<u32>>;
    fn session(&self) -> Session;
    /// The number of the latest lock.
    fn lock(&self) -> u64;
    fn logged(&self) -> &Mutex<Logged>;
    fn log(&self, line: &str);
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

    fn logged(&self) -> &Mutex<Logged> {
        static LOGGED: Mutex<Logged> = Mutex::new(Logged {
            lock: 0,
            lines: Vec::new(),
        });
        &LOGGED
    }

    fn log(&self, line: &str) {
        crate::log!("{line}");
    }
}

/// The field for the PIN. The helper captures it as long as this exists.
pub struct Picture {
    exchange: Exchange,
    context: ID3D11DeviceContext,
    inbox: Mutex<Inbox>,
}

#[derive(Debug, PartialEq)]
pub enum News {
    Nothing,
    Changed,
    Pointer(PointerImage),
    PointerVisible(bool),
}

impl Picture {
    /// `size` is how large the monitor is. Takes two seconds at most.
    pub fn open(gpu: &Gpu, size: Size) -> Result<Self> {
        Self::open_with(&Windows, gpu, size)
    }

    fn open_with(system: &impl System, gpu: &Gpu, size: Size) -> Result<Self> {
        let result = Self::connect(system, gpu, size);
        match &result {
            Ok(Some(_)) => log_once(system, WORKS.into()),
            // The helper and the service see sooner than this that the computer was unlocked.
            Err(why) if system.session() == Session::Locked => {
                log_once(system, format!("{UNUSABLE}: {why:#}"));
            }
            _ => {}
        }
        result?.context("there is nothing to show")
    }

    /// `None` if that is nothing to complain about: there is no service for this user, or the field
    /// is gone already.
    fn connect(system: &impl System, gpu: &Gpu, size: Size) -> Result<Option<Self>> {
        let until = Instant::now() + PATIENCE;
        let Some(service) = system.service()? else {
            return Ok(None);
        };
        let pipe = Pipe::of_service(system.pipe(), PATIENCE, service, || system.service())?;
        let mut inbox = Inbox {
            pipe,
            message: Vec::new(),
        };
        let answer = wait_for(until, || inbox.answer())?;
        if answer == NO_FIELD {
            return Ok(None);
        }
        ensure!(
            answer == READY,
            "the helper gives up: {} ({answer})",
            reason(answer)
        );
        let Message::Texture(handle) = wait_for(until, || inbox.next())? else {
            bail!("the helper says something else");
        };
        let exchange = Exchange::open(gpu, &handle).context("opening the picture")?;
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { exchange.texture.GetDesc(&mut desc) };
        // Otherwise copying does nothing, without an error.
        ensure!(
            (desc.Width, desc.Height) == size && desc.Format == DXGI_FORMAT_B8G8R8A8_UNORM,
            "the picture is of another kind"
        );
        Ok(Some(Self {
            exchange,
            context: gpu.context.clone(),
            inbox: Mutex::new(inbox),
        }))
    }

    /// Waits for something new. A picture has been copied to `into` by then. After an error, this
    /// does not work any more.
    pub fn next(&self, wait: Duration, into: &ID3D11Texture2D) -> Result<News> {
        let start = Instant::now();
        let mut inbox = self.inbox.lock().unwrap();
        loop {
            // This must not wait. The encoders use the same device, and would come to a stop.
            if self.exchange.take(Turn::Viewer, Duration::ZERO)? {
                unsafe { self.context.CopyResource(into, &self.exchange.texture) };
                self.exchange.give(Turn::Helper)?;
                return Ok(News::Changed);
            }
            // There is no other picture until this has been read. It also tells when the helper has
            // ended.
            match inbox.next()? {
                Some(Message::News(news)) => return Ok(news),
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
}

/// Each line is there once for each lock, because this is tried again and again.
fn log_once(system: &impl System, line: String) {
    let mut logged = system.logged().lock().unwrap();
    let lock = system.lock();
    if logged.lock != lock {
        *logged = Logged {
            lock,
            lines: Vec::new(),
        };
    }
    if !logged.lines.contains(&line) {
        system.log(&line);
        logged.lines.push(line);
    }
}

/// For what the helper says at its start.
fn wait_for<T>(until: Instant, mut look: impl FnMut() -> Result<Option<T>>) -> Result<T> {
    loop {
        if let Some(found) = look()? {
            return Ok(found);
        }
        ensure!(Instant::now() < until, "the helper does not start");
        thread::sleep(LOOK);
    }
}

/// What the helper has told, without anything that makes no sense.
enum Message {
    /// The handle is closed together with this, whatever happens to it.
    Texture(OwnedHandle),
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
        // The helper has put it into this process, for this only. How large the texture is does not
        // have to be believed.
        Told::Texture { handle, .. } => {
            Message::Texture(unsafe { OwnedHandle::from_raw_handle(handle as usize as _) })
        }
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
            camera::tests::{FIELD, PROMPT, Pretended, help, number_of},
            service::{self, Helper, instance, tests::OPEN, wait_for_client},
            tests::{a_name, soon},
            write_told,
        },
        *,
    };
    use std::{
        fs::File,
        io::{self, Write},
        os::windows::io::IntoRawHandle,
        process,
        sync::{
            Arc,
            atomic::{AtomicU32, AtomicU64, Ordering::SeqCst},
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

    const SECOND: Duration = Duration::from_secs(1);
    const SOON: Duration = Duration::from_millis(200);
    /// More than two megabytes.
    const TOO_LONG: u32 = (2 << 20) + 1;

    /// What `System::service` says. Gets how often it was asked.
    type Answer = fn(u32) -> Result<Option<u32>>;

    /// A computer that is not real. Its service is this process.
    struct Computer {
        pipe: String,
        service: Answer,
        asked: AtomicU32,
        session: Mutex<Session>,
        lock: AtomicU64,
        logged: Mutex<Logged>,
        lines: Mutex<Vec<String>>,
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

        fn logged(&self) -> &Mutex<Logged> {
            &self.logged
        }

        fn log(&self, line: &str) {
            self.lines.lock().unwrap().push(line.into());
        }
    }

    impl Computer {
        fn new() -> Self {
            Self::with(|_| Ok(Some(process::id())))
        }

        fn with(service: Answer) -> Self {
            Self {
                pipe: a_name(),
                service,
                asked: 0.into(),
                session: Mutex::new(Session::Locked),
                lock: 1.into(),
                logged: Mutex::new(Logged {
                    lock: 0,
                    lines: Vec::new(),
                }),
                lines: Mutex::default(),
            }
        }

        fn open(&self, gpu: &Gpu) -> Result<Picture> {
            Picture::open_with(self, gpu, SIZE)
        }

        /// What the log says since the last time.
        fn lines(&self) -> Vec<String> {
            std::mem::take(&mut *self.lines.lock().unwrap())
        }

        /// Plays the service and its helper for whoever connects next. The pipe stays until that one
        /// has left.
        fn helper(&self, say: impl FnOnce(&mut File) + Send + 'static) -> JoinHandle<()> {
            let mut pipe = instance(&self.pipe, OPEN, false).unwrap();
            thread::spawn(move || {
                wait_for_client(&pipe).unwrap();
                say(&mut pipe);
                soon(|| waiting(&pipe).is_err());
            })
        }

        /// The same with a texture as it should be, and then this.
        fn good_helper(&self, gpu: &Arc<Gpu>, says: Vec<Vec<u8>>) -> JoinHandle<()> {
            let gpu = gpu.clone();
            self.helper(move |pipe| {
                let (_exchange, handle) = Exchange::new(&gpu, SIZE).unwrap();
                let handle = handle.into_raw_handle() as u64;
                pipe.write_all(&[READY]).unwrap();
                pipe.write_all(&message(&Told::Texture { handle, size: SIZE }))
                    .unwrap();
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
            let this = Self {
                computer: Arc::new(Computer::new()),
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
            Picture::open_with(&*self.computer, gpu, size)
        }

        /// See `pattern`.
        pub(in super::super::super) fn show(&self, picture: usize) {
            self.screen.show(FIELD, picture);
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
            match picture.next(2 * SECOND, into).unwrap() {
                News::Nothing => panic!("there is no picture"),
                News::Changed => return number_of(gpu, into),
                _ => {}
            }
        }
    }

    /// Leaves out what comes with the first picture.
    fn wait_until_quiet(picture: &Picture, into: &ID3D11Texture2D) {
        while picture.next(SOON, into).unwrap() != News::Nothing {}
    }

    /// A handle that this process has got, and what tells whether it is still open: the other end.
    fn a_handle() -> (u64, File) {
        let name = a_name();
        let pipe = instance(&name, OPEN, true).unwrap();
        let other = File::options().read(true).write(true).open(name).unwrap();
        (pipe.into_raw_handle() as u64, other)
    }

    fn shared(gpu: &Gpu, size: Size, format: DXGI_FORMAT) -> u64 {
        let texture = gpu.shareable(size, format).unwrap();
        let resource: IDXGIResource1 = texture.cast().unwrap();
        let access = DXGI_SHARED_RESOURCE_READ.0 | DXGI_SHARED_RESOURCE_WRITE.0;
        let handle = unsafe { resource.CreateSharedHandle(None, access, PCWSTR::null()) };
        handle.unwrap().0 as u64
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

    /// Nothing has moved since then.
    #[test]
    fn a_picture_from_before_is_there_at_once() {
        let Some(gpu) = gpu() else { return };
        let (screen, into) = (LockScreen::new(), texture(&gpu));
        let picture = screen.open(&gpu, SIZE).unwrap();
        thread::sleep(SECOND);
        let start = Instant::now();
        assert_eq!(picture.next(SECOND, &into).unwrap(), News::Changed);
        assert!(start.elapsed() < SOON / 2, "{:?}", start.elapsed());
        assert_eq!(number_of(&gpu, &into), Some(0));
    }

    #[test]
    fn nothing_new_takes_as_long_as_it_should() {
        let Some(gpu) = gpu() else { return };
        let (screen, into) = (LockScreen::new(), texture(&gpu));
        let picture = screen.open(&gpu, SIZE).unwrap();
        wait_until_quiet(&picture, &into);
        let start = Instant::now();
        let news = picture.next(Duration::from_millis(100), &into).unwrap();
        let took = start.elapsed().as_millis();
        assert_eq!(news, News::Nothing);
        assert!((80..300).contains(&took), "{took} ms");
        let start = Instant::now();
        assert_eq!(picture.next(Duration::ZERO, &into).unwrap(), News::Nothing);
        assert!(start.elapsed() < Duration::from_millis(50));
    }

    /// See `Exchange::take`.
    #[test]
    fn others_can_use_the_graphics_card_meanwhile() {
        let Some(gpu) = gpu() else { return };
        let (screen, into) = (LockScreen::new(), texture(&gpu));
        let picture = screen.open(&gpu, SIZE).unwrap();
        wait_until_quiet(&picture, &into);
        let (from, to) = (texture(&gpu), texture(&gpu));
        let copies = thread::scope(|scope| {
            let waiting = scope.spawn(|| picture.next(SECOND, &into).unwrap());
            let mut copies = 0;
            while !waiting.is_finished() {
                unsafe {
                    gpu.context.CopyResource(&to, &from);
                    gpu.context.Flush();
                }
                copies += 1;
                thread::sleep(Duration::from_millis(5));
            }
            assert_eq!(waiting.join().unwrap(), News::Nothing);
            copies
        });
        assert!(copies > 50, "{copies} in a second");
    }

    #[test]
    fn the_end_of_the_helper_is_noticed() {
        let Some(gpu) = gpu() else { return };
        for has_turn in [true, false] {
            let (screen, into) = (LockScreen::new(), texture(&gpu));
            let picture = screen.open(&gpu, SIZE).unwrap();
            thread::sleep(2 * SOON);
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
            assert!(picture.next(5 * SECOND, &into).is_err());
            let took = unlocking.join().unwrap().elapsed();
            assert!(took < SECOND / 2, "{took:?}, {has_turn}");
        }
    }

    #[test]
    fn it_ends_when_nobody_looks_any_more() {
        let Some(gpu) = gpu() else { return };
        let (screen, into) = (LockScreen::new(), texture(&gpu));
        let picture = screen.open(&gpu, SIZE).unwrap();
        wait_until_quiet(&picture, &into);
        assert_eq!(screen.ends(), 0);
        let start = Instant::now();
        drop(picture);
        soon(|| screen.ends() == 1);
        assert!(start.elapsed() < SECOND / 2);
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
        let news = picture.next(SECOND, &into).unwrap();
        assert!(news == News::Pointer(image.clone()));
        assert_eq!(
            picture.next(SECOND, &into).unwrap(),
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
        let news = picture.next(2 * SECOND, &into).unwrap();
        assert!(news == News::Pointer(image));
        assert_eq!(
            picture.next(SECOND, &into).unwrap(),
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
        let (handle, other) = a_handle();
        let rubbish = [
            // It is refused before the rest comes.
            TOO_LONG.to_le_bytes().to_vec(),
            u32::MAX.to_le_bytes().to_vec(),
            vec![0; 4],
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
            message(&Told::Texture { handle, size: SIZE }),
        ];
        assert_eq!(rubbish[6].len(), message(&told(pointer((2, 2)))).len() - 1);
        for bytes in rubbish {
            let computer = Computer::new();
            let helper = computer.good_helper(&there, vec![bytes.clone()]);
            let picture = computer.open(&here).unwrap();
            let start = Instant::now();
            assert!(picture.next(SECOND, &into).is_err(), "{bytes:?}");
            assert!(start.elapsed() < SECOND / 2, "it waits, {bytes:?}");
            drop(picture);
            end(helper);
        }
        assert!(waiting(&other).is_err(), "the handle is still open");
    }

    #[test]
    fn a_texture_that_does_not_fit_is_refused() {
        let Some(gpu) = gpu() else { return };
        let larger = (SIZE.0 + 8, SIZE.1);
        let (no_texture, other) = a_handle();
        let good = DXGI_FORMAT_B8G8R8A8_UNORM;
        for (handle, size) in [
            (no_texture, SIZE),
            (shared(&gpu, larger, good), larger),
            (shared(&gpu, larger, good), SIZE),
            (shared(&gpu, SIZE, DXGI_FORMAT_R8G8B8A8_UNORM), SIZE),
        ] {
            assert!(!opens(&gpu, &Told::Texture { handle, size }), "{size:?}");
        }
        assert!(waiting(&other).is_err(), "the handle is still open");
        // It has to come first.
        assert!(!opens(&gpu, &Told::PointerVisible(true)));
        let handle = shared(&gpu, SIZE, good);
        assert!(opens(&gpu, &Told::Texture { handle, size: SIZE }));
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
        assert!(start.elapsed() < SECOND, "it waits");
        end(helper);
        opens
    }

    #[test]
    fn it_does_not_wait_for_long_for_a_helper() {
        let Some(gpu) = gpu() else { return };
        let gpu = &gpu;
        thread::scope(|scope| {
            for says in [&[][..], &[READY], &[READY, 1, 0]] {
                scope.spawn(move || {
                    let computer = Computer::new();
                    let helper = computer.helper(|pipe| pipe.write_all(says).unwrap());
                    let start = Instant::now();
                    assert!(computer.open(gpu).is_err());
                    let took = start.elapsed().as_millis();
                    assert!((1800..2500).contains(&took), "{took} ms");
                    end(helper);
                });
            }
        });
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
        let there = Arc::new(gpu().unwrap());
        let computer = Computer::new();
        let fails = |answer: u8| {
            let helper = computer.helper(move |pipe| pipe.write_all(&[answer]).unwrap());
            assert!(computer.open(&here).is_err());
            end(helper);
        };
        let works = || {
            let helper = computer.good_helper(&there, vec![]);
            drop(computer.open(&here).unwrap());
            end(helper);
        };
        let no_picture =
            format!("{UNUSABLE}: the helper gives up: it cannot capture the screen ({NO_PICTURE})");
        let no_rights = format!(
            "{UNUSABLE}: the helper gives up: it does not have the rights of the system \
             ({NOT_SYSTEM})"
        );
        for lock in 1..4 {
            computer.lock.store(lock, SeqCst);
            fails(NO_PICTURE);
            fails(NOT_SYSTEM);
            works();
            fails(NO_PICTURE);
            works();
            assert_eq!(computer.lines(), [&no_picture, &no_rights, WORKS]);
        }

        // The field is gone, or the computer was unlocked meanwhile.
        computer.lock.store(4, SeqCst);
        fails(NO_FIELD);
        for session in [Session::Unlocked, Session::Unknown] {
            *computer.session.lock().unwrap() = session;
            fails(NO_PICTURE);
        }
        assert_eq!(computer.lines(), [""; 0]);
    }
}
