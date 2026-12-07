//! What each key says, in up to three short lines drawn by BareDeck in its
//! embedded Inter Bold, and whether it blinks.

use std::collections::BTreeMap;

use crate::{
    api::{Rules, State},
    failure::Failure,
    schedule::{Feed, Key},
};

/// What one request brought back.
#[derive(Clone, Debug, PartialEq)]
pub enum Data {
    /// Firing alerts.
    Count(u64),
    Rules(Rules),
}

/// The latest reply to each request.
pub type Results = BTreeMap<Feed, Result<Data, Failure>>;

/// Shown until the first reply.
pub const WAITING: &str = "Grafana";

/// The most characters of a rule's name a key shows.
const NAME: usize = 10;

/// Whether a key blinks (`setAttention`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Blink {
    On,
    Off,
}

/// A key's text, and whether it blinks (`setAttention`): while alerts fire
/// or its rule does. A key whose figure can't be had doesn't blink, as it
/// no longer knows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Face {
    pub text: String,
    pub attention: Blink,
}

impl Face {
    fn calm(text: String) -> Self {
        Self {
            text,
            attention: Blink::Off,
        }
    }
}

/// The face of `key`, given the configuration's problem, if any, and the
/// latest replies.
pub fn face(key: &Key, setup: Option<&Failure>, results: &Results) -> Face {
    if let Some(failure) = setup {
        return Face::calm(failure.face());
    }
    let Some(feed) = key.feed() else {
        return Face::calm(Failure::NoUid.face());
    };
    match (key, results.get(&feed)) {
        (_, None) => Face::calm(WAITING.to_owned()),
        (_, Some(Err(failure))) => Face::calm(failure.face()),
        (Key::Firing { .. }, Some(Ok(Data::Count(0)))) => Face::calm("All\nclear".to_owned()),
        (Key::Firing { .. }, Some(Ok(Data::Count(count)))) => Face {
            text: format!("{count}\nfiring"),
            attention: Blink::On,
        },
        (Key::Rule(uid), Some(Ok(Data::Rules(rules)))) => match rules.get(uid) {
            Some(Some(rule)) => Face {
                text: format!("{}\n{}", state(&rule.state), short(&rule.name)),
                attention: if rule.state == State::Firing {
                    Blink::On
                } else {
                    Blink::Off
                },
            },
            Some(None) => Face::calm(Failure::NoRule(uid.clone()).face()),
            // Asked for in a later request.
            None => Face::calm(WAITING.to_owned()),
        },
        // A reply of another feed's kind, which no round records.
        _ => Face::calm(WAITING.to_owned()),
    }
}

fn state(state: &State) -> &str {
    match state {
        State::Normal => "Normal",
        State::Pending => "Pending",
        State::Recovering => "Recovering",
        State::Firing => "FIRING",
        State::NoData => "No data",
        State::Error => "Error",
        State::Paused => "Paused",
        State::Other(other) => other,
    }
}

/// `name`, cut to `NAME` characters with an ellipsis when longer.
fn short(name: &str) -> String {
    let name = name.trim();
    if name.chars().count() <= NAME {
        return name.to_owned();
    }
    let mut cut: String = name.chars().take(NAME - 1).collect();
    cut.push('…');
    cut
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::Rule;

    fn firing() -> Key {
        Key::Firing {
            matchers: vec![],
            written: String::new(),
        }
    }

    fn rules(state: State) -> Results {
        Results::from([(
            Feed::Rules,
            Ok(Data::Rules(Rules::from([
                (
                    "disk".to_owned(),
                    Some(Rule {
                        name: "Disk almost full".to_owned(),
                        state,
                    }),
                ),
                // Asked for, and not listed.
                ("cpu".to_owned(), None),
            ]))),
        )])
    }

    fn shown(text: &str, attention: Blink) -> Face {
        Face {
            text: text.to_owned(),
            attention,
        }
    }

    #[test]
    fn the_firing_key_counts_and_blinks_until_all_is_clear() {
        let count = |count| Results::from([(Feed::Firing(vec![]), Ok(Data::Count(count)))]);
        assert_eq!(
            face(&firing(), None, &count(3)),
            shown("3\nfiring", Blink::On)
        );
        assert_eq!(
            face(&firing(), None, &count(1)),
            shown("1\nfiring", Blink::On)
        );
        assert_eq!(
            face(&firing(), None, &count(0)),
            shown("All\nclear", Blink::Off)
        );
        assert_eq!(
            face(&firing(), None, &Results::new()),
            shown(WAITING, Blink::Off)
        );
    }

    #[test]
    fn the_rule_key_shows_its_state_and_blinks_only_while_firing() {
        let rule = Key::Rule("disk".to_owned());
        for (state, text) in [
            (State::Normal, "Normal"),
            (State::Pending, "Pending"),
            (State::Recovering, "Recovering"),
            (State::NoData, "No data"),
            (State::Error, "Error"),
            (State::Paused, "Paused"),
            (State::Other("muted".to_owned()), "muted"),
        ] {
            assert_eq!(
                face(&rule, None, &rules(state)),
                shown(&format!("{text}\nDisk almo…"), Blink::Off)
            );
        }
        assert_eq!(
            face(&rule, None, &rules(State::Firing)),
            shown("FIRING\nDisk almo…", Blink::On)
        );
        assert_eq!(
            face(&Key::Rule("cpu".to_owned()), None, &rules(State::Firing)),
            shown("Grafana\nNO RULE", Blink::Off)
        );
        // Not asked for yet: a key new to the deck, whose rule comes next.
        assert_eq!(
            face(&Key::Rule("new".to_owned()), None, &rules(State::Firing)),
            shown(WAITING, Blink::Off)
        );
        assert_eq!(
            face(&Key::Rule(String::new()), None, &rules(State::Firing)),
            shown("Grafana\nNO UID", Blink::Off)
        );
        assert_eq!(short("CPU high"), "CPU high");
        assert_eq!(short("Ten chars!"), "Ten chars!");
    }

    #[test]
    fn every_failure_has_its_own_short_face_and_stops_the_blinking() {
        let failures = [
            (Failure::NoUrl, "Grafana\nNO URL"),
            (Failure::BadUrl(String::new()), "Grafana\nBAD URL"),
            (Failure::BadSetting(String::new()), "Grafana\nBAD SETTING"),
            (Failure::NoToken(String::new()), "Grafana\nNO TOKEN"),
            (Failure::Refused(401), "Grafana\nBAD TOKEN"),
            (Failure::Refused(403), "Grafana\nNO ACCESS"),
            (Failure::Offline(String::new()), "Grafana\nOFFLINE"),
            (Failure::BadCert(String::new()), "Grafana\nBAD CERT"),
            (Failure::Moved(None), "Grafana\nMOVED"),
            (Failure::BadMatchers(String::new()), "Grafana\nBAD MATCHERS"),
            (Failure::Status(500), "Grafana\nHTTP 500"),
            (Failure::BadReply(String::new()), "Grafana\nBAD REPLY"),
        ];
        let keys = [firing(), Key::Rule("disk".to_owned())];
        for (failure, expected) in failures {
            // As a reply to every request, and as the configuration's
            // problem, which no reply overrides.
            let failed: Results = [Feed::Firing(vec![]), Feed::Rules]
                .into_iter()
                .map(|feed| (feed, Err(failure.clone())))
                .collect();
            let firing_now = rules(State::Firing);
            for key in &keys {
                assert_eq!(
                    face(key, None, &failed),
                    shown(expected, Blink::Off),
                    "{key:?}"
                );
                assert_eq!(
                    face(key, Some(&failure), &firing_now),
                    shown(expected, Blink::Off),
                    "{key:?}"
                );
            }
        }
    }
}
