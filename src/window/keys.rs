//! What each kind of key is called and does, in plain words. The wording
//! follows the README's key tables, rewritten for someone who never edits
//! the config by hand.

use crate::config::{Count, Key, Provider, SendTemplate};

/// A choice in the key type picker. `key` is what choosing it sets when the
/// key had another type.
pub struct Kind {
    pub name: &'static str,
    pub key: Key,
}

pub const KINDS: [Kind; 11] = [
    Kind {
        name: "Thread count",
        key: Key::Count {
            state: Count::Working,
        },
    },
    Kind {
        name: "Most urgent",
        key: Key::MostUrgent,
    },
    Kind {
        name: "Unseen",
        key: Key::Unseen,
    },
    Kind {
        name: "Overview",
        key: Key::Overview,
    },
    Kind {
        name: "Weekly limit",
        key: Key::WeeklyLimit {
            provider: Provider::Codex,
        },
    },
    Kind {
        name: "New thread",
        key: Key::New,
    },
    Kind {
        name: "Model",
        key: Key::Model,
    },
    Kind {
        name: "Effort",
        key: Key::Effort,
    },
    Kind {
        name: "Send a message",
        key: Key::Send {
            template: SendTemplate::Continue,
        },
    },
    Kind {
        name: "Build or Plan",
        key: Key::Plan,
    },
    Kind {
        name: "Empty",
        key: Key::Empty,
    },
];

/// The position of `key`'s type in `KINDS`. The match has no wildcard, so a
/// new key type does not compile until it has a place in the picker. A
/// plugin key is `PLUGIN`, the pill after `KINDS`: it has no key to set
/// until one of the installed plugins' actions is chosen.
pub fn kind_of(key: &Key) -> usize {
    match key {
        Key::Count { .. } => 0,
        Key::MostUrgent => 1,
        Key::Unseen => 2,
        Key::Overview => 3,
        Key::WeeklyLimit { .. } => 4,
        Key::New => 5,
        Key::Model => 6,
        Key::Effort => 7,
        Key::Send { .. } => 8,
        Key::Plan => 9,
        Key::Empty => 10,
        Key::Plugin { .. } => PLUGIN,
    }
}

/// The key type picker's Plugin pill, after `KINDS`.
pub const PLUGIN: usize = KINDS.len();

/// The parameter a key type takes: its label and the choices, each with the
/// key it makes.
pub fn parameter(key: &Key) -> Option<(&'static str, Vec<(&'static str, Key)>)> {
    match key {
        Key::Count { .. } => Some((
            "Which threads",
            [
                ("Working", Count::Working),
                ("Need you", Count::Needs),
                ("Plan ready", Count::Plan),
                ("Failed", Count::Failed),
            ]
            .into_iter()
            .map(|(name, state)| (name, Key::Count { state }))
            .collect(),
        )),
        Key::WeeklyLimit { .. } => Some((
            "Which provider",
            [
                ("Codex", Provider::Codex),
                ("Claude", Provider::ClaudeAgent),
            ]
            .into_iter()
            .map(|(name, provider)| (name, Key::WeeklyLimit { provider }))
            .collect(),
        )),
        Key::Send { .. } => Some((
            "Which message",
            vec![(
                "“Continue.”",
                Key::Send {
                    template: SendTemplate::Continue,
                },
            )],
        )),
        _ => None,
    }
}

/// The key's name, what it shows, and what pressing it does.
pub struct About {
    pub name: String,
    pub shows: String,
    pub press: String,
}

/// What the window knows of a plugin key's action.
pub enum Offer<'a> {
    /// Not yet: its plugin hasn't been looked for.
    Unknown,
    /// No installed plugin has it.
    Missing,
    /// An installed plugin has it: the plugin's name, when known, the
    /// action's name, and what it shows in the manifest's words.
    Found {
        plugin: Option<&'a str>,
        action: &'a str,
        tooltip: Option<&'a str>,
    },
}

/// What `key` is; `offer` is what is known of a plugin key's action, and
/// other keys ignore it.
pub fn about(key: &Key, offer: Offer<'_>) -> About {
    let (name, shows, press) = match *key {
        Key::Count { state } => {
            let (name, shows) = match state {
                Count::Working => (
                    "Working threads",
                    "How many T3 Code threads are busy working right now, and under that how many are waiting on their background tasks, their subagents or another thread.",
                ),
                Count::Needs => (
                    "Threads that need you",
                    "How many threads are waiting for you to approve something or answer a question. It blinks while any are waiting.",
                ),
                Count::Plan => (
                    "Plans ready",
                    "How many threads have a plan ready for you to review.",
                ),
                Count::Failed => ("Failed threads", "How many threads stopped with an error."),
            };
            (
                name,
                shows,
                "Pressing it does nothing; it only shows the count.",
            )
        }
        Key::MostUrgent => (
            "Most urgent thread",
            "The one thread that most needs you: an approval, a question, a failure, or finished work you have not looked at. It blinks while that thread is waiting for you.",
            "Opens that thread in T3 Code.",
        ),
        Key::Unseen => (
            "Unseen threads",
            "How many finished threads you have not looked at yet, with the title of the newest one.",
            "Opens the newest one in T3 Code.",
        ),
        Key::Overview => (
            "Overview",
            "Four small counts on one key: threads working, threads that need you, newly finished threads and failed threads.",
            "Pressing it does nothing; it only shows the counts.",
        ),
        Key::WeeklyLimit { provider } => (
            match provider {
                Provider::Codex => "Codex weekly limit",
                Provider::ClaudeAgent => "Claude weekly limit",
            },
            "How much of this week's usage is left, and when it resets. When the provider can't be used it says why instead: SIGNED OUT, ERROR, DOWN or NO ACCESS. STALE means the figure is old.",
            "Asks T3 Code to check the limits again right away.",
        ),
        Key::New => (
            "New thread",
            "A shortcut for starting a new thread.",
            "Opens a blank thread in the same project as the thread you opened last, or in a scratch project when there is none.",
        ),
        Key::Model => (
            "Model",
            "Which model the thread you opened last is using.",
            "Switches to the next of your favorite models.",
        ),
        Key::Effort => (
            "Effort",
            "How much thinking effort the model uses for the thread you opened last.",
            "Steps through the effort levels the model offers.",
        ),
        Key::Send { template } => match template {
            SendTemplate::Continue => (
                "Send “Continue.”",
                "Sends the message “Continue.” to the thread you opened last, without typing.",
                "The first press shows what will be sent and to which thread. Press again within 10 seconds to send it. Holding the first press for half a second offers to restart the thread instead.",
            ),
        },
        Key::Plan => (
            "Build or Plan",
            "Whether the thread you opened last builds right away or plans first.",
            "Switches the thread between Build and Plan, when its provider supports planning.",
        ),
        Key::Empty => ("Empty", "A dark key.", "Pressing it does nothing."),
        Key::Plugin { ref action, .. } => return plugin_about(action, offer),
    };
    About {
        name: name.to_owned(),
        shows: shows.to_owned(),
        press: press.to_owned(),
    }
}

/// A plugin key, in its manifest's words when they are known, and by its
/// action's UUID when they aren't.
fn plugin_about(action: &str, offer: Offer<'_>) -> About {
    match offer {
        Offer::Found {
            plugin,
            action,
            tooltip,
        } => {
            let plugin = plugin.map_or_else(|| "its plugin".to_owned(), str::to_owned);
            About {
                name: action.to_owned(),
                shows: tooltip.map_or_else(
                    || {
                        format!(
                            "What {plugin} draws on it. The plugin's manifest doesn't say more."
                        )
                    },
                    str::to_owned,
                ),
                press: format!("Pressing it tells {plugin}, which decides what happens."),
            }
        }
        Offer::Missing => About {
            name: action.to_owned(),
            shows: format!(
                "No installed plugin has the action {action}, so the key shows NOT INSTALLED. Its plugin's .sdPlugin folder goes in the plugins folder."
            ),
            press: "Pressing it does nothing until its plugin is installed.".to_owned(),
        },
        Offer::Unknown => About {
            name: action.to_owned(),
            shows: format!(
                "What the plugin with the action {action} draws on it. BareDeck is still looking for that plugin."
            ),
            press: "Pressing it tells the plugin, which decides what happens.".to_owned(),
        },
    }
}
