//! When each request is due, given the keys on the deck, what came back
//! last and the time. A request nothing on the deck needs is never due, so
//! with no keys there is nothing to wake for.

use std::{collections::BTreeMap, time::Duration};

use tokio::time::Instant;

use crate::api::Kind;

/// What one key shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Key {
    Clients(Kind),
    Throughput,
    Gateway,
    Devices,
}

impl Key {
    /// The requests behind this key's figure.
    pub fn feeds(self) -> &'static [Feed] {
        match self {
            Self::Clients(Kind::All) => &[Feed::Clients(Kind::All)],
            Self::Clients(Kind::Wired) => &[Feed::Clients(Kind::Wired)],
            Self::Clients(Kind::Wireless) => &[Feed::Clients(Kind::Wireless)],
            Self::Throughput => &[Feed::Statistics],
            Self::Gateway => &[Feed::Devices, Feed::Statistics],
            Self::Devices => &[Feed::Devices],
        }
    }
}

/// One request, in the order a round makes them: the device list first, as
/// it names the gateway whose statistics follow.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Feed {
    Devices,
    Statistics,
    Clients(Kind),
}

pub const CLIENTS: Duration = Duration::from_secs(15);
/// The console refreshes its WAN rates about every 5 s; asked every second,
/// the key shows each refresh within a second.
pub const THROUGHPUT: Duration = Duration::from_secs(1);
pub const SLOW: Duration = Duration::from_secs(30);
const FIRST_RETRY: Duration = Duration::from_secs(5);
const LAST_RETRY: Duration = Duration::from_secs(60);

/// What is known of one request.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Record {
    /// When it last came back.
    pub last: Option<Instant>,
    /// How many times in a row it has failed.
    pub failures: u32,
    /// A key press asked for it now.
    pub forced: bool,
}

/// Everything the schedule depends on.
#[derive(Debug, Default)]
pub struct Schedule {
    pub records: BTreeMap<Feed, Record>,
    /// Whether the gateway's device id is known.
    pub gateway_known: bool,
}

/// Which feeds are due at `now`, and when the next one falls due after
/// that (`None`: nothing to wake for).
#[derive(Debug, PartialEq, Eq)]
pub struct Plan {
    pub due: Vec<Feed>,
    pub next: Option<Instant>,
}

enum Due {
    Now,
    At(Instant),
}

impl Schedule {
    pub fn plan(&self, keys: &[Key], now: Instant) -> Plan {
        let mut due = Vec::new();
        let mut next: Option<Instant> = None;
        for feed in wanted(keys) {
            match self.due(feed, keys) {
                Some(Due::Now) => due.push(feed),
                Some(Due::At(at)) if at <= now => due.push(feed),
                Some(Due::At(at)) => next = Some(next.map_or(at, |next| next.min(at))),
                None => {}
            }
        }
        Plan { due, next }
    }

    fn due(&self, feed: Feed, keys: &[Key]) -> Option<Due> {
        let record = self.records.get(&feed).copied().unwrap_or_default();
        let Some(last) = record.last else {
            return Some(Due::Now);
        };
        if record.forced {
            return Some(Due::Now);
        }
        if record.failures > 0 {
            return Some(Due::At(last + retry(record.failures)));
        }
        let shows = |shown: Key| keys.contains(&shown);
        match feed {
            Feed::Clients(_) => Some(Due::At(last + CLIENTS)),
            Feed::Statistics if shows(Key::Throughput) => Some(Due::At(last + THROUGHPUT)),
            Feed::Statistics => Some(Due::At(last + SLOW)),
            // Throughput alone needs the list only to find the gateway.
            Feed::Devices if !shows(Key::Gateway) && !shows(Key::Devices) && self.gateway_known => {
                None
            }
            Feed::Devices => Some(Due::At(last + SLOW)),
        }
    }
}

/// The feeds `keys` need, each once.
pub fn wanted(keys: &[Key]) -> Vec<Feed> {
    let mut feeds: Vec<Feed> = keys
        .iter()
        .flat_map(|key| key.feeds().iter().copied())
        .collect();
    // Throughput needs the gateway's id from the device list.
    if keys.contains(&Key::Throughput) {
        feeds.push(Feed::Devices);
    }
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

    fn at(start: Instant, seconds: u64) -> Instant {
        start + Duration::from_secs(seconds)
    }

    fn fetched(schedule: &mut Schedule, feeds: &[Feed], when: Instant) {
        for feed in feeds {
            schedule.records.insert(
                *feed,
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
        let mut schedule = Schedule::default();
        assert_eq!(
            schedule.plan(&[], start),
            Plan {
                due: vec![],
                next: None
            }
        );
        // Even with history, failures and a press behind it.
        fetched(&mut schedule, &[Feed::Devices, Feed::Statistics], start);
        schedule.records.entry(Feed::Devices).or_default().failures = 3;
        schedule.records.entry(Feed::Statistics).or_default().forced = true;
        assert_eq!(
            schedule.plan(&[], at(start, 100)),
            Plan {
                due: vec![],
                next: None
            }
        );
    }

    #[test]
    fn only_the_requests_the_keys_need_are_due() {
        let start = Instant::now();
        let schedule = Schedule::default();
        assert_eq!(
            schedule.plan(&[Key::Clients(Kind::Wired)], start).due,
            vec![Feed::Clients(Kind::Wired)]
        );
        assert_eq!(
            schedule.plan(&[Key::Devices], start).due,
            vec![Feed::Devices]
        );
        // Statistics need the gateway's id from the device list.
        assert_eq!(
            schedule.plan(&[Key::Throughput], start).due,
            vec![Feed::Devices, Feed::Statistics]
        );
        assert_eq!(
            schedule
                .plan(&[Key::Gateway, Key::Clients(Kind::All)], start)
                .due,
            vec![Feed::Devices, Feed::Statistics, Feed::Clients(Kind::All)]
        );
    }

    #[test]
    fn each_figure_refreshes_at_its_own_pace() {
        let start = Instant::now();
        let mut schedule = Schedule {
            gateway_known: true,
            ..Schedule::default()
        };
        let keys = [Key::Clients(Kind::All), Key::Devices];
        fetched(
            &mut schedule,
            &[Feed::Clients(Kind::All), Feed::Devices],
            start,
        );
        assert_eq!(
            schedule.plan(&keys, at(start, 1)),
            Plan {
                due: vec![],
                next: Some(at(start, 15))
            }
        );
        assert_eq!(
            schedule.plan(&keys, at(start, 15)).due,
            vec![Feed::Clients(Kind::All)]
        );
        fetched(&mut schedule, &[Feed::Clients(Kind::All)], at(start, 15));
        assert_eq!(
            schedule.plan(&keys, at(start, 16)).next,
            Some(at(start, 30))
        );
        assert_eq!(
            schedule.plan(&keys, at(start, 30)).due,
            vec![Feed::Devices, Feed::Clients(Kind::All)]
        );

        // The gateway's statistics without throughput: every 30 s.
        fetched(&mut schedule, &[Feed::Devices, Feed::Statistics], start);
        assert_eq!(
            schedule.plan(&[Key::Gateway], at(start, 1)).next,
            Some(at(start, 30))
        );
    }

    /// The console refreshes its WAN rates about every 5 s, unaligned with
    /// the plugin, so each refresh shows within a second.
    #[test]
    fn the_wan_rate_is_asked_for_every_second() {
        let start = Instant::now();
        let mut schedule = Schedule {
            gateway_known: true,
            ..Schedule::default()
        };
        fetched(&mut schedule, &[Feed::Devices, Feed::Statistics], start);
        for keys in [&[Key::Throughput][..], &[Key::Throughput, Key::Gateway]] {
            assert_eq!(
                schedule.plan(keys, start).next,
                Some(at(start, 1)),
                "{keys:?}"
            );
            assert_eq!(
                schedule.plan(keys, at(start, 1)).due,
                vec![Feed::Statistics]
            );
        }
    }

    #[test]
    fn throughput_needs_the_device_list_only_to_find_the_gateway() {
        let start = Instant::now();
        let mut schedule = Schedule {
            gateway_known: true,
            ..Schedule::default()
        };
        let keys = [Key::Throughput];
        fetched(&mut schedule, &[Feed::Devices, Feed::Statistics], start);
        // Found the gateway once: the device list isn't asked for again.
        assert_eq!(
            schedule.plan(&keys, at(start, 600)).due,
            vec![Feed::Statistics]
        );
        // A site without a gateway is looked at again every 30 s, not at once.
        schedule.gateway_known = false;
        assert_eq!(
            schedule.plan(&keys, at(start, 1)).due,
            vec![Feed::Statistics]
        );
        assert_eq!(
            schedule.plan(&keys, at(start, 30)).due,
            vec![Feed::Devices, Feed::Statistics]
        );
    }

    #[test]
    fn failures_back_off_to_a_minute_and_a_press_asks_now() {
        assert_eq!(
            (1..=7).map(retry).collect::<Vec<_>>(),
            [5, 10, 20, 40, 60, 60, 60].map(Duration::from_secs)
        );
        let start = Instant::now();
        let mut schedule = Schedule::default();
        let keys = [Key::Clients(Kind::All)];
        schedule.records.insert(
            Feed::Clients(Kind::All),
            Record {
                last: Some(start),
                failures: 4,
                forced: false,
            },
        );
        assert_eq!(schedule.plan(&keys, at(start, 1)).next, Some(at(start, 40)));
        schedule
            .records
            .entry(Feed::Clients(Kind::All))
            .or_default()
            .forced = true;
        assert_eq!(
            schedule.plan(&keys, at(start, 1)).due,
            vec![Feed::Clients(Kind::All)]
        );
    }
}
