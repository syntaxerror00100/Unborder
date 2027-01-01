# Using the lock screen from another computer

Design, 2026-12-29. The user approved the outline that day: the real lock screen, keyboard and mouse
first, then the picture. It replaces the design from 2026-12-24, in which the PIN was typed on a card.
*My call* marks what was decided while writing this.

## What the user wants

They come back from a break. The laptop next to them is locked. Today the pointer still gets there, but
nothing they type arrives, and if the laptop's screen is shown here, it disappears. So they have to
stand up and use the laptop's own keyboard.

They want to use the lock screen like everything else on the laptop, "like Mouse Without Borders", and to
see it here.

## What they get

1. **Keyboard and mouse.** The pointer goes to the locked laptop as always. A key or a click opens the
   field, they type the PIN and are in.
2. **The picture.** Where the laptop's screen is shown here, pinned or not, the lock screen is shown, too.
   Nothing disappears when the laptop is locked.

The first part is released by itself. It is useful to everybody who can see the laptop's own screen.

Both only need the new version on the computer that is locked. Keys and pictures travel between the
computers as they do today, so there is nothing new to say, and `VERSION` stays 2.

## Goals

- Unlock a computer after a break without touching it.
- Off at first. It is turned on at the computer that is locked, by an administrator.
- As little as possible runs with system rights.

## Not goals

- Signing in after a restart. Unborder only runs once the user has signed in.
- Permission prompts.
- Ctrl+Alt+Del. Computers that ask for it have to be unlocked by hand.
- Waking a computer that already sleeps.
- Users without administrator rights there. Unborder never runs as administrator for them, so the service
  does not accept it. For them, everything is as without the service.

## What would make it a failure

- Somebody uses this to click a permission prompt, to type into anything but the lock screen, or to get
  more rights on that computer.
- The rest of a PIN ends up in a window.
- What was typed ends up in a log or a file, or with another program of the user.

## Approaches

| | Good | Bad |
| --- | --- | --- |
| **The real lock screen** (picked) | Works like everything else. The user sees every message of Windows. Nothing new on the computer with the keyboard | A little more runs with system rights |
| Type on a card | Least code with system rights | Another thing to learn. The user does not see what Windows says |
| Unlock all together | Nothing to type | Has to store the password of the other computer |

Within the first one, *my call*: the part with system rights only takes the picture. It could also encode
it, which is simpler, but then the media libraries would work with system rights, too. Taking it needs the
graphics driver there. That is why it is a process of its own, apart from the one that types.

## How it works

### The service and the helper

Only the system can use the desktop of the lock screen. So there is a Windows service, a small program of
its own next to `unborder.exe`: `unborder-lock.exe`. It has no network, no window and no settings.

1. The **service** waits on a named pipe that only the system and administrators may open, and that rejects
   other computers. So only the background process can use it, and only while that runs as administrator.
2. The background process connects when the computer is locked. If the service is not running, another
   program could have made a pipe with that name to get the PIN. So before it sends anything, the background
   process makes sure that the process at the other end is the one that Windows runs for the service. It
   lets the other end find out who it is, but not act in its name.
3. The service finds out from the pipe in which session the background process is. It hangs up unless that
   session is the one at the screen and is locked.
4. It starts the **helper** with system rights in that session, and gives it this connection. The service
   itself reads nothing from it. A new connection ends the helper from before.
5. The helper does what it is told until the computer is unlocked, somebody else is at the screen, or the
   connection ends. Then it ends, too.

The helper runs in a job that ends it together with the service. As long as the computer is locked, the
background process tries again if the connection ends. The picture will have a pipe and a process of its own.

Nobody can look at the lock screen and at a log at the same time, so the log of the background process has to
say afterwards what was wrong. The helper sends exactly one number at its start: that it can press keys, or
which of its checks has failed. For each lock, the log says once that the lock screen can be used, once each
different reason why it cannot, and once if a connection breaks while the computer is certainly still locked.
Unlocking is not an error.

### Rules for the helper

The clock and the field for the PIN are on two different desktops: the clock is `LockApp.exe` on the one of
the user (`Default`), the field `LogonUI.exe` on `Winlogon`. The test on 2026-12-29 has shown that. So the
helper always follows the desktop that gets the input.

Before it presses anything, the session has to be at the screen, and the system has to say for certain that
it is locked. This is checked last. Then it depends on the window in front:

| In front | A key | A button or the wheel |
| --- | --- | --- |
| `LogonUI.exe` on `Winlogon` | Pressed and let go of at once. Shift, Ctrl, Alt and Windows stay down as long as they are held | If the window below the pointer is also `LogonUI.exe` |
| `LockApp.exe` on `Default` | One press of Space, whichever key it was. Nothing for Shift, Ctrl, Alt and Windows | If the window below the pointer is also `LockApp.exe` |
| Anything else, or nothing | Nothing | Nothing |

- Both programs only count if they are in the Windows folder.
- On `Default`, other programs of the user can see each key. So no key that could be part of a PIN is ever
  pressed there. The first key only opens the field, and does nothing more until it has been let go.
- Shift, Ctrl and Alt may still be held since the clock when the field is there. Then they go down before the
  next key. Otherwise a password would be wrong, and nobody would see why.
- A permission prompt is `consent.exe`, so it gets nothing.
- Moving the pointer only needs a locked session, because it does nothing by itself.
- Letting go also tells which key it was, and Windows can unlock between the two. So the helper does both in
  one step, as the first test did. A key that is held down repeats as usual.
- What was pressed before the computer was locked is let go of when the user does that. Otherwise the Windows
  key could stay down after Windows + L.
- When the helper ends, it lets go of what is still down: Shift, Ctrl, Alt, Windows and buttons.

It never writes down which keys it gets. Its messages have no `Debug` output.

### On the locked computer, in the background process

`platform::input::inject` is where all input from other devices ends up. It gets a switch:

| State | Keys, buttons and the wheel go to |
| --- | --- |
| Not locked | `SendInput`, as today |
| Locked, and there is a helper | The helper |
| Locked, without one | Nowhere |
| Locked, and the service is not installed, or Unborder does not run as administrator | `SendInput`, as today |
| Just unlocked | Nowhere, until the user rests |

Without the service, nothing is different from before: whoever has not turned this on does not lose any keys
after unlocking either. The same goes for a user without administrator rights, who can never open the pipe.
Only the rights of Unborder itself decide this. A pipe that refuses may be one of another program, and then the
PIN would go to the desktop.

From locking until the user has rested, the system is asked for every key, because its message about unlocking
comes later than the end of the helper. If it does not say for certain, the state stays what it was. While the
computer is not locked, nothing is asked, so that using it is as fast as before. Moving always works.

Letting go follows the key. What was pressed on the desktop is let go of there, as soon as that is possible.
What was left out or went to the helper is never let go of on the desktop: the last digit of a PIN usually
comes up only after Windows has unlocked, and programs there could see which one it was.

The message about locking comes a moment later than the lock, and what is let go of in between is lost. So
Shift, Ctrl, Alt, Windows, the left button and the L of Windows + L are let go of once more then. No other
key, because it may already be one of the PIN.

*Just unlocked* begins whenever the computer is not locked any more, whoever has unlocked it. For keys, it
ends when none has come for two seconds. For buttons and the wheel, it ends after one second, and the first
of them then ends it for keys, too. Windows accepts many PINs without Enter, so the Enter that follows would
otherwise press something. And if a face unlocks the computer, a click that was meant for the lock screen
can come too late. Moving the pointer does not end it.

What decides this is plain logic without the system, in `src/lock.rs`, so that tests can cover all of it.

### The picture

*Changed on 2026-12-29, after 0.4.0 had run on two computers.* The clock is on the desktop of the user, and the
background process can capture it without any help. It does so already. Only the field for the PIN needs the
rights of the system. So the helper for the picture hands over nothing else, and never goes to the desktop of
the user.

1. While another computer looks at the screen, the background process captures it as always. When Windows
   refuses because the field is there, and the computer is locked for certain, it connects to a second pipe of
   the service. It checks who is at the other end in the same way as for keys.
2. The service starts a second helper, on the desktop of the field. It reads nothing from its connection, so
   nobody can tell it anything.
3. The helper makes a texture on the graphics card, and gives the background process access to it. Both use it in
   turn. So nothing leaves the graphics card, and `source.rs` goes on converting, encoding and sending. The image
   of the pointer comes through the pipe.
4. The helper ends when nobody looks any more, when another desktop gets the input, or when it is not certain
   that the computer is locked. Then the background process captures by itself again. If a helper runs but gives
   no picture, for example because of a permission prompt, the other computer is told after two seconds, unless
   it shows a black one.

Right before each picture is handed over, the helper makes sure that the session is locked, that `Winlogon` gets
the input, and that `LogonUI.exe` from the Windows folder is in front. A permission prompt is on the same desktop,
so there is no picture of it.

Changing from one to the other takes a moment. Today the other computer hears at once that the screen is not
available. Then a pinned screen disappears, the pointer comes home, and a PIN could end up in a program there. So
if there is a service, the locked computer says nothing for up to two seconds, and the last picture stays that
long. After a black picture (see below), it is up to ten seconds: a graphics card that wakes up with the display
can need longer than two, and nothing old can be seen meanwhile. This has to happen on the locked computer,
because the other one may have an older version.

If it does not work, everything is as today: the other computer is told that the screen is not available, and the
monitor belongs to it again. The pointer then comes back although nobody wanted that. Up to now, what is typed
after it does nothing until the mouse is used or nothing is typed for two seconds. That is too short for a PIN.
For a pinned screen, it is 30 seconds from now on *(my call)*, counted from when it has disappeared.

While it is locked, a pinned screen does not keep the display of the laptop on. It goes dark after a while on
both, and comes back when the pointer gets there *(my call)*. Windows does not say anything when the display is
off, and there are just no more pictures. So the locked computer sends a black one then. The monitor stays pinned.
Turning the display on with a small movement (`power::show_to_other`) goes through the helper for keys.

Who may see the lock screen? Those who may see the screen, with the setting that exists. The lock screen can
show the user's name and notifications.

The log says once for each lock that the lock screen can be shown, and once each different reason why it cannot.

### Staying awake

If the service is there, a locked computer that is plugged in stays awake for up to four hours, with its
screen off. On battery it sleeps as usual. Decided by the user.

### Turning it on

A checkbox in the installer, off at first: **Let connected devices use the lock screen**. It needs **Let
connected devices also control programs that run as administrator**. The installer adds the service if it is
on and removes it if not. The uninstaller removes it.

If the service ends with an error, Windows starts it again a minute later, each time. Nobody would notice
before they stand in front of a lock screen that does not react. If somebody stops it, it stays stopped. For
an update, the installer deletes the service before it ends anything by force. Otherwise Windows could start
it again while its file is being replaced.

It could be a switch in the settings, but any program of the user can use those.

It applies to all connected devices. They still need the PIN. Unborder does not count attempts *(my
call)*: Windows does that, exactly as for somebody at the keyboard, and the user sees what it says.

## Tests before building

The first one is done: `specs/unlock-test-results.md`. A service can start a helper that types into the lock
screen, and the PIN was accepted 0.1 seconds after Enter.

The second one had to answer this before the picture is built:

1. Can the helper capture the clock and the field for the PIN?
2. Can the background process read the pictures from the shared texture?
3. How long is there no picture when the desktop changes?
4. Does the pointer move there with `SendInput`, and is its image captured?

It is done, too, and everything works: see the same file.

## Order of the work

1. Keyboard and mouse: the switch in `inject`, the service and the helper, staying awake, the installer,
   README and DESIGN. This is version 0.4.0.
2. The picture (`specs/2026-12-29-lock-screen-picture-plan.md`). The installer for its test is called 0.5.0. Both are
   released together as version 1.0.0.

## Testing

- `src/lock.rs`: the table of states, and how *just unlocked* ends. Which windows may get what.
- With a pretended helper: keys go there and nowhere else while locked, and nothing of a PIN comes out after
  unlocking.
- That the pipe refuses programs with normal rights, that the background process refuses a pipe that is not
  from the service, and that the service hangs up if the session is not locked. These need no administrator, so
  they always run.
- What the log says: each reason once for each lock, and nothing about unlocking.
- On a computer where permission prompts are on, before the release: one that is open while locking, and one
  that a program asks for while it is locked.
- By hand on two real computers: PIN, password, a wrong PIN, fingerprint, the number pad, Windows + L from
  here, a key held down on the clock, Shift held from the clock into the field, typing right after the field has
  opened, another user signed in, unlocking by hand while somebody types from here, the screen off, plugged in
  for longer than the sleep setting, the other computer with 0.3.1.

## Limits to write into the README

- It does not work after a restart until somebody has signed in there. The same goes for Remote Desktop and
  switching the user, until the user of Unborder is the one at the screen again.
- Programs on the computer with the keyboard can see the PIN.
- It does not work for users without administrator rights there, and not on computers that ask for
  Ctrl+Alt+Del.
- It needs both options in the installer on the computer that is locked.
- The first key or click only opens the field, as on the computer's own keyboard.
- If somebody types there at the same time, the keys get mixed, as on a computer that is not locked.
- Until the second part: the lock screen can only be seen there.

## Left to the builder

The names in the code, the format on the pipe, and how the two parts of `unborder-lock.exe` share their
code.
