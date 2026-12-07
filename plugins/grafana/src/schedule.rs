//! When each request is due, given the keys on the deck, what came back
//! last and the time. A request nothing on the deck needs is never due, so
//! with no keys there is nothing to wake for.

use std::{collections::BTreeMap, time::Duration};

use tokio::time::Instant;

/// What one key shows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Key {
    /// The firing alerts every one of these label matchers matches; none
    /// counts every firing alert.
    Firing {
        matchers: Vec<String>,
        /// The `matchers` setting as written, for Grafana's alert list.
        written: String,
    },
    /// The state of the alert rule with this uid; empty when not set.
    Rule(String),
}

impl Key {
    /// The request behind this key's figure, if it has one.
    pub fn feed(&self) -> Option<Feed> {
        match self {
            Self::Firing { matchers, .. } => Some(Feed::Firing(matchers.clone())),
            Self::Rule(uid) if uid.is_empty() => None,
            Self::Rule(_) => Some(Feed::Rules),
        }
    }
}

/// One request. Firing keys with the same matchers share one; every rule
/// key's rule comes in one request for them all.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Feed {
    Firing(Vec<String>),
    Rules,
}

const FIRST_RETRY: Duration = Duration::from_secs(5);
const LAST_RETRY: Duration = Duration::from_secs(60);

/// What is known of one request.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Record {
    /// When it last came back.
    pub last: Option<Instant>,
    /// How many times in a row it has failed.
    pub failures: u32,
    /// A key press, or a key new to it, asked for it now.
    pub forced: bool,
}

/// Which feeds are due at `now`, and when the next one falls due after
/// that (`None`: nothing to wake for).
#[derive(Debug, PartialEq, Eq)]
pub struct Plan {
    pub due: Vec<Feed>,
    pub next: Option<Instant>,
}

/// Every feed's record, and the pause between requests.
#[derive(Debug)]
pub struct Schedule {
    pub records: BTreeMap<Feed, Record>,
    pub interval: Duration,
}

impl Schedule {
    pub fn new(interval: Duration) -> Self {
        Self {
            records: BTreeMap::new(),
            interval,
        }
    }

    pub fn plan<'a>(&self, keys: impl IntoIterator<Item = &'a Key>, now: Instant) -> Plan {
        let mut due = Vec::new();
        let mut next: Option<Instant> = None;
        for feed in wanted(keys) {
            match self.due(&feed) {
                Some(at) if at > now => next = Some(next.map_or(at, |next| next.min(at))),
                _ => due.push(feed),
            }
        }
        Plan { due, next }
    }

    /// When `feed` is due; `None`: now.
    fn due(&self, feed: &Feed) -> Option<Instant> {
        let record = self.records.get(feed).copied().unwrap_or_default();
        let last = record.last?;
        if record.forced {
            return None;
        }
        if record.failures > 0 {
            return Some(last + retry(record.failures));
        }
        Some(last + self.interval)
    }
}

/// The feeds `keys` need, each once.
pub fn wanted<'a>(keys: impl IntoIterator<Item = &'a Key>) -> Vec<Feed> {
    let mut feeds: Vec<Feed> = keys.into_iter().filter_map(Key::feed).collect();
    feeds.sort();
    feeds.dedup();
    feeds
}

/// The pause after `failures` failures in a row: 5 s, doubling to 60 s.
pub fn retry(failures: u32) -> Duration {
    FIRST_RETRY
        .saturating_mul(1 << failures.saturating_sub(1).min(4))
        .min(LAST_RETRY)
}

#[cfg(test)]
mod tests {
    use super::*;

    const INTERVAL: Duration = Duration::from_secs(30);

    fn at(start: Instant, seconds: u64) -> Instant {
        start + Duration::from_secs(seconds)
    }

    fn firing(matchers: &[&str]) -> Key {
        Key::Firing {
            matchers: matchers.iter().map(|&m| m.to_owned()).collect(),
            written: matchers.join(", "),
        }
    }

    fn fetched(schedule: &mut Schedule, feeds: &[Feed], when: Instant) {
        for feed in feeds {
            schedule.records.insert(
                feed.clone(),
                Record {
                    last: Some(when),
                    ..Record::default()
                },
            );
        }
    }

    #[test]
    fn no_keys_means_nothing_due_and_nothing_to_wake_for() {
        let start = Instant::now();
        let mut schedule = Schedule::new(INTERVAL);
        let none = Plan {
            due: vec![],
            next: None,
        };
        assert_eq!(schedule.plan(&[], start), none);
        // Even with history, failures and a press behind it.
        fetched(&mut schedule, &[Feed::Rules, Feed::Firing(vec![])], start);
        schedule.records.entry(Feed::Rules).or_default().failures = 3;
        schedule
            .records
            .entry(Feed::Firing(vec![]))
            .or_default()
            .forced = true;
        assert_eq!(schedule.plan(&[], at(start, 100)), none);
        // A rule key without a uid needs nothing either.
        assert_eq!(schedule.plan(&[Key::Rule(String::new())], start), none);
    }

    #[test]
    fn keys_sharing_matchers_share_one_request_and_rules_share_another() {
        let start = Instant::now();
        let schedule = Schedule::new(INTERVAL);
        let keys = [
            firing(&["severity=\"critical\""]),
            firing(&["severity=\"critical\""]),
            firing(&[]),
            Key::Rule("a".to_owned()),
            Key::Rule("b".to_owned()),
        ];
        assert_eq!(
            schedule.plan(&keys, start).due,
            [
                Feed::Firing(vec![]),
                Feed::Firing(vec!["severity=\"critical\"".to_owned()]),
                Feed::Rules,
            ]
        );
    }

    #[test]
    fn each_request_comes_again_after_the_interval() {
        let start = Instant::now();
        let mut schedule = Schedule::new(Duration::from_secs(10));
        let keys = [firing(&[]), Key::Rule("a".to_owned())];
        fetched(&mut schedule, &[Feed::Firing(vec![])], start);
        fetched(&mut schedule, &[Feed::Rules], at(start, 4));
        assert_eq!(
            schedule.plan(&keys, at(start, 1)),
            Plan {
                due: vec![],
                next: Some(at(start, 10))
            }
        );
        assert_eq!(
            schedule.plan(&keys, at(start, 10)),
            Plan {
                due: vec![Feed::Firing(vec![])],
                next: Some(at(start, 14))
            }
        );
    }

    #[test]
    fn failures_back_off_to_a_minute_and_a_press_asks_now() {
        assert_eq!(
            (1..=7).map(retry).collect::<Vec<_>>(),
            [5, 10, 20, 40, 60, 60, 60].map(Duration::from_secs)
        );
        let start = Instant::now();
        let mut schedule = Schedule::new(INTERVAL);
        let keys = [Key::Rule("a".to_owned())];
        schedule.records.insert(
            Feed::Rules,
            Record {
                last: Some(start),
                failures: 4,
                forced: false,
            },
        );
        // Past the interval, yet still backing off.
        assert_eq!(schedule.plan(&keys, at(start, 1)).next, Some(at(start, 40)));
        schedule.records.entry(Feed::Rules).or_default().forced = true;
        assert_eq!(schedule.plan(&keys, at(start, 1)).due, vec![Feed::Rules]);
    }
}
