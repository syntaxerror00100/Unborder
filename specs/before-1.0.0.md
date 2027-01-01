# Before version 1.0.0

What has to be tried on real computers, what still has to be decided, what was decided along the way, and what is known
and stays as it is.

## 1. To try on the laptop

**2026-12-30:** the user has installed 0.5.0 on both computers and says "it works!". Which of these points they have
tried is not known.

**2027-01-01:** the user decided to release without the rest of this list. It stays here for the next version.

Install the test version (0.5.0) on both computers and connect them again once. On the laptop, turn on
**Administrator rights** and **Use the lock screen** in the installer. Do it once with the laptop's screen pinned on the
desktop PC, and once without.

**The field for the PIN**

1. Lock the laptop. Open the field from the desktop PC with Space, then with Enter, then with a click. The field is
   shown on the desktop PC, and the pinned screen does not disappear. How long does it take from the clock to the
   field?
2. Type the PIN. The laptop is unlocked, and its desktop is shown again.
3. Type a wrong PIN. The message about it is shown, and the next try works.
4. Lock it from the desktop PC with Windows + L. Nothing is typed anywhere, and no key stays down afterwards.
5. Clock, field, wait until the clock comes back, field again.

**The display**

6. Leave the laptop locked until its display turns off. The desktop PC shows black instead of an old picture, and a
   pinned screen stays pinned.
7. Move the pointer there. The display turns on, and the lock screen is shown again.
8. The other way round: the display turns off first, then the laptop locks. After that, the desktop must not be seen
   again on the desktop PC. It may stay black until something changes, for up to a minute.
9. Locked and plugged in, the laptop can be reached for up to four hours. On battery it sleeps as before.

**Other things**

10. Hold Shift while the field opens, and switch the user while Shift is held. No key stays down.
11. A permission prompt while the laptop is not locked is not shown on the desktop PC, as before.
12. Turn the option off by running the installer again. The lock screen behaves as in 0.3.0.
13. Cancel an update half-way, then run the installer again. The lock screen works again.
14. Uninstall. The service `UnborderLock` and the task `Unborder` are gone.
15. Install with `/DIR=C:\Test` and administrator rights chosen. A message says that Unborder runs with normal rights.

**The log of the laptop**, afterwards: after the field was closed normally, it must not say "the other process is gone".
If the field was not shown, it says why.

## 2. To decide before the release

- Decided on 2026-12-30: the website no longer says "This is an early version", and the version is 1.0.0 from now on.
  If anything changes before the release, install that again by hand on the test computers: they already have a 1.0.0
  then, and no update is offered to them.
- Decided on 2027-01-01: 1.0.0 is released without a certificate. The warning of SmartScreen would stay at first with
  one, too. Later, with more users: SignPath Foundation (free, shows its own name, only for projects that are known),
  and if that fails, Certum Open Source (49 euros, shows the real name of the user).
- Checked on 2027-01-01: the oldest version of Rust is 1.95, because egui 0.38 needs that, and not 1.89 as Unborder has
  said since 0.1.0. It was built and tested with 1.101, which the user has installed. Nobody has tried 1.95 itself.
- The website and the README may only go public together with the release.
- Decided on 2027-01-01: the branch `steady-picture` is not in 1.0.0. It sends 60 even pictures per second while the
  graphics card of the laptop is too busy for more, and only matters above 60 Hz. The user has not tried it there yet.
  It is finished, reviewed and up to date with 1.0.0.

## 3. Decided along the way

Each line says what was decided, and what it costs if that was wrong. Those that were replaced later say so.

### Keyboard and mouse on the lock screen

1. Several keys that are still held can be let go of at once. Cost: nothing.
2. On the lock screen, a key goes down and up in one step, so that it is not let go of on the desktop. Cost: holding a
   key repeats a little differently.
3. Without the service, or when Windows says that it is unlocked, the background program stops trying. Cost: the lock
   screen cannot be used until the next lock.
4. Which model does which task. Cost: nothing for the program.
5. A key held since before the lock does not reach the lock screen. Cost: nothing visible.
6. A key that did not go to the desktop stays without effect until it is let go of. Cost: one held key does nothing.
7. Letting go of a key is always passed on, without asking whether it is locked. Cost: none known.
8. Commits name the model that did the work. Cost: nothing.
9. What was pressed on the desktop before the lock is let go of as soon as that is possible, if necessary more than
   once. Cost: letting go twice, which does nothing.
10. That also goes for keys let go of in the last two seconds before the lock (Windows + L). Cost: the same.
11. Unborder first learns about the lock itself, then tells the rest. Cost: nothing.
12. A single wrong "unlocked" from Windows is corrected within a second. Cost: one more question to Windows per
    second.
13. The log can have two lines for one lock: why not yet, then that it works. Cost: one line too many.
14. Without the service, everything is as in 0.3.0. Cost: somebody without the option can type into the clock, as
    before.
15. One administrator test became an ordinary one that always runs. Cost: nothing.
16. If the program with system rights crashes, Windows writes no report about it, because what was typed could be in
    it. Cost: a crash there is harder to find.
17. That program is checked for safe loading of libraries, too. Cost: nothing.
18. One test connects both real ends with a pretended helper. Cost: nothing.
19. With system rights, it was only tried in your test. Cost: a mistake shows up later.
20. A click only works where the lock screen is below the pointer. Cost: a click that does nothing.
21. A key can reach the desktop in the moment of unlocking, because Windows cannot check and press in one step. A
    digit of the PIN cannot. Cost: one Space or click on the desktop.
22. The service is not started again after an error. *Replaced by 44.*
23. A short lack of memory or the like does not end the service. Cost: a broken one keeps refusing.
24. Tests never change how this PC sleeps. Cost: nothing.
25. Each new lock starts its own four hours. Cost: a laptop is awake longer than expected.
26. Only a power supply that Windows reports for certain counts as plugged in. Cost: that laptop sleeps as before.
27. An old lock can never take the place of a new one. Cost: a few lines of code.
28. The four hours count from when the lock screen could be used first. Cost: some seconds.
29. The two boxes in the installer are nested. *Replaced by 32.*
30. The installer waits up to ten seconds for the service to end, then ends it by force. Cost: a slower update.
31. The installer also says so if the service cannot be started. Cost: one message more.
32. The two boxes are side by side, and the lock screen needs administrator rights. Cost: some code in the installer.
33. The service is only made below the folder for programs. Cost: no lock screen in another folder.
34. An update while the list of services is open shows a message, and running it again repairs it. Cost: a second run.
35. The README says that typing is left out right after unlocking. Cost: a sentence too many.
36. The README and the website name the lock screen near the top. Cost: two lines too many.
37. The README and the website say that computers have to be connected again once. Cost: nothing.
38. "No processor time while nothing happens" stays on the website, although a locked laptop looks every 50 ms. Cost:
    one sentence that is not quite exact.
39. The README says that lid and power button do what Windows is set to do. Cost: nothing.
40. Two reviews ran at the same time. Cost: nothing.
41. Each reason why the lock screen cannot be used is logged once per lock. Cost: a repeated one is seen once.
42. Shift, Ctrl and Alt that are held from the clock into the field are kept. Cost: once a wrong password, if it went
    down in just the wrong second.
43. Without administrator rights, it is as without the service. Cost: typing into the clock is possible, as in 0.3.0.
44. Windows starts the service again a minute after an error. Cost: two lines in the installer.
45. Eight small findings of the first final review were fixed. Cost: nothing.
46. The log may say "refused" right after locking and then that it works. Cost: a line that confuses.
47. If a service that was ended by force keeps its name for a minute, the installer says so. Cost: a second run.

### The picture

- P1. Right after an update, two seconds of an old picture are possible. Cost: just that.
- P2. The test installers say 0.5.0, the release says 1.0.0. Cost: one more build.
- P3. If the settings cannot be read for three seconds, Unborder does not start and says so. Cost: opening it once
  more.
- P4. If the key of this computer cannot be opened, a copy of the settings is kept. Cost: a small file.
- P5. Two checks are stricter than planned. Cost: nothing.
- P6. One picture of a permission prompt could be handed over in the moment it appears on the locked laptop. Cost: one
  picture, for a computer that may see this screen anyway.
- P7. The helper is asked every 2 ms instead of waited for. Cost: a little work for the processor while the field is
  shown.
- P8. One shared check for the image of the pointer. Cost: nothing.
- P9. The log says why the picture ends. Cost: a line too many.
- P10. A second picture memory from the helper is refused. Cost: nothing known.
- P11. Opening can take four seconds with two watching computers and a helper that hangs. *Extended by P27.*
- P12. A closed field counts as an error only after a second. Cost: half a second until the clock is shown.
- P13. Independent parts were built at the same time. Cost: nothing.
- P14. Typing is left out for 30 seconds if another computer takes the pointer. *Withdrawn, replaced by P17.*
- P15. A settings file without a key counts as a first start. Cost: whoever deletes the key by hand loses the
  connections.
- P16. The same as 8.
- P17. The 30 seconds only count if the pinned screen has really disappeared. Cost: a PIN could go to a program here
  if a third computer takes the pointer at just that moment.
- P18. While the laptop is locked, Unborder asks more often whether the lock screen can be shown. Cost: 0.1 ms each
  time.
- P19. The crash that you had was fixed right away. Cost: more time.
- P20. The installer is built last. Cost: nothing.
- P21. After the display was off, nothing from before the lock is shown again. Cost: black for a moment longer.
- P22. All eleven findings about the texts were fixed. Cost: nothing.
- P23. A slow helper gets up to eight seconds. *Withdrawn, replaced by P24.*
- P24. A slow helper gets two seconds for each try. Cost: a laptop that always needs longer never shows the field. The
  log says so.
- P25. The second crash, with graphics cards from NVIDIA, was fixed, too. Cost: more time.
- P26. Three small points about the tests were fixed along with it. Cost: nothing.
- P27. With two watching computers and a helper that hangs, an old picture can stay for six seconds. Cost: just that.
- P28. A name in the code. Cost: nothing.
- P29. Windows keeps the video libraries loaded once a screen was shown. Cost: about 1 MB of memory.
- P30. After a black picture, Unborder tries for ten seconds before the monitor is given back. Cost: black for eight
  seconds longer if the lock screen cannot be shown.
- P31. If something covers the field for more than ten seconds right after the display came on, and the field then
  closes, a pinned screen can still disappear. Cost: move the pointer there again.
- P32. Two fragile tests were changed along with the last fixes. Cost: nothing.
- P33. The explanation of a setting wraps onto a second line. Before, the one about showing this screen was cut off.
  Cost: one row is taller than the others.
- P34. That explanation says that the computer stays on while its screen is shown. Really it is a pinned screen, or a
  moving pointer, that keeps it on. Cost: somebody expects it to stay on for longer than it does.

### After the review on 2026-12-30

The user started a review of the whole branch. It had eight findings; they chose to have these two fixed before 1.0.0.
The others are in section 4.

- P35. A computer that was removed while Unborder ran with normal rights is taken out of the protected list at the next
  start with administrator rights. Cost: whoever loses the settings file and restores it later connects again once.
- P36. After the user has unpinned a screen, a pause of two seconds is enough to type here, not 30. The 30 seconds stay for
  a screen that disappears by itself. Cost: the end of something typed there could go to a program here if they unpin
  in the middle of it and pause.

## 4. Known, and left as it is

**Could be noticed, but rarely**

- A permission prompt that covers the field leaves the old picture of the field there until the prompt is gone.
- A second computer that starts to look right after the lock may see nothing until something changes, for up to a
  minute. If it has the laptop pinned, the pinned screen can disappear there after two seconds.
- Whoever comes back while the display is still dark sees nothing instead of black until the display is on.
- A key that is held while a screen disappears loses its next press once. So does one on the lock screen if NumLock or
  Shift changed in between.
- Right-click, Back and Forward that are held during the lock can be let go of more than once. A menu can open after
  unlocking because of that.
- If Windows cannot store the approval of a new computer, only the other one lists the two as connected. Removing it
  there repairs that.
- The same digit held on two keyboards while it is unlocked counts as one.
- Switching back to a user who is still locked can take 30 seconds until the lock screen can be used.
- A helper that hangs and has to be ended can leave Shift, Ctrl or Alt down.
- Letting go is given up if Windows shows no desktop for 0.1 s, when the user is switched for example.
- Without the service, typing can be left out for a moment after unlocking.

**Installer**

- A cancelled update turns the lock screen off without a word. Running the installer again repairs it.
- It does not notice if the service ends right after it was started. The log says so.
- An update with `/DIR=` and another folder leaves the old `unborder-lock.exe` in the old one, without a service.
- For `C:\Program Files (x86)` or short names like `PROGRA~1`, the message about the unsafe folder is not quite true.
- In an unsafe folder, the uninstaller could be replaced by another program. Windows asks before it runs. So since
  0.1.
- Windows may start the service again by itself only after the next start of the PC.
- If an older version is in an unsafe folder, and an update into the usual folder with `/DIR=` is stopped half-way,
  the old start entry stays until the update is run again.

**Settings**

- Only one copy of damaged settings is kept.

**Log**

- It does not say when the lock screen works again after a break, or that a helper crashed after its first picture.
- An error while Unborder asks for its own rights counts as "no administrator rights".

**Inside the program**

- A message to the background program that was cut off in the middle ends the connection, which is then made again.
- Stopping the service while somebody looks takes a second.
- An earlier failure still counts after a quiet time, so the next one ends the helper at once. It is started again.
- While the display is dark, Unborder asks ten times a second whether the lock screen can be shown.
- There can only be one question about connecting at a time.
- If the encoder skips the last picture, letting go of it takes half a second, and it stays in memory. Some graphics
  cards only allow a few encoders, so after several times the picture could be encoded by the processor, or fail.
- A program that puts a removed computer back into the settings before Unborder runs as administrator again still gets
  it trusted. With normal rights, Unborder has no place to write that the program could not change, too.
- If an encoder cannot be started, a part of it stays in memory.

**Tests**

- On a computer without a graphics card, some of them pass without testing anything.
- `pictures_look_the_same_at_the_other_end` fails if the tests run four times at once.
- The limit in the test about sharing the graphics card is loose.
- `a_thread_that_is_busy_can_be_interrupted` can fail on a very busy computer.
- They leave small folders called `unborder-test-…` in the temporary folder of Windows.
- The tests that capture the screen fail if the display is off, because Windows gives no pictures then.
- No test covers a window of another program with the same title as the question about connecting.
