# Unlock Card Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Unlock a locked computer by typing its PIN on a card that Unborder shows on the computer in use.

**Architecture:** A new kind of connection tells the other devices whether this one is locked and carries complete attempts. The router sends keys to a card instead of to a locked device, and the card collects them until Enter. On the locked computer, a small service with system rights starts a helper on the desktop of the lock screen, which types them there.

**Tech Stack:** Rust 1.89 (edition 2024), `windows-sys` 0.61, `postcard`, Inno Setup 6. No new dependencies.

**Spec:** `specs/2026-12-24-unlock-card-design.md`

## Global Constraints

- `docs/` is the public website. Plans, results and designs go to `specs/`.
- `rust-version` stays `1.89`. `cargo clippy --all-targets` and `cargo fmt --check` report nothing.
- `VERSION` in `src/proto.rs` stays 2. Devices with 0.3.x keep working in every other way.
- What is typed never gets into a log, a file, `Debug` output, a command line, or the `View` for the window.
- At most 256 keys in an attempt. At most three attempts in a row that do not work. A minute without a key, or leaving, forgets what was typed.
- Nothing outside `src/platform` calls the operating system.
- Comments and user-visible text are short, plain sentences like those around them.
- Tests must not show anything on the desktop of whoever runs them, or type there.
- The release is 0.4.0.

## Review Focus

1. The lock screen is unlocked by hand or by face while somebody types on the card: the rest must not land in a window there. (Task 3)
2. Enter is held down, or pressed with nothing typed: that must not use up an attempt. (Task 2)
3. Caps Lock is on at one of the two computers: the characters are still those the user meant. (Tasks 2 and 6)
4. The service is not there, and a program with normal rights has opened a pipe with its name: it must not get the PIN. (Task 6)
5. Two computers try to unlock the same one at once: one attempt at a time, and the second does not count as a wrong one. (Task 5)

## Before starting

- `tests/administrator.rs` has passed in an administrator terminal and 0.3.1 is committed. Task 6 relies on `guard.rs` and `rights.rs` from there.
- Work on a new branch `unlock-card` from that commit.

## Files

| File | Responsibility |
| --- | --- |
| `src/card.rs` (new) | What the card says and what was typed on it. Pure logic, no system calls. |
| `src/proto.rs` | `Purpose::Lock`, `Lock`, `LockState`, `Readiness`, `Attempt` |
| `src/router.rs` | When keys go to a card, and when they do nothing |
| `src/engine/lock.rs` (new) | The lock connection, attempts, where cards are |
| `src/platform/windows/card.rs` (new) | Draws cards |
| `src/platform/windows/unlock.rs` (new) | Talks to the service |
| `src/bin/unborder-unlock.rs` (new) | The service and its helper |
| `src/platform/windows/power.rs` | Stays awake while locked |
| `installer/unborder.iss` | The option, the service |

---

### Task 1: The test that is thrown away

Needs the user at the computer. **Do not start Task 6 before its results are in.** Tasks 2 to 5 do not depend on it.

**Files:**
- Create: `spike/` (its own Cargo project, listed in `.git/info/exclude`, never committed)
- Create: `specs/unlock-test-results.md`

**Interfaces:**
- Produces, in the results file, the values for Task 6: `OPEN_KEY` (virtual key that opens the field), `OPEN_WAIT` (milliseconds until it is ready), `AFTER_WRONG` (keys to press before the next attempt), and an answer to each of the nine questions in the spec.

- [ ] **Step 1: Write the program.** `spike.exe run <number>` asks for that many attempts in the terminal, without showing them. It keeps them in memory and hands them to a service through a pipe that only administrators can open. The service is named `UnborderSpike`, runs once as LocalSystem, and is removed at the end. It waits until the console session is locked and starts itself in that session on `winsta0\winlogon` with `CreateProcessAsUserW`. That process gets the attempts through its standard input and types each with `SendInput`. `result.txt` gets the name of the input desktop, what `SendInput` returned, the class and process of the window in front, and whether the session was unlocked within five seconds. It never gets what was typed.
- [ ] **Step 2: Ask the user to run it with 0 attempts** in an administrator terminal, and to lock the computer. Expected: `result.txt` names the desktop `Winlogon`, and `sc.exe query UnborderSpike` says afterwards that there is no such service.
- [ ] **Step 3: Ask the user to run it with 2 attempts**, first a wrong PIN and then the right one. The user types them there and does not tell them to anybody. Repeat it for each question in the spec that can be tested on that computer. Questions about Windows 10 need a second one; if there is none, write "not tested".
- [ ] **Step 4: Write `specs/unlock-test-results.md`** with one line for each question and the values above. Look up the consequence in the table of the spec. If it says that the approach ends, stop here and tell the user.
- [ ] **Step 5: Delete `spike/`** and commit the results file.

---

### Task 2: The card

**Files:**
- Create: `src/card.rs`
- Modify: `src/proto.rs` (add `Readiness`, `Attempt`), `src/lib.rs`
- Test: in `src/card.rs`

**Interfaces:**
- Consumes: `proto::Key`
- Produces:

```rust
// proto.rs
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub enum Readiness { Ready, TooMany, NotOffered }
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub enum Attempt { Unlocked, Failed, TooMany, Busy }

// card.rs
pub const MAX_KEYS: usize = 256;
pub const FORGET_AFTER: Duration = Duration::from_secs(60);

#[derive(Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Stroke { pub key: Key, pub shift: bool, pub alt_gr: bool, pub caps: bool }

/// Overwritten when it is dropped. `Debug` prints `Keys`, and nothing about them.
#[derive(PartialEq, Serialize, Deserialize)]
pub struct Keys(Vec<Stroke>);
impl Keys { pub fn strokes(&self) -> &[Stroke]; pub fn is_valid(&self) -> bool /* 1..=MAX_KEYS */ }

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Says { Type { dots: usize, has_failed: bool, caps: bool }, Trying, TooMany, NotOffered }

pub struct Card { /* private */ }
impl Card {
    pub fn new(readiness: Readiness) -> Self;
    pub fn set_readiness(&mut self, readiness: Readiness);
    /// Caps Lock of this computer, when the pointer gets there.
    pub fn arrive(&mut self, caps: bool);
    /// Nothing that was typed is left.
    pub fn leave(&mut self);
    /// The attempt, if this was Enter.
    pub fn key(&mut self, key: Key, down: bool, now: Instant) -> Option<Keys>;
    pub fn answered(&mut self, attempt: Attempt);
    /// Forgets what is too old. True if that has changed anything.
    pub fn expire(&mut self, now: Instant) -> bool;
    pub fn says(&self) -> Says;
}
```

- [ ] **Step 1: Write the failing tests**, with a helper `press(card, vk)` that sends down and up, and `vks(&keys) -> Vec<u16>`:

```rust
fn enter_sends_everything_at_once()       // 1 2 3 4: None each time, dots 4. Enter: vks == [0x31, 0x32, 0x33, 0x34], says Trying
fn enter_alone_is_no_attempt()            // Enter on an empty card: None, still Type { dots: 0, .. }
fn holding_enter_is_one_attempt()         // 1, Enter down three times: one Some. answered(Failed), Enter down again: None
fn nothing_is_typed_during_an_attempt()   // after Enter: 5 gives None, answered(Failed) => dots 0, has_failed true
fn backspace_and_escape_take_back()       // 1 2 3 Backspace => dots 2, vks after Enter == [0x31, 0x32]; Esc => dots 0
fn shift_alt_gr_and_caps_lock_are_part_of_it() // Shift+A => shift; right Alt+E => alt_gr; arrive(true), A => caps; Caps Lock pressed => caps false again
fn shortcuts_are_not_typed()              // Ctrl+V and Alt+F4 add no dots; F5, Tab and the arrows neither
fn the_number_pad_counts()                // VK 0x61 0x62 => dots 2
fn there_is_a_limit()                     // 300 keys => dots 256
fn it_is_forgotten_after_a_minute()       // key at t; expire(t + 59 s) false; expire(t + 60 s) true, dots 0
fn leaving_forgets()                      // 1 2, leave(), arrive(false) => dots 0, has_failed false
fn only_a_card_that_is_ready_takes_keys() // TooMany and NotOffered: 1 and Enter give None; says TooMany / NotOffered
fn answers_change_what_it_says()          // TooMany => says TooMany; Busy => Type { has_failed: true, .. }
fn debug_does_not_tell()                  // format!("{keys:?}") == "Keys"
```

- [ ] **Step 2: Run them.** `cargo test --lib card::` Expected: FAIL.
- [ ] **Step 3: Implement.** The list has room for `MAX_KEYS` from the start, so that growing leaves no copies behind. Overwriting uses `ptr::write_volatile`. A typed key is one that is not a modifier, Enter, Backspace, Esc, Tab, an arrow or F1 to F24, and that is not pressed together with Ctrl or Alt, except for AltGr (right Alt, which Windows reports together with left Ctrl).
- [ ] **Step 4: Run them.** Expected: PASS. Then the whole suite.
- [ ] **Step 5: Commit** `Add the card that a PIN is typed on`

---

### Task 3: The router sends keys to the card

**Files:**
- Modify: `src/router.rs`
- Test: in `src/router.rs`, with the `Rig` that is there

**Interfaces:**
- Consumes: `Card`, `Keys`, `Says`, `Readiness`, `Attempt`
- Produces:

```rust
impl Router {
    /// `None` if it is not locked, or not known to be.
    pub fn set_lock(&mut self, id: DeviceId, readiness: Option<Readiness>);
    pub fn answered(&mut self, id: DeviceId, attempt: Attempt); // Unlocked is the same as set_lock(id, None)
    /// What Enter has completed since the last call.
    pub fn take_attempt(&mut self) -> Option<(DeviceId, Keys)>;
    pub fn set_caps(&mut self, is_on: bool);
    pub fn expire_cards(&mut self, now: Instant) -> bool;
    /// All devices that are locked, and whether the pointer is there.
    pub fn cards(&self) -> Vec<(DeviceId, Says, bool)>;
    /// Where the pointer has left this device.
    pub fn left_at(&self) -> Point;
}
```

- [ ] **Step 1: Write the failing tests:**

```rust
fn keys_go_to_the_card_of_a_locked_device()
    // B locked and Ready, pointer on B: 1, Enter => both swallowed, drain(&b) has no Input::Key,
    // take_attempt() == Some((B, _)) once, then None
fn clicks_do_nothing_on_a_locked_device()        // button and wheel: SWALLOW, nothing sent
fn the_pointer_leaves_a_locked_device_as_usual() // back over the edge: focus None, and dots are 0 when it returns
fn shortcuts_work_on_the_card()                  // Ctrl+Alt+Shift+Home: focus None. Ctrl+Alt+Shift+L: lock_all
fn the_rest_of_a_pin_goes_nowhere()
    // type 1 2, set_lock(B, None), then 3, 4 and Enter: SWALLOW, nothing sent to B, focus still B
fn typing_works_again_after_a_pause_or_with_the_mouse()
    // as above, then a click: the next key is sent. Again, with moves that add up to more than SHAKE. Again, with
    // `typed` more than PAUSE ago
fn a_key_that_was_pressed_on_the_card_is_not_released_there() // 1 down, set_lock(B, None), 1 up: nothing sent
fn a_lock_that_is_not_known_any_more_is_the_same()            // set_lock(B, None) without an attempt: same rule
fn keys_are_sent_as_before_without_a_lock()
```

- [ ] **Step 2: Run them.** `cargo test --lib router::` Expected: the new ones FAIL.
- [ ] **Step 3: Implement.** A new field `hushed: Option<Point>` adds up the movement since the card went away, and is cleared by more than `SHAKE`, a button, the wheel, or a key after `PAUSE`. It is set when a card goes away while the pointer is there. Keys for the card and hushed keys go into `held_between`, which `on_press` already keeps from the other device, and `on_shortcut` looks at that set, too. `go_to`, `come_home` and `remove_peer` call `Card::leave` or drop the card.
- [ ] **Step 4: Run them.** Expected: PASS, and all router tests from before.
- [ ] **Step 5: Commit** `Type on the card while a device is locked`

---

### Task 4: Say that a computer is locked

This is useful by itself: the card appears with "Unlock it there."

**Files:**
- Create: `src/engine/lock.rs`, `src/platform/windows/card.rs`
- Modify: `src/proto.rs`, `src/engine.rs`, `src/engine/screen.rs` (`redial_videos`), `src/engine/view.rs`, `src/ipc.rs`, `src/ui/desk.rs`, `src/platform/mod.rs`, `src/platform/windows/shell.rs`, `src/platform/windows/power.rs`, `src/main.rs`
- Modify, because `Engine::start` changes: `tests/common/mod.rs`, `tests/two_devices.rs`, `tests/administrator.rs`
- Test: `tests/lock.rs` (new), `src/proto.rs`, `src/platform/windows/card.rs`

**Interfaces:**
- Consumes: Task 3
- Produces:

```rust
// proto.rs
Purpose::Lock { session: u64 }   // the last one, number 4
#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub enum Lock { State(Option<Readiness>), Try(Keys), Result(Attempt) }

// engine.rs. Replaces the `guard` parameter of `Engine::start`.
#[derive(Clone, Default)]
pub struct Powers {
    pub guard: Option<Arc<dyn Guard>>,
    pub unlocker: Option<Arc<dyn Unlocker>>,
    /// Shows exactly these cards. Nothing in tests, which must not show any.
    pub show_cards: Option<Arc<dyn Fn(Vec<CardLook>) + Send + Sync>>,
}
pub fn start(dir: &Path, desktop: Desktop, powers: Powers) -> Result<Arc<Self>>;

// card.rs
pub trait Unlocker: Send + Sync {
    fn readiness(&self) -> Readiness;
    /// Waits for the result, for ten seconds at most.
    fn unlock(&self, keys: Keys) -> Attempt;
}
#[derive(Clone, Debug, PartialEq)]
pub struct CardLook { pub name: String, pub says: Says, pub is_here: bool, pub monitor: Screen, pub fills_it: bool }
impl CardLook { pub fn text(&self) -> (String, String) } // title and body

// platform::Handler
fn unlocked(&self);
// platform
pub fn show_cards(cards: Vec<CardLook>);
pub fn is_caps_lock_on() -> bool;
// ipc::DeviceView
pub is_locked: bool,
```

- [ ] **Step 1: Write the failing tests.** In `proto.rs`, extend `older_versions_understand_everything_but_video` with number 4. In `card.rs`, the exact text:

| `says`, `is_here` | Title | Body |
| --- | --- | --- |
| `Type`, true | `{name} is locked` | `Type its PIN or password.` and with `caps`, a second line `Caps Lock is on.` |
| `Type { has_failed }`, true | same | `That did not work. Try again.` |
| `Type`, false | same | `Move the pointer here to unlock it.` |
| `Trying` | same | `Unlocking…` |
| `TooMany` | same | `Unlock it there this time.` |
| `NotOffered` | same | `Unlock it there. To do it from here, run the installer there again and turn that on.` |

  With both `has_failed` and `caps`, the body has both lines, `That did not work. Try again.` first. Under the dots, a card that takes keys shows `Enter to unlock`.

  In `tests/lock.rs`, with two devices and a `show_cards` that records:

```rust
fn a_locked_device_says_so()       // b.engine.locked(): a's view has is_locked, b.engine.unlocked(): not any more
fn the_card_is_there_while_the_pointer_is() // pointer to b by Handler::input: one CardLook NotOffered; back: none
fn a_device_that_connects_while_locked_says_so()
fn older_versions_have_no_card()   // a peer from `common::introduce` that refuses Purpose::Lock: online, is_locked false,
                                   // and Msg::Input still arrives there
fn a_removed_device_has_no_card()
```

- [ ] **Step 2: Run them.** `cargo test --lib card:: && cargo test --lib proto:: && cargo test --test lock` Expected: FAIL.
- [ ] **Step 3: Implement the connection.** `Peer` gets `lock: Option<LockLink { id, queue, stream }>` and `lock_dial`, closed wherever `video` is. The part of `redial_videos` that decides what is due and notes the result moves to functions that both kinds use. `Engine` has `is_locked: AtomicBool`, first set from `power::is_unlocked()`, which becomes `pub`. `locked` and `unlocked` send `Lock::State` to all, with the readiness of the unlocker or `NotOffered`.
- [ ] **Step 4: Implement the card window.** One thread, one window for each card, styles as in `viewer.rs` (`WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE`, `WM_MOUSEACTIVATE` gives `MA_NOACTIVATE`), drawn with GDI at the scale of the monitor. `fills_it` covers the monitor with a plain background. The monitor is the one from `pins::monitor_for`, or else the one that `left_at` is on. `main.rs` passes `platform::show_cards`.
- [ ] **Step 5: Implement the text in the window.** In `desk.rs`, `Locked, {:.1} ms away` instead of `Connected, {:.1} ms away`.
- [ ] **Step 6: Run everything.** Expected: PASS. Then look at each of the six texts once in a real window, light and dark, at 100% and 150%.
- [ ] **Step 7: Commit** `Say when a computer is locked`

---

### Task 5: Attempts between two computers

**Files:**
- Modify: `src/engine/lock.rs`, `src/engine.rs` (`Handler::input`), `src/secure.rs`
- Test: `tests/lock.rs`, `src/secure.rs`

**Interfaces:**
- Consumes: `Unlocker`, `Router::take_attempt`, `Router::answered`
- Produces: `secure::Sender::wipe(&mut self)` and `secure::Receiver::wipe(&mut self)`, which overwrite `plain`

- [ ] **Step 1: Write the failing tests**, with a `Pretended` unlocker that has a PIN, counts calls and can be made to wait:

```rust
fn the_right_pin_unlocks()               // type it on a: b's unlocker gets those keys, card gone, is_locked false
fn a_wrong_pin_can_be_tried_again()      // Type { dots: 0, has_failed: true }, then the right one works
fn too_many_attempts_are_told_to_everybody() // third Failed => readiness TooMany: a and a second device c both say TooMany
fn one_attempt_at_a_time()               // a and c try while the unlocker waits: one call, the other gets Busy
fn attempts_need_a_locked_device()       // a peer from the test sends Try while b is not locked: unlocker not called
fn attempts_of_a_removed_device_do_nothing()
fn invalid_attempts_close_the_connection() // 0 and 257 keys
fn nothing_typed_is_left_in_the_link()   // secure.rs: after wipe, plain is all zeros
```

- [ ] **Step 2: Run them.** `cargo test --test lock` Expected: FAIL.
- [ ] **Step 3: Implement.** `Handler::input` calls `take_attempt` after `handle` and queues `Lock::Try`. The receiving side checks `is_valid`, `is_locked` and that the device is paired, then calls the unlocker on a thread of its own named `unlock`, guarded by an `AtomicBool`. After the result it sends `Lock::Result` to the one that asked, and `Lock::State` to all if the readiness has changed. Both threads of the lock connection call `wipe` after every message. `maintain` calls `expire_cards`.
- [ ] **Step 4: Run everything.** Expected: PASS.
- [ ] **Step 5: Commit** `Send attempts to unlock to the computer that is locked`

---

### Task 6: The service

Needs the results of Task 1.

**Files:**
- Create: `src/bin/unborder-unlock.rs`, `src/platform/windows/unlock.rs`
- Modify: `src/platform/windows/mod.rs`, `src/main.rs`, `Cargo.toml` (`default-run = "unborder"`, `Win32_System_Services`, `Win32_System_Pipes`, `Win32_NetworkManagement_NetManagement`)
- Test: in `src/platform/windows/unlock.rs`, `tests/administrator.rs`

**Interfaces:**
- Consumes: `Keys`, `Readiness`, `Attempt`, `OPEN_KEY`, `OPEN_WAIT`, `AFTER_WRONG`
- Produces:

```rust
// platform/windows/unlock.rs
pub const PIPE: &str = r"\\.\pipe\Unborder unlock";
pub const SERVICE: &str = "UnborderUnlock";
#[derive(Serialize, Deserialize)] pub enum Ask { Readiness, Unlock(Keys) }
#[derive(Serialize, Deserialize)] pub enum Answer { Readiness(Readiness), Attempt(Attempt) }
/// Nothing if this program does not run as administrator.
pub fn unlocker() -> Option<Arc<dyn Unlocker>>;
/// How many attempts in a row are allowed. 0 for the policy means that it has no limit. If the
/// result is 0, the service says `NotOffered`.
pub fn allowed_attempts(policy: u32) -> u32;
/// What to press and release, in order. `caps` is the Caps Lock of the lock screen.
pub fn presses(keys: &Keys, caps: bool) -> Vec<(Key, bool)>;
```

- [ ] **Step 1: Write the failing tests:**

```rust
fn fewer_attempts_than_the_policy() // 0 => 3, 10 => 3, 4 => 3, 3 => 2, 1 => 0
fn modifiers_surround_a_key()       // Shift+A => Shift down, A down, A up, Shift up. AltGr => left Ctrl and right Alt
fn caps_lock_is_evened_out()        // stroke.caps != caps => Caps Lock is pressed once before it
fn an_attempt_ends_with_enter()
fn no_attempts_at_all_is_not_offered() // a policy of 1 => Readiness::NotOffered, not TooMany
// tests/administrator.rs, ignored like the others there
fn programs_with_normal_rights_cannot_ask() // opening PIPE inside with_normal_rights: access denied
fn nothing_is_typed_while_unlocked()        // Unlock while the session is not locked: Failed, and it does not count
fn a_pipe_of_somebody_else_is_not_trusted() // a pipe with a test name, created inside with_normal_rights: the client
                                            // refuses before it writes anything
```

- [ ] **Step 2: Run the ones that need no rights.** `cargo test --lib unlock::` Expected: FAIL.
- [ ] **Step 3: Implement the service.** `unborder-unlock.exe` without arguments is the service, and with `--type` the helper.
  - The pipe has the security `D:P(A;;GA;;;SY)(A;;GA;;;BA)`, `FILE_FLAG_FIRST_PIPE_INSTANCE` and `PIPE_REJECT_REMOTE_CLIENTS`. A message is a `u32` length, at most 16 KB, and `postcard`.
  - The session comes from `GetNamedPipeClientSessionId`. It must be `WTSGetActiveConsoleSessionId` and locked. If not, the answer is `Failed` and nothing is counted.
  - The helper is started with `CreateProcessAsUserW`, a copy of the service's token with that session, and the desktop `winsta0\winlogon`. The keys go through its standard input. It checks before every press that the session is locked, and, if question 7 of the test asks for it, that the window in front belongs to the lock screen.
  - Failed attempts are counted in memory. `SERVICE_CONTROL_SESSIONCHANGE` with `WTS_SESSION_UNLOCK` sets the count back to 0. The policy is `usrmod3_lockout_threshold` from `NetUserModalsGet`.
- [ ] **Step 4: Implement the client.** Before it writes, it checks with `GetSecurityInfo` that the owner of the pipe is the system or the administrators. A program with normal rights cannot make a pipe with such an owner. It opens it with `SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION`. If the service does not answer, the readiness is `NotOffered`. `main.rs` passes `platform::unlocker()`.
- [ ] **Step 5: Run everything**, and ask the user to run the administrator tests. Expected: PASS.
- [ ] **Step 6: Commit** `Add the service that types into the lock screen`

---

### Task 7: The option in the installer

**Files:**
- Modify: `installer/unborder.iss`

**Interfaces:**
- Consumes: `SERVICE`, `unborder-unlock.exe`

- [ ] **Step 1: Add the task** `unlock`, unchecked: `Let connected devices unlock this computer`. In `CurPageChanged` and when the list is clicked, it is only available if `administrator` is checked.
- [ ] **Step 2: Install and remove the service.** `PrepareToInstall` stops and deletes it, and closes `unborder-unlock.exe`, as `StopRunningCopies` does for the other. The service runs with system rights, so its program must stay in the folder that only administrators can change: keep `DisableDirPage=yes`. If the task is chosen, `CurStepChanged` runs `sc.exe create UnborderUnlock binPath= "\"{app}\unborder-unlock.exe\"" start= auto obj= LocalSystem DisplayName= "Unborder Unlock"` and starts it. If it is not chosen, the program is not installed either (`Tasks: unlock`, and `[InstallDelete]` for an earlier one). Uninstalling stops and deletes it.
- [ ] **Step 3: Build it.** `cargo build --release`, then `ISCC.exe installer\unborder.iss`. Expected: `Successful compile`.
- [ ] **Step 4: Ask the user to check four cases** in an installed copy with `sc.exe qc UnborderUnlock`: off (does not exist), on (`LocalSystem`, path in quotes), on and then off again (does not exist), uninstalled (does not exist).
- [ ] **Step 5: Commit** `Let the installer turn unlocking on`

---

### Task 8: Stay awake while locked

**Files:**
- Modify: `src/platform/windows/power.rs`, `src/engine/lock.rs`
- Test: in `src/platform/windows/power.rs`

**Interfaces:**
- Produces: `pub fn stay_reachable(is_wanted: impl Fn() -> bool + Send + 'static)`

- [ ] **Step 1: Write the failing test** for `fn is_reachable(locked_for: Duration, is_wanted: bool, is_plugged_in: bool) -> bool`: true at 0 h and 3 h 59 min when wanted and plugged in; false at 4 h, on battery, and when not wanted.
- [ ] **Step 2: Run it.** `cargo test --lib power::` Expected: FAIL.
- [ ] **Step 3: Implement.** A thread asks for `ES_CONTINUOUS | ES_SYSTEM_REQUIRED`, without `ES_DISPLAY_REQUIRED`, so that the screen turns off. It checks every 30 seconds, takes the request back while on battery and makes it again when plugged in, and ends after four hours or when it is not wanted. `Engine::locked` starts it if the readiness is `Ready`; `is_wanted` is whether it is still locked.
- [ ] **Step 4: Run everything.** Expected: PASS. Then lock a computer with the option on: `powercfg /requests` in an administrator terminal lists `unborder.exe` under SYSTEM and not under DISPLAY.
- [ ] **Step 5: Commit** `Stay awake while locked, so that it can be unlocked from elsewhere`

---

### Task 9: The card on a pinned monitor

**Files:**
- Modify: `src/engine/lock.rs`, `src/engine/screen.rs` (`update_pins`)
- Test: `tests/lock.rs`

**Interfaces:**
- Consumes: `Router::cards`, `pins::pinned_to`, `pins::choose`

- [ ] **Step 1: Write the failing tests** for a pure function in `src/pins.rs`, `pub fn with_cards(shown: Pins, pinned: &Pins, cards: &[(DeviceId, Says, bool)]) -> Pins`:

```rust
fn a_locked_screen_keeps_its_monitor()       // pinned, card Type / Trying / TooMany: in there
fn without_unlocking_the_monitor_is_free()   // pinned, NotOffered: not in there
fn a_card_that_is_not_pinned_takes_no_monitor()
```

  And in `tests/lock.rs`: `fn unpinning_takes_the_card_away()`: a pinned device with a card, `Command::Show(id, None)`, and no card is left.

- [ ] **Step 2: Run them.** Expected: FAIL.
- [ ] **Step 3: Implement.** `update_pins` uses `with_cards`, and `is_shown` is also true for a device with a card there. Such a card has `fills_it: true` and is shown whether the pointer is there or not. `update_pins` runs whenever a `Lock::State` arrives or a lock connection ends.
- [ ] **Step 4: Run everything.** Expected: PASS.
- [ ] **Step 5: Commit** `Keep the card on the monitor of a pinned screen`

---

### Task 10: Documentation and the real test

**Files:**
- Modify: `README.md`, `DESIGN.md`, `docs/index.html`, `Cargo.toml`, `Cargo.lock`

- [ ] **Step 1: README.** A section `Unlock another computer from here`: both options in the installer, both computers with 0.4.0, how to type, and what the pinned monitor does. Add the limits from the spec, and those that Task 1 has found. Change the first line under `Limits` and the sentence about a locked laptop under `Keep it there`. Say that a laptop stays awake for up to four hours when it is plugged in.
- [ ] **Step 2: DESIGN.** `card.rs`, `engine/lock.rs` and `unborder-unlock.exe` in the table, the fourth connection under `Connections`, and a section `Unlocking` with the reasons from the spec.
- [ ] **Step 3: Website.** The sentence about the lock screen, and version 0.4.0. Set the version in `Cargo.toml` and build once for `Cargo.lock`.
- [ ] **Step 4: Ask the user to go through this on two real computers**, and write down the results in `specs/unlock-test-results.md`: PIN; password; wrong PIN and then the right one; three wrong ones, then by hand, then from here again; last sign-in with a fingerprint or face; a permission prompt open while locking; another user signed in; pinned and not pinned; laptop locked for longer than its sleep setting; the other computer with 0.3.1.
- [ ] **Step 5: Run everything once more**, with clippy, fmt and the administrator tests. Expected: PASS and no output.
- [ ] **Step 6: Commit** `Describe unlocking and set the version to 0.4.0`
