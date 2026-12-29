# Typing into the lock screen: results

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
