# BareDeck

Lean, native Rust software for the Elgato Stream Deck. No browser engine, no
Node.js, no window running in the background: one small program that talks to
the deck over USB, draws each key itself, and redraws a key only when what it
shows has changed.

> Status: early. First-party plugins come with it for T3 Code (live thread
> status, keys that blink when an agent is waiting on you, new thread, model,
> effort, five-hour and weekly usage limits), UniFi Network, Grafana and,
> on macOS, System Monitor.

## Why

Existing Stream Deck software is heavy. Measured on an Apple Silicon Mac in
December 2026, OpenDeck 2.14.3 driving a 15-key Stream Deck MK.2 with its
window closed used:

| | Idle | One key blinking |
|---|---|---|
| CPU | 1.8% of one core | 4.0% of one core |
| Memory | 679 MB | 704 MB |

Most of that memory is a web engine (about 470 MB): OpenDeck draws every key on
an HTML canvas in a hidden web page, and each plugin runs in its own Node.js
process. Elgato's own app has the same shape.

BareDeck on the same Mac, the same deck and the same live T3 Code server, with
the equivalent monitoring keys (CPU time over 60 seconds, memory as the
`footprint` tool reports it):

| | Idle | Keys blinking for a waiting thread |
|---|---|---|
| CPU | 0.00 s in 60 s, and 0.00 s for the plugin | 0.15% of one core |
| Memory | 19 MB, plus 4 MB for the T3 Code plugin | 19 MB, plus 4 MB |
| Processes | 2: BareDeck and the T3 Code plugin | 2 |

BareDeck's figures were taken while T3 Code was still built in, with the deck
attached. Moving T3 Code into its plugin left BareDeck's own CPU unchanged and
lowered its memory: with no Stream Deck attached, the headless deck
(`baredeck run`) went from 4.8 MB to 3.6 MB. The plugin's were taken with the
same keys against the same server. A blinking key
costs the plugin nothing: it asks once, and BareDeck alternates the two frames
itself.

The background host and editor run separately. In December 2026 we measured
the release build on Apple silicon with macOS `footprint`. We changed the
layout on the same host, running each plugin alone for a minute. USB access
was blocked, so the host retried the device connection. System Monitor read
local counters. The other plugins had no accounts configured.

| Layout | Host | Plugin | Editor |
|---|---:|---:|---:|
| Empty | 17.1 MiB | — | Closed |
| System Monitor Overview | 18.9 MiB | 2.4 MiB | Closed |
| UniFi clients | 21.5 MiB | 2.7 MiB | Closed |
| Grafana firing alerts | 20.2 MiB | 2.6 MiB | Closed |
| T3 Code Overview | 18.7 MiB | 2.6 MiB | Closed |
| System Monitor Overview with the window open | 20.9 MiB | 2.2 MiB | 399.6 MiB |

The editor owns the window's graphics allocations. Closing it ends that
process. Settings includes the editor in the total while it is open.

We measured the headless host (`baredeck run`) for a minute per layout in
isolated profiles with USB access blocked and no accounts configured.
With one Storage key set to All, System Monitor used 0.31 seconds of CPU
in that minute. With one usage key, the T3 Code plugin used 0.00 seconds.

| Headless layout | Host | Plugin |
|---|---:|---:|
| Empty | 5.9 MiB | — |
| System Monitor Overview | 9.1 MiB | 2.9 MiB |
| System Monitor Storage | 9.0 MiB | 3.1 MiB |
| UniFi clients | 7.3 MiB | 2.7 MiB |
| Grafana firing alerts | 6.2 MiB | 2.6 MiB |
| T3 Code usage limits | 6.4 MiB | 2.8 MiB |

## Design

- **One native host process**, plus one small native process for each plugin
  the deck uses. USB access through
  [`elgato-streamdeck`](https://github.com/OpenActionAPI/rust-elgato-streamdeck).
  Keys are drawn in Rust and sent as the small JPEGs the device expects.
- **Declarative configuration.** A config file says what each key does, so a
  deck can live in version control or a Nix configuration.
- **Integrations as native plugins.** T3 Code, UniFi Network, Grafana and
  System Monitor (macOS) ship as first-party plugins. They are native programs
  that speak the OpenAction protocol, with no web view or JavaScript runtime. A
  deck without plugin keys runs no plugin code: no thread, socket or timer.
- **Nothing heavy in the background.** One process drives the deck and shows
  a menu bar or tray icon. The same program runs the editor in a separate
  process only while its window is open.
- **macOS, Linux and Windows**, each checked by CI on every change.

See [`docs/adr/0001-architecture.md`](docs/adr/0001-architecture.md).

"Stream Deck" and "Elgato" are trademarks of Corsair; BareDeck is an
independent project that works with their hardware.

## Running it

You need macOS, Linux or Windows, a 15-key Stream Deck MK.2, and, for the
example deck's T3 Code keys, the T3 Code desktop app running on the same
computer. The T3 Code plugin finds T3 Code by itself. The easiest way in is to
open BareDeck (below), which does steps 2 and 3 for you (after `cargo install`,
install the T3 Code plugin first, as step 3 shows).

1. Install BareDeck:

   - macOS, with Homebrew: `brew trust --tap divmode/tap` (Homebrew loads
     casks only from taps you trust), then
     `brew install --cask divmode/tap/baredeck`. This puts `BareDeck.app` in
     Applications and the `baredeck` command on your PATH. The app is not
     notarized, so allow its first launch once in System Settings, Privacy &
     Security, "Open Anyway"
     ([Apple's instructions](https://support.apple.com/en-us/102445));
     `brew upgrade` keeps that approval, quits the
     running BareDeck and opens the new one. Installed with the formula before
     0.6.1? Switch once: quit BareDeck, delete any copy you made in
     `~/Applications`, run `brew uninstall --formula baredeck`, install the
     cask and open BareDeck from Applications. To remove it with its login
     item, use `brew uninstall --zap --cask baredeck`.
   - Linux, with Homebrew: `brew trust --tap divmode/tap`, then
     `brew install divmode/tap/baredeck`.
   - macOS, by hand: the macOS archives on the
     [releases page](https://github.com/DivMode/baredeck/releases) hold
     `BareDeck.app`; its command is `BareDeck.app/Contents/MacOS/baredeck`.
     Move it into Applications before opening it. The app is not notarized,
     so macOS blocks it the first time when the archive came through a
     browser; allow it once in System Settings, Privacy & Security, "Open
     Anyway" ([Apple's instructions](https://support.apple.com/en-us/102445))
   - Every release of `BareDeck.app` is signed with one identity, so macOS
     asks for a permission, such as reading a deck on an external drive, only
     once for all releases. A `BareDeck.app` with any other signature, such as
     one you bundled yourself, is a different app to macOS and would ask
     again, so it refuses to run before it reads any file. Run the bare
     `baredeck` program you built instead.
   - Linux, by hand: the Linux archives on the releases page hold the
     `baredeck` binary, with the first-party plugins in `plugins/` beside it.
     Keep that folder next to the binary.
   - Any system, from crates.io: `cargo install --locked baredeck`
     (`--locked` keeps the dependency versions CI tested). This installs
     BareDeck alone, without the first-party plugins (see
     [Plugins](#plugins)).
   - From a checkout: `cargo install --locked --path .`, also without them.

   Building with cargo needs the Xcode Command Line Tools on macOS, and on
   Linux `pkg-config`, `libudev-dev` and the X11, Wayland, xkbcommon,
   fontconfig and Vulkan development packages the window needs (or your
   distribution's equivalents; the list is in
   [`.github/workflows/ci.yml`](.github/workflows/ci.yml)). The Linux
   binaries from Homebrew need the same libraries' runtime packages, and
   glibc 2.35 or later. On Linux, also let your user
   reach the Stream Deck with this udev
   rule, saved as `/etc/udev/rules.d/70-streamdeck.rules`; then unplug the deck
   and plug it in again:

   ```
   SUBSYSTEM=="hidraw", ATTRS{idVendor}=="0fd9", TAG+="uaccess"
   ```

2. Give the T3 Code plugin a token, or let it issue one itself. When the
   token file is missing or T3 Code rejects the token, the plugin runs T3
   Code's own `~/.t3/bin/t3 auth session issue` (`t3.cmd` on Windows) and
   writes the new token there (mode 0600). If you prefer to issue the token
   yourself (for example, to omit `orchestration:operate` for a read-only
   deck), redirect `t3` into the token file so it never appears on screen:

   ```sh
   mkdir -p ~/.config/baredeck
   (umask 077; ~/.t3/bin/t3 auth session issue --label BareDeck --ttl 365d \
     --scope orchestration:read --scope orchestration:operate \
     --token-only > ~/.config/baredeck/token)
   ```

   On Windows, in PowerShell:

   ```powershell
   New-Item -ItemType Directory -Force "$HOME\.config\baredeck" | Out-Null
   & "$HOME\.t3\bin\t3.cmd" auth session issue --label BareDeck --ttl 365d `
     --scope orchestration:read --scope orchestration:operate `
     --token-only | Out-File -Encoding ascii "$HOME\.config\baredeck\token"
   ```

   Your user folder is private to you on Windows, so the token is too.

   `orchestration:read` lets the deck show thread status and usage;
   `orchestration:operate` lets the control keys act (see below). The session
   appears in T3 Code's settings, where you can revoke it. When a token
   expires or is revoked, the plugin replaces it with one that has both
   scopes. For a read-only deck, leave out `operate`, keep the token in another
   private file, and make the token file a symbolic link to it; the plugin
   never replaces a link, so issue a new token before it expires.
3. Copy [the example config](examples/t3-deck.toml) to
   `~/.config/baredeck/deck.toml`. Its `[plugins."com.divmode.t3code"]` table
   sets `token_file = "~/.config/baredeck/token"` (an absolute path, or `~/`
   for your home folder, so a deck kept in a shared repository needs no user
   name) and leaves `origin` unset so the plugin finds T3 Code automatically:
   each time it connects it reads the address T3 Code wrote when it started, in
   `~/.t3/userdata/server-runtime.json`, and follows T3 Code to a new port. The
   plugin only reads that file. To use a fixed address instead, set
   `origin = "http://127.0.0.1:3773"`, or `[::1]` for IPv6. Either way the
   address must be plain `http` on this computer (a loopback address); the
   plugin refuses any other, from `deck.toml` or from T3 Code's runtime file,
   so the token never leaves the computer.

   If you installed BareDeck with `cargo install`, also install the T3 Code
   plugin (the release archives, Homebrew and `BareDeck.app` bring it):

   ```sh
   baredeck plugin install github.com/DivMode/baredeck/com.divmode.t3code
   ```
4. Quit any other application using the Stream Deck, such as Elgato's app or
   OpenDeck, then open BareDeck (below).

The Unseen and Most urgent keys open threads in T3 Code desktop.

### Opening BareDeck

Open `BareDeck.app` on macOS, or run:

```sh
baredeck                             # ~/.config/baredeck/deck.toml
baredeck --config path/to/deck.toml
```

Without a config, BareDeck writes a starting `deck.toml`, from the example,
with `start_at_login = true` and the T3 Code plugin configured with
`token_file = "~/.config/baredeck/token"`. When that token file is missing, or
T3 Code rejects the token, the T3 Code plugin runs T3 Code's own
`~/.t3/bin/t3 auth session issue` and writes the new token there (mode 0600),
so `deck.toml` is all there is to set up. Then BareDeck drives the deck and
shows its window and an icon in the menu bar (macOS) or the system tray (Linux,
Windows). Clicking the icon shows the window, and so does pressing it with
VoiceOver or the keyboard on macOS; right-clicking it opens its menu, which
says what the deck is doing (such as "Deck running" or "Stream Deck unplugged")
and has Show BareDeck and Quit BareDeck.

On macOS, only the editor appears in the Dock. The background host uses
the menu bar. Closing the window ends the editor and releases its graphics
memory. The deck, plugins and icon keep running. Show BareDeck, or opening BareDeck
again, brings the editor forward or starts it if closed. There is only one
host and at most one editor, both from the same installation. Quit BareDeck
clears the keys, turns off the backlight and exits both processes. Choose
Quit from the icon, the app menu or Cmd-Q on macOS, or the window's title
bar on Linux and Windows. BareDeck keeps running if you unplug the Stream
Deck and finds it within a few seconds of plugging it back in.

The "Show the icon in the menu bar" switch in Settings ("in the tray" on Linux
and Windows; `show_menu_bar_icon` in `deck.toml`) hides the icon. Without it,
open BareDeck again to show the window. On Linux the icon is a
StatusNotifierItem: KDE, most other desktops and GNOME with the AppIndicator
extension show it; a desktop with no tray shows none. See
[`docs/adr/0004-one-app.md`](docs/adr/0004-one-app.md).

If the deck stays dark, the window says why: a `deck.toml` that can't be read
fills the window with the reason, and the status line at the bottom says when
no Stream Deck is plugged in (another app may be holding it) or the deck has
stopped. When a plugin cannot connect, its keys say
why on the deck itself (see [T3 Code plugin](#t3-code-plugin)), and its log in
`~/.config/baredeck/plugin-state/<uuid>.log` has the details.

### Editing the deck

`deck.toml` is the deck. The window shows the 15 keys in the middle exactly as
the Stream Deck draws them, live from their plugins, the selected key's name,
description, settings and Clear key underneath, and every installed plugin's
actions on the right. The editor numbers the keys 1–15 from left to right,
top to bottom, and highlights the selected number and border. Click a number
beside an action to select that key. **Unused** means no key uses the action.
The dot beside a plugin shows its status. Select a key and click an action's
name, drag an action onto any key, or drag one key onto another to swap them,
settings and all. The editor has no settings of its own. Everything it shows
comes from the file, and every change is a line you could also edit by hand.

The Settings button at the top of the window (or Cmd-, on macOS, Ctrl-, on
Linux and Windows) opens Settings in the same window, with a section list on
the left. If the selected key belongs to an installed plugin, Settings opens
that plugin and highlights the key. Otherwise it opens **General**.
Click a numbered key heading in Settings to select it on the deck.
**Done** and the mouse Back button both return to the keys.
On macOS you can also press **⌘[**.

- **General.** Resource usage shows the total memory and CPU used by BareDeck
  and its plugins, with separate figures for the background host, the editor,
  the plugins together and each plugin the keys use. Click a plugin to open
  its settings. Readings refresh every two seconds. CPU is measured per
  core, so the total can exceed 100%. A dash means a reading is missing,
  including CPU until the second reading. General also has "Start when I log
  in", the icon's switch and the deck file's path.
- **Stream Deck.** Brightness.
- **One section per installed plugin**, whether or not a key uses it: whether
  the deck runs it, its memory and CPU use and Restart (or that no key uses
  it), the settings all its keys share (such as UniFi Network's console and API
  key file or T3 Code's address and token file), and Update when it came from
  GitHub. You can also change each key's choices and switches here. Select
  the key in the deck grid to edit its text, numbers and file paths. Each
  plugin's heading in the action list links straight to its Settings section.
- **Install a plugin.** Installing plugins from GitHub.

There is no Save button: every finished edit writes `deck.toml` at once,
changing only the edited values and keeping your comments and layout. Clicks,
drops, swaps, Clear key and switches write immediately; the brightness slider
previews on the deck while dragged and writes on release; text fields wait for
Return, or for you to leave the key, the Settings section or the window (the
field says when what you typed is not saved yet), so a half-typed address or
file path reaches neither `deck.toml` nor the deck nor a plugin. If the file
changed since the window read it, the write refuses and offers "Reload from
file". Whenever there is no unwritten edit, BareDeck checks the file every
500 ms and reloads changes made in a text editor automatically. If an edit is
invalid or the file is
temporarily unavailable, the deck keeps the last valid version. Writes follow
symbolic links to the final target. Both the target file and its directory must
be writable, so a deck in the read-only Nix store still opens read-only. Opened
from Explorer on Windows, BareDeck closes the console window Windows gives it.
See [`docs/adr/0002-window.md`](docs/adr/0002-window.md) and
[`docs/adr/0007-deck-editor.md`](docs/adr/0007-deck-editor.md).

### Start at login

Nothing starts BareDeck at login unless you ask. Install it somewhere stable
(Homebrew's cask and formula and `cargo install` all do), then turn on "Start when I log in" in
the window's Settings, or put `start_at_login = true` in `deck.toml`. BareDeck applies the
setting whenever it loads the file: on, it adds a login item that starts
`baredeck --hidden --config <your deck>`, the deck and the icon without the
window; off, or with no line, it removes it. The login item runs the BareDeck
you opened, so after moving it, open it once from its new place.

| System  | Login item | Log |
| ------- | ---------- | --- |
| macOS   | launchd agent `~/Library/LaunchAgents/io.github.divmode.baredeck.plist` | `~/Library/Logs/baredeck.log` |
| Linux   | systemd user unit `~/.config/systemd/user/baredeck.service` | `journalctl --user -u baredeck` |
| Windows | `baredeck` value under `HKEY_CURRENT_USER\Software\Microsoft\Windows\CurrentVersion\Run` | `%LOCALAPPDATA%\baredeck\baredeck.log` |

On Linux the systemd user unit starts with the desktop's
`graphical-session.target`, which GNOME and KDE Plasma reach; on a desktop or
window manager that does not, leave the switch off and add
`baredeck --hidden` to its own autostart instead.

If BareDeck exits with an error, the login item starts it again 30 seconds
later; after Quit it stays quit until the next login. On Windows the login
item runs a small supervisor that starts BareDeck without a console window
and does this.

BareDeck 0.3's login item (`baredeck run`, from `baredeck service install`)
is replaced the first time this BareDeck opens that deck: its deck is stopped,
`start_at_login = true` is written to `deck.toml`, and the login item is
rewritten to start the app.
A login item that starts another deck file is left alone. So is one BareDeck
did not write, such as a Nix-managed agent: another BareDeck agent in
`launchctl list` on macOS, or a `baredeck.service` that is a link (as Home
Manager installs it) on Linux. The switch then stays off and says so.

To remove a 0.3 login item for another deck file that you no longer want
(BareDeck then says it is already running without a window): on macOS run
`launchctl bootout gui/$(id -u)/io.github.divmode.baredeck` and delete
`~/Library/LaunchAgents/io.github.divmode.baredeck.plist`; on Linux run
`systemctl --user disable --now baredeck` and delete
`~/.config/systemd/user/baredeck.service`; on Windows delete the `baredeck`
Run value and sign out.

### Without a desktop

On a machine with no desktop, run the deck alone:

```sh
baredeck run --config ~/.config/baredeck/deck.toml
```

It has no window, icon or login item, and refuses to start while BareDeck is
already running. It checks the config every 500 ms like the app, logs why an
edit could not be used, and waits for the Stream Deck when it is unplugged.
Start it at boot with the machine's own service manager, such as a systemd
unit you write.

### T3 Code controls

The five control actions in the example use the default thread selection of
Turnkey, the Stream Deck plugin they are adapted from.
They follow the last thread opened in T3 Code. When it leaves the board, the
most recently opened remaining thread takes over, followed by the first thread
in Turnkey's attention order if none has an open stamp.

| Position (0-based) | TOML key | What it does |
|---|---|---|
| 7 | `{ type = "plugin", action = "com.divmode.t3code.new" }` | Opens a blank thread in the selected thread's project, or in the scratch project when the board is empty. |
| 8 | `{ type = "plugin", action = "com.divmode.t3code.model" }` | Shows the selected thread's model and cycles through visible favorites, or through its provider's visible models. |
| 9 | `{ type = "plugin", action = "com.divmode.t3code.effort" }` | Shows and cycles through the current model's effort levels. Claude's Ultrathink, when offered, prefixes prompts sent by this deck. |
| 10 | `{ type = "plugin", action = "com.divmode.t3code.send", settings = { template = "continue" } }` | Reviews `Continue.` and its target on release. Press again 750 ms to 10 seconds later to send. A tap starts, steers, or queues as T3 Code decides. A first press held for at least 500 ms reviews a restart. |
| 11 | `{ type = "plugin", action = "com.divmode.t3code.plan" }` | Switches the selected thread between Build and Plan when the provider supports Plan. |

Give the token both `orchestration:read` and `orchestration:operate` to use
these controls. A scope refusal briefly shows **Read-only** on the key
that was pressed. T3 Code assigns these RPC scopes in `RpcAuthorization.ts`.

| RPC | Scope |
|---|---|
| `orchestration.subscribeShell`, `subscribeServerConfig`, `server.refreshProviders` | `orchestration:read` |
| `orchestration.launchThread`, `projects.ensureScratch` | `orchestration:operate` |
| `orchestration.dispatchCommand` (model, effort, send, plan, and the New key's visit when the row is already listed) | `orchestration:operate` |

### Usage limit keys

A `com.divmode.t3code.weekly` key shows a provider's usage limits
(`settings = { provider = "codex" }`, `"claudeAgent"` or `"antigravity"`): the
provider's name in its brand colour (Claude orange, Codex white, Gemini purple,
from Gemini's gradient, kept clear of the UniFi keys' blue) over the share left
in each reported window. The key shows **5H** only for a general five-hour
limit, and **WK** for a weekly limit. It omits model-specific windows such as
Claude's Sonnet or Fable weekly limits.

By default, **5H** shows the percentage left and counts down to the reset
when a fresh reading reaches **0%**. **WK** shows the percentage and the
local reset date. Its countdown appears only on that date, with a fresh
reading at **0%**. For example, a weekly limit spent on Dec 19 that resets
on Dec 21 at 23:41:38 shows **Dec 21** alone under **WK 0%** until local
midnight on Dec 21, when **23h 41m** appears below the date.

Reset details appear only if the provider supplies them. The window with
less left takes the brand colour on its label. A figure turns amber at 35%
left and red at 15%. At **0%** the reset turns red too.

Choose what each key shows under **Settings → T3 Code** or in the selected
key's inspector. **5H reset time**, **Weekly reset time** and **Weekly reset
date** each offer **At 0%** (fresh readings only), **Always** and **Never**.
Both time fields also offer **At 0%, on reset day**.

**Reset clock** applies to both times. **Countdown** updates hourly with a
day or more left (**2d 8h**), every minute with less than a day left
(**8h 05m**) and every second in the last hour (**41m 08s**). It stops at
**0m 00s**. Choose **24-hour** (**14:05:38**) or **12-hour (AM/PM)**
(**2:05:38 PM**) for the fixed local time of the reset.

In `deck.toml`, the same choices go in the key's `settings`. For example,
this key always shows the five-hour reset time, shows the weekly date and
time only at 0%, and uses the 12-hour clock.

```toml
settings = { provider = "codex", five_hour_time = "always", weekly_time = "at_zero", weekly_date = "at_zero", clock = "12h" }
```

The defaults are `five_hour_time = "at_zero"`, `weekly_time = "reset_day"`,
`weekly_date = "always"` and `clock = "countdown"`. Use `"never"` to hide
any reset field, or `"24h"` or `"12h"` for a fixed clock. An invalid choice
uses its own default and leaves the other choices and the provider unchanged.

When the provider cannot run or its limits cannot be read, the key says why
instead, first match wins. A provider that cannot run shows even if a hub
still reports fresh numbers for it:

| Key says | When |
|---|---|
| **SIGNED OUT** | Every enabled instance of the provider is signed out. |
| **NOT SHARED** | With no fresh figure left, T3 Code asks for a sign-in before it reads the limits (Antigravity: T3 Code's own "Sign in with Google", apart from the sign-in its threads use). |
| **ERROR** | No instance is ready or in warning and one reports an error. Also, with no fresh figure left, the limits read failed or a hub that reports the provider errored. |
| **DOWN** | No enabled instance, or none installed or ready. |
| **NO ACCESS** | With no fresh figure left, T3 Code needs usage access to read the limits. |

A provider is fine when any enabled instance is installed, ready or in warning,
and signed in. If a reading is old or its reset has passed, the key replaces
the percentage with **STALE** and dims reset fields set to **Always**. A fresh
window takes priority until T3 Code reports new figures.

An `"antigravity"` key shows Antigravity's Gemini models, which T3 Code reads
with `agy usage` (T3 Code 0.1.14 or newer, Antigravity 1.5.22 or newer, and
T3 Code's own Antigravity sign-in with Google). The Claude and GPT models'
separate Antigravity allowance is not shown.

Pressing the key sends `server.refreshProviders` at once. A press while its
last refresh is unanswered starts no second one. The plugin also asks T3 Code
to rescan limits every five minutes, and every third of those asks is a full
refresh that re-checks provider health, so health is at most 15 minutes old.
When a fresh window reaches its reset, the plugin requests one limits scan
immediately unless a scheduled scan is already due.

### Plugins

A plugin is an `.sdPlugin` folder in `~/.config/baredeck/plugins/`
(`$HOME\.config\baredeck\plugins\` on Windows) whose program speaks the
[OpenAction](https://openaction.amankhanna.me/) WebSocket protocol, the one
OpenDeck uses. Plugins built on the Rust
[`openaction`](https://crates.io/crates/openaction) crate run unchanged. A
plugin key names one of its plugin's actions, with settings the plugin reads:

```toml
keys = [
  # ...
  { type = "plugin", action = "com.example.net.clients", settings = { site = "default" } },
]

# Settings every key of one plugin shares.
[plugins."com.example.net"]
token_file = "~/.config/example/token"
```

The window makes a plugin key too: select a key and click one of the installed
plugins' actions on the right, or drag an action onto any key; drag one key
onto another to swap them, settings and all. The action list shows every plugin
in the plugins folder, read when the window is open, including the ones
BareDeck can't run, with why. Actions a plugin hides from its list, or makes
only for dials, are not offered. Putting another action on a key starts with no
settings, since the old ones belonged to the action they were written for.

A plugin describes its settings for the window in a `baredeck.json` beside
its `manifest.json`. The window then draws them as fields: the action's own
settings under "This key" beneath the deck when one of its keys is selected,
and the ones every key of the plugin shares in the plugin's section of Settings,
which the Settings link beside the plugin in the action list opens. Each
finished edit writes `deck.toml` at once; text, number and file fields stay in
the field while typing and apply only on Return, or when you leave the key, the
section or the window, so a half-typed server address or key path reaches
neither `deck.toml` nor the plugin:

```json
{
  "plugin": [
    { "name": "console", "label": "Console", "type": "text",
      "placeholder": "https://192.168.1.1", "help": "The console's address." }
  ],
  "actions": {
    "com.example.net.clients": [
      { "name": "kind", "label": "Which clients", "type": "choice", "default": "all",
        "options": [{ "value": "all", "label": "All" }, { "value": "wired", "label": "Wired" }] }
    ]
  }
}
```

`plugin` fields go in `[plugins."<plugin uuid>"]`, and each action's fields
in its keys' `settings`. Both lists are optional. Each field has a `name`
(the setting in `deck.toml`), a `label` and a `type`, and may have `help`,
`placeholder` and `default`, which is what the plugin uses while the setting
is not set:

| Type | Edited as |
| --- | --- |
| `text` | Text. Emptied, the setting is removed. |
| `number` | A number, with optional `min` and `max`; written as an integer when whole. Text that isn't a number, or is out of range, is refused under the field. Emptied, the setting is removed. |
| `switch` | On or off, `true` or `false`. |
| `choice` | One of its `options`, each `{ "value": …, "label": … }`; while unset, the `default` shows as chosen. |
| `file` | A path, typed or picked with Choose…. |

A `secret` field is not supported yet: it shows read-only, as does a field
of a type BareDeck doesn't know. Settings in `deck.toml` that no field
describes show read-only beneath the fields. A `baredeck.json` that can't be
used, such as a choice with no options or two fields of one name, shows the
key's settings read-only with the reason, and the plugin's Settings section
gives the same reason; a plugin with no `baredeck.json` shows its settings
read-only too. Those are edited in `deck.toml`. Other hosts ignore the
file.

BareDeck starts a plugin when a key of the deck uses it and stops it when
none does. It runs the program named by the manifest's `CodePath` for the
system (`CodePathMac`, `CodePathWin` or `CodePathLin`, or `CodePaths` by
target) and lets it connect only from this computer, only once, and only
under the UUID it was started with. A plugin that exits is started again after
1 second, doubling to at most 30. Its output goes to
`plugin-state/<uuid>.log` beside the plugins folder. Each plugin's section in
Settings shows whether the deck runs it and, while it runs, its memory and CPU,
read every 2 seconds only while the window is open; each plugin BareDeck can
run has a Restart, which stops it and starts it again at once, without the
pause after a stop, and Update when it was installed from GitHub. Settings'
"Install a plugin" section installs plugins from GitHub (see
[Installing and updating plugins](#installing-and-updating-plugins)). A
plugin whose program is replaced on disk, as an update replaces it, is
stopped and its new program started the next time BareDeck looks plugins up.

The key shows the action's manifest image and title until the plugin sets its
own with `setTitle`, `setImage` or `setState`; `showOk` and `showAlert` flash
a mark. An image is PNG, JPEG or SVG, up to 1 MB: in `setImage`, a data URL,
an SVG string, or a path inside the plugin's folder, which, like a manifest
image with no extension, is looked for as `.svg`, `@2x.png`, then `.png`. SVG
text is drawn in BareDeck's own font, and an SVG's `<image>` elements are not
drawn. A PNG or JPEG whose sides are whole multiples of the key's, such as
216 pixels for a 72-pixel key, is reduced by averaging each block of pixels,
as an SVG is, so it stays sharp; one the key's size is drawn as it is, and
any other size is resized. BareDeck adds one event of its own:
`{"event":"setAttention","context":…,"payload":{"on":true}}` makes a key blink
amber until `"on":false` or the plugin stops.
With `"image"`, taken as `setImage` takes one and within the same limits, the
key instead alternates between its face and that image, the title over both,
and keeps that image when `setImage` changes the face; an image BareDeck
refuses leaves the amber blink, and `"on":false` forgets the image. A
plugin sends it only when `-info`'s `application.version` starts with
`BareDeck`. Each key's face changes
at most 10 times a second and the deck's 30 times a second, the newest face
winning. A press sends `keyDown` and `keyUp`, and a key with two states
switches between them as OpenDeck does. `openUrl` opens http and https
links.

What a plugin saves with `setSettings` and `setGlobalSettings` is kept in
`plugin-state/<uuid>.json`, readable only by you, never in `deck.toml`. A
key's saved settings belong to its deck file, slot and action, so a key moved
to another slot by hand starts with `deck.toml`'s settings alone. Where
`deck.toml` sets a field the plugin also saved, `deck.toml` wins and BareDeck
says so once.

Not yet supported: property inspectors. The design is
[ADR 0006](docs/adr/0006-plugins.md).

#### Plugins that come with BareDeck

BareDeck comes with [UniFi](#unifi-plugin), [Grafana](#grafana-plugin)
and [T3 Code](#t3-code-plugin). On macOS it also includes
[System Monitor](#system-monitor-plugin).

- `BareDeck.app` (the cask, or the macOS archives) holds them in
  `BareDeck.app/Contents/Resources/plugins`;
- the Linux archives hold them in `plugins/` beside the binary;
- the Homebrew formula (Linux) installs them in `share/baredeck/plugins`
  under its prefix, beside `bin/`;
- `cargo install` brings none: from 0.7.0 on, install each
  with `baredeck plugin install github.com/DivMode/baredeck/<uuid>` (see
  [Installing and updating plugins](#installing-and-updating-plugins)),
  which takes the `<uuid>-<target>.streamDeckPlugin` file of the
  [release](https://github.com/DivMode/baredeck/releases) for your system,
  or build them from a checkout (as in [UniFi plugin](#unifi-plugin)).

Each time BareDeck opens, it copies each of them into the plugins folder
when that plugin isn't installed, or the installed copy's `Version` is
older, replacing the whole folder; it does this before it runs any plugin.
An installed copy of the same or a newer version is left as it is, and so
are a copy whose version isn't dotted numbers, a symbolic link to a folder
of your own, and a copy whose manifest it can't read, which it says on
standard error. So these plugins update with BareDeck, and a copy you built
yourself with a newer version stays. A bundled plugin's folder you delete
comes back the next time BareDeck opens; it runs only while a key names one
of its actions. A copy installed from GitHub that a newer bundled version
replaces loses its `baredeck-source.json`, and from then on updates with
BareDeck.

#### Installing and updating plugins

A plugin published as a GitHub release installs from its repository:

```sh
baredeck plugin install github.com/<owner>/<repo>          # the latest release
baredeck plugin install github.com/<owner>/<repo>@v1.2.0   # the release tagged v1.2.0
baredeck plugin install github.com/<owner>/<repo>/<plugin uuid>  # one plugin of several
baredeck plugin update <plugin uuid>                       # the latest release again
```

`https://github.com/<owner>/<repo>` and a trailing `.git` work too. BareDeck
asks GitHub for the release, with no account and nothing about you, and
downloads its one `.streamDeckPlugin` file, or else its one `.zip`, up to
64 MB. A release may hold several `.streamDeckPlugin` files. With a
plugin's UUID after the repository, BareDeck keeps only
`<uuid>.streamDeckPlugin` and `<uuid>-….streamDeckPlugin`, and the plugin it
installs must then be the one named. Either way, when more than one file is
left, it takes the one whose name ends in this system's target, such as
`-aarch64-apple-darwin.streamDeckPlugin`. BareDeck's own releases from 0.7.0 on
carry each of its plugins this way, as
`<uuid>-<target>.streamDeckPlugin` for each system they are built for, so
`cargo install` users can install them, and OpenDeck can too:

```sh
baredeck plugin install github.com/DivMode/baredeck/com.divmode.t3code
baredeck plugin install github.com/DivMode/baredeck/com.divmode.grafana
baredeck plugin install github.com/DivMode/baredeck/com.divmode.unifi
baredeck plugin install github.com/DivMode/baredeck/com.divmode.system-monitor  # macOS
```

Before installing anything it checks the archive's list of entries:
one `<uuid>.sdPlugin` folder and nothing beside it, no absolute paths, `..`
or symbolic links, at most 4096 entries and 256 MB unpacked, and a
`manifest.json` naming a program for this system that is in the archive. It
then shows the repository, the release, the plugin's name, UUID and version,
the program it will run, and for an update the version installed now, and
asks `Install it? [y/N]`. A plugin is a program that runs as you, with your
access, so answer yes only for one you trust. It asks only in a terminal:
with standard input from anything else it refuses, and no option skips the
question.

The plugin goes into the plugins folder, with a `baredeck-source.json` in
its folder recording the repository, the plugin's UUID when the address
named it, and the tag and file it came from, which `update` reads, so it
takes the same plugin again; a plugin copied in by hand has none, and updates by hand.
`install` refuses a plugin already installed, and `update` replaces the
whole folder, keeping nothing of the old one. A running BareDeck uses a
newly installed plugin for keys that name its actions the next time it looks
plugins up: when `deck.toml` changes, when you edit the deck in the window,
or when the window shows its list of plugins. After an update from the
command line, quit BareDeck and open it again, so the new version runs at
once; on Windows, quit it before updating. Releases marked as pre-releases
install only when named with `@<tag>`. BareDeck never checks for updates by
itself.

The window does the same from Settings' "Install a plugin" section: type
`github.com/<owner>/<repo>`, with `/<plugin uuid>` for one plugin of several
and `@<tag>` for one release, and click Look up. It checks the release exactly as the command does, then shows the same
facts and the same warning, with Install and Cancel; nothing is written
until you click Install. A failure, such as GitHub's limit on requests or an
archive BareDeck refuses, shows there in the command's words. A plugin that
is installed already is offered Update instead, which replaces it with the
release you looked up. The confirmation then says where the installed copy
came from, and warns in red when that isn't the repository you looked up,
since the release would get the plugin's settings and any key in them. A
plugin folder that is a link, such as to a build of your own, is never
replaced. Each plugin with a `baredeck-source.json` has Update in its Settings
section, which looks up the latest release of the repository it came from,
as `baredeck plugin update` does. The download and the install run on a
thread of their own only while you wait for them; while one runs, the
section says so and another can't start. Afterwards the deck uses the
plugin at once, without restarting BareDeck. After an update, the deck
stops the copy of the plugin it was running and starts the new version; it
does the same, the next time it looks plugins up, for a plugin updated from
the command line. On Windows a running plugin's folder can't be moved, so
the window can't update a plugin that a key is using: quit BareDeck and run
`baredeck plugin update`.

#### System Monitor plugin

[System Monitor](plugins/system-monitor) shows the Mac running BareDeck.
Choose a key and pick an action under **System Monitor**, or use its action
ID in `deck.toml`. The same keys work with `baredeck run --config path/to/deck.toml`
without a window or menu bar. No setup or account is needed.

| Action | ID | What the key shows |
|---|---|---|
| CPU | `com.divmode.system-monitor.cpu` | CPU in use across all cores, from 0% to 100% |
| Memory | `com.divmode.system-monitor.memory` | RAM used and macOS memory pressure |
| Storage | `com.divmode.system-monitor.storage` | Free space on mounted drives. By default, press for the next volume |
| Overview | `com.divmode.system-monitor.overview` | CPU above RAM and memory pressure. By default, press to switch to storage and back |

Drag **Storage** onto a key to see the startup data volume (**Mac**), other
physical volumes and mounted network shares. The key shows one volume at a
time, at the same text size as the other keys. It starts on the first drive
and waits for a press. The heading counts the pages, as in **FREE 2/5**. Network
names are blue. Each page shows the space available on that volume in
decimal units. Two volumes can share the same underlying space, so there is
no total. Names are shortened to fit and numbered when they would look
alike.

On **Overview** and **Memory**, the RAM bar's length shows the share in use.
Its colour shows the pressure macOS reports. Green means normal, amber with
**!** means warning and red with **!!** means critical. A grey bar means
pressure is unavailable.
The CPU bar turns amber at 75% and red at 90%.

Open **Settings → System Monitor** to change the options for each assigned
key. You can also select the key in the deck grid. Both places edit the
same settings.

On **Storage** and **Overview**, choose **Drives** for that key.

| Drives | `drives` in the key's settings | What it shows |
|---|---|---|
| All (default) | `"all"` | Local and network volumes together |
| Local | `"local"` | Startup and other mounted physical drives |
| Network | `"network"` | Mounted network shares |
| Startup + swap | `"startup"` | Startup disk free space and swap used, as on the former Swap + Disk key |
| One volume | `"one"` | Just the mount named in **Volume** |
| Selected | `"selected"` | Only the mounted volumes listed in **Volume**, in the same order as All |

Select the key on the deck to edit **Volume**. Use an exact name under
`/Volumes` (such as `Archive`), a full mount path, or `/` for startup.
For **Selected**, separate entries with commas, as in
`settings = { drives = "selected", volume = "/, Archive, /mnt/Team" }`.
Use **One volume** for a name containing a comma. The key shows
**unavailable** if nothing matches. It never opens the path you type.

On **Storage**, **On press** defaults to **Next volume** (`press = "next"`).
It wraps within the chosen drives. A single volume stays put. **Cycle views**
(`"cycle"`) steps through All, Local, Network, Startup + swap and, if
configured, One volume or Selected. **Do nothing** (`"none"`) ignores
presses. Turn on **Rotate every 5 seconds** (`rotate = true`, off by default)
to advance automatically. Pressing for the next volume restarts the five seconds.

On **Overview**, **On press** defaults to **Switch views** (`press = "switch"`).
Choose **Do nothing** (`"none"`) to stay on the initial view. Storage pages
on Overview always rotate every five seconds. Presses affect only that key
and leave saved settings unchanged, even on a read-only deck.

On **Memory** and **Overview**, set **RAM display** to **Used / total GB**
(the default) or **Percent**. On **Overview**, set **Initial view** to
**CPU + RAM** or **Storage**. In `deck.toml`, the equivalent
key settings are `ram = "gb"` or `"percent"` and, for Overview, `view = "system"`
(the default) or `"storage"`.

RAM includes app, wired and compressed memory and excludes cached files
and purgeable pages. RAM and swap use 2³⁰ bytes per GB.
The keys share one reading per second for each visible figure. While storage
is visible the plugin checks the mount list every second. It includes drives
and shares hidden in Finder, skipping hidden volumes in the startup APFS
container, system mounts, helpers and disk images. It reads the startup disk
directly and uses macOS's cached space figures for other volumes so a disconnected
share cannot stall the keys. Cached figures can lag until macOS refreshes
them. CPU needs two readings, so the first percentage takes up to a second.
Removing the last System Monitor key stops the plugin.

#### UniFi plugin

[`plugins/unifi`](plugins/unifi) is a plugin, `com.divmode.unifi`, that shows
a UniFi Network console's status through its local Network Integration API. It
asks only while one of its keys is on the deck, and only for what those keys
show: the clients every 15 seconds, the WAN rate every second, the gateway and
devices every 30. A press fetches that key's figure at once. To find the
gateway, the plugin looks for a device carrying the Integration API's
`gateway` feature and, on consoles whose device list omits it, matches the MAC
against the console's `stat/device-basic` list. That fallback is one extra
small request, made only while the gateway isn't known: once on a console
that has one, and with every device poll on a site that has none. It speaks the
protocol OpenDeck uses, but it has no property inspector, so its settings
come only from BareDeck's `deck.toml`: edited there, or in the window through
its `baredeck.json`. Each key is drawn as a panel with a UniFi-blue bar along
its top and what it shows (WAN, GATEWAY, CLIENTS, DEVICES) as its heading, so
it reads as the network's, not the computer's.

| Action | Shows |
| --- | --- |
| `com.divmode.unifi.clients` | Connected clients; `settings = { kind = "wired" }` or `"wireless"` counts one kind (default `"all"`) |
| `com.divmode.unifi.throughput` | The gateway's WAN download and upload rate, in bits per second |
| `com.divmode.unifi.gateway` | The gateway's state, CPU and memory use |
| `com.divmode.unifi.devices` | Adopted devices online out of the total, then how many the console cannot reach, if any |

It comes with `BareDeck.app`, the Homebrew formula and the release archives
(see [Plugins that come with BareDeck](#plugins-that-come-with-baredeck)).
From a checkout, build it and install the program beside its manifest and
`baredeck.json` (on Windows the program is `bin\baredeck-unifi.exe`):

```sh
cargo build --release -p baredeck-unifi
mkdir -p ~/.config/baredeck/plugins/com.divmode.unifi.sdPlugin/bin
cp plugins/unifi/manifest.json plugins/unifi/baredeck.json ~/.config/baredeck/plugins/com.divmode.unifi.sdPlugin/
cp target/release/baredeck-unifi ~/.config/baredeck/plugins/com.divmode.unifi.sdPlugin/bin/
```

```toml
keys = [
  { type = "plugin", action = "com.divmode.unifi.clients", settings = { kind = "wireless" } },
  { type = "plugin", action = "com.divmode.unifi.throughput" },
  # ...
]

[plugins."com.divmode.unifi"]
console = "https://192.168.1.1"
# The API key, in a file of its own: deck.toml may be in version control.
api_key_file = "~/.config/baredeck/unifi-key"
# Optional: a site id or internalReference (default: the "default" site).
# site = "default"
# Optional: the SHA-256 fingerprint the console's certificate must have.
# certificate = "AB:CD:…"
# Optional: a small UNIFI tag at the top of each key; the blue bar marks
# them either way.
# show_brand = true
```

Create the key in UniFi Network under Settings → Control Plane →
Integrations. A key carries the role of the admin who creates it, so a key
made by a read-only admin is the safest; the plugin only reads.

UniFi consoles use a self-signed certificate, so the plugin pins it instead of
checking it against a certificate authority. A `certificate` in `deck.toml`
is the pin. Without one, the plugin trusts the certificate it meets first and
saves its fingerprint in `pins`, keyed by the console's origin (such as
`https://192.168.1.1`), in
`~/.config/baredeck/plugin-state/com.divmode.unifi.json`; `pins` is the only
thing the plugin saves. Each console gets its own pin, so pointing `console`
at another console trusts that one on first use and keeps the others' pins.
From then on any other certificate is refused and the key shows `CERT
CHANGED`. If the console's certificate really changed, the plugin's log
(`plugin-state/com.divmode.unifi.log`) gives the new fingerprint: set it as
`certificate` in `deck.toml`, or remove that console's entry from `pins` to
trust its next certificate on first use. Other faces say what is wrong: `NO CONSOLE`,
`NO KEY`, `BAD KEY` (the console refused the key), `OFFLINE`, `NO SITE` and
`NO GATEWAY`, with the detail in the log.

#### Grafana plugin

[`plugins/grafana`](plugins/grafana) is a plugin, `com.divmode.grafana`, that
shows Grafana's alerts through Grafana-managed alerting's HTTP API, on
Grafana Cloud or your own Grafana. It asks only while one of its keys is on
the deck, every 30 seconds by default, and never writes to Grafana. A short
press fetches that key's figure at once; holding a key for half a second
opens the page behind it in your browser.

| Action | Shows |
| --- | --- |
| `com.divmode.grafana.firing` | How many alerts are firing, leaving out silenced and inhibited ones, and blinks while any are; `settings = { matchers = 'severity="critical"' }` counts only those that match, in Alertmanager's syntax, several separated by commas. Holding it opens Grafana's alert list. |
| `com.divmode.grafana.rule` | One alert rule's state, `settings = { uid = "<rule uid>" }`: Normal, Pending, FIRING, Recovering, No data, Error or Paused, blinking while it fires. Holding it opens the rule's page. |

It comes with `BareDeck.app`, the Homebrew formula and the release archives
(see [Plugins that come with BareDeck](#plugins-that-come-with-baredeck)). To
build it yourself, install the program beside its manifest and
`baredeck.json` (on Windows the program is `bin\baredeck-grafana.exe`):

```sh
cargo build --release -p baredeck-grafana
mkdir -p ~/.config/baredeck/plugins/com.divmode.grafana.sdPlugin/bin
cp plugins/grafana/manifest.json plugins/grafana/baredeck.json ~/.config/baredeck/plugins/com.divmode.grafana.sdPlugin/
cp target/release/baredeck-grafana ~/.config/baredeck/plugins/com.divmode.grafana.sdPlugin/bin/
```

```toml
keys = [
  { type = "plugin", action = "com.divmode.grafana.firing", settings = { matchers = 'severity="critical"' } },
  { type = "plugin", action = "com.divmode.grafana.rule", settings = { uid = "fe2kq0xy1abcde" } },
  # ...
]

[plugins."com.divmode.grafana"]
url = "https://example.grafana.net"
# A service account token, in a file of its own: deck.toml may be in
# version control.
token_file = "~/.config/baredeck/grafana-token"
# Optional: seconds between requests while a key is on the deck (default
# 30, at least 10).
# interval = 30
```

Make the token in Grafana under Administration → Users and access → Service
accounts. The Viewer role is enough: the plugin reads alert instances and
rules (`alert.instances:read`, `alert.rules:read`). A rule's UID is the part
of its address between `/alerting/grafana/` and `/view`.

Rule keys ask for their rules by UID (`rule_uid`), which Grafana filters by
from 12.4 on. Older versions ignore it and return every rule, so on a large
installation rule keys need Grafana 12.4 or later: the full list can run
past the plugin's limits of 8 MB per reply and 8 seconds per request.

`https://` addresses are checked against both the system's trust store and
Mozilla's root certificates, so a Grafana with a certificate from a private
CA works once that CA is in the system's trust store. `http://` works too,
for a Grafana on your own network, but the token then crosses the network
unencrypted. The plugin follows no redirects, so the token goes only to the
address you set. It uses a proxy only when the environment BareDeck runs in
sets one: `HTTPS_PROXY`, `HTTP_PROXY` or `ALL_PROXY` (or their lowercase
forms), with `NO_PROXY` (or `no_proxy`) naming hosts to reach directly.

The firing count comes from Grafana's own Alertmanager, and holding a firing
key opens that Alertmanager's alert list. If your Grafana sends its alerts
only to an external Alertmanager, that one holds them and the key shows
`All clear`; point the key at rules with `uid` instead. Other faces say what
is wrong: `NO URL`, `BAD URL`, `BAD SETTING`, `NO TOKEN`, `BAD TOKEN`
(Grafana refused the token), `NO ACCESS` (the token's role can't read that
key's alerts or rules), `OFFLINE`, `BAD CERT` (Grafana's certificate isn't
trusted), `MOVED` (Grafana redirects elsewhere; the log names where, to set
as `url`), `HTTP <status>` (another HTTP error), `BAD MATCHERS`, `NO UID`,
`NO RULE` and `BAD REPLY`, with the detail in the plugin's log
(`plugin-state/com.divmode.grafana.log`).

#### T3 Code plugin

[`plugins/t3code`](plugins/t3code) is a plugin, `com.divmode.t3code`, with
T3 Code's monitoring and control keys. It comes with BareDeck (see
[Plugins that come with BareDeck](#plugins-that-come-with-baredeck)), and
[the example deck](examples/t3-deck.toml) and default `deck.toml` use it. It
connects to T3 Code only while one of its keys is on the deck.

| Action | Shows and does |
| --- | --- |
| `com.divmode.t3code.count` | How many threads are in a state: `settings = { state = "working" }` (the default; threads waiting on their subagents or background tasks show beneath), `"needs"` (blinks while any thread waits on you), `"plan"` or `"failed"`. |
| `com.divmode.t3code.unseen` | How many finished threads you have not looked at yet, and the newest one's title. Press to open it in T3 Code. |
| `com.divmode.t3code.urgent` | The thread that needs you most: an approval, a question, a failure or a finished run, blinking while it waits on you. Press to open it in T3 Code. |
| `com.divmode.t3code.overview` | Working, needs, new and failed thread counts on one key; the needs quadrant blinks while any thread waits on you. |
| `com.divmode.t3code.weekly` | Usage left and the weekly reset date by default, with a countdown at 0% (the weekly countdown only on its reset day). Use `settings = { provider = "codex" }` (the default), `"claudeAgent"`, or `"antigravity"` (its Gemini models). Press to refresh the limits ([Usage limit keys](#usage-limit-keys)). |
| `com.divmode.t3code.new` | Starts a new thread in the selected thread's project (or a scratch project when there is none) and opens it in T3 Code ([T3 Code controls](#t3-code-controls)). |
| `com.divmode.t3code.model` | Shows and cycles the selected thread's model. |
| `com.divmode.t3code.effort` | Shows and cycles the selected thread's effort, including Claude's Ultrathink when offered. |
| `com.divmode.t3code.send` | Sends a message: `settings = { template = "continue" }` (the default). Reviews `Continue.` on release; press again 750 ms to 10 seconds later to send, or hold the first press for at least 500 ms to review a restart. |
| `com.divmode.t3code.plan` | Switches the selected thread between Build and Plan when the provider supports it. |

A press acts only on the thread the key showed when it went down: opening
that thread on `unseen` and `urgent`, or refusing with **Thread changed** on a
control key if another thread took over before the face updated. Keys blink
only under BareDeck, the one host with `setAttention`.

```toml
[plugins."com.divmode.t3code"]
# The T3 Code token, which the plugin writes itself with T3 Code's own t3
# command (mode 0600) when the file is missing or T3 Code rejects the token.
# An absolute path, or one starting with ~/.
token_file = "~/.config/baredeck/token"
# Optional: a fixed loopback address. Left unset, the plugin finds T3 Code
# each time it connects, in ~/.t3/userdata/server-runtime.json.
# origin = "http://127.0.0.1:3773"
```

The token stays in its file. To know, across restarts, that the token in
the file is the one it issued, the plugin keeps only that token's SHA-256
and when it was issued, in `plugin-state`, never in deck.toml. A token it
issued that T3 Code rejects is not replaced until a day after it was issued,
so a plugin that keeps restarting doesn't issue one each time; after that,
one T3 Code revoked or let expire is replaced. Delete the file to have a new token issued at once.
A token file that is a symbolic link is never replaced.

**Older deck files.** Existing `deck.toml` files that use the older `type = "count"`,
`"unseen"`, `"most-urgent"`, `"overview"`, `"weekly-limit"`, `"new"`, `"model"`,
`"effort"`, `"send"` or `"plan"` key forms, or top-level `origin` and
`token_file` fields, still load as these plugin keys and this
`[plugins."com.divmode.t3code"]` table. The top-level fields are used only
while that table is absent or empty; once it has any setting, as it does
after you save one in the window, only the table is read, and a top-level
field it leaves out is ignored. An old relative
`token_file` still means a file beside `deck.toml`. BareDeck never writes the
old forms back, and leaves them in place so older versions can still read
the file.

When the plugin cannot connect, every key shows `T3` with a second line
saying why; the full message is in the plugin's log
(`plugin-state/com.divmode.t3code.log`):

- **`NOT RUNNING`** — T3 Code isn't running (no `origin` is set and its runtime file is missing). Start T3 Code.
- **`OPEN T3 CODE`** — T3 Code's `t3` command isn't installed yet. Open T3 Code once so the plugin can issue a token.
- **`BAD TOKEN`** — T3 Code rejected the token, and either the plugin won't replace it yet (it issued that token less than a day ago, or the token file is a symbolic link, which is never replaced) or the token it just issued was rejected too; or the token file can't be used (it can't be opened or read, isn't private to its owner (mode 0600), or is empty or invalid). Delete the token file to have a new one issued, or fix its permissions or whatever manages the link.
- **`SETTINGS`** — the plugin's settings in `deck.toml` cannot be used (for example, a missing or relative `token_file`, or a non-loopback `origin`). Fix the plugin's settings.
- **`OFFLINE`** — connecting, or another connection failure. Check the plugin's log.

## Development

`just check` runs what CI runs: formatting, Clippy with warnings as errors,
the tests, [`cargo-deny`](https://github.com/EmbarkStudios/cargo-deny) and
[`cargo-machete`](https://github.com/bnjbvr/cargo-machete); `just` lists each
step on its own. The lints in `Cargo.toml` and `clippy.toml` keep production
code free of `unwrap`, `expect`, `panic!` and bool parameters, ask for a
reason on every suppression and a `// SAFETY:` comment on every `unsafe`
block, and refuse silent lossy casts and dropped results. `deny.toml` allows
crates.io dependencies under permissive licences (and MPL-2.0) with no known
vulnerability.

To measure the T3 Code plugin's press-to-RPC, reply-to-face and
snapshot-to-all-faces latencies on macOS or Linux, run
`cargo test --release -p baredeck-t3code --locked -- --ignored --nocapture latency`.
BareDeck's own share (press to plugin, `setImage` to face, and face to
device write, against a fake plugin and device) is measured by
`cargo test --release -p baredeck --locked -- --ignored --nocapture latency`.

### Releases

Before merging a change to the host or a first-party plugin, measure it
on the deck and update the [resource figures](#why) as required by
[ADR 0006, decision 11](docs/adr/0006-plugins.md).

Every push to `main` runs CI and builds the release archives. Once both
pass, the development Mac signs and pushes
a stable `vX.Y.Z` tag on the tested commit. It takes the higher of the version
in the root `Cargo.toml` and the next patch after the latest stable tag.
To start a new minor or major release line, raise the root version and
update `Cargo.lock`. Routine patches need no version commit.

The [release workflow](.github/workflows/release.yml) accepts the root
version or a higher patch on the same line. It builds the host and plugins
at the tag version, keeping the locked dependencies. Both bundled and
standalone plugin manifests use `X.Y.Z.0` so even a code-only change updates
an older install. The app still leaves newer copies and developer symlinks
alone. The workflow publishes the crate from a clean export of the tag
through crates.io trusted publishing. Pull requests that run this workflow
exercise the next patch above the root version without publishing.

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or
[MIT license](LICENSE-MIT) at your option.

Third-party material, with its license text in [`LICENSES/`](LICENSES):

- The T3 Code plugin adapts Turnkey v1.3.0, copyright Alejandro
  Martinez ([MIT](LICENSES/turnkey.txt)).
- The T3 Code plugin's control key glyphs follow Lucide icons, as Turnkey's do
  ([ISC](LICENSES/lucide.txt)).
- The text fields in the window adapt GPUI's text input example,
  copyright Zed Industries, Inc. ([Apache-2.0](LICENSES/gpui.txt)).
- The T3 Code plugin's attention, usage pooling and protocol rules follow T3
  Code, copyright T3 Tools Inc. ([MIT](LICENSES/t3code.txt)).
