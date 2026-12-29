# Keyboard and Mouse on the Lock Screen: Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Use the keyboard and mouse of another computer on the lock screen of this one.

**Architecture:** On the locked computer, `inject` hands input to a helper instead of `SendInput`. A small service with system rights starts that helper in the session of the user. All rules are plain logic in `src/lock.rs`. Nothing changes between the computers.

**Tech Stack:** Rust 1.89 (edition 2024), `windows-sys` 0.61, `postcard`, Inno Setup 6. No new dependencies.

**Spec:** `specs/2026-12-29-lock-screen-design.md`. This plan is its first part, version 0.4.0. The picture gets a plan of its own.

## Global Constraints

- `rust-version` stays `1.89`. `cargo clippy --all-targets` and `cargo fmt --check` report nothing.
- `VERSION` in `src/proto.rs` stays 2, and nothing in `src/proto.rs` changes.
- What is typed never gets into a log, a file, an error message, a command line or `Debug` output of the new code.
- Nothing outside `src/platform` calls the operating system. `src/bin/unborder-lock.rs` only calls the library.
- If the system does not say for certain whether the session is locked, the background process keeps the state it had, and the helper presses nothing.
- Letting go goes where the press went. If the press was left out or went to the helper, letting go never reaches the desktop. Only Shift, Ctrl, Alt, Windows and buttons that the helper still holds down may be let go of there, when it ends.
- While the computer is not locked, input takes the same way as today, and the system is asked nothing.
- Comments and visible text are short, plain sentences like those around them. `docs/` is the public website.
- Tests must not show anything on the desktop of whoever runs them, press keys, lock the computer or touch services. What needs administrator rights is `#[ignore]`, and only the user runs it.

## Review Focus

1. The PIN is accepted without Enter, and Enter still comes: it must not press anything on the desktop. (Task 1)
2. Windows + L comes from the other computer: the Windows key must not stay down after unlocking. (Task 1)
3. The last digit of the PIN is let go of after Windows has unlocked: no program on the desktop may see which key it was. (Task 1)
4. The service is stopped or being updated, and another program has made the pipe: it must get nothing. (Task 2)
5. Windows does not know whether the session is locked, for example in a remote session: Unborder must work as before. (Task 1)

## Files

| File | Responsibility |
| --- | --- |
| `src/lock.rs` (new) | Where input goes (background process), and what is pressed (helper). No system calls. |
| `src/platform/windows/lock/mod.rs` (new) | What both sides share: names, `session`, reading and writing messages |
| `src/platform/windows/lock/client.rs` (new) | The background process: connects while the computer is locked |
| `src/platform/windows/lock/service.rs` (new) | The service: the pipe, starting the helper |
| `src/platform/windows/lock/helper.rs` (new) | The helper: follows the desktop, presses |
| `src/bin/unborder-lock.rs` (new) | Calls the service or the helper |
| `src/platform/windows/input.rs` | `inject` goes through `lock::Hands` |
| `src/platform/windows/power.rs` | Stays awake while locked |
| `installer/unborder.iss` | The option and the service |

The throwaway program in `spike/src/` (not in git) has working code for the service, the helper, the pipe and following the desktop. It may be read and taken over where it fits. It is much longer than needed here.

---

### Task 1: The rules

**Files:**
- Create: `src/lock.rs`
- Modify: `src/lib.rs`
- Test: in `src/lock.rs`

**Interfaces:**
- Consumes: `proto::{Input, Key, Button}`
- Produces:

```rust
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Session { Locked, Unlocked, Unknown }

/// Where input from other devices goes. In the background process.
pub struct Hands { /* private */ }
impl Hands {
    pub const fn new() -> Self; // not locked
    /// `session` is asked at most once for each input, and only from locking until the user has rested.
    pub fn put(&mut self, input: Input, session: impl FnOnce() -> Session, now: Instant, here: impl Fn(Input));
    pub fn set_session(&mut self, session: Session, now: Instant, here: impl Fn(Input));
    /// `None` if the helper is gone.
    pub fn set_helper(&mut self, helper: Option<Sender<Input>>);
}

/// What the helper sees. `None` for a program that is neither of the two, or not in the Windows folder.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Program { LogonUi, LockApp }
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Desk { User, SignIn, Other } // `Default`, `Winlogon`
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Sight { pub desk: Desk, pub front: Option<Program>, pub below: Option<Program> }

/// `Tap` is down and up in one step. No `Debug`, because it could tell what is typed.
#[derive(Clone, Copy, PartialEq)]
pub enum Act { Do(Input), Tap(Key), Skip }
/// What opens the field for the PIN.
pub const SPACE: Key = Key { vk: 0x20, scan: 0x39, extended: false };

/// What the helper has pressed.
#[derive(Default)]
pub struct Fingers { /* private */ }
impl Fingers {
    pub fn act(&mut self, input: Input, sight: impl FnOnce() -> Sight, is_locked: impl FnOnce() -> bool) -> Act;
    /// The modifiers and buttons that are still down, as input that lets go of them.
    pub fn let_go(&mut self) -> Vec<Input>;
}
```

- [ ] **Step 1: Write the failing tests.** For `Hands`, with a channel as the helper and a list for `here`:

```rust
fn everything_is_pressed_here_while_unlocked()
fn it_asks_nothing_while_unlocked()              // `session` panics: key, button, wheel, move, letting go: here
fn a_lock_sends_everything_to_the_helper()       // session Locked: key, button, wheel, move, and letting go: helper gets them, here nothing
fn without_a_helper_nothing_is_pressed()         // Locked, set_helper(None) or its receiver dropped: key, button, wheel and letting go of them nowhere; move: here
fn the_rest_of_a_pin_goes_nowhere()              // Locked; then session says Unlocked at t: keys at t, t+1.9 s, t+3.8 s nowhere, key at t+5.9 s here
fn it_starts_when_the_helper_is_gone_first()     // Locked, set_helper(None), then keys while session still says Locked, then Unlocked: nothing of it here
fn clicks_end_it_after_a_second()                // unlocked at t: click and wheel at t+0.9 s nowhere; click at t+1.1 s here, and a key right after it here
fn moving_does_not_end_it()                      // unlocked at t, moves at t+1.5 s here, key at t+1.6 s nowhere
fn the_last_digit_comes_up_unseen()              // 5 down to the helper; helper gone; session Unlocked; 5 let go: nowhere. The same if 5 was left out
fn windows_and_l_do_not_stay_down()              // Win and L down while Unlocked, then Locked. Both let go with a helper: it gets both. Without one: nothing yet,
                                                 // and the next helper gets both. If none comes: here when unlocked. Let go only after unlocking: here
fn a_new_helper_knows_nothing_of_the_old_one()   // A down to the first helper; second helper; A let go: nowhere
fn an_unknown_session_changes_nothing()          // Locked + Unknown: helper. Just unlocked + Unknown: nowhere
fn a_late_answer_does_no_harm()                  // set_session(Locked), session still says Unlocked for one key, then Locked: that key nowhere, the next one to the helper
```

For `Fingers`:

```rust
fn the_field_gets_every_key()                    // SignIn + front LogonUi: 0x31 => Tap(it), again while held => Tap; Shift, Ctrl, Alt and Windows (generic, left, right) => Do
fn the_clock_only_gets_a_space()                 // User + front LockApp: 0x31 => Tap(SPACE); Shift, Ctrl, Alt and Windows => Skip
fn a_key_that_opened_the_field_does_not_repeat() // Tap(SPACE), then the same key down again with LogonUi in front: Skip; let go; down again: Tap(it)
fn nothing_else_gets_anything()                  // SignIn + None, User + None, Other + LogonUi, SignIn + LockApp, User + LogonUi: key, button, wheel => Skip
fn a_click_needs_the_right_window_below()        // front LogonUi, below None => Skip; both LogonUi => Do; the same with LockApp on User. Wheel, too
fn letting_go_follows_the_key()                  // Shift or a button that is down => Do; tapped, opened the field or skipped => Skip; never seen here, so pressed before the lock => Do
fn nothing_is_pressed_unless_it_is_locked()      // is_locked false: key, button, wheel, move => Skip; letting go of a Shift or button that is down => Do
fn the_lock_is_checked_last()                    // `sight` sets a flag that `is_locked` asserts
fn it_lets_go_of_everything()                    // Shift and left button down, Ctrl down and let go, A tapped: let_go() gives Shift and the button, then nothing
```

- [ ] **Step 2: Run them.** `cargo test --lib lock::` Expected: FAIL.
- [ ] **Step 3: Implement.** `Hands` has three states: unlocked, locked, and resting with the time of unlocking and of the last key. While locked or resting, `session` is asked for everything but moves, before deciding, and can lead from resting back to locked. It remembers which keys and buttons are down on the desktop, which are down at the current helper, and which it still has to let go of. Letting go of something it has not seen go down does nothing while locked or resting.
- [ ] **Step 4: Run them, then everything.** Expected: PASS.
- [ ] **Step 5: Commit** `Decide where input goes while the computer is locked`

---

### Task 2: The background process

**Files:**
- Create: `src/platform/windows/lock/mod.rs`, `src/platform/windows/lock/client.rs`
- Modify: `src/platform/windows/input.rs`, `src/platform/windows/shell.rs`, `src/platform/windows/power.rs` (`is_unlocked` uses `session`), `src/platform/windows/mod.rs`, `Cargo.toml` (`Win32_System_Pipes`, `Win32_System_Services`)
- Test: in `client.rs`, `mod.rs`

**Interfaces:**
- Consumes: Task 1
- Produces:

```rust
// lock/mod.rs
pub const PIPE: &str = r"\\.\pipe\Unborder lock input";
pub const SERVICE: &str = "UnborderLock";
pub fn session(id: u32) -> Session;      // `Locked` only if it is the one at the screen
pub fn own_session() -> Session;         // The same, but without asking who is at the screen
/// The helper sends this one byte when it can press keys. Nothing else ever comes back.
pub const READY: u8 = 1;
/// One byte for the length, then `postcard`.
pub fn write_input(to: &mut impl Write, input: Input) -> io::Result<()>;
pub fn read_input(from: &mut impl Read) -> Result<Input>;
// lock/client.rs
/// The computer was locked. Connects, and tries again as long as it is locked.
pub fn locked();
pub fn unlocked();
```

- [ ] **Step 1: Write the failing tests:**

```rust
fn inputs_survive_the_way()              // every kind of Input; read_input fails for a length of 0, for more than 64, and for rubbish
fn a_pipe_of_another_program_gets_nothing() // a pipe with a test name in this process, expected process = own id + 1: the client fails, and
                                         // the pipe has received no byte
fn the_right_pipe_gets_the_input()       // expected process = own id: no helper before READY; then input arrives in order
fn a_closed_pipe_is_noticed()            // the server closes after READY while nothing is sent: no helper within a second
```

- [ ] **Step 2: Run them.** `cargo test --lib lock` Expected: FAIL.
- [ ] **Step 3: Implement the client.** One thread while the computer is locked: open `PIPE` with `SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION`; compare `GetNamedPipeServerProcessId` with `dwProcessId` from `QueryServiceStatusEx` for `SERVICE`; wait up to 5 seconds for `READY`; then `set_helper(Some(sender))` and write what comes from the channel. Every 100 ms without input, `PeekNamedPipe` tells whether the pipe is still open. A blocking read would hold up writing on the same handle. If anything fails: `set_helper(None)`, and again after 1 second, five times, and then every 30 seconds. `unlocked()` ends it. If the system says `Unlocked`, that only counts as the same from the sixth try on, because it can come late right after locking. If there is no such service (`ERROR_SERVICE_DOES_NOT_EXIST`), it does not try again and logs nothing. It logs once for each lock that the lock screen can be used, or why not, and nothing about input.
- [ ] **Step 4: Connect it.** `input.rs` has `static HANDS: Mutex<Hands>`; what `inject` does today becomes `press`, which the helper uses, too. `tap(key: Key)` next to it sends down and up in one `SendInput`. `nudge` stays as it is. In `shell.rs`, `WTS_SESSION_LOCK` calls `lock::locked()` after `handler.locked()`; `WTS_CONSOLE_CONNECT` does so after `rehook()` if `own_session()` is `Locked`; `WTS_SESSION_UNLOCK` calls `lock::unlocked()`. Calling `locked()` twice changes nothing. Both tell `HANDS` first, with `set_session`: `set_helper` alone does not lock it. `run` calls `lock::locked()` at the start if the session is `Locked`.
- [ ] **Step 5: Run everything.** Expected: PASS.
- [ ] **Step 6: Commit** `Hand input to the service while the computer is locked`

---

### Task 3: The service and the helper

**Files:**
- Create: `src/platform/windows/lock/service.rs`, `src/platform/windows/lock/helper.rs`, `src/bin/unborder-lock.rs`
- Modify: `src/platform/windows/lock/mod.rs`, `Cargo.toml` (`default-run = "unborder"`, `Win32_System_JobObjects`, `Win32_System_StationsAndDesktops`), `build.rs` if the second program needs something else
- Test: in both files, `tests/administrator.rs`

**Interfaces:**
- Consumes: `Fingers`, `Sight`, `session`, `read_input`, `press`, `tap`, `PIPE`, `SERVICE`
- Produces: `pub fn run_lock_program() -> Result<()>` in `platform`. Without arguments it is the service, with `--helper <session>` the helper. `src/bin/unborder-lock.rs` has `#![windows_subsystem = "windows"]`, calls `platform::init()` like `main.rs`, and ends with exit code 1 on an error.

- [ ] **Step 1: Write the failing tests:**

```rust
// helper.rs
fn only_the_programs_of_windows_count()  // %SystemRoot%\System32\LogonUI.exe => LogonUi; %SystemRoot%\SystemApps\X\LockApp.exe => LockApp;
                                         // C:\Users\x\LogonUI.exe, %SystemRoot%\Temp\LockApp.exe, consent.exe => None. Upper and lower case are the same
fn it_ends_when_the_connection_does()    // the loop with a pretended pipe and pretended `press`: Shift down, then the end: Shift is let go of
// service.rs
fn only_the_session_at_the_screen_is_served() // pure: may_serve(client: u32, at_screen: u32, state: Session): only if equal and Locked
// tests/administrator.rs, ignored like the others there
fn programs_with_normal_rights_cannot_use_the_lock_screen() // the pipe under a test name, opened inside with_normal_rights: access denied
```

- [ ] **Step 2: Run the ones that need no rights.** Expected: FAIL.
- [ ] **Step 3: Implement the service.** It takes `SERVICE_CONTROL_STOP`. The pipe: security `D:P(A;;GA;;;SY)(A;;GA;;;BA)`, both directions, `PIPE_REJECT_REMOTE_CLIENTS`, the first instance with `FILE_FLAG_FIRST_PIPE_INSTANCE`, two instances, so that the next one can connect while a helper runs. If it cannot have the first instance, it ends with an error. After each connection: `GetNamedPipeClientSessionId`, `may_serve`, end the helper from before, start the next one with `CreateProcessAsUserW`: a copy of its own token with `TokenSessionId` set, `lpDesktop` `winsta0\winlogon`, the connection as standard input and the only inherited handle, and a job with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`. The service never reads from the connection.
- [ ] **Step 4: Implement the helper.** It refuses to run unless it is the system in that session. It sends `READY`. One thread reads input, moves to the desktop that gets the input (`OpenInputDesktop`, `SetThreadDesktop`) if that has changed, asks `Fingers` and presses. `below` is `GetAncestor(WindowFromPoint(..), GA_ROOT)` at the pointer. A second thread looks every 50 ms whether the session is still locked and at the screen. If not, or if the connection ends, it lets go of everything and ends the process. It writes no log.
- [ ] **Step 5: Run everything.** Expected: PASS. `cargo build --release` makes `unborder.exe` and `unborder-lock.exe`. Both contain the manifest from `assets/` with `loadFrom`, and every library that `unborder-lock.exe` is linked to and that Windows does not always take from its own folder (`KnownDLLs`) is in it. `unborder-lock.exe --helper 1` with normal rights ends with an error and presses nothing.
- [ ] **Step 6: Commit** `Add the service that uses the lock screen`

---

### Task 4: Stay awake while locked

**Files:**
- Modify: `src/platform/windows/power.rs`, `src/platform/windows/lock/client.rs`
- Test: in `power.rs`

**Interfaces:**
- Produces: `pub(super) fn stay_reachable(is_wanted: impl Fn() -> bool + Send + 'static)`

- [ ] **Step 1: Write the failing test** for `fn is_reachable(locked_for: Duration, is_wanted: bool, is_plugged_in: bool) -> bool`: true at 0 h and 3 h 59 min when wanted and plugged in; false at 4 h, on battery, and when not wanted.
- [ ] **Step 2: Run it.** `cargo test --lib power::` Expected: FAIL.
- [ ] **Step 3: Implement.** A thread asks for `ES_CONTINUOUS | ES_SYSTEM_REQUIRED`, without `ES_DISPLAY_REQUIRED`, so that the screen turns off. There is never more than one such thread. It looks every 30 seconds, takes the request back on battery and makes it again when plugged in (`GetSystemPowerStatus`), and ends after four hours or when it is not wanted. The client starts it when the first helper of a lock is there; it is wanted while the computer is locked.
- [ ] **Step 4: Run everything.** Expected: PASS.
- [ ] **Step 5: Commit** `Stay awake while locked, so that others can unlock it`

---

### Task 5: The installer

**Files:**
- Modify: `installer/unborder.iss`

**Interfaces:**
- Consumes: `SERVICE`, `unborder-lock.exe`

- [ ] **Step 1: Add the task** `lockscreen`, unchecked: `Let connected devices use the lock screen`. It can only be chosen while `administrator` is, and is cleared with it.
- [ ] **Step 2: Install and remove the service.** `PrepareToInstall` stops and deletes `UnborderLock` and ends `unborder-lock.exe`, always. With the task: the program is installed, and `sc.exe create UnborderLock binPath= "\"{app}\unborder-lock.exe\"" start= auto obj= LocalSystem DisplayName= "Unborder Lock Screen"`, a description, and start, before Unborder itself starts. Without it: no service, and an earlier `unborder-lock.exe` is deleted. The uninstaller stops and deletes the service. If creating it fails, the installer says so and goes on. Keep `DisableDirPage=yes`: the program runs with system rights, so only administrators may be able to change its folder.
- [ ] **Step 3: Build it.** `cargo build --release`, then `ISCC.exe installer\unborder.iss`. Expected: `Successful compile`. Do not run the result.
- [ ] **Step 4: Commit** `Let the installer turn on the lock screen`

---

### Task 6: Documentation, version and the real test

**Files:**
- Modify: `README.md`, `DESIGN.md`, `docs/index.html`, `Cargo.toml`, `Cargo.lock`, `specs/unlock-test-results.md`

- [ ] **Step 1: README.** A section `Use the lock screen`: both options in the installer of the computer that is locked, only that one needs 0.4.0, press a key and then type the PIN, it stays awake for up to four hours when plugged in. Every limit from the spec. Change what `Limits` says about the lock screen today.
- [ ] **Step 2: DESIGN.** `lock.rs`, `platform/windows/lock/` and `unborder-lock.exe` in the table, and a section `The lock screen` with the reasons from the spec.
- [ ] **Step 3: Website.** The sentence about the lock screen, and version 0.4.0. Set it in `Cargo.toml` and build once for `Cargo.lock`.
- [ ] **Step 4: Run everything**, with clippy and fmt. Expected: PASS and no output. Commit `Describe the lock screen and set the version to 0.4.0`.
- [ ] **Step 5: Ask the user** for the administrator tests, for the installer with the option on, off, and uninstalled (`sc.exe qc UnborderLock`), and for the list under `Testing` in the spec on two real computers. Write the results into `specs/unlock-test-results.md`. No release before the permission prompts have been tested on a computer that has them on.
