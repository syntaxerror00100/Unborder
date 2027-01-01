# The Picture of the Lock Screen: Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Whoever looks at a computer from another one also sees the field for the PIN while it is locked.

**Architecture:** The background process captures the clock by itself, as it does today. When Windows refuses because the field is there, `camera.rs` gets its pictures from a second helper with system rights, through a texture that both processes share. The helper reads nothing from its connection, and only captures the field. Nothing changes between the computers.

**Tech Stack:** Rust 1.89 (edition 2024), `windows` 0.62 for graphics, `windows-sys` 0.61 for the rest, `postcard`, Inno Setup 6. No new dependencies.

**Spec:** `specs/2026-12-29-lock-screen-design.md`, section "The picture". The next release is 1.0.0, decided by the user on 2026-12-29. It has everything since 0.3.0, and is only released after the user has tested it. The installers for the tests are called 0.5.0, so that the laptop is still offered the real 1.0.0 afterwards.

## Global Constraints

- `rust-version` stays `1.89`. `cargo clippy --all-targets` and `cargo fmt --check` report nothing.
- `VERSION` in `src/proto.rs` stays 2, and nothing in `src/proto.rs` changes. The other computer may have 0.3.0.
- The helper for the picture reads nothing from its connection. It hands over a picture only if, asked right before that, the session is locked for certain, the desktop `Winlogon` gets the input, and `LogonUI.exe` from the Windows folder is in front.
- Pictures and what is typed never get into a log, a file or an error message.
- If the service is missing, stopped or too old, or Unborder has no administrator rights, capturing and what the other computer is told are as in 0.4.0.
- While the computer is not locked, capturing takes the same way as today, and the system is asked nothing more for each picture.
- Nothing outside `src/platform` calls the operating system.
- Libraries for graphics are only loaded through `src/platform/windows/screen/libraries.rs`, because the helper has the rights of the system.
- Comments and visible text are short, plain sentences like those around them. `docs/` is the public website.
- Tests must not show anything on the desktop of whoever runs them, press keys, move the pointer, lock the computer or touch services. What needs administrator rights is `#[ignore]`, and only the user runs it.

## Review Focus

1. The field opens while the laptop's screen is pinned on the other computer: the pinned screen must not disappear, and the pointer must stay on it. (Task 3)
2. The computer is unlocked, or a permission prompt appears, between capturing a picture and handing it over: nobody gets that picture. (Task 1)
3. Nothing moves on the field for a minute, and then somebody starts to look: there must be a picture at once. (Task 2)
4. The laptop turns its display off while it is locked: the other computer must not show an old picture for hours, and moving the pointer there brings it back. (Task 3)
5. Two other computers look at the locked one at the same time: both get pictures, and there is one helper. (Task 2)

## Files

| File | Responsibility |
| --- | --- |
| `src/lock.rs` | `Sight::may_show`: what may be handed over |
| `src/platform/windows/screen/exchange.rs` (new) | A texture that two processes use in turn |
| `src/platform/windows/lock/camera.rs` (new) | The helper for the picture |
| `src/platform/windows/lock/picture.rs` (new) | The other end, in the background process |
| `src/platform/windows/lock/service.rs`, `mod.rs` | The second pipe, and starting that helper |
| `src/platform/windows/screen/camera.rs` | Gets its pictures from Windows or from the helper |
| `src/screen.rs` | `Outage`: what the other computer hears while there is no picture |
| `src/platform/windows/screen/source.rs`, `power.rs`, `input.rs` | Uses that. Goes dark with the display |
| `src/router.rs` | How long typing is left out after a pinned screen has disappeared |
| `src/config.rs` | Settings that cannot be read are never replaced |
| `installer/unborder.iss` | No administrator rights from a folder that everybody can change |

The throwaway program in `spike/src/` (not in git) has working code for sharing a texture (`graphics.rs`), giving a handle to another process (`look.rs`) and opening it (`view.rs`). It may be read and taken over where it fits. It is much longer than needed here.

---

### Task 1: The helper for the picture

**Files:**
- Create: `src/platform/windows/screen/exchange.rs`, `src/platform/windows/lock/camera.rs`
- Modify: `src/lock.rs`, `src/platform/windows/lock/{mod,service,helper}.rs`, `src/platform/windows/screen/{mod,gpu,camera}.rs`
- Test: in the same files

**Interfaces:**
- Consumes: `Server`, `Helper`, `System` (service), `Desktop`, `program_of`, `is_system`, `own_session_id`, `watch` (helper), `Gpu::for_screen`, `wait_for_frame`, `pointer_image`
- Produces:

```rust
// src/lock.rs
impl Sight { pub fn may_show(self) -> bool } // only the field: `SignIn`, and `LogonUi` in front

// screen/exchange.rs
pub enum Turn { Helper = 0, Viewer = 1 }
pub struct Exchange { pub texture: ID3D11Texture2D, /* its mutex */ }
impl Exchange {
    /// It is the helper's turn first. The handle has no name, so only who gets it can open it.
    pub fn new(gpu: &Gpu, size: Size) -> Result<(Self, OwnedHandle)>;
    pub fn open(gpu: &Gpu, handle: &OwnedHandle) -> Result<Self>;
    /// False if it is still the turn of the other one after this time. An error if that one is gone.
    pub fn take(&self, turn: Turn, wait: Duration) -> Result<bool>;
    pub fn give(&self, to: Turn) -> Result<()>;
}

// lock/mod.rs
pub const PICTURE_PIPE: &str = r"\\.\pipe\Unborder lock picture";
pub const NO_FIELD: u8 = 8;   // "the field for the PIN is not there"
pub const NO_PICTURE: u8 = 9; // "it cannot capture the screen"
/// What the helper says after `READY`: four bytes for the length, and then this with `postcard`.
pub enum Told {
    /// Comes once, before the first picture. The handle belongs to the background process already.
    Texture { handle: u64, size: Size },
    Pointer { data: Vec<u8>, size: Size, hot: (i32, i32) },
    PointerVisible(bool),
}

// lock/camera.rs
pub const ARGUMENT: &str = "--camera"; // the session comes after it, as for `--helper`
```

How it works:

- The service has two `Server`s, one for each pipe, each with a helper of its own. If either cannot go on, the service ends. Stopping it ends both helpers.
- The helper starts on `winsta0\winlogon` and never changes its desktop. It checks what the other helper checks (system rights, own session, locked), then that `Winlogon` gets the input, and answers with one byte as that one does. `watch` ends it if it hangs after unlocking.
- It finds the process at the other end with `GetNamedPipeClientProcessId`, and puts the handle of the texture into it with `DuplicateHandle`. It asks afterwards whether the connection is still there, because the number could belong to somebody else by then.
- It holds the texture while it waits for a picture. When one has come, it copies it, checks `may_show`, the desktop and the lock, and only then gives the turn away. If a check fails, it keeps the turn, stops capturing, and starts again once `may_show` is true, so that the next picture is a new one.
- It ends when the connection does (it looks at least every 50 ms), when another desktop gets the input, when it is not locked for certain, or when capturing does not work for two seconds.
- `AcquireSync` in the `windows` crate says that all is well when the time is over or the other process is gone. Call it through the vtable, as `spike/src/graphics.rs` does.
- Rotated screens are refused as in `Camera::start`.

- [ ] **Step 1: Write the failing tests**
  - `src/lock.rs`, `only_the_field_may_be_shown`: `may_show` is true for `{ desk: SignIn, front: Some(LogonUi), below: anything }`, and false for all other combinations of `Desk` and `Option<Program>`.
  - `exchange.rs`, `whose_turn_it_is_is_told_correctly`: with two `Gpu`s in one process, `take(Viewer, 20 ms)` is `Ok(false)` first, `take(Helper, 20 ms)` is `Ok(true)`, and after `give(Viewer)` the other way round. A made-up picture that was copied in at one end reads the same at the other end.
  - `exchange.rs`, `it_is_an_error_if_the_other_one_is_gone`: the helper's end is dropped while it has the turn, together with its device. `take(Viewer, 1 s)` is an error.
  - `camera.rs` with a pretended Windows, which makes up pictures and says what is in front:
    - `the_other_end_gets_pictures_and_the_pointer`: `READY`, `Told::Texture` with the right size, a picture, `Told::Pointer`, `Told::PointerVisible`.
    - `nothing_is_handed_over_once_something_else_is_there`: after the picture was captured and before it is given, the pretended Windows says each of these in turn: unlocked, unknown, another desktop, no program in front. `take(Viewer, 300 ms)` is `Ok(false)` each time.
    - `after_a_prompt_the_next_picture_is_a_new_one`: something else is in front for a moment. Capturing was started again, and what was captured before that never arrives.
    - `it_ends_when_nobody_looks_any_more`: the client is closed. It ends within 200 ms, also if nothing on the screen changes.
    - `it_tells_which_check_has_failed`: `NOT_SYSTEM`, `OTHER_SESSION`, `NOT_LOCKED`, `NO_FIELD` and `NO_PICTURE`.
  - `service.rs`, `the_two_helpers_do_not_get_in_each_others_way`: two servers. A connection to one leaves the helper of the other alone, and stopping ends both.
- [ ] **Step 2: Run them.** `cargo test --lib lock:: && cargo test --lib exchange` Expected: they do not compile, or FAIL.
- [ ] **Step 3: Implement it.** `libraries.rs` stays the only way to the graphics libraries. `tests/libraries.rs` must still pass for `unborder-lock.exe`.
- [ ] **Step 4: Run everything**, with clippy and fmt. Expected: PASS and no output.
- [ ] **Step 5: Commit** `Let the service capture the field for the PIN`

### Task 2: The other end

**Files:**
- Create: `src/platform/windows/lock/picture.rs`
- Modify: `src/platform/windows/lock/{mod,client}.rs`, `src/platform/windows/screen/camera.rs`
- Test: in the same files

**Interfaces:**
- Consumes: everything that Task 1 produces; `Pipe`, `process_of`, `explain` and the check of the owner in `client.rs`
- Produces:

```rust
// lock/mod.rs
/// Whether the field for the PIN can be shown: this program has administrator rights, and the service runs.
pub fn can_show() -> bool;

// lock/picture.rs
pub struct Picture { /* private */ }
pub enum News { Nothing, Changed, Pointer(PointerImage), PointerVisible(bool) }
impl Picture {
    /// `size` is how large the monitor is. Takes two seconds at most.
    pub fn open(gpu: &Gpu, size: Size) -> Result<Self>;
    /// Waits for something new. A picture has been copied to `into` by then.
    pub fn next(&self, wait: Duration, into: &ID3D11Texture2D) -> Result<News>;
}
```

How it works:

- `Camera::start` tries `DuplicateOutput` first, always. Only if that says `E_ACCESSDENIED` and `lock::own_session()` is `Locked`, it tries `Picture::open`. If that fails, the error is the one from `DuplicateOutput`, so that `source.rs` does what it does today.
- `State::duplication` becomes one of the two ways to get pictures. Whoever watches does so for all others, as today, so two computers share one helper. When nobody looks any more, the connection is closed.
- An error of `Picture::next` is `lost()` for the camera: everything is made again, and that starts with `DuplicateOutput`.
- The owner of the pipe is checked twice, exactly as in `Watch::connect`. Both use the same function.
- The pipe does not wait (`PIPE_NOWAIT`). A message can come in pieces, so they are collected. More than 2 MB, a second `Texture`, or anything that is not a `Told` is an error. The texture must have the size of the monitor and the format `DXGI_FORMAT_B8G8R8A8_UNORM`.
- `next` waits with `Exchange::take`, for at most 20 ms at a time, and looks at the pipe in between.
- The log says `the lock screen can be shown on other devices`, or `the lock screen cannot be shown on other devices: <why>`, each different text once for each lock. That the field is not there (`NO_FIELD`) or that the computer was unlocked meanwhile is not a reason for a line.

- [ ] **Step 1: Write the failing tests**, with a helper from Task 1 on a pretended Windows in another thread:
  - `pictures_arrive_in_the_texture_of_the_camera`: a made-up picture is the same afterwards.
  - `a_picture_from_before_is_there_at_once`: `Picture::open`, and the helper has had its picture for a second already. `next(1 s)` gives `Changed`.
  - `nothing_new_takes_as_long_as_it_should`: `next(100 ms)` gives `Nothing` after 80 to 300 ms.
  - `the_end_of_the_helper_is_noticed`: `next(5 s)` is an error within 500 ms, whether the helper has the turn or not.
  - `messages_come_in_pieces`: a pointer of 128 by 128 pixels, more than fits in the pipe, arrives whole.
  - `rubbish_is_refused`: too long, not a `Told`, a second texture, a texture of another size.
  - `a_pipe_of_another_program_is_not_used`: nothing is read from it, and no handle is opened.
  - `two_who_look_share_one_helper` in `camera.rs`: two `Capture`s of the same `Gpu` both get the picture, and the pretended service has started one helper. When both are dropped, it ends.
  - `each_reason_is_logged_once_for_each_lock`.
- [ ] **Step 2: Run them.** `cargo test --lib picture && cargo test --lib camera` Expected: FAIL.
- [ ] **Step 3: Implement it.** So that tests can do without the lock screen, `Camera` gets what decides between the two ways from outside, like the `System` traits in `lock/`.
- [ ] **Step 4: Run everything**, with clippy and fmt, and `cargo test --lib screen -- --ignored captured several this_screen moving` for the way without the helper. These keep pictures in memory and show nothing. Expected: PASS and no output.
- [ ] **Step 5: Commit** `Show the field for the PIN to other devices`

### Task 3: Without a gap, and dark with the display

**Files:**
- Modify: `src/screen.rs`, `src/platform/windows/screen/source.rs`, `src/platform/windows/power.rs`, `src/platform/windows/input.rs`
- Test: in the same files

**Interfaces:**
- Consumes: `lock::can_show`, `lock::own_session`, `lock::HANDS` through `input::inject`
- Produces:

```rust
// src/screen.rs
/// The screen cannot be captured. Decides what the other device hears about that, and when to try again.
#[derive(Default)]
pub struct Outage { /* private */ }
pub struct Failure {
    /// `Interrupted` or `Failed`
    pub item: Item,
    /// The session is locked, or that is not known.
    pub is_locked: bool,
    /// The session is locked for certain, and the lock screen can be shown.
    pub can_return: bool,
}
impl Outage {
    /// There is a picture again.
    pub fn end(&mut self);
    /// What to send now, in this order, and how long to wait before the next try.
    pub fn failed(&mut self, failure: Failure, now: Instant) -> (Vec<Item>, Duration);
}
```

How it works:

- `Outage` takes over what `Shared::run` decides today with `told`, `failing` and `told_locked`: a new item is sent once; `Interrupted` is sent a second time as soon as `is_locked`; it tries again after 500 ms, and after 3 s once ten seconds have passed.
- New: while `can_return` and less than two seconds have passed since the first failure, nothing is sent, and it tries again after 50 ms. After that, everything is as today.
- `lock::can_show` is only asked if capturing has failed and the session is locked.
- An encoder that works is kept when only the desktop has changed (`DXGI_ERROR_ACCESS_LOST` while locked), because making a new one takes long. If the next try fails with anything but `E_ACCESSDENIED`, all is made again, as today.
- `Studio::play` looks before each picture whether the display is off. Only if it is, it asks whether the session is locked. If both are true, it sends one black picture and no more. When the display is on again, it sends the latest picture first, complete, whether or not a new one has come.
- `Video::Play` with the same `visit` as before does not call `power::show_to_other` while the session is locked. With a new one it does.
- `input::nudge` goes the way of `inject` while the session is locked: two times `Input::Move`, by one pixel and back.

- [ ] **Step 1: Write the failing tests**
  - `src/screen.rs`:
    - `an_outage_is_told_as_before`: without `can_return`, the items and waits are those of today, for a failure that lasts 12 s, that changes from `Interrupted` to `Failed`, and that is locked from the first or from the third try.
    - `the_other_device_does_not_notice_the_field_opening`: `can_return`, failures at 0, 50 and 100 ms, then `end`. Nothing was sent.
    - `it_is_told_after_two_seconds`: `can_return` all the time. Nothing until 1.9 s, `Interrupted` twice at 2 s, and then nothing more.
    - `a_lock_that_is_noticed_late_does_not_hide_a_pinned_screen`: the first failure is not locked, and sends `Interrupted`. The next ones have `can_return`, and send nothing before two seconds.
    - `each_outage_starts_over`: after `end`, two new seconds.
  - `source.rs`, with a pretended display and session:
    - `a_dark_display_is_shown_as_black_once`, and `it_is_back_with_the_display`: the first picture after that is complete, and is the latest one, although nothing new was captured.
    - `asking_again_does_not_keep_a_locked_display_on`: the same visit while locked does not, a new visit does, and the same visit while not locked does.
- [ ] **Step 2: Run them.** `cargo test --lib screen` Expected: FAIL.
- [ ] **Step 3: Implement it.**
- [ ] **Step 4: Measure** how long a new `Studio` takes on this computer, and how long one that is kept takes to send its first picture, and write both into the report. If all steps from the field opening to the first picture take more than a second together, say so.
- [ ] **Step 5: Run everything**, with clippy and fmt, and the ignored tests from Task 2. Expected: PASS and no output.
- [ ] **Step 6: Commit** `Keep showing the screen while it changes to the lock screen`

### Task 4: Typing after a pinned screen has disappeared

**Files:**
- Modify: `src/router.rs`
- Test: in `src/router.rs`

**Interfaces:** nothing new outside.

How it works: when `release` takes the pointer home from a pinned screen (`on_pinned`), whatever the reason, typing is left out until the mouse is used, as today, or until nothing has been typed for 30 seconds. That time starts when the screen disappears, also if nothing was typed before. Everywhere else it stays two seconds.

- [ ] **Step 1: Write the failing test** `a_pin_does_not_end_up_here_after_a_pinned_screen_is_gone`: a click opens the field, and nothing was typed for a minute. The pinned screen disappears. Three seconds later a digit is typed: `SWALLOW`, down and up. 29 seconds after that one, the next: `SWALLOW`. 31 seconds after that: `PASS`. In a second run, moving the mouse by 27 pixels or a click is enough at once. Change `what_is_typed_when_a_screen_disappears_does_not_go_elsewhere` only where the pause of a pinned screen is meant.
- [ ] **Step 2: Run it.** `cargo test --lib router` Expected: FAIL.
- [ ] **Step 3: Implement it.**
- [ ] **Step 4: Run everything**, with clippy and fmt. Expected: PASS and no output.
- [ ] **Step 5: Commit** `Wait longer before typing goes here after a pinned screen is gone`

### Task 5: Settings that cannot be read are never lost

Not about the picture. The user wants this fixed in the same release.

**Files:**
- Modify: `src/config.rs`
- Test: in `src/config.rs`

**Interfaces:** `Config::load` keeps its signature.

How it works: today `Config::load` takes every error of reading `config.json` for a first start. It makes a new identity without connected computers, and saves over the file.

- Only `ErrorKind::NotFound` means a first start.
- After any other error it tries again every 100 ms, for three seconds. Then it fails with the context `reading the settings`, and changes nothing. `main.rs` already shows such an error to the user.
- A damaged file is set aside as `config.damaged.json`, as today. If that does not work, it fails in the same way, and does not save over the file.
- If the file has a key, but this user cannot open it (`platform::unprotect`), a new identity is made as today. Before that, the file is copied to `config.damaged.json`, because it still has the names of the connected computers. The log says so. An empty key is a first start and copies nothing.

- [ ] **Step 1: Write the failing tests**
  - `settings_that_cannot_be_read_are_not_replaced`: another handle has the file open without sharing (`share_mode(0)`) all the time. `load` fails after 2.5 to 6 s, and the file has the same bytes as before.
  - `settings_that_can_be_read_a_moment_later_are_kept`: the same handle is closed after 500 ms. `load` gives the same identity and the connected computer.
  - `a_damaged_file_that_cannot_be_set_aside_is_not_replaced`: `config.damaged.json` is a folder that is not empty.
  - `the_file_is_kept_if_its_key_cannot_be_opened`: the key is changed to other hexadecimal digits. A new identity without connected computers, and `config.damaged.json` has the bytes from before.
  - `a_first_start_sets_nothing_aside`.
- [ ] **Step 2: Run them.** `cargo test --lib config` Expected: FAIL.
- [ ] **Step 3: Implement it.**
- [ ] **Step 4: Run everything**, with clippy and fmt. Expected: PASS and no output.
- [ ] **Step 5: Commit** `Never replace settings that cannot be read`

### Task 6: No administrator rights from a folder that everybody can change

Not about the picture. The user wants this fixed in the same release.

**Files:**
- Modify: `installer/unborder.iss`

**Interfaces:** uses `IsBelowProgramFolder`, which is there already for the service.

How it works: `/DIR=` can put Unborder into a folder where every program can replace it. The task that starts it at sign-in then gives administrator rights to whatever is there.

- `CreateSignInTask` sets `RunLevel` to 1 only if the task `administrator` is selected and `{app}\unborder.exe` is below the folder for programs of Windows.
- If it is selected, but the program is elsewhere, Unborder still starts at sign-in, with normal rights. One message says why, in place of the one about the service: `Unborder is installed, but connected devices cannot control programs that run as administrator or use the lock screen. Other programs could change Unborder in this folder.` It is suppressible, like the others. The part about the lock screen is only there if that was chosen, too.
- Nothing changes for an installation in the usual folder.

- [ ] **Step 1: Implement it.** There are no automatic tests for the installer. Compile a copy of the script with the output in the scratchpad (`ISCC.exe /O<folder>`), never with `/O-`: that deletes the finished installer. Expected: it compiles without warnings.
- [ ] **Step 2: Write into the report**, as a table, what happens for each combination of the folder (usual, another one) and the two options: the run level, whether there is a service, and which message appears. Read it from the code, line by line.
- [ ] **Step 3: Run everything**, with clippy and fmt. Expected: PASS and no output.
- [ ] **Step 4: Commit** `Give administrator rights only where nobody else can change the program`

### Task 7: Describe it, and the installer for the test

**Files:**
- Modify: `README.md`, `DESIGN.md`, `docs/index.html`, `Cargo.toml`, `Cargo.lock`, `installer/unborder.iss` (only if a text there is wrong now)

The texts are for people who have 0.3.0 and get 1.0.0. The numbers 0.3.1, 0.4.0 and 0.5.0 were never published, so no text for users mentions them, also where it does today. Only `Cargo.toml` says 0.5.0 until the release.

- [ ] **Step 1: README.** "Use the lock screen": the lock screen is shown where the laptop's screen is shown, if the laptop has 1.0.0. A pinned screen stays, and goes dark together with the laptop's display. Moving the pointer there turns it on again. Under "Limits": permission prompts are still not shown. Whoever may see the laptop's screen also sees its lock screen, with the name of the user and notifications. What the two lines in the log mean. What happens with settings that cannot be read (Task 5), if the README says anything about that file.
- [ ] **Step 2: DESIGN.md.** "The lock screen": the second helper, why it only captures the field, why it reads nothing, and the three checks before each picture. "Showing screens" and "Pinned screens": what happens in the first two seconds, the black picture, `Play` while locked, and the 30 seconds. Why settings that cannot be read are not replaced, and why another folder gets no administrator rights.
- [ ] **Step 3: Website.** The sentence that the lock screen is not shown is wrong now. Version 1.0.0, and the size of the installer.
- [ ] **Step 4: Run everything**, with clippy and fmt, `cargo build --release`, and `ISCC.exe installer\unborder.iss`. Expected: PASS and no output. Commit `Describe the picture of the lock screen`
- [ ] **Step 5: The user tests it** on two computers: the field shown after Space, Enter and a click, with a pinned screen and without; unlocking; a wrong PIN; locking with Windows + L; leaving it locked until the display is off, and coming back; the log. The results go into `specs/unlock-test-results.md`.
