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
  does not accept it.

## What would make it a failure

- Somebody uses this to click a permission prompt, to type into anything but the lock screen, or to get
  more rights on that computer.
- The rest of a PIN ends up in a window.
- What was typed ends up in a log or a file.
- It gets in the way of somebody who sits at the locked computer.

## Approaches

| | Good | Bad |
| --- | --- | --- |
| **The real lock screen** (picked) | Works like everything else. The user sees every message of Windows. Nothing new on the computer with the keyboard | A little more runs with system rights |
| Type on a card | Least code with system rights | Another thing to learn. The user does not see what Windows says |
| Unlock all together | Nothing to type | Has to store the password of the other computer |

Within the first one, *my call*: the part with system rights only takes the picture. It could also encode
it, which is simpler, but then drivers and media libraries would work with system rights for every picture.

## How it works

### The service and the helper

Only the system can use the desktop of the lock screen. So there is a Windows service, a small program of
its own next to `unborder.exe`: `unborder-lock.exe`. It has no network, no window and no settings.

1. The **service** waits on a named pipe that only the system and administrators may open, and that rejects
   other computers. So only the background process can use it, and only while that runs as administrator.
2. The background process connects when the computer is locked. The service finds out from the pipe in which
   session it is. It hangs up unless that session is the one at the screen and is locked.
3. It starts the **helper** with system rights in that session, and gives it this connection. The service
   itself reads nothing from it. It allows one helper at a time.
4. The helper does what it is told until the computer is unlocked or the connection ends. Then it ends, too.

The helper runs in a job that ends it together with the service.

### Rules for the helper

The clock and the field for the PIN are on two different desktops: the clock is `LockApp.exe` on the one of
the user (`Default`), the field `LogonUI.exe` on `Winlogon`. The test on 2026-12-29 has shown that. So the
helper always follows the desktop that gets the input.

Before it presses a key or a button, or turns the wheel, all of this has to be true. Otherwise it leaves it
out:

- The session is at the screen, and the system says for certain that it is locked. This is checked last.
- The window in front belongs to `LogonUI.exe` or `LockApp.exe` from the Windows folder. On `Winlogon`,
  there may also be none.
- For buttons and the wheel, the same goes for the window below the pointer.

A permission prompt is `consent.exe`, so it gets nothing. Moving the pointer only needs a locked session,
because it does nothing by itself. Releasing is only for what the helper has pressed. When it ends, it
releases everything that is still held down.

It never writes down which keys it gets. Its messages have no `Debug` output.

### On the locked computer, in the background process

`platform::input::inject` is where all input from other devices ends up. It gets a switch:

| State | Input goes to |
| --- | --- |
| Not locked | `SendInput`, as today |
| Locked, and there is a helper | The helper |
| Locked, without one | `SendInput`, as today. It only reaches the clock |
| Just unlocked | Keys are left out until the user rests |

*Just unlocked* begins when the helper or the system says so, whoever has unlocked it. It ends when no key
has come for two seconds, or with a click, the wheel, or a movement of more than a few pixels. Windows
accepts many PINs without Enter, so the Enter that follows would otherwise press something. `router.rs`
has the same rule for a pointer that was sent back.

What decides this is plain logic without the system, in `src/lock.rs`, so that tests can cover all of it.

Turning on the screen with a small movement (`power::show_to_other`) goes the same way.

### The picture

The helper captures the main monitor the way `camera.rs` does, on whichever desktop gets the input, and
starts again when that changes. It copies each picture into a texture that the background process can open,
too. So nothing leaves the graphics card, and `source.rs` goes on converting, encoding and sending. It only
gets its pictures from somewhere else while the computer is locked. The image of the pointer comes through
the pipe.

The helper only captures while somebody is looking. If it does not work, everything is as today: the other
computer is told that the screen is not available, and the monitor belongs to it again.

Who may see the lock screen? Those who may see the screen, with the setting that exists. The lock screen can
show the user's name and notifications.

### Staying awake

If the service is there, a locked computer that is plugged in stays awake for up to four hours, with its
screen off. On battery it sleeps as usual. Decided by the user.

### Turning it on

A checkbox in the installer, off at first: **Let connected devices use the lock screen**. It needs **Let
connected devices also control programs that run as administrator**. The installer adds the service if it is
on and removes it if not. The uninstaller removes it.

It could be a switch in the settings, but any program of the user can use those.

It applies to all connected devices. They still need the PIN. Unborder does not count attempts *(my
call)*: Windows does that, exactly as for somebody at the keyboard, and the user sees what it says.

## Tests before building

The first one is done: `specs/unlock-test-results.md`. A service can start a helper that types into the lock
screen, and the PIN was accepted 0.1 seconds after Enter.

The second one has to come before the picture, but not before keyboard and mouse:

1. Can the helper capture the clock and the field for the PIN?
2. Can the background process read the pictures from the shared texture?
3. How long is there no picture when the desktop changes?
4. Does the pointer move there with `SendInput`, and is its image captured?

If 1 fails, there is no second part. If only 2 fails, pictures go through memory, which costs more time.

## Order of the work

1. Keyboard and mouse: the switch in `inject`, the service and the helper, staying awake, the installer,
   README and DESIGN. This is version 0.4.0.
2. The picture. This is version 0.5.0.

## Testing

- `src/lock.rs`: the table of states, and how *just unlocked* ends. Which windows may get what.
- Two engines with a pretended helper, like in `tests/guard.rs`: keys go there and nowhere else while locked,
  and nothing of a PIN comes out after unlocking.
- As administrator: the pipe refuses programs with normal rights, and the service hangs up if the session is
  not locked.
- By hand on two real computers: PIN, password, a wrong PIN, fingerprint, the number pad, a permission prompt
  that is open while locking, another user signed in, unlocking by hand while somebody types from here, the
  screen off, plugged in for longer than the sleep setting, the other computer with 0.3.1.

## Limits to write into the README

- It does not work after a restart until somebody has signed in there.
- It does not work for users without administrator rights there, and not on computers that ask for
  Ctrl+Alt+Del.
- It needs both options in the installer on the computer that is locked.
- Until the second part: the lock screen can only be seen there.

## Left to the builder

The names in the code, the format on the pipe, and how the two parts of `unborder-lock.exe` share their
code.
