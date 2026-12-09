# ADR 0004: One app, with a menu bar icon

- Status: accepted
- Date: 2026-12-04
- Issue: #24
- Supersedes: ADR 0002 decisions 4, 7, 8 and 11, the runtime half of
  decision 2, and the 500 ms reload as the window's way to reach the deck
  (decision 6); ADR 0003 decision 4's restart rule.
- Amended: 2026-12-08, the window keeps its Quit button only off macOS,
  where there is no app menu or ⌘Q (ADR 0007 decision 3): decision 5.
- Amended: 2026-12-08, T3 Code moved into its plugin (#59; ADR 0006
  decision 8): the deck's state no longer says whether T3 Code is connected,
  and the menu's status line speaks only of the deck, for example "Deck
  running", "Stream Deck unplugged", "Deck stopped" or "deck.toml has a
  problem".

## Context

Since ADR 0002, BareDeck runs as two processes: the window, and a hidden deck
that a login item starts (`baredeck run`). The window watches T3 Code a second
time as a viewer, and its "Start when I log in" switch, on Save, both starts
or stops the deck and adds or removes the login item. Nothing on screen says
whether the deck is running. People who install BareDeck from this public
repository found that confusing, and the owner rejected it.

OpenDeck (`nekename/OpenDeck`, `src-tauri/src/main.rs`) is one app: a tray
icon with Show and Quit, closing the window hides it, "Start at login" is a
separate setting that starts the app hidden, and opening the app again shows
the running copy's window. BareDeck adopts that model on macOS, Linux and
Windows.

## Decision

1. **One process.** Opening BareDeck starts the deck and shows the window.
   The deck runs on its own thread, `deck`, inside a single-threaded Tokio
   runtime, the same loop `baredeck run` runs on the main thread. GPUI keeps
   the main thread, which AppKit requires and which runs the platform event
   loop the tray icon needs on macOS and Windows. The two talk through Tokio's
   runtime-agnostic channels, which GPUI awaits on its main-thread executor as
   the window already did with T3 Code's views:
   - deck to app: a `watch` channel with the deck's state: the view it shows,
     whether T3 Code is connected, and whether a Stream Deck is open;
   - app to deck: an `mpsc` channel of commands: use this config, and quit.
   The window reads the deck's own state. There is at most one T3 Code
   connection, the deck's, and only while a key uses T3 Code, so the window
   no longer watches as a viewer and `Role::Viewer` goes. Edits reach the
   running deck as they are made; Save writes `deck.toml`, which stays the
   record that is kept. The deck still rereads
   the file every 500 ms (ADR 0002 decision 6) for edits made elsewhere.

   The app loads `deck.toml`, checks whether it can write it and reads its
   token file on a third thread, `deck.toml`, which rereads the file every
   500 ms and sends each change to the main thread through a Tokio channel
   (#26). Opening a file can block indefinitely: a held-back privacy check,
   stalled sandbox or TCC daemons, a network or external volume, a FIFO. On
   2026-12-05 a login item sat for ten hours in `open(deck.toml)` on the main
   thread, with no icon, no window and no log line, and a restart had to
   force-quit it. The main thread never waits on the `deck.toml` thread, so
   the icon, the window and Quit work while a read is outstanding; a read
   outstanding for more than 3 seconds is shown and logged as "Waiting to
   read deck.toml (<path>)", and Quit exits without joining the thread. Save
   and the two switches still check and write the file on the main thread
   when clicked.
2. **The deck waits for its Stream Deck.** A missing or unplugged Stream Deck
   is a state the app shows, not an exit: the deck retries until one appears.
   `baredeck run` shares the loop and behaves the same.
3. **Quit turns the deck off.** Quit, from the icon's menu or the window,
   clears every key, sets the brightness to 0, stops the deck thread and exits
   with status 0.
4. **The icon comes from the `tray-icon` crate.** GPUI 0.2.2 has no tray or
   status item API: its source carries `src/platform/mac/status_item.rs`, but
   no module declares it, so it is not compiled and nothing public reaches it.
   `tray-icon` (0.28, from the Tauri project) gives one API on all three
   systems: `NSStatusItem` on macOS and `Shell_NotifyIcon` on Windows, both
   served by GPUI's main-thread event loop, and on Linux its `ksni` backend,
   a StatusNotifierItem over D-Bus that runs on its own thread. BareDeck
   turns off the default `libappindicator` backend, so building and running
   on Linux needs no GTK or AppIndicator libraries, and a desktop without a
   tray host simply shows no icon. A left click shows the window and a right
   click opens the menu, on all three systems (`with_menu_on_left_click(false)`
   since 0.5.2; tray-icon opens the menu on a left click by default on macOS
   and Windows). Clicks and menu choices arrive on tray-icon's event handlers
   and are passed to GPUI through a channel. On macOS tray-icon sends nothing
   for the Accessibility press (VoiceOver, Full Keyboard Access) while the menu
   is off the left button, so BareDeck sets the status item button's own
   target and action, which only that press reaches, to show the window
   (issue #32). The menu has a status
   line (deck connected, T3 Code offline, Stream Deck unplugged), Show
   BareDeck, and Quit. `show_menu_bar_icon = true|false` in `deck.toml`,
   optional and true when absent, hides it; the window has a switch that
   applies at once.
5. **Closing the window hides it; the deck keeps running.** GPUI 0.2.2
   decides what happens when the last window closes per system, so each gets
   the means it allows:
   - macOS: the window really closes, which frees it, and the app no longer
     quits when it does. The app switches to the accessory activation policy
     while no window is open, so its Dock icon goes away, and back to regular
     when the window opens.
   - Windows: GPUI ends its message loop when the last window closes, so the
     app keeps one window that is never shown (`show: false`) for its whole
     life, and the real window closes and frees as on macOS.
   - Linux: GPUI ends its event loop when the last window closes and maps
     every window it opens, so there is no window to hide behind. Starting
     hidden opens no window; once opened, closing the window minimizes it.
     Showing it, unless it is already the active window, opens a fresh
     window and then removes the old one, because Wayland compositors refuse
     to raise a window for an app that asks without an activation token.
   Unsaved edits live in the app, not the window, so reopening shows them.
   The window has a Quit button, so the app works fully without the icon.
6. **One copy per user.** At start the app takes an exclusive lock on a file
   in a private per-user directory (`File::try_lock`), held until it exits; the
   system releases it if the process dies. When the lock is taken, the launch
   asks the running copy to show its window and exits: through a Unix socket
   beside the lock on macOS and Linux, through a named event in the session's
   `Local\` namespace on Windows. `baredeck run` takes the same lock and,
   when it is held, says that BareDeck is already running and exits non-zero.
   On macOS, opening `BareDeck.app` again also shows the window through
   GPUI's reopen callback.
7. **Start at login means only that.** `start_at_login` stays in `deck.toml`
   (the config denies unknown fields, so existing files must still load). It
   now says only whether BareDeck starts at login. The switch applies as soon
   as it is flipped, writing the field and the login item without Save. The
   app also applies the field whenever it loads or reloads the file, so a hand
   edit takes effect while it runs. The login item starts
   `baredeck --hidden --config <path>`: the deck and the icon, no window. A
   login item that BareDeck wrote for 0.3 (`run --config`, restarted always)
   is replaced with the new one; a login item that runs another deck file is
   left alone, and when another login item starts BareDeck (ADR 0002
   decision 8's `other_agent`), the switch says so and stays off. (Since
   0.5.0 it is disabled but shows the file's `start_at_login`, so it no
   longer reads as off when the file says on.)
   `baredeck service` goes: nothing needs it once the app applies the field.
8. **Restart only on a crash.** Quit exits 0, and a login item must not undo
   it. launchd: `KeepAlive = { SuccessfulExit = false; }`. systemd:
   `Restart=on-failure`, in a user unit wanted by `graphical-session.target`,
   since BareDeck needs the desktop. Windows: the `--keep-alive` supervisor
   starts the app again only after a non-zero exit. Each keeps its 30-second
   delay.
9. **`baredeck run` stays** as the headless deck for machines with no
   desktop. It has no window, icon or login item; such a machine runs it under
   its own service manager.

## Consequences

- One process holds the deck, the icon and, while it is open, the window.
  Memory with the window closed is measured on #24 against the 0.3.1 deck
  (about 19 MB resident) and the 0.3.1 window plus deck (about 100 MB).
- BareDeck gains `tray-icon` and, through it, `muda`; on macOS they use the
  `objc2` crates GPUI's dependencies already pull in, and on Linux `ksni`
  uses the `zbus` GPUI already pulls in.
- On Linux the window minimizes rather than hides once it has been opened,
  until GPUI can keep its event loop running with no window.
- `baredeck service install|uninstall|apply` is gone. Its replacement is the
  switch, or `start_at_login` in the file, applied by the running app.
