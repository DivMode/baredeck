//! The plugin's one poller. It holds every key on the deck and runs at most
//! one round of requests at a time, on its own task, for the feeds that are
//! due. With no keys there is no round, no client and no timer: it waits
//! for the next event.

use std::{
    collections::{BTreeMap, BTreeSet},
    future,
    path::PathBuf,
    sync::Arc,
};

use reqwest::header::HeaderValue;
use serde_json::{Map, Value};
use tokio::{
    sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel},
    task::JoinHandle,
    time::{Instant, sleep_until},
};

use crate::{
    api::{self, ChosenSite, Console},
    config::{Config, KeyReader},
    face::{self, Brand, Data, Results},
    failure::Failure,
    schedule::{self, Feed, Key, Record, Schedule},
    tls::{Fingerprint, Pin},
};

/// What the actions and the host tell the poller.
#[derive(Debug)]
pub enum Event {
    /// A key appeared, or its settings changed.
    Appear {
        context: String,
        key: Key,
    },
    Disappear {
        context: String,
    },
    /// A key was pressed: its figures are fetched now.
    Press {
        context: String,
    },
    /// The global settings, from `didReceiveGlobalSettings`.
    Globals(Map<String, Value>),
}

/// Where faces, as SVG images, and saved settings go: the OpenAction host.
pub trait Host: Send + 'static {
    fn show(&mut self, context: &str, svg: &str) -> impl Future<Output = ()> + Send;
    fn save_globals(&mut self, globals: &Map<String, Value>) -> impl Future<Output = ()> + Send;
}

pub async fn run(mut events: UnboundedReceiver<Event>, host: impl Host) {
    let (done, mut outcomes) = unbounded_channel();
    let mut poller = Poller::new(host, done);
    loop {
        let wake = poller.wake(Instant::now());
        tokio::select! {
            event = events.recv() => match event {
                Some(event) => poller.handle(event).await,
                None => break,
            },
            Some(outcome) = outcomes.recv() => poller.apply(outcome, Instant::now()).await,
            () = sleep(wake) => {}
        }
        poller.start(Instant::now());
        poller.show().await;
    }
}

async fn sleep(until: Option<Instant>) {
    match until {
        Some(until) => sleep_until(until).await,
        None => future::pending().await,
    }
}

struct Poller<H> {
    host: H,
    done: UnboundedSender<Outcome>,
    keys: BTreeMap<String, Key>,
    /// The saved `pins`, console origin to certificate fingerprint, as last
    /// received, with the pins learned since.
    pins: Map<String, Value>,
    /// `None` until the global settings arrive.
    config: Option<Result<Config, Failure>>,
    pin: Arc<Pin>,
    /// The HTTP client, kept only while keys are on the deck, so its
    /// connection pool's timer goes with them.
    console: Option<Console>,
    key: Option<HeaderValue>,
    /// Reads the key file, across rounds.
    reader: Arc<KeyReader>,
    site: Option<ChosenSite>,
    gateway: Option<String>,
    schedule: Schedule,
    results: Results,
    /// The face each key was last given.
    shown: BTreeMap<String, String>,
    /// The problems in the log now, so each is told once.
    told: BTreeSet<String>,
    /// The round under way, and its number; outcomes of older rounds are
    /// dropped.
    round: Option<JoinHandle<()>>,
    rounds: u64,
}

impl<H: Host> Poller<H> {
    fn new(host: H, done: UnboundedSender<Outcome>) -> Self {
        Self {
            host,
            done,
            keys: BTreeMap::new(),
            pins: Map::new(),
            config: None,
            pin: Arc::default(),
            console: None,
            key: None,
            reader: Arc::default(),
            site: None,
            gateway: None,
            schedule: Schedule::default(),
            results: Results::new(),
            shown: BTreeMap::new(),
            told: BTreeSet::new(),
            round: None,
            rounds: 0,
        }
    }

    fn shown_keys(&self) -> Vec<Key> {
        self.keys.values().copied().collect()
    }

    async fn handle(&mut self, event: Event) {
        match event {
            Event::Appear { context, key } => {
                self.keys.insert(context, key);
            }
            Event::Disappear { context } => {
                self.keys.remove(&context);
                self.shown.remove(&context);
                if self.keys.is_empty() {
                    self.stop().await;
                }
            }
            Event::Press { context } => {
                if let Some(key) = self.keys.get(&context) {
                    for feed in key.feeds() {
                        self.schedule.records.entry(*feed).or_default().forced = true;
                    }
                }
            }
            Event::Globals(globals) => {
                let config = Some(Config::from_settings(&globals));
                self.pins = match globals.get("pins") {
                    Some(Value::Object(pins)) => pins.clone(),
                    _ => Map::new(),
                };
                match (&config, &self.config) {
                    // Only the look changed: the faces are redrawn from
                    // what is known, with no new requests.
                    (Some(Ok(new)), Some(Ok(old))) if new.same_console(old) => {
                        self.config = config;
                    }
                    _ if config != self.config => self.reconfigure(config).await,
                    _ => {}
                }
            }
        }
    }

    /// No keys: the round in flight and the client go. The round's number
    /// moves on, so an outcome it sent before it was stopped is dropped
    /// rather than taken for the next round's. A certificate the round
    /// trusted on first use is saved all the same.
    async fn stop(&mut self) {
        if let Some(round) = self.round.take() {
            round.abort();
        }
        self.rounds += 1;
        self.console = None;
        self.save_learned().await;
    }

    /// New settings: everything learned from the old console is dropped.
    async fn reconfigure(&mut self, config: Option<Result<Config, Failure>>) {
        self.stop().await;
        let certificate = match &config {
            Some(Ok(config)) => config.certificate,
            _ => None,
        };
        self.pin = Arc::new(Pin::new(certificate));
        self.key = None;
        self.site = None;
        self.gateway = None;
        self.schedule = Schedule::default();
        self.results.clear();
        if let Some(Err(failure)) = &config {
            self.tell(failure.to_string());
        }
        self.config = config;
    }

    fn wake(&self, now: Instant) -> Option<Instant> {
        if self.round.is_some() || !matches!(self.config, Some(Ok(_))) {
            return None;
        }
        self.schedule.plan(&self.shown_keys(), now).next
    }

    /// Starts a round for the feeds due, unless one is under way.
    fn start(&mut self, now: Instant) {
        if self.round.is_some() || self.keys.is_empty() {
            return;
        }
        let Some(Ok(config)) = &self.config else {
            return;
        };
        let due = self.schedule.plan(&self.shown_keys(), now).due;
        if due.is_empty() {
            return;
        }
        let console = match &self.console {
            Some(console) => console.clone(),
            None => match Console::new(config.base.clone(), Arc::clone(&self.pin)) {
                Ok(console) => self.console.insert(console).clone(),
                Err(failure) => {
                    self.tell(failure.to_string());
                    self.record(
                        due.into_iter().map(|feed| (feed, Err(failure.clone()))),
                        now,
                    );
                    return;
                }
            },
        };
        let round = Round {
            number: self.rounds,
            console,
            key: self.key.clone(),
            reader: Arc::clone(&self.reader),
            key_file: config.key_file.clone(),
            site: self.site.clone(),
            wanted_site: config.site.clone(),
            gateway: self.gateway.clone(),
            feeds: due,
        };
        let done = self.done.clone();
        self.round = Some(tokio::spawn(async move {
            #[expect(
                clippy::let_underscore_must_use,
                reason = "the send fails only once the poller has stopped, and then no one needs the outcome"
            )]
            let _ = done.send(round.run().await);
        }));
    }

    async fn apply(&mut self, outcome: Outcome, now: Instant) {
        self.save_learned().await;
        if outcome.number != self.rounds {
            return;
        }
        self.round = None;
        if let Some(key) = outcome.key {
            self.key = key.ok();
        }
        if let Some(Ok(site)) = &outcome.site {
            if self.site.is_none()
                && let Some(Ok(config)) = &self.config
            {
                eprintln!("Connected to {}: site {}.", config.origin(), site.id);
            }
            self.site = Some(site.clone());
        }
        self.gateway = outcome.gateway;
        let fetched = |feed| outcome.results.iter().any(|(each, _)| *each == feed);
        let (listed, measured) = (fetched(Feed::Devices), fetched(Feed::Statistics));
        self.record(outcome.results.into_iter(), now);
        // The gateway an older list named is gone: read the list again at
        // once. Only this round's statistics count, as an older reply has
        // been acted on; and when this round read the list, the 404 stands
        // and is retried as any failure is.
        if measured
            && !listed
            && let Some(Err(Failure::Status(404))) = self.results.get(&Feed::Statistics)
        {
            self.gateway = None;
            self.schedule.records.remove(&Feed::Devices);
        }
        self.schedule.gateway_known = self.gateway.is_some();
        // Replies no key shows any more go, and their problems with them.
        let wanted = schedule::wanted(&self.shown_keys());
        self.results.retain(|feed, _| wanted.contains(feed));
        // Tell each problem once, when it starts.
        let now_told: BTreeSet<String> = self
            .results
            .values()
            .filter_map(|result| result.as_ref().err().map(ToString::to_string))
            .collect();
        for problem in now_told.difference(&self.told) {
            eprintln!("{problem}");
        }
        self.told = now_told;
    }

    /// Notes each feed's reply in the schedule and the results.
    fn record(
        &mut self,
        results: impl Iterator<Item = (Feed, Result<Data, Failure>)>,
        now: Instant,
    ) {
        for (feed, result) in results {
            let record = self.schedule.records.entry(feed).or_default();
            *record = Record {
                last: Some(now),
                failures: if result.is_ok() {
                    0
                } else {
                    record.failures + 1
                },
                forced: false,
            };
            if matches!(result, Err(Failure::BadKey(_) | Failure::NoKey(_))) {
                // Read the key file again next time: it may have been fixed.
                self.key = None;
            }
            self.results.insert(feed, result);
        }
    }

    /// Saves the certificate the current console's pin trusted on first use,
    /// if it has one not yet saved. It is read from the pin itself rather
    /// than from a round's outcome, which a stopped round never delivers.
    async fn save_learned(&mut self) {
        if let Some(learned) = self.pin.take_learned() {
            self.trust(learned).await;
        }
    }

    /// The certificate trusted on first use is pinned, and saved in `pins`
    /// under the console's origin beside the other consoles' pins. The
    /// plugin saves `pins` and nothing else.
    async fn trust(&mut self, learned: Fingerprint) {
        let Some(Ok(config)) = &mut self.config else {
            return;
        };
        config.certificate = Some(learned);
        let origin = config.origin();
        self.pins
            .insert(origin.clone(), Value::String(learned.to_string()));
        let mut saved = Map::new();
        saved.insert("pins".to_owned(), Value::Object(self.pins.clone()));
        self.host.save_globals(&saved).await;
        eprintln!(
            "Trusted {origin}'s certificate on first use and saved it in `pins`: \
             SHA-256 {learned}. A different certificate will be refused."
        );
    }

    /// Logs `message` unless it is already in the log.
    fn tell(&mut self, message: String) {
        if self.told.insert(message.clone()) {
            eprintln!("{message}");
        }
    }

    /// Gives each key its face, when it changed.
    async fn show(&mut self) {
        let (setup, brand) = match &self.config {
            Some(Err(failure)) => (Some(failure), Brand::default()),
            Some(Ok(config)) => (None, config.brand),
            None => (None, Brand::default()),
        };
        let mut changed = Vec::new();
        for (context, key) in &self.keys {
            let face = if self.config.is_none() {
                face::waiting(brand)
            } else {
                face::face(*key, setup, &self.results, brand)
            };
            if self.shown.get(context) != Some(&face) {
                changed.push((context.clone(), face));
            }
        }
        for (context, face) in changed {
            self.host.show(&context, &face).await;
            self.shown.insert(context, face);
        }
    }
}

/// One round of requests, run on its own task.
struct Round {
    number: u64,
    console: Console,
    key: Option<HeaderValue>,
    reader: Arc<KeyReader>,
    key_file: PathBuf,
    site: Option<ChosenSite>,
    wanted_site: Option<String>,
    gateway: Option<String>,
    feeds: Vec<Feed>,
}

struct Outcome {
    number: u64,
    /// The API key, when the round read the key file.
    key: Option<Result<HeaderValue, Failure>>,
    /// The site, when the round looked it up.
    site: Option<Result<ChosenSite, Failure>>,
    gateway: Option<String>,
    results: Vec<(Feed, Result<Data, Failure>)>,
}

impl Round {
    async fn run(self) -> Outcome {
        let mut outcome = Outcome {
            number: self.number,
            key: None,
            site: None,
            gateway: self.gateway.clone(),
            results: Vec::new(),
        };
        let key = match self.key.clone() {
            Some(key) => key,
            None => {
                let read = self.reader.read(&self.key_file).await;
                outcome.key = Some(read.clone());
                match read {
                    Ok(key) => key,
                    Err(failure) => return self.failed(outcome, &failure),
                }
            }
        };
        let site = match self.site.clone() {
            Some(site) => site,
            None => {
                let site = self
                    .console
                    .sites(&key)
                    .await
                    .and_then(|sites| api::choose_site(&sites, self.wanted_site.as_deref()));
                outcome.site = Some(site.clone());
                match site {
                    Ok(site) => site,
                    Err(failure) => return self.failed(outcome, &failure),
                }
            }
        };
        let mut stopped: Option<Failure> = None;
        for feed in &self.feeds {
            if let Some(failure) = &stopped {
                outcome.results.push((*feed, Err(failure.clone())));
                continue;
            }
            let result = match feed {
                Feed::Devices => self
                    .console
                    .devices(&key, &site, outcome.gateway.as_deref())
                    .await
                    .map(|devices| {
                        outcome.gateway =
                            devices.gateway.as_ref().map(|gateway| gateway.id.clone());
                        Data::Devices(devices)
                    }),
                Feed::Statistics => match &outcome.gateway {
                    Some(gateway) => self
                        .console
                        .statistics(&key, &site.id, gateway)
                        .await
                        .map(Data::Statistics),
                    None => Err(Failure::NoGateway),
                },
                Feed::Clients(kind) => self
                    .console
                    .clients(&key, &site.id, *kind)
                    .await
                    .map(Data::Clients),
            };
            if let Err(failure) = &result
                && failure.is_console_wide()
            {
                stopped = Some(failure.clone());
            }
            outcome.results.push((*feed, result));
        }
        outcome
    }

    /// Every feed of the round failed with `failure`.
    fn failed(&self, mut outcome: Outcome, failure: &Failure) -> Outcome {
        outcome.results = self
            .feeds
            .iter()
            .map(|feed| (*feed, Err(failure.clone())))
            .collect();
        outcome
    }
}

#[cfg(test)]
mod tests {
    //! The poller against the fake console, on tokio's paused clock: what
    //! the keys show, which requests go out and when, and that nothing goes
    //! out once the keys have gone. The fake console answers over real
    //! sockets on this thread, so the tests wait for it by yielding, which
    //! never moves the paused clock, rather than by awaiting, which would
    //! let the clock jump to the next timer (a request's timeout) while the
    //! sockets are busy.

    use super::*;
    use crate::{
        api::{
            Kind,
            tests::{
                GATEWAY, Seen, fake_console, fake_console_with, reply, unmarked_gateway_reply,
            },
        },
        testing::Certified,
    };

    use crate::{config, schedule::Plan};
    use anyhow::{Result, bail};
    use std::time::Duration;
    use tokio::sync::mpsc;

    /// What the poller sent the host.
    #[derive(Debug, PartialEq)]
    enum Sent {
        /// The image's text, as read from the top (face::tests::read).
        Image(String, String),
        Globals(Map<String, Value>),
    }

    struct Recorder(mpsc::UnboundedSender<Sent>);

    impl Recorder {
        fn record(&self, sent: Sent) {
            #[expect(
                clippy::let_underscore_must_use,
                reason = "the send fails only once the test has ended"
            )]
            let _ = self.0.send(sent);
        }
    }

    impl Host for Recorder {
        async fn show(&mut self, context: &str, svg: &str) {
            self.record(Sent::Image(context.to_owned(), face::tests::read(svg)));
        }

        async fn save_globals(&mut self, globals: &Map<String, Value>) {
            self.record(Sent::Globals(globals.clone()));
        }
    }

    struct Plugin {
        events: mpsc::UnboundedSender<Event>,
        sent: mpsc::UnboundedReceiver<Sent>,
        requests: mpsc::UnboundedReceiver<Seen>,
        certified: Certified,
        console: reqwest::Url,
        globals: Map<String, Value>,
        key_file: PathBuf,
        directory: PathBuf,
    }

    impl Drop for Plugin {
        fn drop(&mut self) {
            #[expect(
                clippy::let_underscore_must_use,
                reason = "a scratch folder left behind is harmless"
            )]
            let _ = std::fs::remove_dir_all(&self.directory);
        }
    }

    /// Enough turns of the scheduler for a round against the fake console
    /// to finish many times over.
    const TURNS: usize = 200_000;

    async fn plugin(name: &str) -> Result<Plugin> {
        plugin_with(name, reply).await
    }

    async fn plugin_with(
        name: &str,
        responder: fn(&str) -> (&'static str, String),
    ) -> Result<Plugin> {
        let certified = Certified::new()?;
        let (base, requests) = fake_console_with(&certified, "the-key", responder).await?;
        let directory =
            std::env::temp_dir().join(format!("baredeck-unifi-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&directory)?;
        let key_file = directory.join("key");
        std::fs::write(&key_file, "the-key\n")?;
        let mut globals = Map::new();
        globals.insert("console".to_owned(), Value::String(base.to_string()));
        globals.insert(
            "api_key_file".to_owned(),
            Value::String(key_file.to_string_lossy().into_owned()),
        );
        let (events, received) = mpsc::unbounded_channel();
        let (recorder, sent) = mpsc::unbounded_channel();
        tokio::spawn(run(received, Recorder(recorder)));
        Ok(Plugin {
            events,
            sent,
            requests,
            certified,
            console: base,
            globals,
            key_file,
            directory,
        })
    }

    impl Plugin {
        fn send(&self, event: Event) -> Result<()> {
            Ok(self.events.send(event)?)
        }

        /// The next `count` things sent to the host.
        async fn sent(&mut self, count: usize) -> Result<Vec<Sent>> {
            let mut sent = Vec::new();
            for _ in 0..TURNS {
                while let Ok(item) = self.sent.try_recv() {
                    sent.push(item);
                }
                if sent.len() >= count {
                    return Ok(sent);
                }
                tokio::task::yield_now().await;
            }
            bail!("only {sent:?} was sent")
        }

        /// The next `count` requests' paths below `/v1/`, or the raw target
        /// when the request is not under `/v1/`.
        async fn requests(&mut self, count: usize) -> Result<Vec<String>> {
            let mut seen = Vec::new();
            for _ in 0..TURNS {
                while let Ok(request) = self.requests.try_recv() {
                    let path = request
                        .target
                        .split_once("/v1/")
                        .map_or(request.target.as_str(), |(_, path)| path);
                    seen.push(path.to_owned());
                }
                if seen.len() >= count {
                    return Ok(seen);
                }
                tokio::task::yield_now().await;
            }
            bail!("only {seen:?} were requested")
        }

        /// That nothing more is sent or requested now.
        async fn quiet(&mut self) -> Result<()> {
            for _ in 0..TURNS / 20 {
                tokio::task::yield_now().await;
            }
            if let Ok(sent) = self.sent.try_recv() {
                bail!("sent {sent:?}");
            }
            if let Ok(request) = self.requests.try_recv() {
                bail!("requested {}", request.target);
            }
            Ok(())
        }
    }

    fn image(context: &str, text: &str) -> Sent {
        Sent::Image(context.to_owned(), text.to_owned())
    }

    /// `{"pins": {origin: fingerprint, ...}}`.
    fn pins(pinned: &[(&reqwest::Url, Fingerprint)]) -> Map<String, Value> {
        let pins = pinned
            .iter()
            .map(|(console, pin)| (config::origin(console), Value::String(pin.to_string())))
            .collect();
        Map::from_iter([("pins".to_owned(), Value::Object(pins))])
    }

    const SITE: &str = "sites/88f7af54-98f8-306a-a1c7-c9349722b1f6";

    #[tokio::test(start_paused = true)]
    async fn keys_show_their_figures_and_requests_stop_with_the_keys() -> Result<()> {
        let mut plugin = plugin("figures").await?;
        plugin.send(Event::Appear {
            context: "a".into(),
            key: Key::Clients(Kind::Wired),
        })?;
        plugin.send(Event::Appear {
            context: "b".into(),
            key: Key::Devices,
        })?;
        assert_eq!(
            plugin.sent(2).await?,
            [image("a", "UniFi Waiting"), image("b", "UniFi Waiting")]
        );
        plugin.quiet().await?;

        // The settings arrive: the first round, which pins the console's
        // certificate and saves that pin, and nothing else.
        plugin.send(Event::Globals(plugin.globals.clone()))?;
        assert_eq!(
            plugin.sent(3).await?,
            [
                Sent::Globals(pins(&[(&plugin.console, plugin.certified.fingerprint())])),
                image("a", "WIRED CLIENTS 17"),
                image("b", "DEVICES 2/3 online 1 OFFLINE"),
            ]
        );
        assert_eq!(
            plugin.requests(4).await?,
            [
                "sites?limit=200".to_owned(),
                format!("{SITE}/devices?limit=200&offset=0"),
                format!("{SITE}/devices?limit=200&offset=2"),
                format!("{SITE}/clients?limit=1&filter=type.eq%28%27WIRED%27%29"),
            ]
        );
        plugin.quiet().await?;

        // 15 s on, the clients again and nothing else; the face is the
        // same, so it is not sent again.
        tokio::time::sleep(Duration::from_secs(15)).await;
        assert_eq!(
            plugin.requests(1).await?,
            [format!(
                "{SITE}/clients?limit=1&filter=type.eq%28%27WIRED%27%29"
            )]
        );
        plugin.quiet().await?;

        // A press fetches that key's figure now.
        plugin.send(Event::Press {
            context: "b".into(),
        })?;
        assert_eq!(
            plugin.requests(2).await?,
            [
                format!("{SITE}/devices?limit=200&offset=0"),
                format!("{SITE}/devices?limit=200&offset=2"),
            ]
        );
        plugin.quiet().await?;

        // Gone from the deck: no request, however long it waits.
        plugin.send(Event::Disappear {
            context: "a".into(),
        })?;
        plugin.send(Event::Disappear {
            context: "b".into(),
        })?;
        plugin.quiet().await?;
        tokio::time::sleep(Duration::from_secs(600)).await;
        plugin.quiet().await?;
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn each_console_gets_its_own_pin_and_keeps_the_others() -> Result<()> {
        let mut plugin = plugin("pins").await?;
        plugin.send(Event::Appear {
            context: "a".into(),
            key: Key::Devices,
        })?;
        plugin.send(Event::Globals(plugin.globals.clone()))?;
        let console = plugin.console.clone();
        let first = (&console, plugin.certified.fingerprint());
        assert_eq!(
            plugin.sent(3).await?,
            [
                image("a", "UniFi Waiting"),
                Sent::Globals(pins(&[first])),
                image("a", "DEVICES 2/3 online 1 OFFLINE"),
            ]
        );

        // `console` now names a second console, with no pin of its own;
        // BareDeck hands back the pins saved so far. Its certificate is
        // trusted on first use and pinned beside the first console's.
        let certified = Certified::new()?;
        let (second, _requests) = fake_console(&certified, "the-key").await?;
        let mut globals = plugin.globals.clone();
        globals.insert("console".to_owned(), Value::String(second.to_string()));
        globals.extend(pins(&[first]));
        plugin.send(Event::Globals(globals))?;
        assert_eq!(
            plugin.sent(3).await?,
            [
                image("a", "UniFi Waiting"),
                Sent::Globals(pins(&[first, (&second, certified.fingerprint())])),
                image("a", "DEVICES 2/3 online 1 OFFLINE"),
            ]
        );
        Ok(())
    }

    /// Turning `show_brand` on or off redraws every key at once, from the
    /// figures it has, without asking the console again.
    #[tokio::test(start_paused = true)]
    async fn the_unifi_tag_comes_and_goes_with_its_switch() -> Result<()> {
        let mut plugin = plugin("brand").await?;
        plugin.send(Event::Appear {
            context: "a".into(),
            key: Key::Devices,
        })?;
        plugin.send(Event::Globals(plugin.globals.clone()))?;
        let pinned = pins(&[(&plugin.console, plugin.certified.fingerprint())]);
        assert_eq!(
            plugin.sent(3).await?,
            [
                image("a", "UniFi Waiting"),
                Sent::Globals(pinned.clone()),
                image("a", "DEVICES 2/3 online 1 OFFLINE"),
            ]
        );
        plugin.requests(3).await?;
        plugin.quiet().await?;

        let mut globals = plugin.globals.clone();
        globals.extend(pinned);
        globals.insert("show_brand".to_owned(), Value::Bool(true));
        plugin.send(Event::Globals(globals.clone()))?;
        assert_eq!(
            plugin.sent(1).await?,
            [image("a", "UNIFI DEVICES 2/3 online 1 OFFLINE")]
        );
        plugin.quiet().await?;

        globals.insert("show_brand".to_owned(), Value::Bool(false));
        plugin.send(Event::Globals(globals))?;
        assert_eq!(
            plugin.sent(1).await?,
            [image("a", "DEVICES 2/3 online 1 OFFLINE")]
        );
        plugin.quiet().await?;
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn a_pin_learned_in_a_round_cut_short_is_still_saved() -> Result<()> {
        let mut plugin = plugin("cut-short").await?;
        plugin.send(Event::Appear {
            context: "a".into(),
            key: Key::Devices,
        })?;
        plugin.send(Event::Globals(plugin.globals.clone()))?;
        // The handshake is done once the console has the first request; the
        // page changes before the round, which has two more to make, is
        // over.
        assert_eq!(plugin.requests(1).await?, ["sites?limit=200"]);
        plugin.send(Event::Disappear {
            context: "a".into(),
        })?;
        assert_eq!(
            plugin.sent(2).await?,
            [
                image("a", "UniFi Waiting"),
                Sent::Globals(pins(&[(&plugin.console, plugin.certified.fingerprint())])),
            ]
        );
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn a_missing_key_file_is_shown_and_read_again_on_a_press() -> Result<()> {
        let mut plugin = plugin("key").await?;
        std::fs::remove_file(&plugin.key_file)?;
        plugin.send(Event::Globals(plugin.globals.clone()))?;
        plugin.send(Event::Appear {
            context: "a".into(),
            key: Key::Clients(Kind::All),
        })?;
        assert_eq!(
            plugin.sent(2).await?,
            [image("a", "UniFi Waiting"), image("a", "UniFi NO KEY")]
        );
        plugin.quiet().await?;

        std::fs::write(&plugin.key_file, "the-key")?;
        plugin.send(Event::Press {
            context: "a".into(),
        })?;
        let sent = plugin.sent(2).await?;
        assert_eq!(sent.last(), Some(&image("a", "CLIENTS 42")));
        Ok(())
    }

    fn outcome(gateway: &str, results: Vec<(Feed, Result<Data, Failure>)>) -> Outcome {
        Outcome {
            number: 0,
            key: None,
            site: None,
            gateway: Some(gateway.to_owned()),
            results,
        }
    }

    fn listed(gateway: &str) -> Result<Data, Failure> {
        Ok(Data::Devices(api::Devices {
            online: 1,
            offline: 0,
            total: 1,
            gateway: Some(api::Gateway {
                id: gateway.to_owned(),
                state: "ONLINE".to_owned(),
            }),
        }))
    }

    #[tokio::test(start_paused = true)]
    async fn a_gateway_gone_from_its_statistics_is_looked_for_once() {
        let (done, _outcomes) = mpsc::unbounded_channel();
        let (recorder, _sent) = mpsc::unbounded_channel();
        let mut poller = Poller::new(Recorder(recorder), done);
        poller.keys.insert("a".into(), Key::Gateway);
        poller.keys.insert("b".into(), Key::Devices);
        let now = Instant::now();
        poller
            .apply(
                outcome(
                    "gw",
                    vec![
                        (Feed::Devices, listed("gw")),
                        (Feed::Statistics, statistics()),
                    ],
                ),
                now,
            )
            .await;

        // 5 s on, the statistics of the gateway the list named are gone: the
        // list is read again at once.
        let now = now + Duration::from_secs(5);
        poller
            .apply(
                outcome("gw", vec![(Feed::Statistics, Err(Failure::Status(404)))]),
                now,
            )
            .await;
        assert_eq!(
            poller.schedule.plan(&poller.shown_keys(), now).due,
            [Feed::Devices]
        );

        // The gateway key leaves before that list comes back. The list names
        // the gateway, and nothing more is due until the list's next turn:
        // the earlier 404 does not send it back for the list again.
        poller.keys.remove("a");
        poller
            .apply(outcome("gw", vec![(Feed::Devices, listed("gw"))]), now)
            .await;
        assert_eq!(
            poller.schedule.plan(&poller.shown_keys(), now),
            Plan {
                due: vec![],
                next: Some(now + schedule::SLOW)
            }
        );

        // A 404 for a gateway the list just named stands, and is retried as
        // any failure is, not by reading the list again at once.
        poller.keys.insert("a".into(), Key::Gateway);
        let now = now + schedule::SLOW;
        poller
            .apply(
                outcome(
                    "gw",
                    vec![
                        (Feed::Devices, listed("gw")),
                        (Feed::Statistics, Err(Failure::Status(404))),
                    ],
                ),
                now,
            )
            .await;
        assert_eq!(
            poller.schedule.plan(&poller.shown_keys(), now),
            Plan {
                due: vec![],
                next: Some(now + schedule::retry(2))
            }
        );
    }

    fn statistics() -> Result<Data, Failure> {
        Ok(Data::Statistics(api::Statistics {
            cpu: None,
            memory: None,
            download: None,
            upload: None,
        }))
    }

    /// A console whose device list doesn't mark its gateway (a UCG Industrial
    /// on Network 11.1.61) has it found once through `stat/device-basic`, and
    /// not looked up again while the list still holds it.
    #[tokio::test(start_paused = true)]
    async fn an_unmarked_gateway_is_found_once_through_device_basic() -> Result<()> {
        let mut plugin = plugin_with("known-gateway", unmarked_gateway_reply).await?;
        plugin.send(Event::Appear {
            context: "a".into(),
            key: Key::Gateway,
        })?;
        assert_eq!(plugin.sent(1).await?, [image("a", "UniFi Waiting")]);

        plugin.send(Event::Globals(plugin.globals.clone()))?;
        assert_eq!(
            plugin.sent(2).await?,
            [
                Sent::Globals(pins(&[(&plugin.console, plugin.certified.fingerprint())])),
                image("a", "GATEWAY Online CPU 12% MEM 49%"),
            ]
        );
        assert_eq!(
            plugin.requests(4).await?,
            [
                "sites?limit=200".to_owned(),
                format!("{SITE}/devices?limit=200&offset=0"),
                "/proxy/network/api/s/default/stat/device-basic".to_owned(),
                format!("{SITE}/devices/{GATEWAY}/statistics/latest"),
            ]
        );
        plugin.quiet().await?;

        // Next device-list poll: the gateway is still in the list, so
        // stat/device-basic is not requested again.
        plugin.send(Event::Press {
            context: "a".into(),
        })?;
        assert_eq!(
            plugin.requests(2).await?,
            [
                format!("{SITE}/devices?limit=200&offset=0"),
                format!("{SITE}/devices/{GATEWAY}/statistics/latest"),
            ]
        );
        plugin.quiet().await?;
        Ok(())
    }
}
