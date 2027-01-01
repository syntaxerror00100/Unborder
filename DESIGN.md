# How Unborder works

## Parts

There is one program with two roles. Whoever turns on [the lock screen](#the-lock-screen) also
gets a small second one.

- `unborder.exe --background` watches input, keeps the connections, and shows the icon in
  the notification area. It is what runs all day, so it is small: about 3 MB of memory and
  no processor time while nothing happens.
- `unborder.exe` shows the window. It is a separate process that displays what the
  background process tells it and sends back what the user clicked. A problem in the window
  cannot interrupt the mouse. They talk over a local connection, protected by a token that
  only the same user can read. Its file does not take over the rights of the folder, because
  some programs make accounts of their own and let them read the user's folders.

The background process runs as administrator unless that was turned off in the installer. The
system shields administrator programs from all others: with normal rights, other devices
could not control them, and the pointer could not leave this device while one is in front. The
sign-in task that the installer creates starts it this way. The window always runs with
normal rights, so that files can be dropped on it.

Running as administrator is only safe in `C:\Program Files`, where nobody but administrators can
change the program. With `/DIR=`, the installer can put it into another folder, where other programs
may be able to replace it. What they put there would have administrator rights at the next sign-in. So
outside of `C:\Program Files`, Unborder starts with normal rights, there is no service for the lock
screen, and the installer says so.

Files are always read and written with the user's normal rights. Otherwise any program could
have the background process fetch files for it that only administrators may see. This includes its
own settings and log. They are in the user's profile, where any program can replace a folder with a
link to another one. Folders are shown by the desktop for the same reason: opening one starts
whatever is registered for it, and every program can change that, too.

| File | What it does |
| --- | --- |
| `router.rs` | Decides where each input event goes. Pure logic, no system calls. |
| `engine.rs`, `engine/` | Connections, pairing, transfers, and what the window shows. |
| `secure.rs` | The encrypted link and the pairing code. |
| `discovery.rs` | Finds nearby devices. |
| `proto.rs` | All messages between devices. |
| `outbox.rs` | Messages waiting to be sent. Merges pointer movement if the network is slow. |
| `transfer.rs` | Files and large clipboard contents. |
| `screen.rs`, `engine/screen.rs` | Showing the screens of other devices. |
| `config.rs` | The settings, the paired devices and the key of this device. |
| `guard.rs` | Which devices may control this one while it runs as administrator. |
| `pins.rs` | Screens that stay on a monitor, and how the pointer gets on and off them. |
| `lock.rs` | Where input from others goes while this device is locked, what may be pressed there, and whether the field for the PIN may be shown. Pure logic, no system calls. |
| `menu.rs` | The menu at the top of a screen that is shown here: when it opens, and what is clicked. |
| `layout.rs`, `geometry.rs` | How the screens are arranged, and crossing their edges. |
| `platform/` | Everything that depends on the operating system. |
| `platform/windows/lock/` | The way of input to the lock screen, and of its picture back. |
| `unborder-lock.exe` | The service for the lock screen and its two helpers, a program of its own. |
| `ui/` | The window. |
| `update.rs` | Finds out whether there is a newer version. |

## Pairing

The goal is that pairing takes a click or two and one look, without typing anything, and is still
safe on a network with strangers in it.

1. Every device announces its name in the local network with small broadcast messages.
2. Clicking **Connect** opens an encrypted connection (Noise XX with X25519, ChaCha20-Poly1305
   and BLAKE2s). At this point it is private, but it is not yet certain who is at the other
   end.
3. Both devices derive six digits from that exact connection and show them. Somebody in the
   middle would need two separate connections, and those have different digits.
4. People confirm on both sides, and each device stores the public key of the other one.
   From then on the keys identify the devices. No code is ever needed again, and a device
   with another key is turned away, whatever it calls itself.

Six digits would be too few if an attacker could try many connections until the digits
happen to match. So each side first commits to a random number and only then learns the
other's. That leaves a single blind guess, with a chance of one in a million, and the people
at the screens would see it fail.

A stranger can ask to pair, but nothing else. Only one request is shown at a time. After one
that leads to nothing, others are refused for a while, and longer each time. This also goes for
requests that stop as soon as the digits could be known, and after a pairing that was started
here. Otherwise somebody could cut the connection right before the user confirms, and ask under
the same name. For the same reason, each request has a number that the answer has to come with, and
the button only works once the digits have been there for a second.

A request can also come while the user is writing. So the window appears on top of the others, but the
keyboard stays where it is, also if the request is over before the window is there. If the window
already had it, the button does not work until nobody has
typed for a second, and it only takes a key that came after such a pause.

Messages name the devices, so two of them never have the same name here. The second one gets a number.
Characters that cannot be seen are left out.

With **Visible to nearby devices** off, the device refuses all requests. It does not announce
itself either, except while a paired device is missing, so that the two find each other again. That
announcement has no name in it, but it does contain the public key, so the device can be recognised
by somebody who has seen it before.

Everything a stranger can take part in has a time limit that does not start over when something
arrives, and none of them can use up all the places for connections. There is always one left for
the addresses of paired devices.

Removing a device does not depend on its cooperation. It is told, so that it can remove this
one as well. But from that moment on nothing it sends has any effect, its file and screen
connections are closed, and after two seconds so is the last one. New connections from it are
turned away.

The private key is stored encrypted with the user's Windows account.

### While running as administrator

Then a paired device can do more here than the user's own programs. Those must not be able to add one.
But they can read the token of the window and send the same commands, and they can change the settings
file. So two things are different:

- A click on **Numbers match** is not enough. The background process asks once more in a window of its
  own, and the system does not let programs with fewer rights click in there. It asks only after the
  click, so that a stranger on the network cannot make it appear.
- The devices that the user has agreed to are also in the registry, below `HKLM\SOFTWARE\Unborder`,
  where only administrators can write. A device that is only in the settings file is removed at the
  start, and the window says so. The other way round, a device that is only in the registry was
  removed while Unborder ran with normal rights. It is taken out there at the start, so that nobody can
  bring it back by changing the settings file later.

Versions up to 0.3.0 did not have that list, so after the update all devices have to be connected
again once. The first start must not take them over from the settings file: another program could have
put one there. Asking would not help, because that program also chooses the name that the user would
see. The same goes for devices that were connected while Unborder ran with normal rights, if it runs as
administrator later.

## Connections

Each pair of devices keeps three connections: one for input and small messages, one for
files and clipboard contents, and one for the picture of a screen. A large file or a busy
screen therefore never delays the pointer.

The third one came later. Versions without it turn it away, and everything else works with
them as before. If it breaks, it is opened again without touching the others.

Paired devices connect as soon as they see each other's announcement. Anybody can make one of
those up, so the last address where the device has proven who it is comes first, and then all those
that were announced, not just the latest. If both try at once, the newest connection wins. A device
that has been silent for four seconds counts as gone, and all keys and buttons it was holding down
are released. So does one that takes nothing of what it is sent.

Somebody could announce an address of their own and pass everything on. They could not read it, but
they could cut it off whenever they like. So the device that connects says where it has looked, and
the other one refuses if that is not its own address. The user may have typed in the address of a
router, and then there is no other way. But somebody could also have taken over the address that the
device had before. So that one is only used without this condition after ten seconds of refusals, and
if the device is not announced anywhere else: in the same network, it would be heard by then. After
that, it is used right away until the program ends or the device is announced elsewhere. An address is
stored only if the device has confirmed that it is there itself. Older versions know nothing of all
this, so the protection begins when both have this one. They are 0.3.0 and before, and a 1.0.0 that was
withdrawn on the day of its release, 1 January 2027.

Two things are left. Where announcements do not arrive, whoever takes over the old address is in
between after ten seconds. And somebody who keeps announcing a device that is behind a router keeps it
from connecting. They could do so anyway, by disturbing the network.

Every device has the same arrangement, and the latest edit wins. An edit is later than the one
before it even if the clock of another device is ahead. A device only keeps the places of those it
is paired with, whatever the others send. If an edit from another device changes what is next to this
one, a message says so, also if it is changed back right away. Otherwise a device could lead the
pointer and the keyboard to itself while the user looks elsewhere. Devices also pass on what others
have changed while one was off, so the message cannot say for certain who it was.

## Input

The device whose mouse is being moved does all the thinking. It knows the screen sizes and
the arrangement, calculates where the pointer is on the other device, and sends that
position. The other devices only replay what they receive. This keeps the delay low: about a
quarter of a millisecond is added between the mouse and the network.

A device that has the pointer of this one cannot send input at the same time. If it does, the pointer
comes back first. Otherwise it could send back everything that is typed, and the user would not notice
that it goes through there.

This does not help if the pointer has to cross a device on its way to a third one. If that one in the
middle is in the wrong hands, it can say that its screen is wider than it is, keep the pointer, and
pass everything on. Whoever does not trust a computer should not pair it at all, and least of all place
it between two others.

While the pointer is elsewhere, the local one rests under a tiny invisible window without a
cursor. If the program ends unexpectedly, that window disappears and the pointer is back.

## The lock screen

Only the system can press anything on the lock screen, and Unborder runs as the user. So there is
a service, `unborder-lock.exe`, without network, window or settings. What has the rights of the
system should only be there for those who want it, so the installer adds it if they turn it on.
That is not a setting, because any program of the user can change those. If the service ends with an
error, Windows starts it again a minute later, because nobody would notice before they need it.

A service runs in a session of its own and cannot reach the screen of the user from there. So it
starts a helper in that session, and gives it the connection from the background process. What is
typed goes straight to the helper, and the service reads none of it. The helper ends when the
computer is unlocked. PINs pass through here, so nothing writes down a key. All that comes back is one
number at the start: that the helper can press keys, or which of its checks has failed. The log of the
background process has it.

Each end makes sure who is at the other one. Only the system and administrators may open the pipe.
So programs with normal rights cannot use it. The background process can, but only while it runs as
administrator. That is why the lock screen needs that option. Other computers are turned away, and
the service only serves the session that is at the screen and locked. While the service does not
run, any program can make a pipe with its name, to get the PIN. So before it sends anything, the
background process makes sure that the process at the other end is the one that Windows runs for
the service. It does not let that one act in its name.

The clock of the lock screen is on the desktop of the user, and the field for the PIN on a desktop
of its own. A thread can only see and press on the desktop that it is on, so the helper follows the
one that gets the input. Keys and clicks only go to `LockApp.exe`, the clock, or `LogonUI.exe`, the
field, from the Windows folder. A permission prompt is neither. The helper also only presses while
the system says for certain that the computer is locked, and asks that last, right before pressing.

Other programs of the user can see each key that is pressed where the clock is. So nothing that
could be part of a PIN is pressed there: Shift, Ctrl, Alt and Windows do nothing, and any other key
becomes a tap of Space, which opens the field. In the field, Shift, Ctrl, Alt and Windows stay down
as long as they are held, for capital letters. Shift, Ctrl and Alt also count there if they are held
since the clock. Every other key is pressed and let go of in one step, because letting go also tells
which key it was, and Windows can unlock between the two.

In the background process, letting go goes where the press went. The last digit of a PIN usually
comes up only after Windows has unlocked, and programs there must not see which one it was. What was
pressed before the computer was locked is still let go of, or the Windows key could stay down after
Windows + L.

Once the computer is unlocked, keys and clicks from others are left out for a moment. Windows takes
many PINs without Enter, and the Enter that follows would press something. So keys count again after
two seconds without any. A click counts after one second, and ends the wait for keys, too. Not
sooner, because one that was meant for the lock screen can come late when a face has unlocked the
computer.

Whoever has not turned this on must not notice any of it. Without the service, input and pictures go
the same way as before, also after unlocking. So they do while Unborder runs with normal rights,
because it can never open the pipe then.

A computer that sleeps cannot be reached. So with the lock screen turned on, it stays awake while
it is locked and plugged in, for up to four hours, but its screen may turn off. On battery it
sleeps as usual.

None of this protects from a program with administrator rights on the same computer. It can use the
pipe, too, but it could do all of this without Unborder. Programs on the computer whose keyboard is
used can see the PIN, like everything that is typed there.

### Showing the field for the PIN

The clock is on the desktop of the user, so the background process can capture it like everything else
there. Only the field needs the rights of the system. So the background process always asks Windows
first. If that refuses, and the computer is locked for certain, the pictures come from a second
helper. It has a pipe of its own, with the same checks at both ends.

It is a process of its own, because capturing needs the graphics driver, and that should not be where
PINs pass through. The pictures get to the background process in a texture that both use in turn. Only
the image of the pointer comes through the pipe. The encoding is done in the background process, so
that the media libraries never have the rights of the system.

The second helper hands over nothing but the field, and never goes to the desktop of the user. The
background process does not need it for the clock, and there it could see all the windows. It also reads
nothing from its connection, so nobody can tell it what to do. If something comes, it ends.

Each time it has captured something, it asks three things before the background process gets it: does
the system say for certain that the computer is locked, does the desktop of the field get the input,
and is `LogonUI.exe` from the Windows folder in front? A permission prompt is on the same desktop, and
only the last question keeps it out of the picture. Windows draws a moment later than it changes the
window in front, so after a prompt the helper waits a little and starts capturing again.

It ends when nobody looks any more, when another desktop gets the input, when it is not certain that
the computer is locked, or when capturing has not worked for two seconds. Then the background process
tries by itself again. For each lock, the log says once that the field can be shown, when the first
picture of it is there, and once for each reason why it cannot.

## Showing screens

Unless it is [pinned](#pinned-screens), the screen of another device is shown for exactly as long
as the pointer is on it, as decided by `router.rs`. There is no second state that could disagree.
So whatever brings the pointer back, be it the edge, a shortcut, locking, or a lost connection,
also hides the screen. Which edge leads there is the arrangement of the screens and not a separate
setting.

A picture takes this way:

1. The source copies its main screen with desktop duplication, which reports only changes. A
   program can do that only once at a time, so all devices that watch share it.
2. The graphics card converts it and encodes it as H.264, never larger than the monitor it is
   for. It does so every time the screen is drawn, up to 144 times a second, or as often as
   encoders are able to at that size. Without a suitable encoder, the processor does it, at most
   60 times a second.
3. The viewer decodes it on its graphics card and draws it in a window without a border, above
   everything else. The window never becomes the active one and takes no input.

Crossing the edge should not feel like starting something. So the connection is open and both
sides have their encoder, decoder and hidden window ready from the moment the devices connect.
A black picture is sent through once, because the very first one takes much longer than the
others. Nothing is captured until the pointer crosses. Every visit has a number, which comes
back with each picture. The window appears when the first one of this visit has been decoded,
so an old one that was still on its way is never seen.

Being ready takes memory, mostly for the video encoder: about 240 MB on the device whose
screen is shown and 100 MB on the one that shows it. It takes no processor time. Devices that
do not use this load none of it.

The pointer is not part of the picture. The device with the mouse knows where it is before the
other one does, so the viewer draws it itself. It is as quick as the local pointer, even if the
picture is a little behind.

Only as many pictures are on their way as fit in 50 milliseconds. If the network is slower than
that, pictures are left out instead of queued, and the delay stays short. When the screen stops
changing, a few more pictures are sent to make it sharp. The log of the device that shows the
screen tells how many pictures per second there were.

A device only sends its screen if its own settings allow that, which they do not at first.
Turning it off ends it immediately. Nothing about monitor inputs or display modes is touched.

It is always the main screen, because the user does not expect others to see another one. If the
screen of a third device is shown on it, that one has not agreed to be passed on. So its window is
left out of the picture for as long as anybody watches, and if it is pinned there, nothing is sent.

Shortly before Windows turns the monitors off, it dims them, and there may be no pictures of the
screen any more. So that has to end, too, when somebody wants to see it.

The video comes from another device, and the decoder of Windows was not made for videos that want to
do harm: some of them keep it busy forever. It has a thread of its own, and if it does not answer
for five seconds, the screen is taken away and that device is not shown again until the next start.
Videos that are larger than any that is ever sent are refused, because they take up a lot of memory.

### Pinned screens

A pinned screen stays when the pointer leaves. Its monitor should feel like one that is connected
to the other device, so it stops being part of this one:

- The router takes it out of this device's desktop. A pointer that would move onto that monitor
  goes to the other device instead, to the spot that is shown there, and comes back the same way.
  Where the monitor stands decides this, and not the arrangement. There are no dead corners, and
  the pointer covers the same distance on the monitor as on the one next to it.
- For all other devices, the arrangement still counts, and the pinned screen is part of this
  device: behind its monitor is whatever is next to this device, and who comes from there gets to
  the nearest monitor, whatever it shows.
- Other devices are told that the monitor does not exist. Their pointer could otherwise get lost
  behind the picture.
- A window that is being dragged stops at the edge, because it would end up behind the picture.
- If the screen disappears while the user is typing, the rest could end up in some window here, and
  it may be a password. So keys do nothing until the mouse is used or nothing is typed for 30
  seconds. That starts when the screen disappears, because people pause before they type a PIN. Two
  seconds without a key are enough if a device is suddenly gone whose screen is not pinned, if
  another device's pointer comes here, because a pinned screen stays then, or if the user has unpinned
  the screen, because they know about that.

This only applies while there is something to see, which the viewer reports. When the other device
is gone, cannot be captured, or does not allow it any more, the monitor belongs to this device again,
so there is never a monitor that shows this device's windows but does not let the pointer in.
Interruptions of up to two seconds are waited out, because programs that fill the screen cause them
all the time. If the other device cannot be captured because it is locked, it says so, and the picture
is gone at once. At least one monitor is always left for this device.

When [the field for the PIN](#showing-the-field-for-the-pin) opens or closes, its pictures come from
somewhere else, and that takes a moment. If this device heard about it, the pinned screen would
disappear, the pointer would come back, and the PIN could end up in a program here. So if the locked
device can show the field, it says nothing for about two seconds, and the last picture stays. The
locked one has to do this, because this one may have an older version. It also keeps its encoder,
because making a new one takes time, too. If there is still no picture after that, it says so, and the
monitor belongs to this device again. That also goes for a helper that runs but gives nothing, for
example because a permission prompt is in front.

The settings remember one pin for each monitor, and the last one that the user has pinned wins. A
pinned screen stays on its monitor when the arrangement changes. Every device can change that one,
and none may put itself in front of what the user is doing. Unplugging monitors does not change the
settings, so everything is back when they are.

The viewer puts its window in front again every second, because the taskbar comes to the front now
and then. Nobody touches the other device while the pointer is elsewhere, so its screen would turn
off after a few minutes. To prevent that, `Play` is repeated every 20 seconds as long as the
monitors of this device are on, and keeps the other screen on for a minute. If that is off already,
it is turned on. When everybody leaves, both turn their screens off.

A screen that stays on does not lock itself either, so this must come to an end. For a pinned screen,
`Play` is not sent while this device is locked, not even when the two have just found each other. Nor
is it if nobody has touched this device for an hour, because some monitors never turn off, or if it is
only on because another one has asked for its screen. Otherwise two devices that show each other's
screens would keep each other on forever.

All this relies on the device that watches. One that is paired and wants to keep another one on can do
that anyway, by moving its pointer. The setting that allows others to see the screen says so.

A device that is locked and can show the field for the PIN does not stay on for a repeated `Play`. A
lock screen that is always on is of no use to anybody. Windows does not say anything when the display
turns off. There are just no more pictures, and the last one could be seen for hours. So the locked
device sends a black one then, and the monitor stays pinned. It sends none if it has said before that
there is no picture, because by then the monitor belongs to the watching device again. After a black
one, capturing may fail for ten seconds before it says so: a graphics card that wakes up with the
display can need longer than two, and nothing old can be seen meanwhile.

The display is on again when the pointer moves there, or with the first `Play` of a visit, for which
the locked device moves the pointer by one pixel and back. While the field is there, only the helper
for keys can move it. The latest picture is sent again then, but only if it was captured while the
device was locked. Otherwise the picture stays black until there is a new one, so that nobody sees
again what was on the desktop before.

While the field is there and cannot be shown, the locked device cannot be captured. It keeps the
encoder and, after a while, only looks every few seconds whether it can again.

### The menu on a screen

The viewer draws a small menu over the picture, to pin the screen and to unpin it. The other device
does not know about it. The part of its screen underneath, often the tabs of a browser, has to stay
usable, so `menu.rs` is reluctant to open it: the pointer has to rest at the edge for a third of a
second, and a click before that belongs to the other device and keeps the menu away until the
pointer comes again. It opens by itself only when the pointer gets there for the first time and
when the screen has been pinned or unpinned, for two and a half seconds.

A small tab shows where the menu is. Whoever clicks what they see means that, so a click on the tab
opens the menu and is not sent on. The tab is only there together with the pointer: not on a pinned
screen that somebody just looks at, and not while a program there hides the pointer, as most do
when they play a film.

A click on the menu is taken out before the router sees it, and so is the release that follows,
wherever the pointer is by then. A click only counts once the menu has stopped sliding, because
until then it was meant for something else.

With only one monitor there is nothing to choose, and no menu.

### System libraries

The system libraries for this are loaded when they are first needed. Some editions of Windows
do not have all of them, and Unborder has to start there, too.

All libraries have to come from the system's own folder. Windows would look next to the program
first, where somebody could have put one with the same name, and Unborder may run as administrator.
For those that it starts with, both programs contain a setting that Windows reads before it loads
anything, see `_load_config_used`. A manifest can say it, too, but only with the variable
`%SystemRoot%`, and the user's programs decide about variables. That is also why both programs first
set this one to where Windows really is.

The setting does not count for what these libraries need themselves. `wtsapi32.dll` is the only one
where that matters, so it is loaded later. `tests/libraries.rs` puts a false one of every library that
the system has next to the programs.

## Clipboard

Copying only announces what is available. The contents are fetched when something is pasted,
so copying a large file costs nothing until it is needed. Short text is sent right away.
Contents that a program marks as private, as password managers do, never leave the device.
The others only learn that something was copied, and empty their clipboard.

While a program waits for contents from another device, no other program can use the clipboard. So
this ends after eight seconds without anything new, and after 30 in any case, which is about when
the system gives up, too. What arrives later is refused. Nobody can have a device fetch something
that they offer themselves, because then it would do that all the time.

A device only offers what was copied on itself, to those that it is connected with. It does not pass on
what came from another one. That one may not be paired with all of them, or not any more.

## Received files

Files arrive in a folder of their own, and always with a message, even if only some of them do. There
is one connection for files with each device. A second one replaces it, and what came through the first
one is over, with a message. The other device chooses the numbers of its transfers, so they only tell
them apart within one connection: the end of one cannot hide another one with the same number.
Nothing in there is ever replaced. If a name is taken, the new file or folder gets a number. A name
only counts as free once this transfer has taken it, because others can arrive at the same time. A
file has a different name until it is complete.

Names, sizes and dates come from another device. They cannot lead out of the folder, and neither a
strange date nor a thousand folders inside each other do any harm.

Files are marked like those from the internet, so that Windows asks before it runs a program or a
script. Pictures, films, plain text and documents without macros are not. They only show something,
Office does not let the user edit marked documents at first, and nearly all files come from the
user's own devices.

## Dragging files

When something is dragged past the edge, the drag goes on under the invisible window
mentioned above until the button is released. The system then tells that window which files
they were. Meanwhile the other device starts a drag of its own at the pointer, so the files
can be dropped on anything there. Their contents are fetched the same way as when pasting.

## The window

The window is drawn by the processor (`ui/raster.rs`), not the graphics card. It is small and
only redrawn when something changes. Using the graphics card would take hundreds of megabytes
of memory, and leaves the window empty on computers without a suitable driver.

## Settings

The settings, the paired devices and the key of this device are in one file, `config.json`. If there is
none, this is the first start, and the device gets a new key. A file that is there but cannot be read
must not be taken for that. It would be replaced, and all paired devices would be gone. Virus scanners
and backup programs can keep a file to themselves for a moment, so Unborder tries again for three
seconds. After that it does not start, and says why.

A damaged file is of no use, but it stays there as `config.damaged.json`. There is also a copy with
that name if the key cannot be opened, for example because the file comes from another computer. The
paired devices are gone then, because they know this one by the old key. If the file cannot be kept,
Unborder does not start either.

## New versions

When the window opens, it asks for `releases/latest` on GitHub. The answer is the address of the
latest release, which ends with its version, so there is nothing to download and nothing to tell
but the name of the program. If that version is newer, the window says so next to **Settings**. If
there is no answer, it says nothing.

This is the only thing that uses the internet. The window does it by itself, because the background
process may run as administrator. The button opens a fixed address in the browser, and nothing from
the answer except the three numbers is ever used.

So the tag of a release has to be `v` and the version in `Cargo.toml`, such as `v0.3.0`. Drafts and
pre-releases do not count.

## Supporting another operating system

1. Add a folder next to `src/platform/windows` with the same public functions: `input`, `power`,
   `clipboard`, `drag`, `screen`, `web`, `lock`, and the small ones from `mod.rs`, `shell.rs`,
   `rights.rs` and `guard.rs`.
2. Select it in `src/platform/mod.rs`.

Nothing outside `platform` calls the operating system directly, except that `ui/theme.rs`
looks for the Windows typeface and otherwise uses a bundled one. Keys are sent with their
Windows key codes and set-1 scan codes, so another system has to translate those.
