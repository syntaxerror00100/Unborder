//! The helper for the picture. It has the rights of the system on the desktop of the field for the
//! PIN, and hands pictures of that field to the background process. It captures first and then
//! checks what is there, and hands over nothing else. Nobody can tell it anything, because it reads
//! nothing from its connection.

use super::{
    super::{
        input,
        screen::{
            camera::{Seen, duplicate, wait_for_frame},
            exchange::{Exchange, Turn},
            gpu::Gpu,
        },
        use_real_pixels,
    },
    NO_FIELD, NO_PICTURE, READY, Told, check,
    helper::{self, LOOK, System as _},
    reason, session, waiting, write_told,
};
use crate::{
    lock::{Desk, Session, Sight},
    screen::{PointerImage, Size},
};
use anyhow::{Context, Result, bail, ensure};
use std::{
    fs::File,
    io::{self, Write},
    mem,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    ptr::null_mut,
    sync::atomic::{AtomicBool, Ordering::SeqCst},
    thread,
    time::{Duration, Instant},
};
use windows::Win32::Graphics::Dxgi::IDXGIOutputDuplication;
use windows_sys::Win32::{
    Foundation::{DUPLICATE_SAME_ACCESS, DuplicateHandle},
    System::{
        Pipes::GetNamedPipeClientProcessId,
        Threading::{GetCurrentProcess, OpenProcess, PROCESS_DUP_HANDLE},
    },
};

/// The session comes after it.
pub const ARGUMENT: &str = "--camera";

/// How long capturing may not work before it gives up.
const PATIENCE: Duration = Duration::from_secs(2);

/// Only the service starts this, on the desktop of the field. It never goes to another one.
pub fn run(session: &str) -> Result<()> {
    static IS_OVER: AtomicBool = AtomicBool::new(false);
    let connection = helper::connection()?;
    use_real_pixels();
    serve(prepare(session, &IS_OVER), connection, &IS_OVER)
}

/// An error is the number of the check that has failed.
fn prepare(session: &str, is_over: &'static AtomicBool) -> Result<Windows, u8> {
    Ok(Windows {
        look: helper::begin(session, is_over)?,
        duplication: None,
    })
}

fn serve(
    system: Result<impl System, u8>,
    mut connection: File,
    is_over: &AtomicBool,
) -> Result<()> {
    start(system, &mut connection)?.show(&mut connection, is_over)
}

/// Says first whether it can capture the field, or which check has failed. Then the background
/// process gets the texture, with nothing in it yet.
fn start<S: System>(system: Result<S, u8>, connection: &mut File) -> Result<Camera<S>> {
    let started = system.and_then(|system| Camera::new(system, connection));
    let answer = started.as_ref().map_or_else(|failed| *failed, |_| READY);
    connection.write_all(&[answer])?;
    let Ok((camera, handle)) = started else {
        bail!("{}", reason(answer));
    };
    let handle = hand_to_client(&handle, connection)?;
    let size = camera.size;
    write_told(connection, &Told::Texture { handle, size })?;
    Ok(camera)
}

/// Puts the handle into the process at the other end, and gives the number that it has there.
fn hand_to_client(handle: &OwnedHandle, connection: &File) -> Result<u64> {
    let (mut id, mut there) = (0, null_mut());
    unsafe {
        check(GetNamedPipeClientProcessId(
            connection.as_raw_handle(),
            &mut id,
        ))?;
        let process = OpenProcess(PROCESS_DUP_HANDLE, 0, id);
        if process.is_null() {
            return Err(io::Error::last_os_error().into());
        }
        let process = OwnedHandle::from_raw_handle(process);
        // If it was gone by then, its number could belong to another program.
        ensure!(is_there(connection), "nobody looks any more");
        check(DuplicateHandle(
            GetCurrentProcess(),
            handle.as_raw_handle(),
            process.as_raw_handle(),
            &mut there,
            0,
            0,
            DUPLICATE_SAME_ACCESS,
        ))?;
    }
    Ok(there as u64)
}

/// Whether the background process still looks. It has nothing to say here, and what nobody reads
/// would hide that it is gone. So it counts as gone if it says something.
fn is_there(connection: &File) -> bool {
    waiting(connection).is_ok_and(|count| count == 0)
}

/// What the helper needs from Windows. The one in the tests is not real, and makes up pictures.
trait System {
    /// What is in front, and which desktop gets the input.
    fn sight(&self) -> Sight;
    fn session(&self) -> Session;
    /// The graphics card of the main monitor, and how large that is.
    fn graphics(&self) -> Result<(Gpu, Size)>;
    /// Starts capturing, unless it has started already.
    fn start(&mut self, gpu: &Gpu) -> Result<()>;
    /// Waits for something new. What it gives is only there until `release` or `stop`.
    fn next(&mut self, size: Size, wait: Duration) -> Result<Option<Seen>>;
    fn release(&mut self) -> Result<()>;
    fn stop(&mut self);
}

/// Captures the screen, and hands over only the field.
struct Camera<S> {
    system: S,
    gpu: Gpu,
    size: Size,
    /// The background process can see everything that is in there, so only the field gets there.
    exchange: Exchange,
    has_turn: bool,
    /// Windows draws a moment later what has changed. So the screen may still show something else.
    may_be_old: bool,
    /// What the background process knows.
    pointer_visible: Option<bool>,
}

impl<S: System> Camera<S> {
    /// An error is the number of the check that has failed.
    fn new(mut system: S, connection: &File) -> Result<(Self, OwnedHandle), u8> {
        if system.sight().desk != Desk::SignIn {
            return Err(NO_FIELD);
        }
        let (gpu, size) = system.graphics().map_err(|_| NO_PICTURE)?;
        let (exchange, handle) = Exchange::new(&gpu, size).map_err(|_| NO_PICTURE)?;
        // It may not work yet right after the desktop has changed.
        let start = Instant::now();
        while system.sight().may_show() && system.start(&gpu).is_err() {
            if start.elapsed() > PATIENCE / 2 || !is_there(connection) {
                return Err(NO_PICTURE);
            }
            thread::sleep(LOOK);
        }
        let mut camera = Self {
            system,
            gpu,
            size,
            exchange,
            has_turn: false,
            may_be_old: false,
            pointer_visible: None,
        };
        // Something else can have been in front until now, and it may have been captured already.
        camera.stop();
        Ok((camera, handle))
    }

    /// Goes on until nobody looks any more, the field is gone, or capturing does not work.
    fn show(&mut self, connection: &mut File, is_over: &AtomicBool) -> Result<()> {
        let mut failing = None;
        while !is_over.load(SeqCst) && is_there(connection) {
            let sight = self.system.sight();
            if sight.desk != Desk::SignIn || self.system.session() != Session::Locked {
                break;
            }
            if !sight.may_show() {
                self.stop();
                failing = None;
                thread::sleep(LOOK);
            } else if mem::take(&mut self.may_be_old) {
                thread::sleep(LOOK);
            } else if !self.has_turn {
                self.has_turn = self.exchange.take(Turn::Helper, LOOK)?;
            } else if let Err(error) = self.pass_on(connection) {
                self.stop();
                if failing.get_or_insert_with(Instant::now).elapsed() > PATIENCE {
                    return Err(error);
                }
            } else {
                // Only a picture shows that it works. The turn is gone then.
                failing = failing.filter(|_| self.has_turn);
            }
        }
        Ok(())
    }

    /// Waits a moment for something new on the screen, and hands it over. This is the only place
    /// where a picture gets out.
    fn pass_on(&mut self, connection: &mut File) -> Result<()> {
        self.system.start(&self.gpu)?;
        let Some(seen) = self.system.next(self.size, LOOK)? else {
            return Ok(());
        };
        // It has been captured by now. If anything but the field may be on it, nobody gets it.
        if !self.system.sight().may_show() || self.system.session() != Session::Locked {
            self.stop();
            return Ok(());
        }
        if let Some(picture) = &seen.picture {
            let context = &self.gpu.context;
            unsafe { context.CopyResource(&self.exchange.texture, picture) };
            self.exchange.give(Turn::Viewer)?;
            self.has_turn = false;
        }
        self.system.release()?;

        if let Some(PointerImage { data, size, hot }) = seen.pointer {
            write_told(connection, &Told::Pointer { data, size, hot })?;
        }
        if let Some(is_visible) = seen.pointer_visible
            && self.pointer_visible != seen.pointer_visible
        {
            write_told(connection, &Told::PointerVisible(is_visible))?;
            self.pointer_visible = seen.pointer_visible;
        }
        Ok(())
    }

    /// The next picture is a new one then, even if nothing on the screen has changed.
    fn stop(&mut self) {
        self.system.stop();
        self.may_be_old = true;
    }
}

struct Windows {
    look: helper::Windows,
    /// Nothing while it does not capture.
    duplication: Option<IDXGIOutputDuplication>,
}

impl System for Windows {
    fn sight(&self) -> Sight {
        let desk = helper::desk_with_input().unwrap_or(Desk::Other);
        self.look.sight(desk)
    }

    fn session(&self) -> Session {
        session(self.look.session)
    }

    fn graphics(&self) -> Result<(Gpu, Size)> {
        let screens = input::desktop().screens;
        let main = screens.first().context("there is no screen")?;
        Ok((Gpu::for_screen(main)?, (main.w as u32, main.h as u32)))
    }

    fn start(&mut self, gpu: &Gpu) -> Result<()> {
        if self.duplication.is_none() {
            self.duplication = Some(duplicate(gpu)?);
        }
        Ok(())
    }

    fn next(&mut self, size: Size, wait: Duration) -> Result<Option<Seen>> {
        let duplication = self.duplication.as_ref().context("it has not started")?;
        let frame = wait_for_frame(duplication, wait)?;
        frame.map(|frame| frame.look(duplication, size)).transpose()
    }

    fn release(&mut self) -> Result<()> {
        let duplication = self.duplication.as_ref().context("it has not started")?;
        Ok(unsafe { duplication.ReleaseFrame() }?)
    }

    fn stop(&mut self) {
        self.duplication = None;
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::{
        super::{
            super::screen::{
                exchange::tests::{gpu, picture_of},
                tests::{SIZE, pattern, read, size_of_texture},
            },
            NOT_LOCKED, NOT_SYSTEM, OTHER_SESSION,
            helper::own_session_id,
            service::{instance, tests::OPEN},
            tests::{LONG, a_name, can_be_below, soon},
        },
        *,
    };
    use crate::lock::Program;
    use std::{
        collections::VecDeque,
        io::Read,
        os::windows::io::AsHandle,
        sync::{Arc, Mutex, MutexGuard},
        thread::JoinHandle,
    };
    use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;

    pub(in super::super) const FIELD: Sight = sight(Desk::SignIn, Some(Program::LogonUi));
    /// On the same desktop.
    pub(in super::super) const PROMPT: Sight = sight(Desk::SignIn, None);
    /// The end, and only one thing is different each time.
    const GONE: [(Sight, Session); 4] = [
        (FIELD, Session::Unlocked),
        (FIELD, Session::Unknown),
        (sight(Desk::User, Some(Program::LogonUi)), Session::Locked),
        (sight(Desk::Other, Some(Program::LogonUi)), Session::Locked),
    ];
    const SECOND: Duration = Duration::from_secs(1);
    const SOON: Duration = Duration::from_millis(200);

    const fn sight(desk: Desk, front: Option<Program>) -> Sight {
        let below = front;
        Sight { desk, front, below }
    }

    /// A lock screen that is not real. The test changes what is there while the helper looks.
    #[derive(Clone)]
    pub(in super::super) struct Pretended(Arc<Mutex<Screen>>);

    pub(in super::super) struct Screen {
        pub(in super::super) now: (Sight, Session),
        /// What it is as soon as the next picture has been captured.
        after_picture: Option<(Sight, Session)>,
        /// The field with this picture is back once the helper has looked at something else.
        back_with: Option<usize>,
        /// The number of the picture, see `pattern`.
        picture: usize,
        /// Windows draws the next one a moment later. That starts when the helper looks, as if
        /// everything had changed right before that.
        drawn_next: Option<usize>,
        looked: Option<Instant>,
        pictures: Vec<ID3D11Texture2D>,
        pub(in super::super) pointer: Option<PointerImage>,
        pointer_visible: bool,
        works: bool,
        /// Each start gives only this, and then it does not work.
        pub(in super::super) only_gives: Option<fn() -> Option<Seen>>,
        starts: u32,
        /// When it was told to start, whether that has worked or not.
        tries: Vec<Instant>,
        /// How often somebody has asked what is in front.
        looks: u32,
        is_capturing: bool,
        /// What waits for the helper. The first one is what was drawn when capturing has started.
        captured: VecDeque<usize>,
    }

    impl Pretended {
        pub(in super::super) fn new() -> Self {
            Self(Arc::new(Mutex::new(Screen {
                now: (FIELD, Session::Locked),
                after_picture: None,
                back_with: None,
                picture: 0,
                drawn_next: None,
                looked: None,
                pictures: Vec::new(),
                pointer: None,
                pointer_visible: true,
                works: true,
                only_gives: None,
                starts: 0,
                tries: Vec::new(),
                looks: 0,
                is_capturing: false,
                captured: VecDeque::new(),
            })))
        }

        pub(in super::super) fn screen(&self) -> MutexGuard<'_, Screen> {
            self.0.lock().unwrap()
        }

        pub(in super::super) fn show(&self, sight: Sight, picture: usize) {
            self.screen().show(sight, picture);
        }
    }

    impl Screen {
        /// This is in front right away, but the picture only changes a little later.
        fn show(&mut self, sight: Sight, picture: usize) {
            self.now.0 = sight;
            (self.drawn_next, self.looked) = (Some(picture), None);
        }

        /// The helper has taken everything. It is handed over right after that.
        pub(in super::super) fn is_taken(&self) -> bool {
            self.drawn_next.is_none() && self.captured.is_empty()
        }

        fn draw(&mut self) {
            if self.looked.is_some_and(|at| at.elapsed() > LOOK / 2)
                && let Some(picture) = self.drawn_next.take()
            {
                self.picture = picture;
                if self.is_capturing {
                    self.captured.push_back(picture);
                }
            }
        }
    }

    impl System for Pretended {
        fn sight(&self) -> Sight {
            let mut screen = self.screen();
            screen.looks += 1;
            screen.looked.get_or_insert_with(Instant::now);
            let seen = screen.now.0;
            if seen != FIELD
                && let Some(picture) = screen.back_with.take()
            {
                screen.show(FIELD, picture);
            }
            seen
        }

        fn session(&self) -> Session {
            self.screen().now.1
        }

        fn graphics(&self) -> Result<(Gpu, Size)> {
            let gpu = gpu().context("there is no graphics card")?;
            let pictures = (0..3).map(|number| picture_of(&gpu, &pattern(number)));
            self.screen().pictures = pictures.collect();
            Ok((gpu, SIZE))
        }

        fn start(&mut self, _: &Gpu) -> Result<()> {
            let mut screen = self.screen();
            if !screen.is_capturing {
                screen.tries.push(Instant::now());
            }
            ensure!(screen.works, "it does not work");
            if !screen.is_capturing {
                screen.draw();
                screen.is_capturing = true;
                screen.starts += 1;
                screen.captured = [screen.picture].into();
            }
            Ok(())
        }

        fn next(&mut self, size: Size, wait: Duration) -> Result<Option<Seen>> {
            assert_eq!(size, SIZE);
            let start = Instant::now();
            loop {
                let mut screen = self.screen();
                assert!(screen.is_capturing);
                ensure!(screen.works, "it does not work any more");
                if let Some(gives) = screen.only_gives {
                    ensure!(screen.captured.pop_front().is_some(), "it is lost");
                    return Ok(gives());
                }
                screen.draw();
                if let Some(picture) = screen.captured.pop_front() {
                    if let Some(after) = screen.after_picture.take() {
                        screen.now = after;
                    }
                    return Ok(Some(Seen {
                        pointer: screen.pointer.take(),
                        pointer_visible: Some(screen.pointer_visible),
                        picture: Some(screen.pictures[picture].clone()),
                    }));
                }
                drop(screen);
                if start.elapsed() >= wait {
                    return Ok(None);
                }
                thread::sleep(Duration::from_millis(1));
            }
        }

        fn release(&mut self) -> Result<()> {
            Ok(())
        }

        fn stop(&mut self) {
            self.screen().is_capturing = false;
        }
    }

    /// As long as nobody asks for it, the camera stays, and so does its end of the texture.
    type Helper<S> = JoinHandle<Result<Camera<S>>>;

    /// The background process.
    struct Viewer {
        pipe: File,
        gpu: Gpu,
    }

    /// `None` on a computer without a graphics card.
    fn connect<S: System + Send + 'static>(
        system: S,
        is_over: &'static AtomicBool,
    ) -> Option<(Helper<S>, Viewer)> {
        let gpu = gpu()?;
        let (mut connection, pipe) = connection();
        let helper = thread::spawn(move || {
            let mut camera = start(Ok(system), &mut connection)?;
            camera.show(&mut connection, is_over)?;
            Ok(camera)
        });
        Some((helper, Viewer { pipe, gpu }))
    }

    /// The end of the helper, and the other one.
    fn connection() -> (File, File) {
        let name = a_name();
        let pipe = instance(&name, OPEN, true).unwrap();
        let client = File::options().read(true).write(true).open(name).unwrap();
        (pipe, client)
    }

    static NEVER: AtomicBool = AtomicBool::new(false);

    /// All of what a helper does with this lock screen, for the tests of the other end.
    pub(in super::super) fn help(screen: Pretended, connection: File) {
        let _ = serve(Ok(screen), connection, &NEVER);
    }

    impl Viewer {
        fn read(&mut self, len: usize) -> Vec<u8> {
            soon(|| waiting(&self.pipe).unwrap() > 0);
            let mut data = vec![0; len];
            self.pipe.read_exact(&mut data).unwrap();
            data
        }

        fn told(&mut self) -> Told {
            let len = self.read(4).try_into().unwrap();
            let message = self.read(u32::from_le_bytes(len) as usize);
            postcard::from_bytes(&message).unwrap()
        }

        fn exchange(&mut self) -> Exchange {
            assert_eq!(self.read(1), [READY]);
            let Told::Texture { handle, size } = self.told() else {
                panic!("the texture has to come first");
            };
            let handle = unsafe { OwnedHandle::from_raw_handle(handle as usize as _) };
            let exchange = Exchange::open(&self.gpu, &handle).unwrap();
            assert_eq!(size_of_texture(&exchange.texture), size);
            exchange
        }

        /// The number of the next picture. Gives the turn back.
        fn picture(&self, exchange: &Exchange) -> Option<usize> {
            assert!(exchange.take(Turn::Viewer, LONG).unwrap());
            let number = number_of(&self.gpu, &exchange.texture);
            exchange.give(Turn::Helper).unwrap();
            number
        }
    }

    pub(in super::super) fn number_of(gpu: &Gpu, texture: &ID3D11Texture2D) -> Option<usize> {
        let seen = read(gpu, texture);
        (0..3).find(|number| pattern(*number) == seen)
    }

    /// How long it takes to end. A busy computer can make that longer, but not how often it still looks
    /// around.
    #[track_caller]
    pub(in super::super) fn until_the_end(
        screen: &Pretended,
        has_ended: impl Fn() -> bool,
    ) -> Duration {
        let (start, before) = (Instant::now(), screen.screen().looks);
        soon(has_ended);
        let took = start.elapsed();
        let looks = screen.screen().looks - before;
        assert!(looks < 5, "it goes on, and has looked {looks} times");
        took
    }

    /// It has tried again until this time was over, and only once more after that. The time starts
    /// before the second try.
    #[track_caller]
    fn assert_gave_up_after(limit: Duration, tries: &[Instant]) {
        assert!(tries.len() > 1, "it has not tried again");
        if let [_, second, .., last_but_one, _] = tries {
            let went_on = *last_but_one - *second;
            assert!(went_on <= limit, "it still went on after {went_on:?}");
        }
    }

    #[test]
    fn the_other_end_gets_pictures_and_the_pointer() {
        let screen = Pretended::new();
        // More than there is room for in the pipe.
        let (data, size, hot) = (vec![7; 64 * 64 * 4], (64, 64), (3, -4));
        let (image, shape) = (data.clone(), Told::Pointer { data, size, hot });
        screen.screen().pointer = Some(PointerImage {
            data: image,
            size,
            hot,
        });
        let Some((helper, mut viewer)) = connect(screen.clone(), &NEVER) else {
            return;
        };
        let exchange = viewer.exchange();
        assert_eq!(size_of_texture(&exchange.texture), SIZE);
        assert_eq!(viewer.picture(&exchange), Some(0));
        assert_eq!(viewer.told(), shape);
        assert_eq!(viewer.told(), Told::PointerVisible(true));

        let starts = screen.screen().starts;
        screen.show(FIELD, 1);
        assert_eq!(viewer.picture(&exchange), Some(1));
        // Nothing is told twice.
        screen.screen().pointer_visible = false;
        screen.show(FIELD, 2);
        assert_eq!(viewer.picture(&exchange), Some(2));
        assert_eq!(viewer.told(), Told::PointerVisible(false));
        assert_eq!(screen.screen().starts, starts);
        assert!(!helper.is_finished());
    }

    /// Not even to somebody who does not wait for their turn.
    #[test]
    fn nothing_is_handed_over_once_something_else_is_there() {
        for after in GONE.into_iter().chain([(PROMPT, Session::Locked)]) {
            let screen = Pretended::new();
            screen.screen().after_picture = Some(after);
            let Some((helper, mut viewer)) = connect(screen.clone(), &NEVER) else {
                return;
            };
            let exchange = viewer.exchange();
            soon(|| screen.screen().after_picture.is_none()); // It has been captured by then.
            let is_given = exchange.take(Turn::Viewer, SOON);
            assert!(!is_given.unwrap(), "{after:?}");
            soon(|| !screen.screen().is_capturing || helper.is_finished());
            drop(viewer);
            soon(|| helper.is_finished());
            let camera = helper.join().unwrap().unwrap();
            assert_eq!(number_of(&camera.gpu, &camera.exchange.texture), None);
            assert!(!exchange.take(Turn::Viewer, Duration::ZERO).unwrap());
        }
    }

    #[test]
    fn after_a_prompt_the_next_picture_is_a_new_one() {
        let screen = Pretended::new();
        let Some((_helper, mut viewer)) = connect(screen.clone(), &NEVER) else {
            return;
        };
        let exchange = viewer.exchange();
        assert_eq!(viewer.picture(&exchange), Some(0));
        let starts = screen.screen().starts;
        // It is on the screen for a moment before it is in front.
        {
            let mut screen = screen.screen();
            screen.show(FIELD, 1);
            screen.after_picture = Some((PROMPT, Session::Locked));
        }
        soon(|| screen.screen().now.0 == PROMPT);
        assert!(!exchange.take(Turn::Viewer, SOON).unwrap());
        soon(|| !screen.screen().is_capturing);
        // And for a moment after that, too.
        screen.show(FIELD, 2);
        assert_eq!(viewer.picture(&exchange), Some(2));
        assert_eq!(screen.screen().starts, starts + 1);
    }

    /// The helper has only seen it once, right after capturing it.
    #[test]
    fn a_prompt_that_is_gone_at_once_is_not_handed_over() {
        let screen = Pretended::new();
        let Some((_helper, mut viewer)) = connect(screen.clone(), &NEVER) else {
            return;
        };
        let exchange = viewer.exchange();
        assert_eq!(viewer.picture(&exchange), Some(0));
        let starts = screen.screen().starts;
        let prompt = (PROMPT, Session::Locked);
        {
            let mut screen = screen.screen();
            screen.show(FIELD, 1);
            (screen.after_picture, screen.back_with) = (Some(prompt), Some(2));
        }
        assert_eq!(viewer.picture(&exchange), Some(2));
        assert_eq!(screen.screen().starts, starts + 1);
    }

    /// Nothing on the screen changes in all this time.
    #[test]
    fn it_ends_when_nobody_looks_any_more() {
        if gpu().is_none() {
            return;
        }
        let takes = |gives_back_at: Option<Sight>| {
            let screen = Pretended::new();
            let (helper, mut viewer) = connect(screen.clone(), &NEVER).unwrap();
            let exchange = viewer.exchange();
            assert!(exchange.take(Turn::Viewer, LONG).unwrap());
            // Otherwise the other end still has the picture, and the helper waits for its turn.
            if let Some(sight) = gives_back_at {
                exchange.give(Turn::Helper).unwrap();
                screen.screen().now.0 = sight;
            }
            thread::sleep(SOON);
            assert!(!helper.is_finished());
            drop(viewer);
            until_the_end(&screen, || helper.is_finished())
        };
        for at in [None, Some(FIELD), Some(PROMPT)] {
            assert!(can_be_below(SOON, || takes(at)), "{at:?}");
        }
    }

    /// What nobody reads would also hide that the other end is gone.
    #[test]
    fn it_ends_when_somebody_tells_it_something() {
        if gpu().is_none() {
            return;
        }
        assert!(can_be_below(SOON, || {
            let screen = Pretended::new();
            let (helper, mut viewer) = connect(screen.clone(), &NEVER).unwrap();
            let exchange = viewer.exchange();
            assert!(exchange.take(Turn::Viewer, LONG).unwrap());
            thread::sleep(SOON); // It waits for its turn by then.
            assert!(!helper.is_finished());
            viewer.pipe.write_all(&[READY]).unwrap();
            until_the_end(&screen, || helper.is_finished())
        }));
    }

    #[test]
    fn it_ends_when_the_field_is_gone() {
        if gpu().is_none() {
            return;
        }
        let takes = |gone| {
            let screen = Pretended::new();
            let (helper, mut viewer) = connect(screen.clone(), &NEVER).unwrap();
            let exchange = viewer.exchange();
            assert_eq!(viewer.picture(&exchange), Some(0));
            screen.screen().now = gone;
            until_the_end(&screen, || helper.is_finished())
        };
        for gone in GONE {
            assert!(can_be_below(SOON, || takes(gone)), "{gone:?}");
        }
    }

    /// It waits for somebody to read what it says, and does not get to look at anything. So only
    /// `watch` can end it.
    #[test]
    fn a_viewer_that_does_not_read_cannot_keep_it() {
        static IS_OVER: AtomicBool = AtomicBool::new(false);
        let screen = Pretended::new();
        let (data, size, hot) = (vec![7; 64 * 64 * 4], (64, 64), (0, 0));
        screen.screen().pointer = Some(PointerImage { data, size, hot });
        let Some((helper, mut viewer)) = connect(screen.clone(), &IS_OVER) else {
            return;
        };
        let exchange = viewer.exchange();
        assert_eq!(viewer.picture(&exchange), Some(0));
        thread::sleep(SOON);
        screen.screen().now.1 = Session::Unlocked;
        thread::sleep(SOON);
        assert!(!helper.is_finished(), "it does not notice");
        // `watch` has seen that, and nobody watches any more.
        screen.screen().now.1 = Session::Locked;
        let hands = helper.as_handle().try_clone_to_owned().unwrap();
        helper::watch(|| false, &IS_OVER, &hands);
        soon(|| helper.is_finished());
    }

    #[test]
    fn capturing_may_fail_for_a_moment() {
        if gpu().is_none() {
            return;
        }
        let goes_on = |_| {
            let screen = Pretended::new();
            let (helper, mut viewer) = connect(screen.clone(), &NEVER).unwrap();
            let exchange = viewer.exchange();
            assert_eq!(viewer.picture(&exchange), Some(0));
            // Together, that is longer than it may fail at once.
            (0..2).all(|_| {
                let starts = screen.screen().starts;
                screen.screen().works = false;
                thread::sleep(PATIENCE * 2 / 3);
                screen.screen().works = true;
                soon(|| screen.screen().starts > starts || helper.is_finished());
                if helper.is_finished() {
                    return false;
                }
                assert_eq!(viewer.picture(&exchange), Some(0));
                true
            })
        };
        // On a busy computer, such a moment can be too long. But not every time.
        assert!((0..10).any(goes_on), "it does not start again");
    }

    #[test]
    fn it_ends_when_capturing_does_not_work_any_more() {
        let screen = Pretended::new();
        let Some((helper, mut viewer)) = connect(screen.clone(), &NEVER) else {
            return;
        };
        let exchange = viewer.exchange();
        assert_eq!(viewer.picture(&exchange), Some(0));
        let start = Instant::now();
        {
            let mut screen = screen.screen();
            (screen.works, screen.tries) = (false, Vec::new());
        }
        soon(|| helper.is_finished());
        assert!(start.elapsed() > PATIENCE * 2 / 3);
        assert_gave_up_after(PATIENCE, &screen.screen().tries);
        assert!(helper.join().unwrap().is_err());
    }

    /// The first frame often has no picture. After a change of the resolution, the next one fails.
    #[test]
    fn it_only_works_if_a_picture_comes() {
        for gives in [|| Some(Seen::default()), || None] {
            let screen = Pretended::new();
            let Some((helper, mut viewer)) = connect(screen.clone(), &NEVER) else {
                return;
            };
            let exchange = viewer.exchange();
            assert_eq!(viewer.picture(&exchange), Some(0));
            let start = Instant::now();
            {
                let mut screen = screen.screen();
                (screen.only_gives, screen.tries) = (Some(gives), Vec::new());
                screen.show(FIELD, 1);
            }
            soon(|| helper.is_finished());
            assert!(start.elapsed() > PATIENCE * 2 / 3);
            assert_gave_up_after(PATIENCE, &screen.screen().tries);
            assert!(helper.join().unwrap().is_err());
        }
    }

    /// Everything that comes from a helper with this lock screen, until it ends.
    fn all_from(system: Result<impl System, u8>) -> Vec<u8> {
        let (connection, mut client) = connection();
        assert!(serve(system, connection, &NEVER).is_err());
        let mut said = Vec::new();
        let _ = client.read_to_end(&mut said); // The end of a pipe can count as an error.
        said
    }

    #[test]
    fn it_tells_which_check_has_failed() {
        // Here, it never has the rights of the system.
        for session in [&own_session_id().unwrap().to_string(), "", "x"] {
            assert_eq!(all_from(prepare(session, &NEVER)), [NOT_SYSTEM]);
        }
        for failed in [OTHER_SESSION, NOT_LOCKED] {
            assert_eq!(all_from(Err::<Pretended, _>(failed)), [failed]);
        }
        for desk in [Desk::User, Desk::Other] {
            let screen = Pretended::new();
            screen.screen().now.0 = sight(desk, Some(Program::LogonUi));
            assert_eq!(all_from(Ok(screen.clone())), [NO_FIELD]);
            assert_eq!(screen.screen().starts, 0);
        }
        // The other end does not wait for longer than `PATIENCE`, and the graphics card has to start in
        // that time, too.
        let screen = Pretended::new();
        screen.screen().works = false;
        assert_eq!(all_from(Ok(screen.clone())), [NO_PICTURE]);
        assert_gave_up_after(PATIENCE / 2, &screen.screen().tries);
    }

    /// A prompt is not captured either, but the field may be there soon.
    #[test]
    fn it_waits_for_a_prompt_that_is_there_already() {
        let screen = Pretended::new();
        screen.screen().now.0 = PROMPT;
        let Some((_helper, mut viewer)) = connect(screen.clone(), &NEVER) else {
            return;
        };
        let exchange = viewer.exchange();
        assert!(!exchange.take(Turn::Viewer, SOON).unwrap());
        assert_eq!(screen.screen().starts, 0);
        screen.show(FIELD, 1);
        assert_eq!(viewer.picture(&exchange), Some(1));
    }

    /// The helper has only seen it when it started. Windows still shows it when the graphics card is
    /// ready.
    #[test]
    fn a_prompt_from_before_the_start_is_not_handed_over() {
        let screen = Pretended::new();
        {
            let mut screen = screen.screen();
            (screen.now.0, screen.picture, screen.back_with) = (PROMPT, 1, Some(2));
        }
        let Some((_helper, mut viewer)) = connect(screen.clone(), &NEVER) else {
            return;
        };
        let exchange = viewer.exchange();
        assert_eq!(viewer.picture(&exchange), Some(2));
    }

    /// Its number can belong to another program by then.
    #[test]
    fn who_has_left_gets_no_handle() {
        let Some(gpu) = gpu() else { return };
        let (_exchange, handle) = Exchange::new(&gpu, SIZE).unwrap();
        for said in [&[][..], &[READY]] {
            let (pipe, mut client) = connection();
            assert!(hand_to_client(&handle, &pipe).is_ok());
            client.write_all(said).unwrap();
            drop(client);
            assert!(hand_to_client(&handle, &pipe).is_err());
        }
    }

    /// The real thing, but it takes this desktop for the field.
    struct ThisDesktop(Windows);

    /// `helper::Windows` has no handle of a desktop as long as it does not follow the input.
    unsafe impl Send for ThisDesktop {}

    impl System for ThisDesktop {
        fn sight(&self) -> Sight {
            assert_ne!(self.0.sight(), FIELD);
            FIELD
        }

        fn session(&self) -> Session {
            Session::Locked
        }

        fn graphics(&self) -> Result<(Gpu, Size)> {
            self.0.graphics()
        }

        fn start(&mut self, gpu: &Gpu) -> Result<()> {
            self.0.start(gpu)
        }

        fn next(&mut self, size: Size, wait: Duration) -> Result<Option<Seen>> {
            self.0.next(size, wait)
        }

        fn release(&mut self) -> Result<()> {
            self.0.release()
        }

        fn stop(&mut self) {
            self.0.stop();
        }
    }

    /// The first picture has to come even if nothing on the screen changes. It stays in memory.
    #[test]
    #[ignore = "captures the screen"]
    fn a_real_screen_arrives_at_the_other_end() {
        crate::platform::init();
        for _ in 0..5 {
            let look = helper::Windows::new(own_session_id().unwrap()).unwrap();
            let duplication = None;
            let system = ThisDesktop(Windows { look, duplication });
            let (helper, mut viewer) = connect(system, &NEVER).unwrap();
            let (exchange, start) = (viewer.exchange(), Instant::now());
            while !exchange.take(Turn::Viewer, SOON / 10).unwrap() {
                assert!(start.elapsed() < SECOND, "no picture");
                if waiting(&viewer.pipe).unwrap() > 0 {
                    viewer.told();
                }
            }
            println!("the first picture came after {:?}", start.elapsed());
            let seen = read(&viewer.gpu, &exchange.texture);
            assert!(seen.iter().any(|color| *color != 0));
            drop(viewer);
            let start = Instant::now();
            soon(|| helper.is_finished());
            assert!(start.elapsed() < SOON);
        }
    }
}
