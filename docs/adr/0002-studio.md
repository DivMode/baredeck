# ADR 0002: baredeck Studio, an editor for deck.toml

- Status: accepted
- Date: 2026-12-03

## Context

ADR 0001 (decision 6) keeps the daemon headless and leaves any editor to a
separate GPUI app that runs only while editing. Until now the deck could only
be changed by editing `deck.toml` by hand, and nothing showed what a key does
without reading the README. Some owners keep the file in version control and
document the deck in its comments, like infrastructure as code.

## Decision

1. **deck.toml is the deck; Studio only edits it.** Studio has no settings of
   its own. Everything it shows comes from the file, and everything it can
   change is a field a person can also edit by hand with the same effect:
   `keys`, `brightness` and `start_at_login`. Window size and position are not
   kept anywhere.
2. **A Cargo workspace with a separate binary.** The `baredeck` package gains
   a library target (`src/lib.rs`) that both binaries use. Studio is the
   workspace member `studio/`, binary `baredeck-studio`. Only Studio depends on
   `gpui` (0.2.2 from crates.io) and `toml_edit`; `cargo tree -p baredeck -e
   normal` is unchanged by the split. `cargo build` at the root still builds
   only the daemon.
3. **Keys drawn by the daemon's renderer.** Each face is drawn by
   `render::Renderer` and returned as PNG bytes with every pixel enlarged to a
   3×3 block (`Renderer::png_bytes`). GPUI samples images with linear
   filtering, so the enlargement is done first: a 216-pixel image shown at 108
   points is one image pixel per screen pixel on a Retina display. A key is
   drawn again only when its `Face` changes, and the old image is released.
   Blinking faces are shown in their first frame.
4. **Live faces through the daemon's own connection.** Studio calls
   `t3::watch`, the same function `baredeck run` uses, which reads T3 Code on
   its own thread. Studio watches as `Role::Viewer`: it subscribes to
   everything any key can show, so an unsaved key edit previews live, and it
   never asks T3 Code to refresh providers, which the running deck already
   does; with no deck running, weekly limits age to STALE as they would on
   the deck. Saving does not reconnect. Studio awaits its view channel on GPUI's main-thread
   executor, so it does no work until a view arrives. It never opens the
   Stream Deck, so it runs beside the daemon, and it never sends a command:
   clicking a key selects it for editing. When the token file is missing or
   unusable, or T3 Code is not connected, the keys show what the deck shows
   then and one status line says why.
5. **Saving keeps the file as written.** Studio edits the parsed document with
   `toml_edit` and replaces only the values that changed, keeping each value's
   surrounding comments and spacing; comments, ordering and formatting
   elsewhere are untouched. A new key is written with the `Serialize` that the
   config types derive next to their `Deserialize`, so it loads back. The
   result goes to `deck.toml.new` in the same directory, which is then renamed
   over `deck.toml`. `origin` and `token_file` are never rewritten, and the
   token file is never touched by Save.
6. **Never overwrite edits made elsewhere.** Studio keeps the exact text it
   loaded. Save compares it with the file's current contents and refuses on any
   difference, offering "Reload from file". When the window becomes active
   again and there are no unsaved changes, Studio reloads a file that changed.
   There is no polling and no file watcher, in Studio or in the daemon.
7. **Start at login is in the file too.** `start_at_login = true|false` is an
   optional top-level field, false when absent, which `baredeck run` ignores.
   `service::apply` installs the launchd agent when the field is true and the
   agent is not installed, and uninstalls it when false and installed. Studio
   calls it after every Save; `baredeck service apply --config <path>` calls it
   from the command line, so a hand-edited file has the same effect.
   An agent that runs a different deck file is left alone, so saving one deck
   never stops or restarts the deck that starts at login. When the agent stays
   installed for this file, Save restarts it (`launchctl kickstart -k`) so the deck reads the
   new file; that restart is the only reload mechanism.
8. **One daemon at a time.** Installing, from Studio or
   `baredeck service install`, refuses when `launchctl list` shows
   another label containing "baredeck", such as a Nix-managed
   `org.nix-community.home.baredeck`: two daemons would fight over the deck.
9. **Read-only decks.** When the config file cannot be opened for writing, its
   directory has no write permission, or it is a symbolic link (Home Manager
   links configs into the read-only Nix store, and the atomic rename would
   replace the link with a file), editing is off and a banner says the deck is
   managed elsewhere. Explaining keys still works.
10. **First run.** With no config file, Studio offers setup instead of the
    deck. "Connect to T3 Code" runs T3 Code's own `~/.t3/bin/t3 auth session
    issue … --token-only` with its standard output connected directly to
    `token.new` beside the config, which Studio creates mode 0600 (and sets to
    0600 again, whatever the umask) in a 0700 directory, then renames to
    `token`. The token is never read into Studio, shown, logged or put in an
    argument. Setup then writes `deck.toml` from `examples/t3-deck.toml`, with
    its comments, `token_file = "token"` and, unless the user turned the switch
    off, `start_at_login = true`, which it applies at once.
11. **Studio installs the `baredeck` program next to it.** The agent must run
    the daemon, not Studio, so Studio installs `baredeck` from its own
    directory (as `cargo install` and `target/release` lay them out) and says
    so when it is missing.
12. **Platform code stays in two places.** launchd, `/usr/bin/id` and the
    agent plist live in `service.rs`; the `~/.t3/bin/t3` path lives in
    Studio's `setup.rs`. Both are plain functions, so Linux and Windows
    backends can be added there later.
13. **Runtime shaders.** gpui's `runtime_shaders` feature compiles its Metal
    shaders when the app starts, so building Studio needs only the Command
    Line Tools, not Xcode's `metal` tool.

## Consequences

- The daemon's dependency tree is unchanged; Studio carries GPUI. Built
  through the library instead of as one crate, the release daemon is larger
  (5,058,320 bytes before, 5,366,144 for the split alone, measured
  2026-12-03), and a `cargo build --workspace` unifies GPUI's `image` features
  into it. Accepted: about 0.36 MB on disk, and the daemon runs the
  same code as before. Release builds of the daemon build it alone
  (`cargo build -p baredeck`, or a plain `cargo build` at the root), never as
  part of `--workspace`.
- `Cargo.lock` now lists GPUI's dependencies. A build that vendors the whole
  lock file, such as Nix's `buildRustPackage`, downloads them even when it
  builds only the daemon.
- Studio shows a blinking key in one frame only.
- A deck whose `keys` are written as `[[keys]]` tables is edited in that form;
  inline arrays, as in the example, are edited in place element by element.
- macOS only for now.
