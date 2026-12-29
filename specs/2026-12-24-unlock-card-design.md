# Unlocking another computer from here

Design, 2026-12-24. Approved by the user on 2026-12-29, with the two questions that were open decided as
proposed. *My call* marks what was decided while writing this.

## Why

Unborder promises one keyboard for all computers, and that breaks whenever one of them locks. The
shortcut locks all of them at once, but each has to be unlocked by hand. With pinned screens this
happens after every break: the monitor that shows the laptop stays empty until somebody walks over
and types the PIN there.

Today the pointer can move to a locked computer. What is typed there has no effect, and nothing says
why.

## What it should be like

The pointer goes to a laptop that is locked. A card appears on this computer:

```
        +------------------------------------------+
        |  Work laptop is locked                   |
        |                                          |
        |  Type its PIN or password.               |
        |  [ ● ● ● ●                            ]  |
        |                                          |
        |  Enter to unlock                         |
        +------------------------------------------+
```

The user types, presses Enter, and the laptop unlocks. The card goes away, and the pointer is on the
laptop as usual.

| State | What the card says |
| --- | --- |
| Ready | Type its PIN or password. |
| Trying | Unlocking… |
| Not unlocked | That did not work. Try again. |
| Too many attempts | Unlock it there this time. |
| Not turned on there, or not possible | Unlock it there. To do it from here, run the installer there again and turn that on. |

- Dots show how much has been typed, and never what. Backspace removes one and Esc all of them.
- Moving the pointer away closes the card and forgets what was typed. So does a minute without a key.
- The Unborder window says **Locked** next to that computer instead of **Connected**.

### On a pinned monitor

This is a change from today, decided by the user. A pinned monitor belongs to this computer again while the other one
is locked. If that one can be unlocked from here, the monitor keeps belonging to it instead, and shows
the card on a plain background:

- While the pointer is elsewhere: "Work laptop is locked. Move the pointer here to unlock it."
- While it is there: the card as above.

So the monitor keeps behaving like one that is connected to the laptop, and a laptop connected to a
monitor would show its lock screen there. To get the monitor back meanwhile, unpin it in the window or
with the shortcut. After too many attempts, the monitor keeps the card, which says so. If unlocking is not turned
on there, everything stays as it is today.

### A laptop that goes to sleep

Windows puts many laptops to sleep a few minutes after they were locked, also when they are plugged in.
Then there is nothing to unlock when the user comes back. So if unlocking is turned on, a locked laptop
that is plugged in stays awake for up to four hours, with its screen off. On battery it sleeps as usual.
Decided by the user.

## Goals

- Unlock a computer after a break without touching it, whether its screen is shown here or not.
- Say that a computer is locked, also where unlocking is not turned on.
- Off at first. It is turned on at the computer that will be unlocked, by an administrator.

## Not goals

- Signing in after a restart. Unborder only runs, and can only read its key, once the user has signed in.
- Permission prompts.
- Showing the real lock screen.
- Unlocking several computers at once, or without typing.
- Waking a computer that already sleeps.
- Users without administrator rights on the computer that is unlocked *(my call)*. Unborder never runs as
  administrator for them, so the service does not accept it.

## What would make it a failure

- Another program on that computer uses this to click a permission prompt, to type into anything but
  the lock screen, or to get more rights.
- What was typed ends up in a window of this computer, in a log, in a file, or on another computer.
- The user is locked out because their PIN was tried too often.
- Unborder stores a PIN or password anywhere.

## Approaches

| | Good | Bad |
| --- | --- | --- |
| **1. Type on a card** (picked) | Little code runs with system rights | The real lock screen is not visible |
| 2. Show the real lock screen | The user sees what they type into, and every message | Capturing and encoding the screen would run with system rights: far more code where a mistake is worst |
| 3. Unlock all together | Nothing to type | The other computer has to store the Windows password, and whoever gets into one computer gets into all |

The user picked the first on 2026-12-24.

## How it works

### Only the system can type into the lock screen

The lock screen is on a desktop of its own that not even administrators can use. So there has to be a
Windows service. PowerToys does the same for Mouse Without Borders.

It is a small program of its own, `unborder-unlock.exe`, next to `unborder.exe` *(my call)*. It has no
network, no window, no settings and no log of what it is given. It does one thing: *type this into the
lock screen of this session and press Enter.*

1. It waits on a named pipe that only administrators and the system may open. So only the background
   process can use it, and only while that runs as administrator. The user's other programs cannot.
2. It finds out from the pipe itself in which session the caller is. It refuses unless that session is
   the one at the screen and is locked.
3. It starts itself once more, as a helper on the desktop of the lock screen. The helper gets the keys
   through a pipe and not on its command line, types them, presses Enter and ends.
4. Before each key, the helper checks again that the session is locked. A permission prompt uses the same
   desktop, and as far as known there is none while the session is locked. All of the protection against
   clicking one rests on that, so the test below has to confirm it.
5. It answers *unlocked* as soon as the system says so, and *not unlocked* after five seconds.

After three attempts in a row that did not work, it refuses until somebody has unlocked the computer by
hand *(my call)*. If the lockout policy of the computer allows fewer than four, it is one less than that,
so nobody can use up the user's attempts from elsewhere. Windows has a limit of its own, but it is said not to work on some computers. The service
counts, and not the background process, so that restarting Unborder does not start over.

### Turning it on

A checkbox in the installer, off at first *(my call)*: **Let connected devices unlock this computer**. It
needs **Let connected devices also control programs that run as administrator**. The installer adds the
service if it is on and removes it if not, and the uninstaller removes it. To change it, run the
installer again, like for the other option.

It could be a switch in the settings, but any program of the user can use those. And without the option,
there is no service on the computer at all.

It applies to all connected devices. Those that Unborder accepts while it runs as administrator are on
the list that only administrators can change (`guard.rs`, since 0.3.1).

### Between the computers

A new kind of connection, `Purpose::Lock { session }`, next to the ones for input, files and pictures. As
with pictures, older versions turn it away and everything else works with them as before. `VERSION`
does not change. It is opened and opened again the way `redial_videos` does it.

| Message | From | Meaning |
| --- | --- | --- |
| `State` | the computer it is about | Not locked, or locked and: ready, too many attempts, or not offered. Sent at first and whenever it changes |
| `Try(keys)` | the one with the keyboard | One attempt, complete |
| `Result(outcome)` | the computer it is about | Unlocked, not unlocked, or not any more |

It is *not offered* if the service does not answer.

What is typed is collected here and only sent when Enter is pressed *(my call)*. Then the lock screen
never gets half a password, the card can show the right number of dots, and leaving is the same as never
having typed. It is sent as keys and not as text, and typed there the way `inject` in `input.rs` does it today.
So it is as good as typing on the laptop from here at any other time. If the two computers have different
keyboard layouts, some characters can be others, and the README has to say so. At most 256 keys.

The keys are in memory from the first one until the attempt is sent. They are overwritten then, and when
the card closes. They have no `Debug` output, so that they cannot get into a log by accident.

### On this computer

- `router.rs` decides, as it does for everything else. While the pointer is on a device that is locked,
  keys go to the card and not to the device. The shortcuts still work. Clicks and the wheel do nothing.
  Moving works as before, so the edge leads back.
- While an attempt is running, keys do nothing.
- Whenever the card goes away and the pointer stays, keys do nothing until the mouse is used or nothing
  has been typed for two seconds. The user may still be typing the rest of a PIN, and it must not end up
  in a window on the laptop. This happens after an attempt that has worked, also if that takes longer than
  five seconds, if somebody unlocks the laptop by hand or by face, and if only this connection breaks.
  `router.rs` has such a rule already, but only for a pointer that was sent back.
- The card is a window like that of the viewer: on top, never active, no input of its own. It is drawn
  without the graphics card, because it has to work when no screen is shown and none of the video
  libraries are loaded.
- It appears where the screen of that device is or would be shown, and otherwise in the middle of the
  monitor that the pointer has left.
- For a pinned screen, `update_pins` counts a monitor with the card as one that shows something.

### On the locked computer

The system already tells `shell.rs` about locking and unlocking. Unlocking also has to reach the engine,
which sends the new `State`. The background process passes `Try` on to the service on a thread of its
own, never more than one at a time, and only from devices that are paired.

## First: a test that is thrown away

Whether the lock screen is always ready for typing is not known, and everything depends on it. So the
first step is a small program for one computer, run by hand with system rights. It waits until the
computer is locked, types a wrong PIN and then the right one, and writes down what happened. Somebody has
to be there who can also sign in with the password.

To find out, on Windows 10 and 11:

1. Does typing from the helper reach the field at all?
2. Which key opens the field when the lock screen only shows the clock, and how long does that take?
3. Is the field ready if the last sign-in was with a fingerprint or face?
4. What has to be pressed after a wrong PIN before the next one can be typed?
5. If the PIN is accepted without Enter, does the Enter that follows do any harm?
6. Does it work with a password instead of a PIN, and if there are several users?
7. Can there be a permission prompt while the session is locked: one that was open before, or one that a
   program asks for meanwhile?
8. Does it work while the screen of the laptop is off?
9. Do the number pad and a different keyboard layout give the right characters?

| What fails | What follows |
| --- | --- |
| 1 or 8 | This approach does not work. The choice between the others is open again |
| 7 | The helper also checks that the window in front belongs to the lock screen. If that cannot be told for certain, this approach is not safe enough, and it ends here |
| 4 | One attempt each time the computer is locked, and then by hand |
| 3, 6 or 9 | It is still worth having. The card says that it did not work, and the README names the limit |

## Order of the work

1. The test above.
2. Say that a computer is locked: the connection, `State`, the card without typing, **Locked** in the
   window. This is useful by itself and needs no service.
3. The service, the helper and the option in the installer.
4. Typing on the card.
5. The card on a pinned monitor.
6. README, DESIGN and website. The version is 0.4.0.

## Testing

- `router.rs`: where keys go while a device is locked, during an attempt and after it.
- Two engines with a pretended service, like in `tests/guard.rs`: every row of the table of states, an
  older version without the connection, removing the device during an attempt.
- As administrator: the pipe refuses programs with normal rights, and the service refuses a session that
  is not locked.
- By hand on two real computers: PIN, password, wrong PIN, three wrong ones, fingerprint, locking with a
  permission prompt open, switching users, pinned and not pinned.

## Limits to write into the README

- It does not work after a restart until somebody has signed in there.
- It does not work for users without administrator rights there.
- A company can lock an account after very few wrong passwords, and Unborder does not know about all such
  rules.
- It may not work on computers that ask for Ctrl+Alt+Del, which companies can require.
- It needs both options in the installer on the computer that is unlocked, and version 0.4.0 on both.

## Left to the builder

The look of the card, how it is drawn, the names in the code, the format on the pipe, and how the two
parts of `unborder-unlock.exe` share their code.
