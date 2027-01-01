# Unborder

One mouse, one keyboard and one clipboard across all your computers.

Push the pointer past the edge of one screen and it continues on the next computer. The
keyboard goes with it. Copy on one computer, paste on another. None of that goes through the
internet, and there is no account.

[Download it, or try it out on the website](https://syntaxerror00100.github.io/Unborder/).

![The Unborder window with four computers side by side](docs/window-day.png)

## Install

Run `Unborder-setup.exe` on each computer, on Windows 10 (version 1809) or later, 64-bit.

The installer is not signed yet, so Windows may say that it **protected your PC**. Click **More info**,
then **Run anyway**. After that, Windows asks about an app from an unknown publisher. Only do this with an
installer from the [releases of this project](https://github.com/syntaxerror00100/Unborder/releases/latest).
If there is no **Run anyway**, the rules of your company or Smart App Control in Windows do not allow
unsigned programs.

Unborder starts when you sign in and lives in the notification area, near the clock. Closing
the window does not stop it. To do that, right-click the icon and choose **Quit**. The
installer also allows Unborder through the firewall.

### New versions

When you open the window, Unborder asks GitHub whether there is a newer version. If there is, the
top of the window says so, and **Download** opens its page. Run the installer from there on each
computer, over the old version. Your settings are kept. Your connected computers are, too, but after
an update from 0.3.0 or earlier you [connect them again once](#connect-two-computers), unless the
administrator option is off.

Nothing is downloaded or installed by itself, and Unborder does not use the internet for anything
else. GitHub sees your IP address, like any website you visit, and the name of the program. To turn
this off, open **Settings** and turn off **Look for new versions**.

## Connect two computers

1. Open Unborder on both. Each one shows up under **Nearby** on the other.
2. Click **Connect** on one of them.
3. Both screens show the same six digits. Click **Numbers match** on both. Then Unborder asks once
   more whether they are the same. Click **OK**.

That is all, and only once. From then on they reconnect by themselves whenever both are on,
also after a restart. Repeat this for every computer you want to add. With three or more, connect
each of them to every other one. Two that are only connected to the same third one do not share their
clipboard.

Then drag the screens in the window so they are arranged the way they stand on your desk.

The second question is there because other computers can also control programs that run as
administrator, and programs without such rights cannot click in it. It does not come if you have
turned that off in the installer.

After an update from 0.3.0 or earlier, connect your computers again once, unless you have turned
that off. Nothing is broken: Unborder removes them and says so in its window, because any program
could have added one to the old list. The same goes for computers connected while the administrator
option was off, if you turn it on later.

If a computer does not show up, use **Connect by IP address**. Some guest and company
networks do not let computers find each other.

## Use

| To do this | Do this |
| --- | --- |
| Move to another computer | Push the pointer past the edge of the screen |
| Move with the keyboard | <kbd>Ctrl</kbd>+<kbd>Alt</kbd>+<kbd>Shift</kbd>+<kbd>arrow</kbd> |
| Bring the pointer back | <kbd>Ctrl</kbd>+<kbd>Alt</kbd>+<kbd>Shift</kbd>+<kbd>Home</kbd> |
| Lock all computers | <kbd>Ctrl</kbd>+<kbd>Alt</kbd>+<kbd>Shift</kbd>+<kbd>L</kbd> |
| Copy text, images or files | Copy and paste as usual |
| Move files over | Drag them past the edge and drop them where you want, or copy and paste |
| See the other computer's screen | [Turn it on once](#see-a-laptops-screen-on-your-monitor), then push the pointer past the edge |
| Keep that screen on a monitor | [Pin it](#keep-it-there): click the pin on that computer or in the menu at the top of its screen, or press <kbd>Ctrl</kbd>+<kbd>Alt</kbd>+<kbd>Shift</kbd>+<kbd>P</kbd> while the pointer is there |
| Unlock another computer | [Turn it on once](#use-the-lock-screen), then push the pointer past the edge, press a key and type the PIN |
| Send files | Drop them on the window, or click a computer and choose **Send files…** |
| Remove a computer | Click it and choose **Remove** |

Files you send arrive in `Downloads\Unborder`. Windows may ask before it opens a program or a script
that came from another computer, as it does for downloads.

The pointer does not switch while you move a window or select text, while a game holds on to it, or in the
very corners of the screen, so it does not leave by accident.

## See a laptop's screen on your monitor

Unborder can show the screen of the computer that you are controlling on one of your own
monitors. Push the pointer past the edge, and the laptop fills the monitor. Come back, and
your own windows are there again. The monitor never switches its input or resolution.

Both computers need Unborder 0.2.0 or later.

1. On the laptop, open **Settings** and turn on **Let other computers show this screen**. It
   is off at first, because all computers you have connected can then see that screen.
2. On the computer with the monitors, open **Settings** and turn on **Show the screen of
   *laptop* here**.
3. Below that, choose the edge that leads to the laptop and the monitor to show it on. The
   edge is the same as in the arrangement of the screens, so changing one changes the other.

The laptop's screen has to stay on, so do not close the lid unless another screen is connected
to it. A cable, or Wi-Fi with a strong signal, makes the picture smoother.

### Keep it there

If you have two monitors or more, you can pin the laptop's screen to one of them. It then stays
there when the pointer leaves, and that monitor behaves as if it were connected to the laptop:
the pointer moves on and off it like between any two monitors.

- Click the pin on the laptop in the Unborder window. Click it again to let go.
- Or use the menu at the top of the laptop's screen. While the pointer is there, a small tab in the
  middle of the top edge shows where it is. Click that, or rest the pointer there for a moment, and
  pin or unpin the screen. The menu hides itself when you move on.
- Or press <kbd>Ctrl</kbd>+<kbd>Alt</kbd>+<kbd>Shift</kbd>+<kbd>P</kbd> while the pointer is on
  the laptop.

It is still pinned after a restart. If you have not chosen a monitor in the settings, it is the
one at the edge that leads to the laptop. Your own windows on that monitor stay behind the
laptop's screen until you unpin it.

While the laptop is off or out of reach, the monitor is yours as usual. The same goes while it is
locked and asks for your PIN or password, unless you
[let your other computers use its lock screen](#use-the-lock-screen). If a pinned screen disappears
while the pointer is on it, what you type is left out until you use the mouse or pause for 30 seconds.
That is so that the rest of a password does not end up in one of your own programs.

As long as the monitors of your computer are on and the laptop is not locked, its screen does not
turn itself off, and it does not lock itself. That ends soon after you lock your computer, or an hour
after you have used it the last time. For this, both computers need Unborder 0.3.0 or later.

## Use the lock screen

You can unlock a computer with the mouse and keyboard of another one. Here the laptop is the one
that gets locked. It needs Unborder 1.0.0 or later. It is best to update your other computers, too,
because the new version takes better care of what you type if a [pinned screen](#keep-it-there)
disappears.

Turn it on once:

1. Run the installer on the laptop.
2. Turn on **Let connected devices use the lock screen**. It is off at first, and can only be
   chosen together with **Let connected devices also control programs that run as
   administrator**. To turn it on or off later, run the installer again.

All computers you have connected can then use the laptop's lock screen. They still need your PIN.
It goes over the same encrypted connection as everything else you type, and Unborder does not write
it down. Programs on the computer whose keyboard you use can see it, like everything you type there.

When the laptop is locked:

1. Push the pointer past the edge that leads to it, as usual.
2. Press a key, such as <kbd>Space</kbd>, or click. As on the laptop's own keyboard, this only
   opens the field for the PIN. <kbd>Shift</kbd>, <kbd>Ctrl</kbd>, <kbd>Alt</kbd> and the Windows
   key alone do not open it.
3. Once the field is there, type your PIN or password.

If you [show the laptop's screen on your monitor](#see-a-laptops-screen-on-your-monitor), you see its
lock screen there, too, and a pinned screen stays. Otherwise, look at the laptop's own screen.

So that you can reach it, a locked laptop that is plugged in stays awake for up to four hours. Its
screen may still turn off, and is then black on your monitor, too. Move the pointer there to turn it
on again. On battery the laptop sleeps as usual, and Unborder cannot wake a computer that already
sleeps. Closing the lid or pressing the power button does what Windows is set to do, which is usually
sleep.

Also good to know:

- Right after unlocking, what you type from the other computer is left out until you pause for two
  seconds, or click a second or more after unlocking. That is so that the rest of a PIN does not
  end up in a program.
- After a restart, it does not work until somebody has signed in on the laptop. If somebody signs in
  there with Remote Desktop or switches to another user, it does not work until you are the one who
  is signed in at the laptop's own screen again.
- It does not work for users without administrator rights on the laptop, or if the laptop asks for
  <kbd>Ctrl</kbd>+<kbd>Alt</kbd>+<kbd>Del</kbd> to unlock.
- If somebody types on the laptop at the same time, the keys get mixed, as when it is not locked.

## Limits

- Permission prompts cannot be controlled from another computer. The
  [lock screen](#use-the-lock-screen) can, if you turn that on.
- When a computer's screen is shown on another one, that is always its main screen, without
  sound, and not if it is rotated. Permission prompts and protected videos are not shown. Neither
  are screens of other computers on it. If one is pinned to the main monitor, that computer cannot
  show its own screen elsewhere.
- Whoever may see a computer's screen also sees its lock screen, which can show your name and
  notifications.
- On a pinned screen, you only see the pointer that you move there from this computer, and not one
  that somebody moves on the laptop itself.
- If you turn off the administrator option in the installer, programs that run as
  administrator cannot be controlled, and the pointer cannot leave the screen while one is in
  front. Run the installer again to change it.
- Passwords copied from a password manager stay on that computer, if it marks them as private.
  Most do.
- Pasting is limited to 256 MB. There is no limit when you drag files or use **Send files…**.
- Controlling other computers from inside a virtual machine or a remote session is not
  reliable. The other way round works.

## If something does not work

- **Computers do not find each other.** Check that both are in the same network and that
  **Visible to nearby devices** is on. If you did not use the installer, allow
  `unborder.exe` through the firewall.
- **A paired computer stays offline.** Check that Unborder is running there.
- **The laptop's screen does not appear.** It has to be [turned on](#see-a-laptops-screen-on-your-monitor)
  on both computers. Unborder tells you so the first time you move the pointer there. If it is
  on, open the window: it shows a message if the laptop does not allow it or cannot do it. The
  mouse and keyboard work there in any case.
- **Unborder says that Windows is set to run it on another graphics card.** Windows only lets a program
  capture a screen with the graphics card that the screen is connected to. On the laptop, open
  **Settings > System > Display > Graphics**, choose **Let Windows decide** for Unborder or remove it
  from the list, and start Unborder there again.
- **The lock screen of a computer does not react.** Lock that computer, wait ten seconds, unlock it
  at its own keyboard and look at its log (see below). It should say
  `the lock screen can be used from other devices`, or why not. If it says nothing about that, you
  have no administrator rights there, or the option was not set up: run the installer again with both
  options on, and look out for a message. Restarting the computer and signing in can help, too.
- **You see the lock screen of a computer, but not the field for the PIN.** The field is only shown if
  you [let other computers use the lock screen](#use-the-lock-screen) there. If you do, open the field
  from here, wait ten seconds, unlock that computer at its own keyboard and look at its log. If it says
  `the lock screen can be shown on other devices`, that computer could capture the field. After
  `the lock screen cannot be shown on other devices:` comes the reason why it could not. If it says
  neither, the option may not have been set up. The point above tells what to do then.
- **Unborder could not start, and the message says “reading the settings”.** Another program may be
  using the file with the settings. Open Unborder again a little later. It does not start without its
  settings, because it would forget your connected computers.
- **Anything else.** The log is `%LOCALAPPDATA%\Unborder\unborder.log`. The settings are next
  to it, in `config.json`. Set `save_to` there to receive files in another folder. Quit Unborder before
  you change that file, or the change may be lost. If a mistake makes the file unusable, Unborder
  keeps it as `config.damaged.json` and starts over, without your connected computers.

## Build

You need [Rust](https://rustup.rs) 1.95 or later.

```
cargo build --release
cargo test
```

To make the installer, get [Inno Setup 6](https://jrsoftware.org/isinfo.php) and run:

```
ISCC.exe installer\unborder.iss
```

After changing dependencies, update the license list with
[cargo-about](https://github.com/EmbarkStudios/cargo-about):

```
cargo about generate about.hbs -o THIRD-PARTY.txt
```

The website is `docs/index.html`. [DESIGN.md](DESIGN.md) explains how it works, why pairing is safe, and how to support
another operating system.

## License

[MIT](LICENSE). The components it is built with are listed in
[THIRD-PARTY.txt](THIRD-PARTY.txt).
