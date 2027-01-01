# Using the lock screen: results

## Typing

A program that was thrown away afterwards: a service with system rights that starts a helper in the session
of the user. The helper follows the desktop that gets the input, and types with `SendInput`.

Desktop PC, Windows 11 build 26300, English (US) keyboard, 2026-12-29. Run by the user.

| Question | Answer |
| --- | --- |
| Can a service start a helper that uses the lock screen? | Yes. It was gone again afterwards |
| What is in front while the computer is locked? | For 0.2 s `LogonUI.exe` on the desktop `Winlogon`. Then the clock: `LockApp.exe` on `Default`, for as long as nobody presses a key. Then `LogonUI.exe` on `Winlogon`. No other program |
| Which key opens the field? | Space. `LogonUI.exe` was in front after 42 ms. The PIN was typed after 1500 ms; less was not tried |
| Does a PIN arrive? | Yes. Unlocked 84 ms after Enter |

Not tested: Windows 10, a password, a fingerprint or face, the number pad, other keyboard layouts, the screen
being off, and permission prompts while locked. On that PC they are turned off.

## Capturing

The same program and PC, same day, run twice by the user. The helper captures with `DuplicateOutput` and shares
a texture with a program that only runs as administrator.

| Question | Answer |
| --- | --- |
| Can the clock be captured? | Yes, the whole picture. It also works without the rights of the system |
| Can the field for the PIN be captured? | Yes, the whole picture. Not tried without the rights of the system |
| Do the pictures arrive in the other process? | Yes. All that were compared were the same. Copying one takes 0.1 ms |
| Does the pointer move, and does its image come? | Yes, on both |
| How long is there no picture when the desktop changes? | 0.12 to 0.13 s, nearly all of it for starting the graphics card again |

To remember for the second part:

- A picture only comes when something changes. The clock can stand still for a minute.
- With the display off, no picture and no error comes.
- On `Default`, only hand over pictures while `LockApp.exe` is in front. It is also the desktop of the user.
- `AcquireSync` in the `windows` crate says that all is well when the time is over or the other process is gone.
- Not tested: other graphics cards, more than one monitor, HDR.

## Version 0.4.0 on two computers

The user's own test, 2026-12-29. The laptop had 0.4.0 with both options on, the desktop PC still had 0.3.0. The
laptop's screen was shown on the desktop PC, and not pinned.

| Question | Answer |
| --- | --- |
| Does a key from the other computer open the field? | Yes, Space and Enter do |
| Does the PIN arrive? | Yes. The first digit showed as a dot on the laptop, and the PIN unlocked it |
| What is shown on the other computer? | The clock. The picture ends when the field opens, because only the system can capture that |

Not tested yet: a wrong PIN, clicking, Windows + L from the other computer, a pinned screen, sleep, permission
prompts, turning the option off, and uninstalling.
