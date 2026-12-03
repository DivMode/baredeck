# baredeck

Lean, native Rust software for the Elgato Stream Deck. No browser engine, no
Node.js, no window running in the background: one small program that talks to
the deck over USB, draws each key itself, and redraws a key only when what it
shows has changed.

> Status: early. The first integration being built is T3 Code (live thread
> status, keys that blink when an agent is waiting on you, new thread, model,
> effort, weekly usage). Nothing is released yet.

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

baredeck on the same Mac, the same deck and the same live T3 Code server, with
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
- **No resident UI.** If a settings editor is ever added, it is a separate
  native app (GPUI) that runs only while you edit.
- **macOS first**, Linux and Windows later.

See [`docs/adr/0001-architecture.md`](docs/adr/0001-architecture.md).

"Stream Deck" and "Elgato" are trademarks of Corsair; baredeck is an
independent project that works with their hardware.

## Running it

Copy [the example config](examples/t3-deck.toml), set `token_file` to a plain-text
T3 Code bearer token with `orchestration:read` stored outside the checkout, then run
`cargo run --release -- run --config path/to/deck.toml`.
Relative token paths are resolved beside the config. Use `[::1]` for IPv6.
Create the token file with mode `0600`.
Quit any other application
using the Stream Deck before running. The Unseen and Most urgent keys open
threads in T3 Code desktop.

### Start at login

baredeck has no window, so nothing launches it unless you ask. Install the
binary somewhere stable (`cargo install --path .` puts it in `~/.cargo/bin`),
then run:

```sh
baredeck service install --config ~/.config/baredeck/deck.toml
```

This checks that the config loads, writes a launchd agent to
`~/Library/LaunchAgents/io.github.divmode.baredeck.plist` and starts it.
launchd then starts baredeck at every login, and again within 30 seconds if it
exits, for example while the Stream Deck is unplugged. Errors go to
`~/Library/Logs/baredeck.log`. Run `install` again after moving the binary or
the config. `baredeck service uninstall` stops it and removes the agent.

If something else already starts baredeck, such as a Nix-managed agent, do not
also install the service: two copies would drive the same deck.

To render the example without a device or a network connection, run
`cargo run --release -- preview --config examples/t3-deck.toml --snapshot tests/fixtures/snapshot.json --out target/preview`.
Preview takes a raw T3 Code shell snapshot or a recording with `snapshot` and
`serverConfig` objects, as in the fixture. Include `serverConfig` to preview
weekly usage.

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or
[MIT license](LICENSE-MIT) at your option.
