//! What each kind of key is called and does, in plain words.

use crate::config::Key;

/// A choice in the key type picker. `key` is what choosing it sets when the
/// key had another type.
pub struct Kind {
    pub name: &'static str,
    pub key: Key,
}

pub const KINDS: [Kind; 1] = [Kind {
    name: "Empty",
    key: Key::Empty,
}];

/// The position of `key`'s type in `KINDS`. The match has no wildcard, so a
/// new key type does not compile until it has a place in the picker. A
/// plugin key is `PLUGIN`, the pill after `KINDS`: it has no key to set
/// until one of the installed plugins' actions is chosen.
pub fn kind_of(key: &Key) -> usize {
    match key {
        Key::Empty => 0,
        Key::Plugin { .. } => PLUGIN,
    }
}

/// The key type picker's Plugin pill, after `KINDS`.
pub const PLUGIN: usize = KINDS.len();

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
    match key {
        Key::Empty => About {
            name: "Empty".to_owned(),
            shows: "A dark key.".to_owned(),
            press: "Pressing it does nothing.".to_owned(),
        },
        Key::Plugin { action, .. } => plugin_about(action, offer),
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
