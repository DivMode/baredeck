//! What each key says: up to three short lines, drawn by BareDeck in its
//! embedded Inter Bold, which has every character used here.

use std::collections::BTreeMap;

use crate::{
    api::{Devices, Kind, Statistics},
    failure::Failure,
    schedule::{Feed, Key},
};

/// What one request brought back.
#[derive(Clone, Debug, PartialEq)]
pub enum Data {
    Clients(u64),
    Devices(Devices),
    Statistics(Statistics),
}

/// The latest reply to each request.
pub type Results = BTreeMap<Feed, Result<Data, Failure>>;

/// Shown until the first reply.
pub const WAITING: &str = "UniFi";

/// The face of `key`, given the configuration's problem, if any, and the
/// latest replies.
pub fn face(key: Key, setup: Option<&Failure>, results: &Results) -> String {
    if let Some(failure) = setup {
        return failure.face();
    }
    let get = |feed| results.get(&feed);
    match key {
        Key::Clients(kind) => match get(Feed::Clients(kind)) {
            Some(Ok(Data::Clients(count))) => {
                let label = match kind {
                    Kind::All => "clients",
                    Kind::Wired => "wired",
                    Kind::Wireless => "wireless",
                };
                format!("{count}\n{label}")
            }
            other => fallback(other),
        },
        Key::Throughput => match get(Feed::Statistics) {
            Some(Ok(Data::Statistics(statistics))) => format!(
                "WAN\n↓ {}\n↑ {}",
                rate(statistics.download),
                rate(statistics.upload)
            ),
            other => fallback(other),
        },
        Key::Gateway => gateway(get(Feed::Devices), get(Feed::Statistics)),
        Key::Devices => match get(Feed::Devices) {
            Some(Ok(Data::Devices(devices))) => {
                let shown = format!("{}/{}\ndevices", devices.online, devices.total);
                match devices.offline {
                    0 => shown,
                    offline => format!("{offline} OFFLINE\n{shown}"),
                }
            }
            other => fallback(other),
        },
    }
}

type Reply<'a> = Option<&'a Result<Data, Failure>>;

/// A failure's face, or the waiting face.
fn fallback(reply: Reply<'_>) -> String {
    match reply {
        Some(Err(failure)) => failure.face(),
        _ => WAITING.to_owned(),
    }
}

/// The gateway's state, then its CPU and memory use.
fn gateway(devices: Reply<'_>, statistics: Reply<'_>) -> String {
    let state = match devices {
        Some(Ok(Data::Devices(Devices {
            gateway: Some(gateway),
            ..
        }))) => state(&gateway.state),
        Some(Ok(Data::Devices(_))) => return Failure::NoGateway.face(),
        other => return fallback(other),
    };
    match statistics {
        Some(Ok(Data::Statistics(statistics))) => format!(
            "{state}\nCPU {}\nMEM {}",
            percent(statistics.cpu),
            percent(statistics.memory)
        ),
        // An offline gateway has no fresh statistics; its state says it.
        Some(Err(failure)) if state == "Online" => failure.face(),
        _ => state,
    }
}

/// `CONNECTION_INTERRUPTED` as `Connection interrupted`.
fn state(state: &str) -> String {
    let words = state.replace('_', " ").to_lowercase();
    let mut chars = words.chars();
    chars
        .next()
        .map(|first| first.to_uppercase().chain(chars).collect())
        .unwrap_or_default()
}

fn percent(value: Option<f64>) -> String {
    value.map_or_else(|| "--".to_owned(), |value| format!("{value:.0}%"))
}

/// Bits per second, with SI prefixes: `940 Mb/s`, `4.5 Mb/s`. The figure
/// is rounded before its unit is chosen, so 999.6 kb/s shows as `1.0 Mb/s`.
fn rate(bits: Option<u64>) -> String {
    const UNITS: [&str; 4] = ["b/s", "kb/s", "Mb/s", "Gb/s"];
    let Some(bits) = bits else {
        return "--".to_owned();
    };
    #[expect(
        clippy::cast_precision_loss,
        reason = "a rate is shown to two or three figures"
    )]
    let mut value = bits as f64;
    let mut unit = 0;
    loop {
        // Below 10 of a prefixed unit, one decimal; otherwise none.
        let tenths = unit > 0 && value < 10.0;
        let shown = if tenths {
            (value * 10.0).round() / 10.0
        } else {
            value.round()
        };
        if shown >= 1000.0 && unit + 1 < UNITS.len() {
            value /= 1000.0;
            unit += 1;
        } else if tenths && shown < 10.0 {
            return format!("{shown:.1} {}", UNITS[unit]);
        } else {
            return format!("{shown:.0} {}", UNITS[unit]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{api::Gateway, tls::Fingerprint};

    fn devices(
        online: usize,
        offline: usize,
        total: usize,
        gateway: Option<&str>,
    ) -> Result<Data, Failure> {
        Ok(Data::Devices(Devices {
            online,
            offline,
            total,
            gateway: gateway.map(|state| Gateway {
                id: "gw".to_owned(),
                state: state.to_owned(),
            }),
        }))
    }

    fn statistics(download: u64, upload: u64) -> Result<Data, Failure> {
        Ok(Data::Statistics(Statistics {
            cpu: Some(12.4),
            memory: Some(48.6),
            download: Some(download),
            upload: Some(upload),
        }))
    }

    #[test]
    fn each_action_shows_its_figure() {
        let results = Results::from([
            (Feed::Clients(Kind::All), Ok(Data::Clients(42))),
            (Feed::Clients(Kind::Wired), Ok(Data::Clients(17))),
            (Feed::Clients(Kind::Wireless), Ok(Data::Clients(25))),
            (Feed::Devices, devices(9, 0, 9, Some("ONLINE"))),
            (Feed::Statistics, statistics(94_200_000, 4_500_000)),
        ]);
        let face = |key| face(key, None, &results);
        assert_eq!(face(Key::Clients(Kind::All)), "42\nclients");
        assert_eq!(face(Key::Clients(Kind::Wired)), "17\nwired");
        assert_eq!(face(Key::Clients(Kind::Wireless)), "25\nwireless");
        assert_eq!(face(Key::Throughput), "WAN\n↓ 94 Mb/s\n↑ 4.5 Mb/s");
        assert_eq!(face(Key::Gateway), "Online\nCPU 12%\nMEM 49%");
        assert_eq!(face(Key::Devices), "9/9\ndevices");
    }

    #[test]
    fn offline_devices_lead_the_devices_key() {
        let results = Results::from([(Feed::Devices, devices(6, 2, 8, None))]);
        assert_eq!(
            face(Key::Devices, None, &results),
            "2 OFFLINE\n6/8\ndevices"
        );
        // One updating and one offline: only the one offline is called so.
        let results = Results::from([(Feed::Devices, devices(6, 1, 8, None))]);
        assert_eq!(
            face(Key::Devices, None, &results),
            "1 OFFLINE\n6/8\ndevices"
        );
        let results = Results::from([(Feed::Devices, devices(7, 0, 8, None))]);
        assert_eq!(face(Key::Devices, None, &results), "7/8\ndevices");
    }

    #[test]
    fn rates_read_at_a_glance() {
        assert_eq!(rate(Some(0)), "0 b/s");
        assert_eq!(rate(Some(950)), "950 b/s");
        assert_eq!(rate(Some(512_000)), "512 kb/s");
        assert_eq!(rate(Some(4_500_000)), "4.5 Mb/s");
        assert_eq!(rate(Some(940_000_000)), "940 Mb/s");
        assert_eq!(rate(Some(1_200_000_000)), "1.2 Gb/s");
        // Rounded before the unit is chosen.
        assert_eq!(rate(Some(999_600)), "1.0 Mb/s");
        assert_eq!(rate(Some(9_960_000)), "10 Mb/s");
        assert_eq!(rate(Some(999_700_000)), "1.0 Gb/s");
        assert_eq!(rate(None), "--");
    }

    #[test]
    fn the_gateway_key_shows_a_state_that_is_not_online() {
        let results = Results::from([
            (
                Feed::Devices,
                devices(1, 1, 2, Some("CONNECTION_INTERRUPTED")),
            ),
            (Feed::Statistics, Err(Failure::Status(500))),
        ]);
        assert_eq!(face(Key::Gateway, None, &results), "Connection interrupted");
        let results = Results::from([(Feed::Devices, devices(1, 0, 1, None))]);
        assert_eq!(face(Key::Gateway, None, &results), "UniFi\nNO GATEWAY");
    }

    #[test]
    fn every_failure_has_its_own_short_face() {
        let pin = Fingerprint::of(b"a");
        let failures = [
            (Failure::NoConsole, "UniFi\nNO CONSOLE"),
            (Failure::BadConsole(String::new()), "UniFi\nBAD CONSOLE"),
            (Failure::BadSetting(String::new()), "UniFi\nBAD SETTING"),
            (Failure::NoKey(String::new()), "UniFi\nNO KEY"),
            (Failure::BadKey(401), "UniFi\nBAD KEY"),
            (Failure::BadKey(403), "UniFi\nBAD KEY"),
            (Failure::Offline(String::new()), "UniFi\nOFFLINE"),
            (
                Failure::CertChanged {
                    console: String::new(),
                    refused: crate::tls::Refused {
                        seen: pin,
                        pinned: pin,
                    },
                },
                "UniFi\nCERT CHANGED",
            ),
            (Failure::NoSite(String::new()), "UniFi\nNO SITE"),
            (Failure::NoGateway, "UniFi\nNO GATEWAY"),
            (Failure::Status(500), "UniFi\nHTTP 500"),
            (Failure::BadReply(String::new()), "UniFi\nBAD REPLY"),
        ];
        let keys = [
            Key::Clients(Kind::All),
            Key::Throughput,
            Key::Gateway,
            Key::Devices,
        ];
        for (failure, expected) in failures {
            // As a reply to every request, and as the configuration's
            // problem, which no reply overrides.
            let failed: Results = [Feed::Clients(Kind::All), Feed::Devices, Feed::Statistics]
                .into_iter()
                .map(|feed| (feed, Err(failure.clone())))
                .collect();
            let fine = Results::from([(Feed::Devices, devices(1, 0, 1, Some("ONLINE")))]);
            for key in keys {
                assert_eq!(face(key, None, &failed), expected, "{key:?}");
                assert_eq!(face(key, Some(&failure), &fine), expected, "{key:?}");
            }
        }
        assert_eq!(face(Key::Devices, None, &Results::new()), WAITING);
    }
}
