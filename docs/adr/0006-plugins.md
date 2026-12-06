# ADR 0006: Plugins, as native programs that speak OpenAction

- Status: proposed
- Date: 2026-12-06
- Supersedes, once accepted: ADR 0001 decision 4 (integrations are Rust
  modules in this repository) and its consequence "Every new kind of key is
  Rust code in this repository"; ADR 0002 decision 2's "no workspace"
  (decision 7 below).

## Context

Everything BareDeck shows comes from T3 Code. Four places are written for T3
Code alone:

- the key types in deck.toml (`config::Key`);
- what a key shows (`state::Face`);
- how a key is drawn (`render.rs`);
- the deck's loop (`deck.rs`).

A key for a UniFi network or for Grafana alerts would have to be added to all
four. Every integration would grow this one program, and nobody outside this
repository could add one.

OpenDeck has the plugin model BareDeck wants. Its weight comes from elsewhere.
The following was read in OpenDeck at commit `010bee1` (2026-11-28) and in the
OpenAction docs:

- **Each plugin is a separate program.** It is a `<uuid>.sdPlugin` folder
  holding Elgato's `manifest.json`. OpenDeck chooses the program to run from
  `CodePaths[<rust target triple>]`, then `CodePathMac/Win/Lin`, then
  `CodePath` (`src-tauri/src/plugins/mod.rs`).
  - A `.js` program runs on the system's Node.
  - A `.html` program runs in a hidden web page.
  - Anything else runs directly.

  OpenDeck's own starter pack is a native Rust program built on the
  `openaction` crate (2.8.0, about 40k downloads).
- **Plugins talk over a loopback WebSocket.** OpenDeck starts each one with
  `-port -pluginUUID -registerEvent -info`. Events such as `keyDown`,
  `willAppear` and `didReceiveSettings` go to the plugin. Commands such as
  `setTitle`, `setImage`, `setState`, `showAlert` and `setSettings` come
  back. Elgato's SDK uses the same protocol.
- **Every plugin starts when the app starts**, whether or not a key uses it
  (`main.rs:212`).
- **A key face is pixels or a title.** `setImage` takes a data URL or a
  file path. With no image, a key falls back to the image of the manifest
  state it is in, `States[n]`. OpenDeck draws every key on an HTML canvas,
  so the web engine handles SVG. That page is why OpenDeck's web engine never
  stops (ADR 0001).
- **Settings screens are HTML.** A property inspector must be an
  `.htm`/`.html` file, which Elgato's manifest schema requires, shown in a web
  view. The only alternative is `HasSettingsInterface`, where the plugin opens
  a window of its own.
- **Plugins store their own settings through the host.** `setSettings` and
  `setGlobalSettings` are called freely, often on every key press. The starter
  pack calls `set_global_settings` (`input_simulation.rs:39`), and
  third-party plugins keep API keys this way.
- **Nothing is isolated.** Plugins run with the user's privileges, and any
  local process can register as a plugin UUID that has not yet connected.

There were four ways to add integrations without growing the core:

1. **Rust modules behind Cargo features.** Each one still lands in this
   repository and this program. Rejected, because that is the problem being
   solved.
2. **Dynamic libraries.** Rust has no stable ABI, and a crash in a plugin
   takes the deck down with it. Rejected.
3. **WebAssembly inside the process** (wasmtime, Extism). It is sandboxed,
   and one file runs on every system. But live integrations hold long-lived
   connections: T3 Code's WebSocket, UniFi's event stream, Grafana's API. In
   WebAssembly those need host functions that BareDeck would have to design
   and maintain, and the runtime would be heavier than the deck itself.
   Rejected for now.
4. **Separate programs over a protocol.** Plugins can be written in any
   language, a crash stays inside the plugin, and plugins get real
   networking. The protocol could be a new one for BareDeck alone, which no
   plugin or SDK speaks today, or OpenAction's, which the `openaction` crate
   and OpenDeck's native plugins already speak. **Chosen: separate programs
   speaking OpenAction's protocol.**

## Decision

1. **A plugin is an OpenAction `.sdPlugin` folder, run as a native program.**
   - BareDeck reads the folders in `~/.config/baredeck/plugins/` on every
     system, whichever deck file is open. That is the folder beside the
     default deck.toml (`window::default_config`).
   - It reads them on a background thread, never on the main thread
     (ADR 0004 decision 1).
   - It reads only the manifests of plugins whose actions deck.toml names,
     and only when deck.toml changes. The full list of installed plugins is
     read only while the window shows it or an install runs. The 500 ms
     reread of deck.toml never touches `plugins/`.
   - A `manifest.<os>.json` overrides fields in `manifest.json`.
   - The program is chosen the way OpenDeck chooses it. BareDeck does not run
     `.js` or `.html` code paths, and does not run Windows-only plugins under
     Wine. ADR 0001 decision 5 still applies: a Node bridge may come later as
     an opt-in extra.
   - The window lists any plugin it cannot run, with the reason.

2. **The protocol is OpenAction's, on a loopback WebSocket.** The
   registration arguments, events and commands are the same, so a plugin
   built on the `openaction` crate runs on both BareDeck and OpenDeck.
   - `-info` follows the layout OpenDeck actually sends, not the OpenAction
     spec. `application.platform` is the operating system,
     `application.version` reads "BareDeck <version>", and each device
     carries `size` and `type`. The `openaction` crate fails to start without
     those device fields.
   - Two rules close holes OpenDeck leaves open:
     - A handshake that carries an `Origin` header is refused. Browsers
       always send one. Native clients, the `openaction` crate among them,
       do not. This keeps web pages off the socket.
     - Only a UUID that BareDeck has just started can register, and only
       once.

3. **A plugin runs only while a key uses it.**
   - It starts when the open config shows one of its actions.
   - It stops after the last such key has gone and it has received
     `willDisappear`.
   - A plugin that exits is started again after 1 s, then 2 s, and so on up
     to 30 s. Meanwhile its keys show that the plugin is not running.
   - A deck with no plugin keys starts no plugins and opens no socket.
   - Starting and stopping plugins never redraws a key by itself. A key is
     drawn only when what it shows changes (ADR 0001 decision 2).

4. **deck.toml says what the user chose. A separate state file holds what
   plugins write.**
   - A plugin key in deck.toml looks like this:
     `{ type = "plugin", action = "com.example.unifi.clients", settings = { site = "default" } }`.
     `config::Key` gains this variant and stops being `Copy`.
   - A plugin's global settings go in `[plugins."<plugin uuid>"]`.
   - `setSettings` and `setGlobalSettings` never write to deck.toml. They are
     kept, as JSON, in `~/.config/baredeck/plugin-state/<plugin uuid>.json`
     (mode 0600).
   - A key's stored settings are found by deck file path, slot and action
     UUID. Two deck files therefore never share a key's settings. A key moved
     to another slot by hand starts with deck.toml's settings alone.
   - Writes happen off the deck's loop, through `spawn_blocking` as
     `deck.rs` already does for blocking work. Each write goes to a temporary
     file that is then renamed into place, so a stalled `open()`
     (ADR 0004 decision 1) never freezes the keys.
   - A plugin receives the state file's values with deck.toml's values laid
     over them. Where both name a field, deck.toml wins and BareDeck logs
     that once.
   - This keeps ADR 0001 decision 3 and ADR 0002 decisions 6 and 9 as they
     are:
     - deck.toml changes only when the user changes it;
     - Save never meets a file that a plugin changed underneath it;
     - a deck read-only in the Nix store still works.
   - JSON that TOML cannot hold, such as `null`, never has to be written as
     TOML.
   - Secrets a plugin stores itself go to the 0600 state file, not into a
     deck.toml someone may keep in Git.
   - Secrets the user types in go through a `secret` field in
     `baredeck.json` (decision 6). The window writes such a field to the
     state file and never to deck.toml.
   - A third-party plugin without `baredeck.json` has no such field, so the
     user can only put its key into deck.toml by hand, and the window warns
     about this.
   - First-party plugins take a file path for a key or token and read it
     themselves, as `token_file` works for T3 Code.

5. **BareDeck draws every key.**
   - It implements manifest `States`, `setState`, and a key's fall-back to
     its state's image and title.
   - It resolves an image path with no extension as `.svg`, then `@2x.png`,
     then `.png`, inside the plugin folder, as OpenDeck does.
   - `setTitle` is drawn in BareDeck's own font.
   - `setImage` data URLs are decoded natively, base64 or URL-encoded: PNG
     and JPEG with `image` as today, and SVG with `resvg`, which is given
     BareDeck's embedded font. Any other format shows as "unsupported image"
     until a real plugin needs it.
   - Each distinct image is encoded once to the device's JPEG and cached.
   - `showAlert` and `showOk` are drawn by BareDeck.
   - New dependencies: `resvg`, a base64 decoder, and tokio's `net` and
     `process` features.

6. **Two BareDeck extensions, both invisible to other hosts.**
   - **`setAttention { on }`** makes a key blink: BareDeck alternates two
     images it draws once, as T3 Code's waiting keys blink today. A plugin
     sends it only when `-info` says the host is BareDeck. The `openaction`
     crate sends it through `send_arbitrary_json`.
   - **`baredeck.json`** describes each action's settings as typed fields:
     text, number, switch, choice, file and secret. It lives in the `.sdPlugin`
     folder, not in `manifest.json`, which Elgato's schema and
     `streamdeck pack` would reject. The window draws these fields with GPUI,
     so no HTML property inspector is needed. The user's choices are saved to
     deck.toml like any other edit, except secrets, which go to the state file
     (decision 4).
   - An action without `baredeck.json` shows its settings read-only in the
     window, with a note to edit them in deck.toml.

7. **First-party plugins live in this repository, as a Cargo workspace.**
   - The first are UniFi Network (`plugins/unifi`) and Grafana alerts
     (`plugins/grafana`). Each is an `openaction` plugin with its own
     `.sdPlugin` folder.
   - The host stays one binary with no library target. The workspace exists
     only so the plugins build and release with it.
   - Release archives and the Homebrew formula carry the plugins. The app
     copies them into the plugins folder when the bundled version is newer.
     On macOS they ship in `BareDeck.app/Contents/Resources/plugins`.
   - `cargo install baredeck` installs the host alone. Its users take the
     plugin folders from the releases page.

8. **T3 Code becomes a plugin last.**
   - It moves once UniFi and Grafana have shown that the protocol carries
     live state, long presses and blinking.
   - At that point `config::Key`'s T3 Code variants, `state::Face`,
     `controls.rs` and `t3/` leave the core, and the Settings screen's
     T3 Code section (ADR 0005) becomes that plugin's `baredeck.json`.
   - Until then, T3 Code keys stay built in beside plugin keys.

9. **A plugin installs from any GitHub repository.** This is how an ecosystem
   grows without BareDeck hosting anyone's code.
   - The user gives a repository, with
     `baredeck plugin install github.com/<owner>/<repo>[@<tag>]` or in the
     window's plugin list. BareDeck takes the latest release, or the named
     tag, and downloads its `.streamDeckPlugin` or `.zip` asset, as OpenDeck
     does.
   - Before installing, it reads the archive's list of entries without
     unpacking anything, and checks that the archive holds a manifest and a
     program for this system. It shows the repository, the version and the
     program it will run, and installs only when the user confirms.
     Installing is running someone's code (decision 10).
   - Once the user confirms, it unpacks into a temporary folder. An entry
     whose path would leave that folder, or that is a symbolic link, aborts
     the install. The chosen program is set to mode 0755, because archives
     often drop it, as OpenDeck does (`plugins/mod.rs:325`). The folder is
     then renamed into `plugins/`. This adds the `zip` crate.
   - It records the repository and tag in the plugin state. An update happens
     only when the user asks for one (`baredeck plugin update`). BareDeck
     never checks for updates in the background: no timer and no network
     traffic the user did not ask for.
   - Downloads happen on a background thread. This adds TLS to `ureq`, which
     makes the binary bigger but runs only while installing.
   - Putting a folder in `plugins/` by hand still works. A shared list of
     known plugins, like OpenDeck's `catalogue.json`, comes later in an ADR
     of its own.

10. **Plugins are trusted programs.** They run as the user, with the user's
    access, as they do under OpenDeck and Elgato's app. The window says so
    where it lists plugins and before every install. This ADR adds no
    sandbox.

11. **Performance is a requirement, with numbers.** BareDeck exists because
    other hosts are heavy (ADR 0001), so plugins must not bring that back.
    - **Budgets.** Each is measured as the README's table is (`footprint`,
      and CPU time over 60 s) on the same Mac and the same deck:
      - A deck with no plugin keys keeps the numbers from before this ADR.
        The plugin host starts no thread, socket or timer until a key needs
        one.
      - With plugins running, the host does nothing while nothing changes.
        The socket is event-driven, and BareDeck never polls a plugin.
      - A first-party plugin stays under 10 MB and uses no measurable CPU
        while idle. It wakes only for its own source: UniFi's event stream,
        or a Grafana poll at most once every 30 s by default.
    - **BareDeck protects the deck from any plugin.**
      - A face identical to the one shown is dropped before it is decoded.
      - A key is redrawn at most 10 times a second, and the whole deck at
        most 30 key images a second. Faster updates are coalesced, so only
        the newest face for each key is drawn. Keys still waiting are served
        in turn, so a busy plugin cannot starve another plugin's keys.
        Image writes go over USB on the deck's loop (`Controller::write`),
        which also handles button presses. This cap keeps that loop free
        however a plugin behaves.
      - A message over 4 MB, or an image over 1 MB, is refused and logged.
    - **The cost is visible.** While the window is open, its plugin list
      shows each running plugin's memory and CPU, so a heavy third-party
      plugin can be seen and removed. The figures come from the system's
      per-process call: `proc_pid_rusage` on macOS, `/proc/<pid>` on Linux,
      and `GetProcessMemoryInfo` with `GetProcessTimes` on Windows. They are
      read only for process IDs BareDeck itself started. Nothing is measured
      while the window is closed.
    - **Every release is measured.** Before a release that changes the host
      or a first-party plugin, the deck alone and the deck with each
      first-party plugin are measured, and the README's table is updated. A
      result over budget blocks the release. CI has no Stream Deck, so this
      step is done by hand on the release machine.

## Consequences

- An integration no longer changes the core. Anyone can ship one, and the
  same program runs on OpenDeck.
- Each running plugin is one more process. Decision 11's budget, under
  10 MB, is checked with a real native plugin before this ADR is accepted. A
  deck with no plugin keys costs what it costs today.
- Anyone can publish a plugin from their own GitHub repository, and anyone
  can install it by its URL. BareDeck hosts no one else's code.
- Native OpenAction plugins written for OpenDeck run without their HTML
  settings screens. Until they ship a `baredeck.json`, their settings are
  edited in deck.toml.
- BareDeck gains a second file it writes, the plugin state. Unlike deck.toml,
  it is not meant for version control.
- The work goes in this order:
  1. this ADR;
  2. the plugin host (decisions 1 to 6), with plugin keys beside the
     built-in ones;
  3. UniFi;
  4. Grafana;
  5. T3 Code as a plugin.

  T3 Code goes last because it is the largest move, and because the
  T3 Code Settings screen is still being changed.
