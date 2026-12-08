//! What BareDeck says about itself, decided in one place: the window's status
//! line, the icon's menu line, and the Settings screen's line on the Stream
//! Deck. Plain facts in, every sentence out.

use std::path::Path;

const PLUGGED_IN: &str = "A Stream Deck MK.2 is connected.";
const UNPLUGGED: &str =
    "No Stream Deck MK.2 is plugged in; BareDeck looks for one every few seconds.";

/// How far the window got with deck.toml.
#[derive(Clone, Copy)]
pub enum File {
    /// Until the first read finishes.
    Reading,
    /// It can't be read.
    Broken,
    /// It loaded.
    Loaded,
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
    /// The window's status line.
    pub line: Line,
    /// The Settings screen's Stream Deck line.
    pub device: String,
    /// The icon's menu line.
    pub short: String,
    /// What the window and the log say while a read of deck.toml is slow.
    pub waiting: String,
}

pub fn describe(facts: &Facts) -> Status {
    let waiting = format!("Waiting to read deck.toml ({})", facts.path.display());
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
    } else if facts.device {
        Line {
            text: PLUGGED_IN.into(),
            ok: true,
        }
    } else {
        Line {
            text: UNPLUGGED.into(),
            ok: false,
        }
    };
    Status {
        line,
        device: match facts.deck_error {
            Some(error) => not_running(error),
            None if facts.device => PLUGGED_IN.into(),
            None => UNPLUGGED.into(),
        },
        short: short(facts),
        waiting,
    }
}

fn not_running(error: &str) -> String {
    format!("The deck is not running: {error}.")
}

fn short(facts: &Facts) -> String {
    match facts.file {
        _ if facts.waiting => "Waiting to read deck.toml".into(),
        File::Reading => "Reading deck.toml".into(),
        File::Broken if !facts.deck_running => "deck.toml has a problem".into(),
        _ if !facts.deck_running => "Deck stopped".into(),
        _ if !facts.device => "Stream Deck unplugged".into(),
        _ => "Deck running".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PATH: &str = "/Users/someone/.config/baredeck/deck.toml";
    const UNPLUGGED_TEXT: &str =
        "No Stream Deck MK.2 is plugged in; BareDeck looks for one every few seconds.";

    /// Whether all a line speaks of is well.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Health {
        Ok,
        Problem,
    }

    /// A loaded deck, its thread running, with a Stream Deck plugged in.
    fn facts() -> Facts<'static> {
        Facts {
            path: Path::new(PATH),
            file: File::Loaded,
            waiting: false,
            deck_running: true,
            deck_error: None,
            device: true,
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
        let reading = describe(&Facts {
            file: File::Reading,
            deck_running: false,
            ..facts()
        });
        assert_eq!(reading.short, "Reading deck.toml");

        let waiting = describe(&Facts {
            file: File::Reading,
            deck_running: false,
            waiting: true,
            ..facts()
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
            ..facts()
        });
        assert_eq!(rereading.short, "Waiting to read deck.toml");
        assert!(!rereading.line.ok);

        let broken = describe(&Facts {
            file: File::Broken,
            deck_running: false,
            ..facts()
        });
        assert_eq!(broken.short, "deck.toml has a problem");

        // A broken edit leaves the deck showing the last version that
        // worked, so the icon goes on speaking of the deck.
        let broken_running = describe(&Facts {
            file: File::Broken,
            ..facts()
        });
        assert_eq!(broken_running.short, "Deck running");
    }

    #[test]
    fn deck_stopped() {
        let stopped = describe(&Facts {
            deck_running: false,
            deck_error: Some("the deck stopped; BareDeck's log says why"),
            ..facts()
        });
        let sentence = "The deck is not running: the deck stopped; BareDeck's log says why.";
        assert_eq!(stopped.line, line(sentence, Health::Problem));
        assert_eq!(stopped.device, sentence);
        assert_eq!(stopped.short, "Deck stopped");
    }

    #[test]
    fn stream_deck_connected_and_unplugged() {
        let connected = describe(&facts());
        assert_eq!(
            connected.line,
            line("A Stream Deck MK.2 is connected.", Health::Ok)
        );
        assert_eq!(connected.device, "A Stream Deck MK.2 is connected.");
        assert_eq!(connected.short, "Deck running");

        let unplugged = describe(&Facts {
            device: false,
            ..facts()
        });
        assert_eq!(unplugged.line, line(UNPLUGGED_TEXT, Health::Problem));
        assert_eq!(unplugged.device, UNPLUGGED_TEXT);
        assert_eq!(unplugged.short, "Stream Deck unplugged");
    }
}
