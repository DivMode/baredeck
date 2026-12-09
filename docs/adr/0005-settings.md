# ADR 0005: A Settings screen, and T3 Code's address found automatically

- Status: accepted
- Date: 2026-12-06
- Amends: ADR 0002 decision 5 (`origin` is now written by the window).
- Amended: 2026-12-08, Settings is laid out by section and edits save
  themselves (ADR 0007): decision 3.
- Amended: 2026-12-08, T3 Code moved into its plugin (#59; ADR 0006 decision 8).
  This ADR's T3 Code connection, address field, Reconnect and T3 Code status
  lines are superseded: the T3 Code plugin (`com.divmode.t3code`) finds T3 Code
  the same way, its settings are the plugin's `baredeck.json` fields under
  `[plugins."com.divmode.t3code"]`, Restart lives in the Settings screen's
  Plugins section, and the T3 Code keys' Offline faces report connection
  problems. The Settings screen keeps Startup, Stream Deck and Plugins, and
  `src/window/input.rs` stays for plugin fields and installing from GitHub.
- Amended: 2026-12-08, each plugin's settings for all its keys get a section
  of their own on the Settings screen (decision 3).

## Context

Every deck named T3 Code's address in `origin`, and the example said
`http://127.0.0.1:3773`. A T3 Code serving on another port left that deck
offline, and the window said only that T3 Code was not connected. The
window also had nowhere for settings that are not keys: the two switches and
the brightness sat under the deck, and there was no way to change the
address without a text editor, or to retry a connection without waiting up
to 30 seconds for the next attempt.

T3 Code writes `~/.t3/userdata/server-runtime.json` each time it starts, with
the address it serves on, for example
`{"version":1,"pid":5503,"host":"127.0.0.1","port":3773,"origin":"http://127.0.0.1:3773","startedAt":"…","serverVersion":"0.1.13",…}`.

## Decision

1. **`origin` is optional; absent means automatic.** With no `origin`,
   the deck's T3 Code thread reads `origin` and `serverVersion` from T3 Code's
   runtime file (`src/t3/token.rs` names the path, beside the `t3` command) at
   every connect attempt, so it follows T3 Code to a new port after a restart.
   It opens the file for reading only, reads at most 64 KiB, and never on the
   main thread (ADR 0004 decision 1). The address goes through the same check
   as deck.toml's (`config::loopback_origin`: plain `http`, a loopback IP,
   a valid port), so the token is never sent off the computer. A missing file
   reads as "T3 Code isn't running. BareDeck connects when it starts."; an
   unreadable or malformed file, or an address that fails the check, is
   reported as such, and the deck connects nowhere until it changes. With
   `origin` set, nothing changes. New decks, and the example, leave it unset.
2. **The deck reports where it connects.** Beside its views, the T3 Code
   thread publishes a `Link`: the address of its last attempt, whether it was
   found automatically, T3 Code's version when the runtime file names it, and
   why the last attempt failed. A set `origin` that equals the runtime file's
   takes that file's version too; failing to read the file then only leaves
   the version unknown. The deck passes it to the app with its state,
   and the window's status line and the icon's menu say which address is in
   use and how it was found.
3. **A Settings screen edits deck.toml, and only deck.toml.** A Settings
   button in the window's title bar opens it, and "Back to the deck" returns to
   the key editor. It has three parts:
   - **T3 Code:** the connection in plain words; the address, Automatic or
     Custom; and Reconnect.
     Amended: with no T3 Code key on the deck, BareDeck doesn't connect, so
     the section says so, shows no connection dot and turns Reconnect off;
     the address stays editable for keys still to come.
     Amended (2026-12-08, #59): superseded when T3 Code moved into its plugin
     (ADR 0006 decision 8). The T3 Code section, its address field, Reconnect,
     and the T3 Code status lines in the window and icon menu are gone; the
     plugin finds T3 Code the same way (`server-runtime.json`, loopback check),
     its `origin` and `token_file` are edited through the plugin's
     `baredeck.json` fields, and restarting a plugin lives in the Plugins
     section.
   - **Startup:** "Start when I log in" and the icon's switch, moved from the
     deck screen with their behaviour unchanged.
   - **Stream Deck:** whether a Stream Deck MK.2 is connected, and the
     brightness, moved from the deck screen.
   The address is an edit like a key or the brightness, which Save writes, in place with `toml_edit` as before. Automatic
   removes the `origin` line; Custom writes it, as the first line when it is
   new. Unlike other edits, the deck keeps the saved address until Save:
   connecting while the address is typed would send the token to whatever
   listens on a partial one, such as :80 on the way to :8080. An address the
   check refuses shows the reason under the field and can't be saved. A
   read-only deck shows every setting disabled, as the deck screen does.
   deck.toml stays the whole of BareDeck's configuration (ADR 0002 decision
   1): the screen adds no settings of its own.

   Amended (2026-12-08): between Stream Deck and Plugins, the screen has a
   section for each installed plugin whose `baredeck.json` describes
   settings for all its keys (its `"plugin"` fields, in
   `[plugins."<uuid>"]`), whether or not its keys are on the deck, titled
   with the plugin's name, in the order the plugins are listed. The fields
   are the ones the key panel drew (ADR 0006 decision 6): edits Save
   writes, which the deck uses once saved; settings no field describes show
   read-only beneath them; a `baredeck.json` that can't be used shows its
   reason; a read-only deck shows them disabled. The key panel no longer
   repeats them: under the key's own settings it names the plugin and has a
   "<Plugin> settings" button, which opens this screen scrolled to that
   plugin's section, as does a Settings button beside each plugin in the
   Plugins section (OpenDeck's gear on a plugin's card). The key panel
   scrolls on its own and never makes the deck screen taller than the
   window, so the deck stays in place whatever key is selected.
4. **Reconnect connects again now; it issues no token.** It replaces the T3
   Code connection at once, with `token_file` as it is, skipping the retry
   backoff, and the status line reports how that goes. Issuing a token on
   every press would leave each replaced token's session valid in T3 Code for
   a year, so the only issuing path stays the existing one: a missing token
   file, or a token T3 Code rejects (ADR 0002 decision 10, as amended).
5. **The text field is GPUI's own example, adapted.** GPUI 0.2.2 has no text
   field widget. `examples/input.rs` in the gpui crate (Apache-2.0, Zed
   Industries; `LICENSES/gpui.txt`) implements one on `EntityInputHandler`,
   which also carries IME composition. `src/window/input.rs` keeps what a
   single-line field needs: typing, IME, selection, cut, copy and paste,
   backspace and delete, and left, right, home and end. The cursor moves by
   character rather than grapheme, so it needs no `unicode-segmentation`
   dependency; an address is ASCII.

## Consequences

- A deck with no `origin` works whatever port T3 Code chooses, and a
  `deck.toml` kept in a shared repository needs no machine's port in it.
- Decks that set `origin` load and behave as before. A deck that sets it to
  the usual address can drop the line.
- The deck screen holds only the keys, the key panel and Save; everything
  else is under Settings.
- The window has a text field to maintain, about 600 lines taken from GPUI's
  example rather than a new dependency.
