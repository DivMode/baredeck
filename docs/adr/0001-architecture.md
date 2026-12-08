# ADR 0001: A headless native host with built-in Rust integrations

- Status: accepted
- Date: 2026-12-03
- Superseded in part: 2026-12-06, by ADR 0006 (plugins): decision 4 and the
  consequence "Every new kind of key is Rust code in this repository". New
  integrations are OpenAction plugins; T3 Code stays built in until it
  becomes one, which it did on 2026-12-08 (#59). Decision 3 gains one
  exception: `plugin-state/`, where BareDeck keeps what plugins write. On
  2026-12-08 ADR 0006 also closed decision 5: no JavaScript bridge will be
  built.

## Context

Stream Deck hardware is a USB device with a small screen behind each key. It
runs no user code: the host sends each key a 72×72 JPEG (Stream Deck MK.2) and
receives key presses. Everything else happens on the computer.

The existing software is built for compatibility with Elgato's plugin
ecosystem. Elgato plugins are JavaScript programs with HTML settings pages, so
hosting them needs Node.js and a web engine. OpenDeck (Rust + Tauri) goes
further: it renders every key image on an HTML canvas in its own hidden web
page (`src/lib/rendererHelper.ts`), so the web engine must stay alive even with
no window open. Measured on an Apple Silicon Mac with a 15-key deck and two
Node plugins (2026-12-02), with the window closed:

- memory 679 MB idle: WebKit GPU process 324 MB (293 MB of it graphics buffers),
  WebKit page process 149 MB, OpenDeck 100 MB, two Node plugins 88 MB;
- CPU 1.8% of one core idle, 4.0% while one key blinks.

No existing project offers a lightweight native host for macOS. The
lightweight hosts that exist are Linux-only or unmaintained (deckmaster in Go,
streamdeck-ui and StreamController in Python), and no Stream Deck project uses
a native Rust UI framework such as GPUI.

## Decision

1. **One native Rust process, no window.** USB through `elgato-streamdeck`.
   Key images are drawn in Rust (vector drawing and text rasterised on the CPU;
   a 72×72 image is about 5,000 pixels) and encoded to the device's format.
2. **Redraw on change only.** A key is drawn when its state changes. Animation
   is limited to what carries meaning. A blink alternates two images drawn
   once, and sends only to the keys that blink.
3. **Declarative configuration** in a file. No mutable settings database.
4. **Integrations are Rust modules in this repository**, starting with T3 Code.
5. **Elgato JavaScript plugin compatibility is out of the core.** If added, it
   runs as an opt-in bridge that starts Node only when such a plugin is
   configured, so users who do not use one pay nothing. (Amended by ADR 0006:
   no such bridge will be built. Every plugin is a native program.)
6. **No resident UI.** A settings editor, if ever built, is a separate GPUI app
   that runs only while editing. (Amended by ADR 0002: the editor is
   BareDeck's own window, which runs only while it is open and ships in the
   same program, opened by `baredeck` with no command or, on macOS, by
   opening `BareDeck.app`.)

## Consequences

- Memory and CPU are expected to drop by an order of magnitude. That is
  unproven until measured against the numbers above, on the same machine.
- Every new kind of key is Rust code in this repository. The project gives up
  the Elgato plugin catalogue in exchange.
- Configuration is edited as text, not in a GUI, until an editor exists
  (the BareDeck window, ADR 0002).
