# ADR 0004: One app, with a menu bar icon

- Status: accepted
- Date: 2026-12-04
- Issues: #24, #104, #106
- Amended: 2026-12-11, reserve the Dock icon for the editor from launch
  (decisions 4–6).
- Amended: 2026-12-11, keep one installation and run its editor on demand
  (decisions 1, 3–6).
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

In 0.7.11, closing the last window left graphics allocations in the
process. On a Mac with a live MK.2, graphics accounted for 437.4 MiB of
496.2 MiB while open, and the closed app still used 165.7 MiB after two
openings (#104). Releasing individual images cannot guarantee that the
window system or graphics driver releases all of its pools. Process exit
provides that boundary. Keep the one installation from #11 and #16 and
the one owner of the deck from #24.

## Decision

1. **One executable, one host, at most one editor.** The background host owns
   the per-user lock, tray, login item, bundled plugin installation, USB
   and the only plugin host. Its `deck` thread runs the same single-threaded
   Tokio loop as `baredeck run`. The host receives state on a watch channel
   and sends commands over mpsc. The main thread serves the tray. A hidden
   launch starts no editor.

   Show starts the same executable in a private editor mode with the host's
   version and config path. Both modes run the bundle signature check.
   Linux uses `/proc/self/exe` to run the same image even after replacement.
   Elsewhere the host uses its own absolute executable path, captured at
   startup. A different release refuses the request. If launch fails the
   deck stays available and the tray offers Quit so a fresh launch can
   pick up the installation.

   Two inherited pipes carry newline-delimited JSON. The host sends a
   snapshot at startup and on changes, including plugin faces, process IDs,
   login and icon errors and the current Show or Quit request. A slow reader gets
   the latest snapshot after the one in flight. The editor replies with
   Show acknowledgements, brightness previews, saved login changes, requests to reload, rescan
   plugins or restart one, and Quit. There is no listening editor endpoint,
   second plugin connection or configuration replica to synchronize.

   The host creates the default file once when needed. Each process reads
   deck.toml on its own watcher thread every 500 ms. File opens can block
   indefinitely (#26). After three seconds the app reports the outstanding
   read and keeps Quit available. Quit never joins a reader. The editor
   keeps ADR 0007's conflict checks and atomic saves. After a save it wakes
   the host's reader immediately. Only a brightness preview can precede
   a write. Losing the editor ends the preview and refreshes the file.
   Losing the host ends the editor without committing unfinished fields.
   On Quit the host gives pending login changes up to three seconds to finish.
2. **The deck waits for its Stream Deck.** A missing or unplugged Stream Deck
   is a state the app shows, not an exit: the deck retries until one appears.
   `baredeck run` shares the loop and behaves the same.
3. **Quit turns the deck off.** Quit, from the icon's menu or the window,
   ends the editor, clears every key, sets the brightness to 0, stops
   the deck thread and exits with status 0. Closing the host's pipe also
   tells the editor to exit if the host dies. On Quit the host waits up
   to three seconds before stopping an unresponsive child by its own handle.
4. **The icon comes from the `tray-icon` crate.** GPUI 0.2.2 has no tray or
   status item API: its source carries `src/platform/mac/status_item.rs`, but
   no module declares it, so it is not compiled and nothing public reaches it.
   `tray-icon` (0.28, from the Tauri project) gives one API on all three
   systems: `NSStatusItem` on macOS and `Shell_NotifyIcon` on Windows, both
   served on the main thread. On macOS the bundle declares `LSUIElement`
   so Launch Services starts it without a Dock icon. The host runs
   AppKit directly with accessory activation, including when run as a
   bare executable. It dispatches icon changes to the main queue and
   waits for the deck to stop on native Quit. GPUI 0.2.2 sets regular
   activation before the app's launch callback, too early for the host
   to prevent a second Dock icon. Its headless loop lacks the AppKit
   delegate that handles reopen.
   Windows dispatches messages directly without a DirectX device or a
   hidden GPUI window. On Linux the host uses tray-icon's `ksni` backend,
   a StatusNotifierItem over D-Bus that runs on its own thread. BareDeck
   turns off the default `libappindicator` backend, so building and running
   on Linux needs no GTK or AppIndicator libraries, and a desktop without a
   tray host simply shows no icon. A left click shows the window and a right
   click opens the menu, on all three systems (`with_menu_on_left_click(false)`
   since 0.5.2; tray-icon opens the menu on a left click by default on macOS
   and Windows). Clicks and menu choices arrive on tray-icon's event handlers
   and are passed to the host through a channel. On macOS tray-icon sends nothing
   for the Accessibility press (VoiceOver, Full Keyboard Access) while the menu
   is off the left button, so BareDeck sets the status item button's own
   target and action, which only that press reaches, to show the window
   (issue #32). The menu has the deck's status, Show BareDeck, and Quit.
   `show_menu_bar_icon = true|false` in `deck.toml`,
   optional and true when absent, hides it; the window has a switch that
   applies at once.
5. **Closing the last window ends the editor on every platform.** The
   editor finishes pending fields and slider edits before accepting close,
   keeps the window open if a save failed or conflicted, and waits for a
   confirmed plugin write. The host keeps running. Show focuses an open
   window. On Linux an inactive window is replaced in the same editor
   because Wayland can refuse activation without a token. A Show arriving
   during shutdown is retried after the child is reaped if the editor
   never acknowledged it. A failed startup alone is never retried in a loop.
   Only the editor runs GPUI on macOS, promoting itself to a regular
   app with the Dock icon and app menu. Elsewhere it keeps
   a Quit button even on desktops without a tray.
6. **One host per user.** At start the app takes an exclusive lock on a file
   in a private per-user directory (`File::try_lock`), held until it exits; the
   system releases it if the process dies. When the lock is taken, the launch
   asks the running copy to show its window and exits: through a Unix socket
   beside the lock on macOS and Linux, through a named event in the session's
   `Local\` namespace on Windows. `baredeck run` takes the same lock and,
   when it is held, says that BareDeck is already running and exits non-zero.
   On macOS, the host's AppKit delegate translates a reopen of
   `BareDeck.app` into the same Show request.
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

- Opening a window temporarily adds one process. Settings counts the host,
  editor and running plugins separately. Installation, login commands and
  release artifacts are unchanged.
- BareDeck gains `tray-icon` and, through it, `muda`; on macOS they use the
  `objc2` crates GPUI's dependencies already pull in, and on Linux `ksni`
  uses the `zbus` GPUI already pulls in.
- `baredeck service install|uninstall|apply` is gone. Its replacement is the
  switch, or `start_at_login` in the file, applied by the running app.
