# ADR 0003: macOS, Linux and Windows

- Status: accepted
- Date: 2026-12-03
- Superseded in part: 2026-12-04, ADR 0004 decision 8: login items restart
  BareDeck only after a crash.
- Amended: 2026-12-08, T3 Code moved into its plugin (#59; ADR 0006
  decision 8): decisions 1 to 3, and decision 6's `t3.cmd`, now describe the
  T3 Code plugin (`plugins/t3code`), which keeps `polling` and `getrandom`
  and runs `t3.cmd` without a console. BareDeck itself no longer uses
  `polling`, and uses `getrandom` only to name the temporary folders it
  installs plugins through (`src/plugin/install.rs`).

## Context

ADR 0001 put macOS first. T3 Code also runs on Windows and Linux, and people
who use it there want the same deck. The macOS build relied on Unix-only
pieces: `libc::poll` on the T3 Code socket and a Unix socket pair to wake it
for a key press, `getentropy` for command IDs, file modes for the token, a
launchd agent for starting at login, and `/usr/bin/open` for thread links.

## Decision

1. **One wait on every system.** The T3 Code reader waits through the
   `polling` crate (kqueue, epoll or IOCP) for data, its deadline, or a key
   press, which calls `Poller::notify`. A flag set before the notification
   says a press is queued, so a press that arrives with data, or between
   waits, is never lost. It still uses no CPU while nothing happens.
2. **Command IDs from `getrandom`.** It was already in the dependency tree.
3. **The token is private by the system's own means.** On Unix the reader
   refuses a token file other users can read (mode 0600). On Windows the token
   lives in the user profile, which only its owner and administrators can read
   by default, so there is no mode to check.
4. **Each system's own login item, behind one `apply`.** The rules from ADR
   0002 (install refuses next to another login item; a login item that runs
   another deck is left alone) live once in `service.rs`; each system supplies
   install, uninstall, the installed definition, and how to tell which deck it
   runs.
   - macOS: the launchd agent, unchanged.
   - Linux: a systemd user unit, `Restart=always` with `RestartSec=30`, logging
     to the journal. A `baredeck.service` that is a symlink belongs to a
     configuration manager such as Home Manager, so it is another login item.
   - Windows: a value under the user's `Run` key, which needs no
     administrator rights (a Task Scheduler logon trigger does). It runs
     `baredeck run --keep-alive`, a supervisor that runs the deck as a child
     with no console window, restarts it 30 seconds after it exits like
     launchd and systemd do, and appends its output to
     `%LOCALAPPDATA%\baredeck\baredeck.log`. The supervisor leaves the console
     Windows gives a program started at login, so no window stays open.
     `uninstall` sets a named event the supervisor waits on and waits for its
     named mutex to go; nothing searches for processes by name.
5. **Links open with the system's handler:** `open` on macOS, `xdg-open` on
   Linux, `url.dll,FileProtocolHandler` on Windows.
6. **The window leaves its console on Windows.** The window and the deck are
   one console program (ADR 0002, amended), so the command line keeps its
   output; opened from Explorer, the window leaves the console Windows gave it,
   as the supervisor does at login, and runs `t3.cmd` without a console.
   (The window was first a separate program, `windows_subsystem =
   "windows"`.) T3 Code installs its command line as
   `~/.t3/bin/t3.cmd` on Windows (`launcherPath` in T3 Code's
   `apps/desktop/src/app/DesktopCliShim.ts`).
7. **CI builds and tests all three** on GitHub-hosted macOS, Ubuntu and
   Windows runners for every pull request and push to `main`. Tests that need
   Unix file modes or macOS's `plutil` run only there.

## Consequences

- The daemon gains `polling` and `getrandom` and drops `libc`; on Windows it
  also links `windows-sys`.
- On Windows a console window can flash for a moment at login before the
  supervisor leaves it, and when the window is opened from Explorer.
- On Linux the user needs a udev rule to reach the deck without root; the
  README gives it.
- Login on Linux and Windows is tested by CI only as far as the login item's
  contents; installing a real login item is checked by hand on those systems.
