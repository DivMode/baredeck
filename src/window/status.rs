//! What BareDeck says about itself, decided in one place: the window's status
//! line, the icon's menu line, and the Settings screen's lines on T3 Code and
//! the Stream Deck. Plain facts in, every sentence out.

use std::path::Path;

use crate::t3::{Address, Link, NOT_RUNNING, token::NO_T3};

const PLUGGED_IN: &str = "A Stream Deck MK.2 is connected.";
const UNPLUGGED: &str =
    "No Stream Deck MK.2 is plugged in; BareDeck looks for one every few seconds.";
/// The Settings screen's T3 Code line for a deck without T3 Code keys.
const NO_T3_KEYS: &str = "No key uses T3 Code, so BareDeck doesn't connect to it.";

/// How far the window got with deck.toml.
#[derive(Clone, Copy)]
pub enum File {
    /// Until the first read finishes.
    Reading,
    /// It can't be read.
    Broken,
    /// It loaded; `custom` when, as saved, it names T3 Code's address.
    Loaded { custom: bool },
}

/// What the app knows, as plain values.
pub struct Facts<'a> {
    /// deck.toml's path.
    pub path: &'a Path,
    pub file: File,
    /// Whether a read of deck.toml has taken long.
    pub waiting: bool,
    /// Whether the deck's thread runs.
    pub deck_running: bool,
    /// Why there is no deck, when it stopped or could not start.
    pub deck_error: Option<&'a str>,
    /// Whether a Stream Deck MK.2 is open.
    pub device: bool,
    /// Whether the deck connects to T3 Code, which it does only while a key
    /// uses it. A running deck that doesn't says nothing of T3 Code.
    pub t3: bool,
    /// Whether the deck shows T3 Code.
    pub connected: bool,
    pub link: &'a Link,
    /// Why this deck's token can't be used, when it can't.
    pub token_problem: Option<&'a str>,
}

/// A sentence and whether all it speaks of is well.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Line {
    pub text: String,
    pub ok: bool,
}

/// Every sentence BareDeck says about itself.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Status {
    /// The window's status line: the deck and T3 Code.
    pub line: Line,
    /// The Settings screen's T3 Code line.
    pub t3: Line,
    /// The Settings screen's Stream Deck line.
    pub device: String,
    /// Under Automatic on the Settings screen: the address the deck found,
    /// or why there is none.
    pub found: String,
    /// The icon's menu line.
    pub short: String,
    /// What the window and the log say while a read of deck.toml is slow.
    pub waiting: String,
}

pub fn describe(facts: &Facts) -> Status {
    let waiting = format!("Waiting to read deck.toml ({})", facts.path.display());
    let t3 = t3_line(facts);
    let line = if facts.waiting {
        Line {
            text: format!("{waiting}."),
            ok: false,
        }
    } else if let Some(error) = facts.deck_error {
        Line {
            text: not_running(error),
            ok: false,
        }
    } else if without_t3(facts) {
        Line {
            text: if facts.device { PLUGGED_IN } else { UNPLUGGED }.into(),
            ok: facts.device,
        }
    } else if facts.device {
        t3.clone()
    } else {
        Line {
            text: format!("{} {UNPLUGGED}", t3.text),
            ok: false,
        }
    };
    Status {
        line,
        t3,
        device: match facts.deck_error {
            Some(error) => not_running(error),
            None if facts.device => PLUGGED_IN.into(),
            None => UNPLUGGED.into(),
        },
        found: found(facts),
        short: short(facts),
        waiting,
    }
}

fn not_running(error: &str) -> String {
    format!("The deck is not running: {error}.")
}

/// Whether the deck runs without connecting to T3 Code, having no key that
/// uses it. A deck that isn't running says what it said before.
fn without_t3(facts: &Facts) -> bool {
    facts.deck_running && !facts.t3
}

/// The deck's T3 Code connection, and whether it is connected.
fn t3_line(facts: &Facts) -> Line {
    let link = facts.link;
    if without_t3(facts) {
        // Nothing is connected, so it is not `ok`; the Settings screen shows
        // it without the connection's dot, claiming no connection state.
        return Line {
            text: NO_T3_KEYS.into(),
            ok: false,
        };
    }
    if facts.connected {
        let text = match &link.address {
            Some(address) => format!(
                "Connected to T3 Code {}at {} ({}).",
                address
                    .version
                    .as_ref()
                    .map_or(String::new(), |version| format!("{version} ")),
                address.origin,
                found_how(address)
            ),
            None => "Connected to T3 Code.".into(),
        };
        return Line { text, ok: true };
    }
    let text = if let Some(problem) = facts.token_problem {
        format!("The T3 Code token can't be used: {problem}.")
    } else {
        match (&link.problem, &link.address) {
            (Some(problem), _) if problem == NOT_RUNNING || problem == NO_T3 => problem.clone(),
            (Some(problem), Some(address)) => sentence(format!(
                "Can't reach T3 Code at {} ({}): {problem}",
                address.origin,
                found_how(address)
            )),
            (Some(problem), None) => sentence(problem.clone()),
            (None, Some(address)) => format!(
                "Connecting to T3 Code at {} ({})…",
                address.origin,
                found_how(address)
            ),
            (None, None) => "Connecting to T3 Code…".into(),
        }
    };
    Line { text, ok: false }
}

/// Automatic chosen but not yet saved leaves the deck on the saved address,
/// so it says that.
fn found(facts: &Facts) -> String {
    if let File::Loaded { custom: true } = facts.file {
        return "Save to find T3 Code automatically.".into();
    }
    if without_t3(facts) {
        return "BareDeck looks for T3 Code once a key uses it.".into();
    }
    let link = facts.link;
    match (&link.address, &link.problem) {
        (Some(address), _) if address.automatic => match &address.version {
            Some(version) => format!("Found T3 Code {version} at {}.", address.origin),
            None => format!("Found T3 Code at {}.", address.origin),
        },
        (_, Some(problem)) if problem == NOT_RUNNING => "Not found: T3 Code isn't running.".into(),
        (None, Some(problem)) => sentence(format!("Not found: {problem}")),
        _ => "Looking for T3 Code…".into(),
    }
}

fn short(facts: &Facts) -> String {
    let link = facts.link;
    match facts.file {
        _ if facts.waiting => "Waiting to read deck.toml".into(),
        File::Reading => "Reading deck.toml".into(),
        File::Broken if !facts.deck_running => "deck.toml has a problem".into(),
        _ if !facts.deck_running => "Deck stopped".into(),
        _ if !facts.device => "Stream Deck unplugged".into(),
        _ if without_t3(facts) => "Deck running".into(),
        _ => match (facts.connected, &link.address) {
            (true, Some(address)) => format!(
                "Deck connected to {} ({})",
                host(address),
                short_how(address)
            ),
            (true, None) => "Deck connected".into(),
            _ if link.problem.as_deref() == Some(NOT_RUNNING) => "T3 Code isn't running".into(),
            (false, Some(address)) => format!(
                "T3 Code offline at {} ({})",
                host(address),
                short_how(address)
            ),
            (false, None) => "T3 Code offline".into(),
        },
    }
}

/// Whether the deck found `address` itself or deck.toml names it.
fn found_how(address: &Address) -> &'static str {
    if address.automatic {
        "found automatically"
    } else {
        "custom address"
    }
}

/// `found_how`, for the icon's short menu line.
fn short_how(address: &Address) -> &'static str {
    if address.automatic {
        "automatic"
    } else {
        "custom"
    }
}

/// `address` without its `http://`, for the icon's short menu line.
fn host(address: &Address) -> &str {
    address
        .origin
        .strip_prefix("http://")
        .unwrap_or(&address.origin)
}

/// `text` ending as a sentence does.
fn sentence(mut text: String) -> String {
    if !text.ends_with(['.', '?', '!']) {
        text.push('.');
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    const PATH: &str = "/Users/someone/.config/baredeck/deck.toml";
    const ORIGIN: &str = "http://127.0.0.1:3773";
    const UNPLUGGED_TEXT: &str =
        "No Stream Deck MK.2 is plugged in; BareDeck looks for one every few seconds.";

    /// How the deck came by T3 Code's address.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Found {
        Automatically,
        Custom,
    }

    /// Whether all a line speaks of is well.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Health {
        Ok,
        Problem,
    }

    fn address(found: Found, version: Option<&str>) -> Option<Address> {
        Some(Address {
            origin: ORIGIN.into(),
            automatic: found == Found::Automatically,
            version: version.map(Into::into),
        })
    }

    fn link(address: Option<Address>, problem: Option<&str>) -> Link {
        Link {
            address,
            problem: problem.map(Into::into),
        }
    }

    /// A loaded deck with Automatic saved, its thread running, a Stream Deck
    /// plugged in, and T3 Code not connected.
    fn facts(link: &Link) -> Facts<'_> {
        Facts {
            path: Path::new(PATH),
            file: File::Loaded { custom: false },
            waiting: false,
            deck_running: true,
            deck_error: None,
            device: true,
            t3: true,
            connected: false,
            link,
            token_problem: None,
        }
    }

    fn line(text: &str, health: Health) -> Line {
        Line {
            text: text.into(),
            ok: health == Health::Ok,
        }
    }

    #[test]
    fn deck_toml_being_read_waited_on_or_broken() {
        let none = link(None, None);

        let reading = describe(&Facts {
            file: File::Reading,
            deck_running: false,
            ..facts(&none)
        });
        assert_eq!(reading.short, "Reading deck.toml");

        let waiting = describe(&Facts {
            file: File::Reading,
            deck_running: false,
            waiting: true,
            ..facts(&none)
        });
        assert_eq!(
            waiting.waiting,
            "Waiting to read deck.toml (/Users/someone/.config/baredeck/deck.toml)"
        );
        assert_eq!(
            waiting.line,
            line(
                "Waiting to read deck.toml (/Users/someone/.config/baredeck/deck.toml).",
                Health::Problem
            )
        );
        assert_eq!(waiting.short, "Waiting to read deck.toml");

        // A slow re-read of a deck that is showing says so too.
        let rereading = describe(&Facts {
            waiting: true,
            connected: true,
            ..facts(&none)
        });
        assert_eq!(rereading.short, "Waiting to read deck.toml");
        assert!(!rereading.line.ok);

        let broken = describe(&Facts {
            file: File::Broken,
            deck_running: false,
            ..facts(&none)
        });
        assert_eq!(broken.short, "deck.toml has a problem");

        // A broken edit leaves the deck showing the last version that
        // worked, so the icon goes on speaking of the deck.
        let unreachable = link(address(Found::Custom, None), Some("connection refused"));
        let broken_running = describe(&Facts {
            file: File::Broken,
            ..facts(&unreachable)
        });
        assert_eq!(
            broken_running.short,
            "T3 Code offline at 127.0.0.1:3773 (custom)"
        );
    }

    #[test]
    fn deck_stopped() {
        let none = link(None, None);
        let stopped = describe(&Facts {
            deck_running: false,
            deck_error: Some("the deck stopped; BareDeck's log says why"),
            ..facts(&none)
        });
        let sentence = "The deck is not running: the deck stopped; BareDeck's log says why.";
        assert_eq!(stopped.line, line(sentence, Health::Problem));
        assert_eq!(stopped.device, sentence);
        assert_eq!(stopped.short, "Deck stopped");
    }

    #[test]
    fn stream_deck_unplugged() {
        let automatic = link(address(Found::Automatically, Some("0.0.21")), None);
        let unplugged = describe(&Facts {
            device: false,
            connected: true,
            ..facts(&automatic)
        });
        assert_eq!(
            unplugged.line,
            line(
                "Connected to T3 Code 0.0.21 at http://127.0.0.1:3773 (found automatically). \
                 No Stream Deck MK.2 is plugged in; BareDeck looks for one every few seconds.",
                Health::Problem
            )
        );
        // T3 Code itself is still connected.
        assert!(unplugged.t3.ok);
        assert_eq!(unplugged.device, UNPLUGGED_TEXT);
        assert_eq!(unplugged.short, "Stream Deck unplugged");
    }

    #[test]
    fn connected_automatically_or_at_a_custom_address() {
        let automatic = link(address(Found::Automatically, Some("0.0.21")), None);
        let status = describe(&Facts {
            connected: true,
            ..facts(&automatic)
        });
        let expected = line(
            "Connected to T3 Code 0.0.21 at http://127.0.0.1:3773 (found automatically).",
            Health::Ok,
        );
        assert_eq!(status.line, expected);
        assert_eq!(status.t3, expected);
        assert_eq!(status.device, "A Stream Deck MK.2 is connected.");
        assert_eq!(
            status.found,
            "Found T3 Code 0.0.21 at http://127.0.0.1:3773."
        );
        assert_eq!(status.short, "Deck connected to 127.0.0.1:3773 (automatic)");

        let custom = link(address(Found::Custom, Some("0.0.21")), None);
        let status = describe(&Facts {
            file: File::Loaded { custom: true },
            connected: true,
            ..facts(&custom)
        });
        assert_eq!(
            status.line,
            line(
                "Connected to T3 Code 0.0.21 at http://127.0.0.1:3773 (custom address).",
                Health::Ok
            )
        );
        assert_eq!(status.short, "Deck connected to 127.0.0.1:3773 (custom)");

        let unversioned = link(address(Found::Custom, None), None);
        let status = describe(&Facts {
            file: File::Loaded { custom: true },
            connected: true,
            ..facts(&unversioned)
        });
        assert_eq!(
            status.line,
            line(
                "Connected to T3 Code at http://127.0.0.1:3773 (custom address).",
                Health::Ok
            )
        );
    }

    #[test]
    fn t3_code_not_connected() {
        // Not running: T3 Code's own sentence, and a short one for the icon.
        let not_running = link(None, Some(NOT_RUNNING));
        let status = describe(&facts(&not_running));
        assert_eq!(
            status.line,
            line(
                "T3 Code isn't running. BareDeck connects when it starts.",
                Health::Problem
            )
        );
        assert_eq!(status.found, "Not found: T3 Code isn't running.");
        assert_eq!(status.short, "T3 Code isn't running");

        // Never opened: T3 Code's own sentence.
        let no_t3 = link(None, Some(NO_T3));
        let status = describe(&facts(&no_t3));
        assert_eq!(
            status.t3,
            line(
                "Open T3 Code once so BareDeck can connect.",
                Health::Problem
            )
        );
        assert_eq!(
            status.found,
            "Not found: Open T3 Code once so BareDeck can connect."
        );
        assert_eq!(status.short, "T3 Code offline");

        // A token problem outranks what the link says.
        let unreachable = link(
            address(Found::Automatically, None),
            Some("connection refused"),
        );
        let status = describe(&Facts {
            token_problem: Some("permission denied (os error 13)"),
            ..facts(&unreachable)
        });
        assert_eq!(
            status.line,
            line(
                "The T3 Code token can't be used: permission denied (os error 13).",
                Health::Problem
            )
        );

        // Unreachable at an address: said as one sentence, ending once.
        let status = describe(&facts(&unreachable));
        assert_eq!(
            status.line,
            line(
                "Can't reach T3 Code at http://127.0.0.1:3773 (found automatically): connection refused.",
                Health::Problem
            )
        );
        assert_eq!(status.found, "Found T3 Code at http://127.0.0.1:3773.");
        assert_eq!(
            status.short,
            "T3 Code offline at 127.0.0.1:3773 (automatic)"
        );
        let refused = link(address(Found::Custom, None), Some("HTTP 403."));
        assert_eq!(
            describe(&facts(&refused)).t3.text,
            "Can't reach T3 Code at http://127.0.0.1:3773 (custom address): HTTP 403."
        );

        // Connecting.
        let connecting = link(address(Found::Custom, None), None);
        let status = describe(&facts(&connecting));
        assert_eq!(
            status.line,
            line(
                "Connecting to T3 Code at http://127.0.0.1:3773 (custom address)…",
                Health::Problem
            )
        );
        let none = link(None, None);
        let status = describe(&facts(&none));
        assert_eq!(status.line, line("Connecting to T3 Code…", Health::Problem));
        assert_eq!(status.found, "Looking for T3 Code…");
    }

    #[test]
    fn a_deck_without_t3_code_keys_says_nothing_of_t3_code() {
        // What a deck that never connects leaves: no address, no problem.
        let none = link(None, None);
        let plugged_in = describe(&Facts {
            t3: false,
            ..facts(&none)
        });
        assert_eq!(
            plugged_in.line,
            line("A Stream Deck MK.2 is connected.", Health::Ok)
        );
        assert_eq!(plugged_in.short, "Deck running");
        // Settings: no connection state, and no address being looked for.
        assert_eq!(
            plugged_in.t3,
            line(
                "No key uses T3 Code, so BareDeck doesn't connect to it.",
                Health::Problem
            )
        );
        assert_eq!(
            plugged_in.found,
            "BareDeck looks for T3 Code once a key uses it."
        );

        // Nor does a token problem, nor an unplugged Stream Deck, bring it up.
        let unplugged = describe(&Facts {
            t3: false,
            device: false,
            token_problem: Some("permission denied (os error 13)"),
            ..facts(&none)
        });
        assert_eq!(unplugged.line, line(UNPLUGGED_TEXT, Health::Problem));
        assert_eq!(unplugged.short, "Stream Deck unplugged");
    }

    #[test]
    fn automatic_chosen_but_not_saved() {
        // The deck stays on the saved custom address until Save.
        let custom = link(address(Found::Custom, Some("0.0.21")), None);
        let status = describe(&Facts {
            file: File::Loaded { custom: true },
            connected: true,
            ..facts(&custom)
        });
        assert_eq!(status.found, "Save to find T3 Code automatically.");
    }
}
