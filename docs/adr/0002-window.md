# ADR 0002: The BareDeck window, which edits deck.toml

- Status: accepted
- Date: 2026-12-03
- Amended: 2026-12-04, the window and the deck are one program (#11):
  decisions 2 and 11 and the first consequence.
- Amended: 2026-12-04, the product has one name, BareDeck (#16): the window
  has no name of its own, `baredeck` with no command opens it, and on macOS
  the program ships as `BareDeck.app`.
- Amended: 2026-12-04, the name is written BareDeck wherever people read it
  (the app, its window, menus and prose), like OpenDeck; what people type or
  machines read stays lowercase: the `baredeck` command, crate, Homebrew
  formula, repository and `~/.config/baredeck`.
- Amended: 2026-12-04, Save writes through writable links and the running deck
  reloads changes itself (#19).
- Superseded in part: 2026-12-04, BareDeck is one app with a menu bar icon
  (#24). ADR 0004 replaces decisions 4, 7, 8 and 11 and the runtime half of
  decision 2.
- Amended: 2026-12-06, the Settings screen writes `origin` (ADR 0005):
  decision 5.
- Amended: 2026-12-08, edits save themselves and there is no Save button
  (ADR 0007): decisions 5 and 6.
- Amended: 2026-12-06, plugins (ADR 0006): decision 2's "no workspace". The
  repository is a Cargo workspace so first-party plugins build beside the
  host, which is still one binary with no library target.
- Amended: 2026-12-08, T3 Code moved into its plugin (#59; ADR 0006
  decision 8): decisions 5, 10 and 12. The window's own T3 Code section is
  gone. The plugin's Address and Token file fields are declared in its
  `baredeck.json`, and their values are saved to
  `[plugins."com.divmode.t3code"]`, so Save may now write
  `token_file`; it still never touches the token file itself. The plugin
  issues the token (`plugins/t3code/src/token.rs`, where the `~/.t3/bin/t3`
  path now lives) and waits a day before replacing a token it issued that
  T3 Code rejects. The default deck sets
  `token_file = "~/.config/baredeck/token"` in that table.

## Context

ADR 0001 (decision 6) keeps the daemon headless and leaves any editor to a
separate GPUI app that runs only while editing. Until now the deck could only
be changed by editing `deck.toml` by hand, and nothing showed what a key does
without reading the README. Some owners keep the file in version control and
document the deck in its comments, like infrastructure as code.

## Decision

1. **deck.toml is the deck; the window only edits it.** The window has no
   settings of its own. Everything it shows comes from the file, and everything it can
   change is a field a person can also edit by hand with the same effect:
   `keys`, `brightness` and `start_at_login`. Window size and position are not
   kept anywhere.
2. **One crate, one program.** BareDeck is one product, so it is one
   package building one binary, `baredeck`. With no command, or as
   `baredeck --config <path>`, it opens the window; `baredeck run
   --config <path>` is the deck, and `preview` and `service` are unchanged.
   The window lives in `src/window.rs` and `src/window/`, next to the deck's
   modules; there is no library target and no workspace. The window runs GPUI on
   the main thread, so only `run` builds the deck's single-threaded Tokio
   runtime. (Originally the window was a separate workspace member and binary,
   sharing a library with the daemon.) On macOS the binary ships inside
   `BareDeck.app`, whose `Contents/MacOS/baredeck` is the same program;
   opening the app passes no arguments, so it opens the window.
3. **Keys drawn by the daemon's renderer.** Each face is drawn by
   `render::Renderer` at three times the deck's resolution and returned as PNG
   bytes (`Renderer::png_bytes`): the same shapes and text, laid out in the
   deck's 72-unit space, drawn on a 216-pixel canvas. Shown at 108 points that
   is one image pixel per screen pixel on a Retina display, so text and icon
   edges are sharp; the window does not show the deck's exact pixel grid
   (#22). The deck and `preview` still draw at 72 pixels. A key is
   drawn again only when its `Face` changes, and the old image is released.
   Blinking faces are shown in their first frame.
4. **Live faces through the daemon's own connection.** The window calls
   `t3::watch`, the same function `baredeck run` uses, which reads T3 Code on
   its own thread. The window watches as `Role::Viewer`: it subscribes to
   everything any key can show, so an unsaved key edit previews live, and it
   never asks T3 Code to refresh providers, which the running deck already
   does; with no deck running, weekly limits age to STALE as they would on
   the deck. Saving does not reconnect. The window awaits its view channel on GPUI's main-thread
   executor, so it does no work until a view arrives. It never opens the
   Stream Deck, so it runs beside the daemon, and it never sends a command:
   clicking a key selects it for editing. When the token file is missing or
   unusable, or T3 Code is not connected, the keys show what the deck shows
   then and one status line says why.
5. **Saving keeps the file as written.** The window edits the parsed document with
   `toml_edit` and replaces only the values that changed, keeping each value's
   surrounding comments and spacing; comments, ordering and formatting
   elsewhere are untouched. A new key is written with the `Serialize` that the
   config types derive next to their `Deserialize`, so it loads back. The
   result goes to `deck.toml.new` beside the final target, which is then
   renamed over that file. `origin` and `token_file` are never rewritten, and the
   token file is never touched by Save.
   *Amended in 0.6.0 (ADR 0005):* the Settings screen edits `origin`, which
   Save writes or, for Automatic, removes. `token_file` is still never
   rewritten, and Save still never touches the token file.
6. **Never overwrite edits made elsewhere.** The window keeps the exact text it
   loaded. Save compares it with the file's current contents and refuses on any
   difference, offering "Reload from file". When the window becomes active
   again and there are no unsaved changes, the window reloads a file that
   changed. The daemon re-reads the file through the path it was given every
   500 ms and compares the bytes. A file can sit at the end of a link chain
   that Home Manager replaces on rebuild, and Git can replace the file on
   checkout. A directory watcher can miss a retargeted link. Reading a few KB
   twice a second needs no dependency and works the same on macOS, Linux and
   Windows. When a read or parse fails, the daemon keeps the last valid deck
   and logs the reason once for that change.
7. **Start at login is in the file too.** `start_at_login = true|false` is an
   optional top-level field, false when absent, which `baredeck run` ignores.
   `service::apply` installs the launchd agent when the field is true and the
   agent is not installed, and uninstalls it when false and installed. The
   window calls it after every Save; `baredeck service apply --config <path>` calls it
   from the command line, so a hand-edited file has the same effect.
   An agent that runs a different deck file is left alone. A running deck
   reloads its config after a Save, so Save no longer restarts it.
8. **One daemon at a time.** Installing, from the window or
   `baredeck service install`, refuses when `launchctl list` shows
   another label containing "baredeck", such as a Nix-managed
   `org.nix-community.home.baredeck`: two daemons would fight over the deck.
9. **Read-only decks.** The window follows symbolic links. Editing is on when
   the final target can be opened for writing and its directory is writable.
   A link into the read-only Nix store still opens read-only, and a banner
   says the deck is managed elsewhere. Explaining keys still works.
10. **First run.** With no config file, the window offers setup instead of the
    deck. "Connect to T3 Code" runs T3 Code's own `~/.t3/bin/t3 auth session
    issue … --token-only` with its standard output connected directly to
    `token.new` beside the config, which the window creates mode 0600 (and sets to
    0600 again, whatever the umask) in a 0700 directory, then renames to
    `token`. The token is never read into the window, shown, logged or put in an
    argument. Setup then writes `deck.toml` from `examples/t3-deck.toml`, with
    its comments, `token_file = "token"` and, unless the user turned the switch
    off, `start_at_login = true`, which it applies at once.

    *Amended in 0.5.0:* there is no setup screen. With no config file the app
    writes the default deck itself, on a background thread (never the main
    thread, ADR 0004 decision 1), with `start_at_login = true`, and shows it
    once the `deck.toml` thread reads it. The token moved to the deck's T3 Code
    thread (`src/t3/token.rs`): when `token_file` does not exist, or T3 Code
    answers the ticket request with HTTP 401 or 403, it runs the same `t3 auth
    session issue` into the same 0600 file and connects with the new token. It
    issues at most one token per rejected token in a run (reconnects share the
    record; a relaunch starts a new one): a token it issued that is rejected
    too is logged and not replaced until the token file changes. Network
    errors, other statuses, and a token file that is unreadable, not 0600 or a
    link (dangling, or managed elsewhere) never issue a token or touch the file.
11. **The window installs its own program.** The login item runs
    `env::current_exe()` with `run --config <path>`, the same program the
    window is running as, so there is no second binary to find or to be missing.
    *Amended in 0.5.0:* a program in Homebrew's
    `<prefix>/Cellar/<name>/<version>/…`, which `brew upgrade` deletes, is
    named by `<prefix>/opt/<name>/…` instead when that path is the same file.
12. **Platform code stays in two places.** launchd, `/usr/bin/id` and the
    agent plist live in `service.rs`; the `~/.t3/bin/t3` path lives in
    the window's `src/window/setup.rs`. Both are plain functions, so Linux and Windows
    backends can be added there later. *Amended in 0.5.0:* with the setup
    screen gone, the `~/.t3/bin/t3` path lives in `src/t3/token.rs`, and the
    default deck is written by `src/window/deck.rs`.
13. **Runtime shaders.** gpui's `runtime_shaders` feature compiles its Metal
    shaders when the app starts, so building the window needs only the Command
    Line Tools, not Xcode's `metal` tool.

## Consequences

- The deck carries the window's code and links GPUI's frameworks, but runs
  none of it: GPUI starts only when `baredeck` runs with no command. Measured 2026-12-04 on
  macOS (Apple silicon), release builds: the binary is 17,245,888 bytes
  against 5,364,000 for the deck alone. Held alive after loading the same
  config, the process is 9.8 MB resident against 8.8 MB (physical footprint
  2.98 MB against 2.56 MB); the old deck already linked AppKit through
  hidapi. About 12 MB on disk and 1 MB of memory buy one install, one
  program on the login item, and no second binary to go missing. Had memory
  risen materially, the fallback was one package building two binaries.
- Building BareDeck now needs what the window needs: the Xcode Command Line Tools
  on macOS, and the X11, Wayland, xkbcommon, fontconfig and Vulkan
  development packages on Linux.
- The window shows a blinking key in one frame only.
- A deck whose `keys` are written as `[[keys]]` tables is edited in that form;
  inline arrays, as in the example, are edited in place element by element.
