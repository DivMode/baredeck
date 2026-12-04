# BareDeck

Lean, native Rust software for the Elgato Stream Deck. No browser engine, no
Node.js, no window running in the background: one small program that talks to
the deck over USB, draws each key itself, and redraws a key only when what it
shows has changed.

> Status: early. The first integration being built is T3 Code (live thread
> status, keys that blink when an agent is waiting on you, new thread, model,
> effort, weekly usage).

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
| CPU | 0.00 s in 60 s | 0.15% of one core |
| Memory | 19 MB | 19 MB |
| Processes | 1 | 1 |

## Design

- **One native process.** USB access through
  [`elgato-streamdeck`](https://github.com/OpenActionAPI/rust-elgato-streamdeck).
  Keys are drawn in Rust and sent as the small JPEGs the device expects.
- **Declarative configuration.** A config file says what each key does, so a
  deck can live in version control or a Nix configuration.
- **Integrations in Rust.** Built in, not plugins running in a JavaScript
  runtime. Support for Elgato's JavaScript plugins may come later as an
  opt-in extra that costs nothing when unused.
- **Nothing heavy in the background.** BareDeck draws no UI while it drives
  the deck; its window (GPUI) exists only while you have it open.
- **macOS, Linux and Windows**, each checked by CI on every change.

See [`docs/adr/0001-architecture.md`](docs/adr/0001-architecture.md).

"Stream Deck" and "Elgato" are trademarks of Corsair; BareDeck is an
independent project that works with their hardware.

## Running it

You need macOS, Linux or Windows, a 15-key Stream Deck MK.2, a Rust toolchain,
and the T3 Code desktop app running on the same computer (it serves on
`http://127.0.0.1:3773`). The easiest way in is to open BareDeck (below),
which does steps 2 and 3 for you.

1. Install BareDeck:

   - macOS and Linux, with Homebrew: `brew trust --tap divmode/tap`, then
     `brew install divmode/tap/baredeck` (Homebrew loads formulae only from
     taps you trust). On macOS this installs `BareDeck.app`; Spotlight and
     Launchpad do not list a linked app, so to find it there copy it, again
     after each upgrade:
     `ditto "$(brew --prefix)/opt/baredeck/BareDeck.app" ~/Applications/BareDeck.app`.
     Version 0.2.0 named the app `baredeck.app`: if you copied that one,
     move it to the Trash first. If it started at login, install the login
     item again from the new copy:
     `~/Applications/BareDeck.app/Contents/MacOS/baredeck service install --config ~/.config/baredeck/deck.toml`
   - macOS, by hand: the macOS archives on the
     [releases page](https://github.com/DivMode/baredeck/releases) hold
     `BareDeck.app`; its command is `BareDeck.app/Contents/MacOS/baredeck`.
     Move it into Applications before opening it. The app is not notarized,
     so macOS blocks it the first time when the archive came through a
     browser; allow it once in System Settings, Privacy & Security, "Open
     Anyway" ([Apple's instructions](https://support.apple.com/en-us/102445))
   - Any system, from crates.io: `cargo install --locked baredeck`
     (`--locked` keeps the dependency versions CI tested)
   - From a checkout: `cargo install --locked --path .`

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

2. Give it a T3 Code token. The T3 Code desktop app installs a `t3` command in
   `~/.t3/bin` (`t3.cmd` on Windows); it issues the token and prints only the
   token, so it never appears on screen if you redirect it:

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
   `orchestration:operate` lets the control keys act (see below). Leave out
   `operate` for a read-only deck. The session appears in T3 Code's settings,
   where you can revoke it; issue a new one before it expires.
3. Copy [the example config](examples/t3-deck.toml) to
   `~/.config/baredeck/deck.toml` and set `token_file = "token"`; a relative
   path is resolved beside the config, and `~/` is your home folder, so a
   deck kept in a shared repository can say `token_file =
   "~/.config/baredeck/token"`. Use `[::1]` in `origin` for IPv6.
4. Quit any other application using the Stream Deck, such as Elgato's app or
   OpenDeck, then run `baredeck run --config ~/.config/baredeck/deck.toml`.

The Unseen and Most urgent keys open threads in T3 Code desktop. If the deck
stays dark, run it in a terminal and read what it prints: a refused token,
an unreachable T3 Code, or another app holding the deck.

### Start at login

Nothing starts BareDeck at login unless you ask. Install it somewhere stable
(Homebrew and `cargo install` both do), then run:

```sh
baredeck service install --config ~/.config/baredeck/deck.toml
```

This checks that the config loads, installs a login item and starts it.
BareDeck then starts at every login, and again within 30 seconds if it exits,
for example while the Stream Deck is unplugged. Run `install` again after
moving the binary or the config. `baredeck service uninstall` stops it and
removes the login item.

| System  | Login item | Log |
| ------- | ---------- | --- |
| macOS   | launchd agent `~/Library/LaunchAgents/io.github.divmode.baredeck.plist` | `~/Library/Logs/baredeck.log` |
| Linux   | systemd user unit `~/.config/systemd/user/baredeck.service` | `journalctl --user -u baredeck` |
| Windows | `baredeck` value under `HKEY_CURRENT_USER\Software\Microsoft\Windows\CurrentVersion\Run` | `%LOCALAPPDATA%\baredeck\baredeck.log` |

On Windows the login item runs a small supervisor (`baredeck run --keep-alive`)
that starts the deck without a console window and starts it again after it
exits; `uninstall` and `install` stop it through a named event.

If something else already starts BareDeck, such as a Nix-managed agent, do not
also install the service: two copies would drive the same deck. `install`
refuses when it finds one: another BareDeck agent in `launchctl list` on
macOS, or a `baredeck.service` that is a link (as Home Manager installs it)
on Linux.

The config can say this instead: with `start_at_login = true` in `deck.toml`,
`baredeck service apply --config ~/.config/baredeck/deck.toml` installs the
agent, and with `false` (or no line) it uninstalls it.

### Editing the deck

`deck.toml` is the deck. Open BareDeck to see and change it: its window shows
the 15 keys exactly as the Stream Deck draws them, live from T3 Code,
explains what each key shows and does, and lets you change a key's type, the
brightness and whether BareDeck starts at login. It has no settings of its
own: everything it shows comes from the file, and everything it changes is a
line you could also edit by hand. Save changes only the edited values and
keeps your comments and layout. If the file changed since the window read it,
Save refuses and offers to reload it.

Open `BareDeck.app` on macOS, or run:

```sh
baredeck                             # ~/.config/baredeck/deck.toml
baredeck --config path/to/deck.toml
```

The login item it sets up runs the BareDeck you opened. Without a config, it
offers a first-run setup that asks T3 Code for a token and writes a starting
`deck.toml`. After a Save, it applies `start_at_login` and restarts the
running deck so it shows the change. A config it cannot write, such as one in
the Nix store, opens read-only. Opened from Explorer on Windows, it closes the
console window Windows gives it. See
[`docs/adr/0002-window.md`](docs/adr/0002-window.md).

### T3 Code controls

The five controls in the example use Turnkey's default thread selection. They
follow the last thread opened in T3 Code. When it leaves the board, the most
recently opened remaining thread takes over, followed by the first thread in
Turnkey's attention order if none has an open stamp.

| Position (0-based) | TOML key | What it does |
|---|---|---|
| 7 | `{ type = "new" }` | Opens a blank thread in the selected thread's project, or in the scratch project when the board is empty. |
| 8 | `{ type = "model" }` | Shows the selected thread's model and cycles through visible favorites, or through its provider's visible models. |
| 9 | `{ type = "effort" }` | Shows and cycles through the current model's effort levels. Claude's Ultrathink, when offered, prefixes prompts sent by this deck. |
| 10 | `{ type = "send", template = "continue" }` | Reviews `Continue.` and its target on release. Press again 750 ms to 10 seconds later to send. A tap starts, steers, or queues as T3 Code decides. A first press held for at least 500 ms reviews a restart. |
| 11 | `{ type = "plan" }` | Switches the selected thread between Build and Plan when the provider supports Plan. |

Give the token both `orchestration:read` and `orchestration:operate` to use
these controls. A scope refusal briefly shows **Read-only** on the key
that was pressed. T3 Code assigns these RPC scopes in `RpcAuthorization.ts`.

| RPC | Scope |
|---|---|
| `orchestration.subscribeShell`, `subscribeServerConfig`, `server.refreshProviders` | `orchestration:read` |
| `orchestration.launchThread`, `projects.ensureScratch` | `orchestration:operate` |
| `orchestration.dispatchCommand` (model, effort, send, plan, and the New key's visit when the row is already listed) | `orchestration:operate` |

The controls use the existing WebSocket. A queued button press signals a
local Unix socket pair, waking the synchronous reader even if T3 Code is
between heartbeats. The same thread sends the command and matches its reply.

### Weekly limit keys

A `weekly-limit` key shows the share of the provider's weekly usage left. When
the provider cannot run or its limits cannot be read, it says why instead,
first match wins. A provider that cannot run shows even if a hub still reports
fresh numbers for it:

| Key says | When |
|---|---|
| **SIGNED OUT** | Every enabled instance of the provider is signed out. |
| **ERROR** | No instance is ready or in warning and one reports an error. Also, with no fresh figure left, the limits read failed or a hub that reports the provider errored. |
| **DOWN** | No enabled instance, or none installed or ready. |
| **NO ACCESS** | With no fresh figure left, T3 Code needs usage access to read the limits. |

A provider is fine when any enabled instance is installed, ready or in warning,
and signed in. An old figure alone reads **WEEKLY STALE**.

Pressing the key sends `server.refreshProviders` at once. A press while its
last refresh is unanswered starts no second one. The deck also asks T3 Code to
rescan limits every five minutes, and every third of those asks is a full
refresh that re-checks provider health, so health is at most 15 minutes old.

To render the example without a device or a network connection, run
`cargo run --release -- preview --config examples/t3-deck.toml --snapshot tests/fixtures/controls.json --out target/preview`.
Preview takes a raw T3 Code shell snapshot or a recording with `snapshot` and
`serverConfig` objects, as in the fixture. Include `serverConfig` to preview
control faces and weekly usage. The weekly usage sample is in
`tests/fixtures/snapshot.json`.

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or
[MIT license](LICENSE-MIT) at your option.

Third-party material, with its license text in [`LICENSES/`](LICENSES):

- The T3 Code control keys adapt Turnkey v1.3.0, copyright Alejandro
  Martinez ([MIT](LICENSES/turnkey.txt)).
- The control key glyphs follow Lucide icons, as Turnkey's do
  ([ISC](LICENSES/lucide.txt)).
- Attention, usage pooling and protocol rules follow T3 Code, copyright T3
  Tools Inc. ([MIT](LICENSES/t3code.txt)).
