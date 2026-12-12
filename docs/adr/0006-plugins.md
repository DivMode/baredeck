# ADR 0006: Plugins, as native programs that speak OpenAction

- Status: accepted
- Date: 2026-12-06
- Accepted: 2026-12-06, once the plugin host (#43, #45, #46) and a real
  plugin, UniFi (#47), were built and measured against decision 11. The
  implementation's amendments are folded into decisions 1, 3, 4, 7 and 11,
  each marked "Amended".
- Amended: 2026-12-08, plugin-wide settings take effect when a field is
  finished rather than on Save, and each plugin has its own Settings section
  (ADR 0007): decision 6.
- Amended: 2026-12-11, package plugins for the platforms they declare and
  sample local CPU and memory in System Monitor (decisions 7, 9 and 11).
  First-party plugin packages follow the signed release version (decision 7).
- Supersedes: ADR 0001 decision 4 (integrations are Rust modules in this
  repository) and its consequence "Every new kind of key is Rust code in this
  repository"; ADR 0002 decision 2's "no workspace" (decision 7 below).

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
   - It reads them on a background thread, never on the deck's loop or the
     window's thread (ADR 0004 decision 1).
   - It reads the manifests of the plugins deck.toml's actions name, falling
     back to the other folders only as the amendment below describes, each
     time the deck is given a config (decision 1's amendment). Apart from
     that fallback, every installed plugin's manifest is read only while the
     window shows the list or an install runs. The 500 ms reread of
     deck.toml touches `plugins/` only when it finds the file changed or
     newly writable or read-only.
   - A `manifest.<os>.json` overrides fields in `manifest.json`.
   - The program is chosen the way OpenDeck chooses it. BareDeck does not run
     `.js` or `.html` code paths, and does not run Windows-only plugins under
     Wine.
   - Amended: no Node bridge, web view or Wine layer will be built, opt-in or
     not, because each brings back the weight BareDeck exists to avoid. Every
     plugin is a native program. First-party plugins are native Rust programs
     held to decision 11's budgets, and Rust on the `openaction` crate is the
     way to write one.
   - The window lists any plugin it cannot run, with the reason.
   - Amended: a key finds its plugin by Elgato's naming rule. BareDeck reads
     the folders whose plugin UUID prefixes the action UUID, longest prefix
     first, and reads other folders only for an action none of those
     declares. Plugins are looked for again each time the deck is given a
     config while it has plugin keys: at start, when deck.toml is read
     changed or becomes writable or read-only, on each window edit, Save or
     Reload, and each time the window's plugin list is shown afresh: when
     Plugin is picked for a key, when a plugin key is selected, when the
     Settings screen opens, and when the window opens on one of these. One
     copied in by hand appears, in the list and on its keys, after the next
     of these or a restart. Installing or updating in the window
     (decision 9) also starts a lookup, whether the window is open or not.
   - Amended: a program path that leaves the plugin folder (`..` or an
     absolute path) is refused, as is a missing program. Both show as CAN'T
     RUN, with the reason logged.
   - Amended: each time BareDeck starts a plugin whose program has no
     executable bit, it adds 0755 to the program's mode, as archives often
     drop the bit (decision 9). So it also fixes a hand-copied plugin's
     program that lacks it.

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
     Amended: the window's plugin list has a Restart for each plugin
     BareDeck can run, which stops it and starts it again at once, with no
     pause and its count of stops cleared.
   - A deck with no plugin keys starts no plugins and opens no socket.
   - Starting and stopping a plugin redraws only that plugin's keys, to show
     that it is starting or not running. A key is drawn only when what it
     shows changes (ADR 0001 decision 2).
   - Amended: a plugin's output goes to `plugin-state/<uuid>.log`, appended
     across runs, and started over when the plugin next starts once it is
     past 1 MB.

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
     over them. Where both name a field with different values, deck.toml
     wins and BareDeck logs it once.
   - Amended: a state file BareDeck cannot read, such as one whose
     permissions forbid it, is never written over; what the plugin saves
     meanwhile is dropped once the file can be read again. A damaged file is
     replaced on the next save. A save the disk refuses is retried after
     1 s, doubling to 60 s. The deck file in a key's lookup is its absolute
     path, worked out without touching the file system. Reading the state
     file and starting the program happen on one blocking thread, off the
     deck's loop. On a stalled volume that start may not return, and the
     plugin is not started again until it does, so it holds one thread
     however long the volume stalls; its keys show that it is not running.
     A time limit on the state file alone would not help: the program is
     read from beside it.
   - The state file is the one mutable settings store, an exception to
     ADR 0001 decision 3: it holds only what plugins write, which deck.toml
     must not (below), and the user's choices stay declarative in deck.toml.
   - This keeps ADR 0002 decisions 6 and 9 as they are:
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
   - Amended: the `secret` type is not built yet, because no plugin needs
     it. First-party plugins take a key file (below), and `baredeck.json` is
     BareDeck's own extension, so only a plugin written for BareDeck would
     declare one. Until then the window shows a `secret` field read-only. It
     will be built when such a plugin needs it.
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
   - Each face is encoded to the device's JPEG once and kept while it is on
     the deck.
   - `showAlert` and `showOk` are drawn by BareDeck.
   - New dependencies: `resvg`, a base64 decoder, and tokio's `net` and
     `process` features.
   - Amended: a PNG or JPEG whose sides are whole multiples of the key's is
     reduced by averaging each block of its pixels over the key's black, as
     an SVG, drawn once at the window preview's 216 pixels, already is. A
     plugin can then draw a face at 216 pixels, three times the MK.2's key,
     and have it stay sharp on the key, where the Triangle filter used for
     other sizes blurs each block into its neighbours. One the key's size is
     drawn as it is; any other size is resized as before.

6. **Two BareDeck extensions, both invisible to other hosts.**
   - **`setAttention { on }`** makes a key blink: BareDeck alternates two
     images it draws once, as T3 Code's waiting keys blink today. A plugin
     sends it only when `-info` says the host is BareDeck. The `openaction`
     crate sends it through `send_arbitrary_json`.
   - Amended: `setAttention { on, image }` may name the blink's second image,
     taken as `setImage` takes one (a data URL, an SVG string or a file in the
     plugin's folder), within the same 1 MB cap, through the key's image
     queue off the deck's loop, and refused with the same log line. The
     amber flash replaces the face with the title alone, so a plugin that
     draws a count into its image would lose it on every flash; with an
     image, the key alternates between its face and that image, the title
     over both. The image is part of the face, so each of the two frames is
     encoded once and a blink only writes one of the two kept. A new
     `setImage` keeps it; an image refused, or one that can't be drawn,
     leaves the amber flash; `on: false`, or the plugin stopping, forgets
     it. Without `image`, the blink is as before.
   - **`baredeck.json`** describes a plugin's settings as typed fields: text,
     number, switch, choice, file and secret. Its `plugin` list holds the
     fields every key of the plugin shares, written to
     `[plugins."<plugin uuid>"]`, and its `actions` object holds each
     action's fields by action UUID, written to a key's `settings`. It lives
     in the `.sdPlugin` folder, not in `manifest.json`, which Elgato's schema
     and `streamdeck pack` would reject. The window draws these fields with
     GPUI, so no HTML property inspector is needed. The user's choices are
     saved to deck.toml like any other edit, except secrets, which go to the
     state file (decision 4).
   - An action without `baredeck.json` shows its settings read-only in the
     window, with a note to edit them in deck.toml.
   - Amended: built without the `secret` type (decision 4's amendment); a
     `secret` field, or one of a type BareDeck doesn't know, shows
     read-only. The window reads `baredeck.json`, up to 1 MB, with the
     plugin list, off its thread; the deck never reads it. A file that can't
     be used (broken JSON, a choice with no options, a field without a name
     or two of one name) shows the key's settings read-only with the reason.
     Settings in deck.toml that no field describes show read-only beneath
     the fields. A change to a key's settings is an edit the deck uses at
     once, as the window's other edits are. A change to the plugin-wide
     settings reaches the plugin only once saved, as T3 Code's address
     does: they name a server and a key, and a server address half typed
     is another server, which the plugin would send its key to. Save
     writes each change in place, keeping
     deck.toml's comments; a `[plugins."<uuid>"]` table whose last value is
     removed stays, empty, which the host treats as no table.

7. **First-party plugins live in this repository, as a Cargo workspace.**
   - The first are UniFi Network (`plugins/unifi`) and Grafana alerts
     (`plugins/grafana`). Each is an `openaction` plugin with its own
     `.sdPlugin` folder.
   - The host stays one binary with no library target. The workspace exists
     only so the plugins build and release with it.
   - Amended: the lint floor is the workspace's (`[workspace.lints]`), and
     `just check` and CI lint, test and check licences across the workspace.
     A first-party plugin that needs a secret reads it from a file it is
     given, with a size cap and a time limit, since `open()` can stall
     (ADR 0004).
   - Release archives and the Homebrew formula carry the plugins. The app
     copies them into the plugins folder when the bundled version is newer.
     On macOS they ship in `BareDeck.app/Contents/Resources/plugins`.
   - `cargo install baredeck` installs the host alone. Its users take the
     plugin folders from the releases page.
   - Amended: built. The release workflow builds the whole workspace for
     each target and packages each plugin whose `manifest.json` lists the
     target's platform in `OS`. A `<uuid>.sdPlugin` folder holds the
     manifest, optional `baredeck.json` and `imgs/`, and the program
     Cargo built. The manifest's code path for the system names that
     binary. Linux archives
     carry them in `plugins/` beside the binary; on macOS they are only in
     `BareDeck.app/Contents/Resources/plugins` (`macos/bundle.sh`'s optional
     third argument), with each program signed with the app's identity
     before the app is, since a second, loose copy would be one the app
     never reads. A step after packaging fails unless the archive holds each
     plugin's program, executable and built for the target, and, on macOS,
     signed inside an app whose signature verifies. The Homebrew formula
     installs them as `share/baredeck/plugins`. The app (the window and
     icon, or `baredeck run`), once it holds the instance lock, looks for
     them from its canonical executable path, in `../Resources/plugins` on
     macOS and otherwise in `plugins` beside it, then
     `../share/baredeck/plugins`, and none means nothing happens. Each one is
     installed when its UUID isn't, or the installed `Version` is older;
     versions are dotted numbers compared number by number, a missing one
     counting as 0, and an installed copy whose version is not dotted
     numbers, or whose manifest can't be read, is left alone, the latter
     said on standard error. It goes in place by the same code as
     `baredeck plugin install` and `update` (decision 9's amendment), copied
     rather than unpacked, without a `baredeck-source.json`, since it updates
     with the app. It runs once per process, on a thread that ends when it
     is done, and every plugin lookup, the deck's and the window's list,
     waits for it first on its own blocking thread, so the host never starts
     a copy about to be replaced and nothing stays running afterwards. An
     installed copy that is a symbolic link is left alone too: it is one
     kept by hand, such as a plugin's developer pointing at their own
     build. Since only a newer `Version` replaces an installed copy, the
     release workflow sets every first-party plugin's packaged `Version` to
     the BareDeck tag's `X.Y.Z.0`, both in the bundle and in the standalone
     file. A code change needs no separate manifest bump. The packaging
     step reads only `CodePathMac`, `CodePathLin`
     and `CodePath`, and fails on a first-party plugin that uses `CodePaths`
     or a `manifest.<os>.json` overlay.

8. **T3 Code becomes a plugin last.**
   - It moves once UniFi and Grafana have shown that the protocol carries
     live state, long presses and blinking.
   - At that point `config::Key`'s T3 Code variants, `state::Face`,
     `controls.rs` and `t3/` leave the core, and the Settings screen's
     T3 Code section (ADR 0005) becomes that plugin's `baredeck.json`.
   - Until then, T3 Code keys stay built in beside plugin keys.
   - Amended (2026-12-08, #59): done. The core's T3 Code code (`t3/`,
     `controls.rs`, `render/controls.rs`, built-in key variants and faces, and
     the Settings screen's T3 Code section and status lines) is gone, the
     example and default deck use `com.divmode.t3code`, and a read-only alias
     (`src/config/legacy.rs`) keeps existing deck.toml files loading as plugin
     keys and `[plugins."com.divmode.t3code"]` without writing the old forms
     back.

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
   - Amended: built as the command line first, `baredeck plugin install` and
     `baredeck plugin update <uuid>`, which run in their own process and
     never touch the running app, the window or the deck, so nothing
     downloads on a background thread of the app, as the bullets above
     planned. The window's install button comes later. Only stored and
     deflate entries are unpacked; an encrypted entry, or another method, is
     refused before the user is asked. The repository, tag, asset and install
     time are recorded as `baredeck-source.json` inside the plugin's own
     folder, not in the plugin state file: the running app owns that file and
     caches it, so a second process writing it would lose or clobber what
     either wrote. `update` reads the record, always takes the latest
     release, and refuses a plugin without one. The release's one
     `.streamDeckPlugin` asset is taken, or else its one `.zip`. The download
     is capped at 64 MB, refused as soon as it passes that, and the archive
     at 4096 entries and 256 MB unpacked, counted from the entries' headers
     before installing and again while unpacking, so a header that
     understates an entry stops the install. The check also refuses an entry
     that is not inside one `<uuid>.sdPlugin` folder or whose name is not
     UTF-8, and a manifest `UUID` other than the folder's; the program is
     chosen by the same function as for an installed plugin. The confirmation
     runs only when standard input is a terminal, which it must be, and no
     option skips it. Installing unpacks into a temporary folder inside
     `plugins/`, so the rename stays on one file system; `install` refuses a
     UUID already installed, and `update` renames the old folder aside,
     renames the new one in, and removes the old one, putting it back if the
     new one can't be renamed in. A failed install removes its temporary
     folder, unless the old plugin could not be put back: it then stays in
     the temporary folder, and the error says where. An install interrupted
     by the user can leave a `.baredeck-install-*` folder, which BareDeck
     ignores. A running BareDeck uses a newly installed plugin at its next
     lookup (decision 1's amendment); after an update it must be reopened, as
     a copy of the plugin already running is the old version, its files gone.
     An entry the archive marks executable is made 0755, every other file
     keeps the default mode, and the program is always made 0755. TLS is
     ureq's `rustls` feature: rustls and ring, already in the tree through
     GPUI, with Mozilla's roots compiled in.
   - Amended again: the window installs too, from the Settings screen's
     Plugins section. It takes `github.com/<owner>/<repo>[@<tag>]`, and each
     installed plugin with a `baredeck-source.json` has Update. Every step,
     check and message is the command's own (`plugin::install`: `parse` or
     `recorded`, `look_up`, `Offer::write`): the window shows the same facts
     and trust statement, with Install or Update and Cancel, and shows a
     failure, such as GitHub's rate limit or a refused archive, as the
     command words it, in the section. The lookup and the install each run
     on a thread of their own that the user's click starts and that ends
     with the step, not on the window's thread, GPUI's background executor
     or the deck's loop; while one runs, the section says so and neither
     Look up nor Update can start another. Nothing is polled or downloaded
     until the user asks, and no request carries more than BareDeck's name
     and version. Looking up a plugin that is installed already offers Update
     instead, which puts the release looked up in place of the installed
     folder. Here the window differs from the command, whose `install`
     refuses an installed plugin and whose `update` only takes the recorded
     repository: the window can replace a copy from another source, such as
     a bundled one with a fork's release, so its confirmation names the
     source the installed copy came from (`Offer::other_source`) and warns,
     when that isn't the repository looked up, that the release gets the
     plugin's settings and keys. A folder that is a link is refused, by the
     command too, as the bundled plugins leave one alone. Afterwards the
     window reads its plugin lists again and the deck looks its keys'
     plugins up again, so a new plugin works on its keys at once. The host
     restarts a plugin that a lookup finds replaced: another version,
     another program, or the program's file written since the host read
     it. It stops the old copy and starts the new one at once, with no
     pause, so a window update never leaves the deck running a program
     whose files are gone. This also applies to an update from
     the command line, from the running app's next lookup; the command
     still says to reopen BareDeck, as it can't tell the app to look. On
     Windows a running program and its working folder can't be moved, so
     the window can't update a plugin a key is using, and says, as the
     command does, to quit BareDeck first. Stopping the plugin before the
     write would lift this; it waits until a Windows user needs it.
   - Amended: a release may hold several plugins. The address may name one
     after the repository, `github.com/<owner>/<repo>[/<plugin uuid>][@<tag>]`,
     the UUID reverse-DNS (letters, digits, `-` and `_`, in two or more
     parts between dots). Of the release's `.streamDeckPlugin` files, a
     named plugin keeps only `<uuid>.streamDeckPlugin` and `<uuid>-*`; when
     more than one is left, only those ending in `-<target>.streamDeckPlugin`,
     where the target triple is this build's, mapped from its architecture
     and system for the four released targets and Windows on x86_64 and
     aarch64; a system with no mapping matches none. Exactly one left is
     installed, or else the release's one `.zip`; otherwise the error lists
     the files, and says to name a plugin when several are left for this
     system. A release with one `.streamDeckPlugin`, as third-party ones
     have, installs as before. The archive must hold the plugin the address
     names, or it is refused before the user is asked. `baredeck-source.json`
     records that plugin as `plugin` (absent when none was named, so older
     records still read), and `update` takes the same one. BareDeck's own
     release workflow zips each first-party plugin's folder, as laid out for
     the archives (decision 7's amendment), into
     `<UUID>-<target>.streamDeckPlugin` for each supported target, with one top-level
     entry, `<UUID>.sdPlugin/`, and the program's executable bit kept,
     checks each one unzipped as the archives are checked, and puts them on
     the release and in its checksums, so `cargo install` users and OpenDeck
     can install the first-party plugins.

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
        while idle. It wakes only for its own source, and only while one of
        its keys is on the deck. Amended: UniFi's Integration API has no
        push channel an API key can open, so the UniFi plugin polls only the
        feeds its visible keys show: clients every 15 s, throughput every
        second (the console refreshes its WAN rates about every 5 s, so a
        1 s poll shows each refresh within a second), the device list and
        the gateway's statistics every 30 s, and a
        failed request again after 5 s, doubling to 60 s. A console whose
        device list doesn't mark the gateway (a UCG Industrial on Network
        11.1.61) is asked for its `stat/device-basic` list as well, only
        while the gateway isn't known, so with every device poll on a site
        that has no UniFi gateway. The Grafana
        plugin reads alerting's request-and-answer HTTP API, so it polls
        too, by default once every 30 s and never more often than every
        10 s, except at once on a press or for a new rule key: one request
        for each set of label matchers its firing-count keys use, and one
        for all its rule keys, with the same backoff. System Monitor reads
        the local Mac's counters once a second while its keys are on the
        deck. All its keys share the same sampling loop.
    - **BareDeck protects the deck from any plugin.**
      - A face identical to the one shown is dropped before it is drawn.
      - A key is redrawn at most 10 times a second, and the whole deck at
        most 30 key images a second. Faster updates are coalesced, so only
        the newest face for each key is drawn. Keys still waiting are served
        in turn, so a busy plugin cannot starve another plugin's keys.
        Image writes go over USB on the deck's loop (`Controller::write`),
        which also handles button presses. This cap keeps that loop free
        however a plugin behaves.
      - A message over 4 MB, or an image over 1 MB, is refused and logged.
        Amended: a message over 4 MB closes the plugin's connection, which
        counts as the plugin stopping, so it is started again with the
        usual backoff. A manifest state image over 1 MB is skipped.
    - **The cost is visible.** While the window is open, its plugin list
      shows each running plugin's memory and CPU, so a heavy third-party
      plugin can be seen and removed. The figures come from the system's
      per-process call: `proc_pid_rusage` on macOS, `/proc/<pid>` on Linux,
      and `GetProcessMemoryInfo` with `GetProcessTimes` on Windows. They are
      read only for plugins BareDeck itself started and, in Settings, for
      both BareDeck processes (host and editor, ADR 0004, #104) so General
      can show the combined cost. Nothing is measured while the window is closed.
    - **Every release is measured.** Before a release that changes the host
      or a first-party plugin, the deck alone and the deck with each
      first-party plugin are measured, and the README's table is updated. A
      result over budget blocks the release. CI has no Stream Deck, so this
      step is done by hand on the release machine.

## Consequences

- An integration no longer changes the core. Anyone can ship one, and the
  same program runs on OpenDeck.
- Each running plugin is one more process. A deck with no plugin keys costs
  what it costs today. Measured on acceptance, with BareDeck hidden and its
  USB access denied, over 60 s:
  - no plugin keys: 0.13–0.14 s of CPU, 20–22 MB, 8 threads and no socket,
    the same as before the plugin host;
  - one `openaction` 2.8.0 plugin running adds a loopback listener and one
    connection to BareDeck, which runs the host on the deck's existing
    thread; the plugin itself used 0.00 s of CPU and 3.2 MB;
  - the UniFi plugin polling a console (a fake one, over real TLS) used at
    most 10 ms of CPU a minute and a 2.6 MB footprint, whether the console
    answered or not, at the 5 s WAN poll with text faces. At the 1 s WAN
    poll with SVG faces (0.2.0), against a real console with all four keys
    shown, it used 40 ms a minute and 2.1 MB, and BareDeck 0.22 s a minute
    (0.12 s with 0.1.1), most of the difference drawing each changed face;
  - the Grafana plugin with one firing-count key, answered every 30 s by a
    local server, used under 10 ms of CPU a minute and a 3.3 MB footprint,
    after 60 ms to start, most of it reading the system's trust store,
    which it does again only when its plugin-wide settings change;
    BareDeck's own cost was unchanged.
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

  On acceptance, step 2 is built in part: plugin keys, manifests, running
  plugins, the protocol's events and commands, saved settings, the face
  caps and the logs (#43, #45, #46); since then, SVG images, image files in
  `setImage` and `setAttention`, the Settings screen's list of the
  plugins the deck uses, with each running plugin's cost (decision 11),
  making plugin keys in the window, from a list of every installed plugin's
  actions, with a key's settings shown read-only (decisions 1 and 6),
  `baredeck.json` fields, without the `secret` type (decisions 4 and 6),
  installing and updating from GitHub on the command line and in the
  window, which starts an updated plugin's new version (decision 9), and
  shipping the first-party plugins in the release archives and
  `BareDeck.app`, which the app installs when they are newer (decision 7).
  Nothing listed for it is still to come.

  Step 3, UniFi, is built (#47). Step 4, Grafana, is built: a count of
  firing alerts, narrowed by label matchers, and one rule's state, each
  blinking while it fires (`setAttention`), refreshed by a short press and
  opening Grafana by a long one (`openUrl`), so with UniFi the protocol has
  now carried live state, long presses and blinking (decision 8).

  Step 5 is done (2026-12-08, #59). The T3 Code plugin (`plugins/t3code`,
  `com.divmode.t3code`) carries all of T3 Code's monitoring keys (counts,
  unseen, most urgent, overview and weekly limits) and control actions (`new`,
  `model`, `effort`, `send` and `plan`), drawn at 216 pixels (checked by the
  plugin's golden test) and reduced to the key by averaging, with presses
  acting only on the thread whose face the key showed when it went down. It
  connects only while one of its keys is on the deck and keeps only the issued
  token's SHA-256 and its time in the plugin state. All built-in T3 Code code
  (`t3/`, `controls.rs`, `render/controls.rs`, `config::Key`'s T3 Code
  variants, `state::Face`'s T3 Code faces, and ADR 0005's T3 Code settings
  section, address field, Reconnect and status lines) has left the core, and
  the example and default deck use `com.divmode.t3code`. Existing deck.toml
  files using the old key types or top-level `origin` and `token_file` keep
  loading through a read-only alias (`src/config/legacy.rs`) that maps them to
  `com.divmode.t3code` plugin keys and `[plugins."com.divmode.t3code"]` without
  ever writing the old forms back.
