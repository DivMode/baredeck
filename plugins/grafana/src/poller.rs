//! The plugin's one poller. It holds every key on the deck and runs at most
//! one round of requests at a time, on its own task, for the feeds that are
//! due. With no keys there is no round and no timer: it waits for the
//! next event. It also times presses: a short one fetches the key's
//! figure now, a long one opens the key's page in Grafana.

use std::{
    collections::{BTreeMap, BTreeSet},
    future,
    path::PathBuf,
    sync::Arc,
    time::Duration,
};

use reqwest::header::HeaderValue;
use serde_json::{Map, Value};
use tokio::{
    sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel},
    task::JoinHandle,
    time::{Instant, sleep_until},
};

use crate::{
    api::{self, Grafana},
    config::{Config, DEFAULT_INTERVAL, TokenReader},
    face::{self, Blink, Data, Results},
    failure::Failure,
    schedule::{Feed, Key, Record, Schedule, wanted},
};

/// A press held this long, from keyDown to keyUp, opens Grafana rather than
/// fetching the key's figure.
pub const LONG_PRESS: Duration = Duration::from_millis(500);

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
    /// A key went down.
    Down {
        context: String,
    },
    /// A key came up: a short press fetches its figure now, a long one
    /// opens its page.
    Up {
        context: String,
    },
    /// The global settings, from `didReceiveGlobalSettings`.
    Globals(Map<String, Value>),
}

/// Where faces go, and pages to open: the OpenAction host.
pub trait Host: Send + 'static {
    fn show(&mut self, context: &str, text: &str) -> impl Future<Output = ()> + Send;
    /// Makes the key blink, or stop.
    fn attention(&mut self, context: &str, blink: Blink) -> impl Future<Output = ()> + Send;
    fn open(&mut self, url: &str) -> impl Future<Output = ()> + Send;
}

pub async fn run(mut events: UnboundedReceiver<Event>, host: impl Host) {
    let (done, mut outcomes) = unbounded_channel();
    let mut poller = Poller::new(host, done);
    loop {
        let wake = poller.wake(Instant::now());
        tokio::select! {
            event = events.recv() => match event {
                Some(event) => poller.handle(event, Instant::now()).await,
                None => break,
            },
            Some(outcome) = outcomes.recv() => poller.apply(outcome, Instant::now()),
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
    /// `None` until the global settings arrive.
    config: Option<Result<Config, Failure>>,
    /// The HTTP client, built at the first round and dropped only when the
    /// plugin-wide settings change: building one reads the system's trust
    /// store. With no keys it sends nothing, and its idle connections close
    /// by themselves.
    grafana: Option<Grafana>,
    token: Option<HeaderValue>,
    /// Reads the token file, across rounds.
    reader: Arc<TokenReader>,
    schedule: Schedule,
    results: Results,
    /// The rule uids the latest rules request asked for. A rule key whose
    /// uid it lacks has its rule fetched at once.
    asked: BTreeSet<String>,
    /// When each key still down went down.
    pressed: BTreeMap<String, Instant>,
    /// The text each key was last given, and the keys blinking.
    shown: BTreeMap<String, String>,
    blinking: BTreeSet<String>,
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
            config: None,
            grafana: None,
            token: None,
            reader: Arc::default(),
            schedule: Schedule::new(DEFAULT_INTERVAL),
            results: Results::new(),
            asked: BTreeSet::new(),
            pressed: BTreeMap::new(),
            shown: BTreeMap::new(),
            blinking: BTreeSet::new(),
            told: BTreeSet::new(),
            round: None,
            rounds: 0,
        }
    }

    /// The uids of the rule keys on the deck.
    fn rule_uids(&self) -> BTreeSet<String> {
        self.keys
            .values()
            .filter_map(|key| match key {
                Key::Rule(uid) if !uid.is_empty() => Some(uid.clone()),
                _ => None,
            })
            .collect()
    }

    async fn handle(&mut self, event: Event, now: Instant) {
        match event {
            Event::Appear { context, key } => {
                self.keys.insert(context, key);
            }
            Event::Disappear { context } => {
                self.keys.remove(&context);
                self.shown.remove(&context);
                // A key that comes back is a new key to the host, not
                // blinking.
                self.blinking.remove(&context);
                self.pressed.remove(&context);
                if self.keys.is_empty() {
                    self.stop();
                }
            }
            Event::Down { context } => {
                self.pressed.insert(context, now);
            }
            Event::Up { context } => {
                let (Some(down), Some(key)) =
                    (self.pressed.remove(&context), self.keys.get(&context))
                else {
                    return;
                };
                if now.duration_since(down) >= LONG_PRESS {
                    let key = key.clone();
                    self.open(&key).await;
                } else if let Some(feed) = key.feed() {
                    self.schedule.records.entry(feed).or_default().forced = true;
                }
            }
            Event::Globals(globals) => {
                let config = Some(Config::from_settings(&globals));
                if config != self.config {
                    self.reconfigure(config);
                }
            }
        }
    }

    /// Opens the page in Grafana that `key` shows a figure from.
    async fn open(&mut self, key: &Key) {
        let base = match &self.config {
            Some(Ok(config)) => &config.base,
            Some(Err(failure)) => {
                let message = format!("Grafana can't be opened: {failure}");
                self.tell(message);
                return;
            }
            None => return,
        };
        let page = match key {
            Key::Firing { written, .. } => api::alerts_page(base, written),
            Key::Rule(uid) if uid.is_empty() => api::alerts_page(base, ""),
            Key::Rule(uid) => api::rule_page(base, uid),
        };
        if let Some(page) = page {
            self.host.open(page.as_str()).await;
        }
    }

    /// No keys: the round in flight goes. The round's number moves on, so
    /// an outcome it sent before it was stopped is dropped rather than
    /// taken for the next round's. The client stays for the keys' return:
    /// building one reads the system's trust store, tens of milliseconds
    /// on this thread, and its idle connections close by themselves.
    fn stop(&mut self) {
        if let Some(round) = self.round.take() {
            round.abort();
        }
        self.rounds += 1;
    }

    /// New settings: everything learned from the old ones is dropped.
    fn reconfigure(&mut self, config: Option<Result<Config, Failure>>) {
        self.stop();
        self.grafana = None;
        self.token = None;
        self.schedule = Schedule::new(match &config {
            Some(Ok(config)) => config.interval,
            _ => DEFAULT_INTERVAL,
        });
        self.results.clear();
        self.asked.clear();
        if let Some(Err(failure)) = &config {
            self.tell(failure.to_string());
        }
        self.config = config;
    }

    fn wake(&self, now: Instant) -> Option<Instant> {
        if self.round.is_some() || !matches!(self.config, Some(Ok(_))) {
            return None;
        }
        self.schedule.plan(self.keys.values(), now).next
    }

    /// Starts a round for the feeds due, unless one is under way.
    fn start(&mut self, now: Instant) {
        if self.round.is_some() || self.keys.is_empty() {
            return;
        }
        let Some(Ok(config)) = &self.config else {
            return;
        };
        let uids = self.rule_uids();
        if !uids.is_subset(&self.asked)
            && let Some(record) = self.schedule.records.get_mut(&Feed::Rules)
        {
            record.forced = true;
        }
        let due = self.schedule.plan(self.keys.values(), now).due;
        if due.is_empty() {
            return;
        }
        // A press is answered by this round; one during it, by the next.
        for feed in &due {
            if let Some(record) = self.schedule.records.get_mut(feed) {
                record.forced = false;
            }
        }
        let grafana = match &self.grafana {
            Some(grafana) => grafana.clone(),
            None => match Grafana::new(config.base.clone()) {
                Ok(grafana) => self.grafana.insert(grafana).clone(),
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
            grafana,
            token: self.token.clone(),
            reader: Arc::clone(&self.reader),
            token_file: config.token_file.clone(),
            feeds: due,
            uids: uids.into_iter().collect(),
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

    fn apply(&mut self, outcome: Outcome, now: Instant) {
        if outcome.number != self.rounds {
            return;
        }
        self.round = None;
        if let Some(token) = outcome.token {
            self.token = token.ok();
        }
        if let Some(asked) = outcome.asked {
            self.asked = asked;
        }
        self.record(outcome.results.into_iter(), now);
        // Replies no key shows any more go, and their problems with them.
        let wanted = wanted(self.keys.values());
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
            let record = self.schedule.records.entry(feed.clone()).or_default();
            *record = Record {
                last: Some(now),
                failures: if result.is_ok() {
                    0
                } else {
                    record.failures + 1
                },
                forced: record.forced,
            };
            if matches!(result, Err(Failure::Refused(_) | Failure::NoToken(_))) {
                // Read the token file again next time: it may have been
                // fixed.
                self.token = None;
            }
            self.results.insert(feed, result);
        }
    }

    /// Logs `message` unless it is already in the log.
    fn tell(&mut self, message: String) {
        if self.told.insert(message.clone()) {
            eprintln!("{message}");
        }
    }

    /// Gives each key its face, and starts or stops its blinking, when that
    /// changed.
    async fn show(&mut self) {
        let setup = match &self.config {
            Some(Err(failure)) => Some(failure),
            _ => None,
        };
        let mut texts = Vec::new();
        let mut blinks = Vec::new();
        for (context, key) in &self.keys {
            let face = if self.config.is_none() {
                face::Face {
                    text: face::WAITING.to_owned(),
                    attention: Blink::Off,
                }
            } else {
                face::face(key, setup, &self.results)
            };
            if self.shown.get(context) != Some(&face.text) {
                texts.push((context.clone(), face.text));
            }
            if self.blinking.contains(context) != (face.attention == Blink::On) {
                blinks.push((context.clone(), face.attention));
            }
        }
        for (context, text) in texts {
            self.host.show(&context, &text).await;
            self.shown.insert(context, text);
        }
        for (context, blink) in blinks {
            self.host.attention(&context, blink).await;
            if blink == Blink::On {
                self.blinking.insert(context);
            } else {
                self.blinking.remove(&context);
            }
        }
    }
}

/// One round of requests, run on its own task.
struct Round {
    number: u64,
    grafana: Grafana,
    token: Option<HeaderValue>,
    reader: Arc<TokenReader>,
    token_file: PathBuf,
    feeds: Vec<Feed>,
    /// The rule keys' uids, for the rules request.
    uids: Vec<String>,
}

struct Outcome {
    number: u64,
    /// The `Authorization` header, when the round read the token file.
    token: Option<Result<HeaderValue, Failure>>,
    /// The uids asked for, when the round made the rules request.
    asked: Option<BTreeSet<String>>,
    results: Vec<(Feed, Result<Data, Failure>)>,
}

impl Round {
    async fn run(self) -> Outcome {
        let mut outcome = Outcome {
            number: self.number,
            token: None,
            asked: self
                .feeds
                .contains(&Feed::Rules)
                .then(|| self.uids.iter().cloned().collect()),
            results: Vec::new(),
        };
        let token = match self.token.clone() {
            Some(token) => token,
            None => {
                let read = self.reader.read(&self.token_file).await;
                outcome.token = Some(read.clone());
                match read {
                    Ok(token) => token,
                    Err(failure) => {
                        outcome.results = self
                            .feeds
                            .iter()
                            .map(|feed| (feed.clone(), Err(failure.clone())))
                            .collect();
                        return outcome;
                    }
                }
            }
        };
        let mut stopped: Option<Failure> = None;
        for feed in &self.feeds {
            if let Some(failure) = &stopped {
                outcome.results.push((feed.clone(), Err(failure.clone())));
                continue;
            }
            let result = match feed {
                Feed::Firing(matchers) => {
                    self.grafana.firing(&token, matchers).await.map(Data::Count)
                }
                Feed::Rules => self
                    .grafana
                    .rules(&token, &self.uids)
                    .await
                    .map(Data::Rules),
            };
            if let Err(failure) = &result
                && failure.is_grafana_wide()
            {
                stopped = Some(failure.clone());
            }
            outcome.results.push((feed.clone(), result));
        }
        outcome
    }
}

#[cfg(test)]
mod tests {
    //! The poller against the fake Grafana, on tokio's paused clock: what
    //! the keys show and when they blink, which requests go out and when,
    //! what a press does, and that nothing goes out without keys.
    //!
    //! The fake Grafana (wiremock) answers on its own thread, so while a
    //! round is under way the test must not let this runtime fall idle: the
    //! paused clock would jump to the next timer, the request's timeout,
    //! before the answer came. So the tests wait by yielding, which never
    //! moves the paused clock, and each round they let run ends in a face
    //! that changes, which they wait for before moving the clock or reading
    //! wiremock's record of requests (behind a lock its server holds while
    //! it answers). A round whose answer came late would show OFFLINE, or
    //! put the next request out of step, and fail the test.

    use super::*;
    use crate::api::tests::{FakeGrafana, TOKEN, alert, authorization, json, rule, rules_reply};

    use anyhow::{Result, bail};
    use tokio::sync::mpsc;

    /// What the poller sent the host.
    #[derive(Debug, PartialEq)]
    enum Sent {
        Title(String, String),
        Attention(String, Blink),
        Open(String),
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
        async fn show(&mut self, context: &str, text: &str) {
            self.record(Sent::Title(context.to_owned(), text.to_owned()));
        }

        async fn attention(&mut self, context: &str, blink: Blink) {
            self.record(Sent::Attention(context.to_owned(), blink));
        }

        async fn open(&mut self, url: &str) {
            self.record(Sent::Open(url.to_owned()));
        }
    }

    struct Plugin {
        events: mpsc::UnboundedSender<Event>,
        sent: mpsc::UnboundedReceiver<Sent>,
        grafana: FakeGrafana,
        /// How many of the fake Grafana's requests the test has seen.
        seen: usize,
        globals: Map<String, Value>,
        token_file: PathBuf,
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

    /// Enough turns of the scheduler for a round against the fake Grafana
    /// to finish many times over.
    const TURNS: usize = 200_000;

    async fn plugin(name: &str) -> Result<Plugin> {
        let grafana = FakeGrafana::start().await;
        let directory =
            std::env::temp_dir().join(format!("baredeck-grafana-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&directory)?;
        let token_file = directory.join("token");
        std::fs::write(&token_file, format!("{TOKEN}\n"))?;
        let mut globals = Map::new();
        globals.insert("url".to_owned(), Value::String(grafana.base()?.to_string()));
        globals.insert(
            "token_file".to_owned(),
            Value::String(token_file.to_string_lossy().into_owned()),
        );
        let (events, received) = mpsc::unbounded_channel();
        let (recorder, sent) = mpsc::unbounded_channel();
        tokio::spawn(run(received, Recorder(recorder)));
        Ok(Plugin {
            events,
            sent,
            grafana,
            seen: 0,
            globals,
            token_file,
            directory,
        })
    }

    impl Plugin {
        fn send(&self, event: Event) -> Result<()> {
            Ok(self.events.send(event)?)
        }

        fn appear(&self, context: &str, key: Key) -> Result<()> {
            self.send(Event::Appear {
                context: context.to_owned(),
                key,
            })
        }

        fn configure(&self) -> Result<()> {
            self.send(Event::Globals(self.globals.clone()))
        }

        /// Presses the key `context` for `held`, on the paused clock.
        async fn press(&self, context: &str, held: Duration) -> Result<()> {
            self.send(Event::Down {
                context: context.to_owned(),
            })?;
            tokio::time::sleep(held).await;
            self.send(Event::Up {
                context: context.to_owned(),
            })
        }

        /// The next `count` things sent to the host, and any more sent by
        /// then.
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

        /// The requests made since the last look, each as its path and
        /// query. Asked once the round that made them is over, when none
        /// is in flight.
        async fn requests(&mut self) -> Result<Vec<String>> {
            let requests = self.grafana.requests().await?;
            let new = requests.get(self.seen..).unwrap_or_default();
            self.seen = requests.len();
            let mut seen = Vec::new();
            for request in new {
                assert_eq!(request.method.as_str(), "GET");
                assert_eq!(authorization(request).as_deref(), Some("Bearer glsa_token"));
                let query: Vec<String> = request
                    .url
                    .query_pairs()
                    .map(|(name, value)| format!("{name}={value}"))
                    .collect();
                seen.push(format!("{} {}", request.url.path(), query.join("&")));
            }
            Ok(seen)
        }

        /// That nothing more is sent or requested now.
        async fn quiet(&mut self) -> Result<()> {
            for _ in 0..TURNS / 20 {
                tokio::task::yield_now().await;
            }
            if let Ok(sent) = self.sent.try_recv() {
                bail!("sent {sent:?}");
            }
            let requested = self.requests().await?;
            if !requested.is_empty() {
                bail!("requested {requested:?}");
            }
            Ok(())
        }
    }

    fn title(context: &str, text: &str) -> Sent {
        Sent::Title(context.to_owned(), text.to_owned())
    }

    fn blink(context: &str, blink: Blink) -> Sent {
        Sent::Attention(context.to_owned(), blink)
    }

    fn firing(matchers: &str) -> Key {
        Key::Firing {
            matchers: crate::config::matchers(matchers),
            written: matchers.to_owned(),
        }
    }

    const ALERTS: &str =
        "/api/alertmanager/grafana/api/v2/alerts active=true&silenced=false&inhibited=false";
    const RULES: &str = "/api/prometheus/grafana/api/v1/rules";

    #[tokio::test(start_paused = true)]
    async fn keys_show_their_figures_and_requests_stop_with_the_keys() -> Result<()> {
        let mut plugin = plugin("figures").await?;
        let mut alerts = vec![alert("Disk", "critical")];
        plugin
            .grafana
            .answer(&alerts, &[rule("disk", "Disk", "inactive", "ok")])
            .await;
        plugin.appear("a", firing(r#"severity="critical""#))?;
        plugin.appear("b", firing(r#"severity="critical""#))?;
        plugin.appear("c", Key::Rule("disk".to_owned()))?;
        assert_eq!(
            plugin.sent(3).await?,
            [
                title("a", "Grafana"),
                title("b", "Grafana"),
                title("c", "Grafana")
            ]
        );
        plugin.quiet().await?;

        // The settings arrive: one alert list for the two keys with the same
        // matchers, one rule list.
        plugin.configure()?;
        assert_eq!(
            plugin.sent(5).await?,
            [
                title("a", "1\nfiring"),
                title("b", "1\nfiring"),
                title("c", "Normal\nDisk"),
                blink("a", Blink::On),
                blink("b", Blink::On),
            ]
        );
        let both = [
            format!(r#"{ALERTS}&filter=severity="critical""#),
            format!("{RULES} rule_uid=disk&limit_alerts=0"),
        ];
        assert_eq!(plugin.requests().await?, both);
        plugin.quiet().await?;

        // 30 s on, both again; only the face that changed is sent again.
        plugin
            .grafana
            .answer(&alerts, &[rule("disk", "Disk", "pending", "ok")])
            .await;
        tokio::time::sleep(Duration::from_secs(29)).await;
        plugin.quiet().await?;
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(plugin.sent(1).await?, [title("c", "Pending\nDisk")]);
        assert_eq!(plugin.requests().await?, both);
        plugin.quiet().await?;

        // One key leaves: its feed is still wanted by the other.
        plugin.send(Event::Disappear {
            context: "a".into(),
        })?;
        plugin.quiet().await?;
        alerts.push(alert("Memory", "critical"));
        plugin
            .grafana
            .answer(&alerts, &[rule("disk", "Disk", "pending", "ok")])
            .await;
        tokio::time::sleep(Duration::from_secs(30)).await;
        assert_eq!(plugin.sent(1).await?, [title("b", "2\nfiring")]);
        assert_eq!(plugin.requests().await?, both);

        // Gone from the deck: no request, however long it waits.
        for context in ["b", "c"] {
            plugin.send(Event::Disappear {
                context: context.into(),
            })?;
        }
        plugin.quiet().await?;
        tokio::time::sleep(Duration::from_secs(600)).await;
        plugin.quiet().await?;
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn without_keys_nothing_is_ever_asked() -> Result<()> {
        let mut plugin = plugin("idle").await?;
        plugin.configure()?;
        plugin.quiet().await?;
        tokio::time::sleep(Duration::from_secs(3600)).await;
        plugin.quiet().await?;
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn keys_blink_while_alerts_fire_and_stop_when_they_clear() -> Result<()> {
        let mut plugin = plugin("attention").await?;
        let mut alerts = vec![alert("A", "critical"), alert("B", "warning")];
        let firing_rule = [rule("disk", "Disk", "firing", "ok")];
        plugin.grafana.answer(&alerts, &firing_rule).await;
        plugin.appear("a", firing(""))?;
        plugin.appear("r", Key::Rule("disk".to_owned()))?;
        plugin.configure()?;
        assert_eq!(
            plugin.sent(6).await?,
            [
                title("a", "Grafana"),
                title("r", "Grafana"),
                title("a", "2\nfiring"),
                title("r", "FIRING\nDisk"),
                blink("a", Blink::On),
                blink("r", Blink::On),
            ]
        );
        assert_eq!(plugin.requests().await?.len(), 2);
        plugin.quiet().await?;

        // Still firing, one alert fewer: a new count, no second blink.
        alerts.pop();
        plugin.grafana.answer(&alerts, &firing_rule).await;
        tokio::time::sleep(Duration::from_secs(30)).await;
        assert_eq!(plugin.sent(1).await?, [title("a", "1\nfiring")]);
        assert_eq!(plugin.requests().await?.len(), 2);
        plugin.quiet().await?;

        // All clear: the blinking stops.
        plugin
            .grafana
            .answer(&[], &[rule("disk", "Disk", "inactive", "ok")])
            .await;
        tokio::time::sleep(Duration::from_secs(30)).await;
        assert_eq!(
            plugin.sent(4).await?,
            [
                title("a", "All\nclear"),
                title("r", "Normal\nDisk"),
                blink("a", Blink::Off),
                blink("r", Blink::Off),
            ]
        );
        assert_eq!(plugin.requests().await?.len(), 2);
        plugin.quiet().await?;
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn a_short_press_fetches_now_and_a_long_one_opens_grafana() -> Result<()> {
        let mut plugin = plugin("press").await?;
        plugin.appear("a", firing(r#"severity="critical""#))?;
        plugin.appear("r", Key::Rule("disk".to_owned()))?;
        plugin.configure()?;
        assert_eq!(
            plugin.sent(4).await?,
            [
                title("a", "Grafana"),
                title("r", "Grafana"),
                title("a", "All\nclear"),
                title("r", "Grafana\nNO RULE"),
            ]
        );
        assert_eq!(plugin.requests().await?.len(), 2);
        plugin.quiet().await?;

        // Just short of long: that key's figure, now, and nothing opens.
        let one = [alert("Disk", "critical")];
        plugin.grafana.answer(&one, &[]).await;
        plugin
            .press("a", LONG_PRESS - Duration::from_millis(1))
            .await?;
        assert_eq!(
            plugin.sent(2).await?,
            [title("a", "1\nfiring"), blink("a", Blink::On)]
        );
        assert_eq!(
            plugin.requests().await?,
            [format!(r#"{ALERTS}&filter=severity="critical""#)]
        );
        plugin.quiet().await?;
        plugin
            .grafana
            .answer(&one, &[rule("disk", "Disk", "inactive", "ok")])
            .await;
        plugin.press("r", Duration::from_millis(100)).await?;
        assert_eq!(plugin.sent(1).await?, [title("r", "Normal\nDisk")]);
        assert_eq!(
            plugin.requests().await?,
            [format!("{RULES} rule_uid=disk&limit_alerts=0")]
        );
        plugin.quiet().await?;

        // Held long enough: the key's page opens, and nothing is fetched.
        let base = plugin
            .grafana
            .base()?
            .as_str()
            .trim_end_matches('/')
            .to_owned();
        plugin.press("a", LONG_PRESS).await?;
        assert_eq!(
            plugin.sent(1).await?,
            [Sent::Open(format!(
                "{base}/alerting/groups?alertmanager=grafana&queryString=severity%3D%22critical%22"
            ))]
        );
        plugin.quiet().await?;
        plugin.press("r", Duration::from_secs(3)).await?;
        assert_eq!(
            plugin.sent(1).await?,
            [Sent::Open(format!("{base}/alerting/grafana/disk/view"))]
        );
        plugin.quiet().await?;

        // A key up without its key down does nothing.
        plugin.send(Event::Up {
            context: "a".into(),
        })?;
        plugin.quiet().await?;
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_request_is_retried_after_5_s_doubling_to_60() -> Result<()> {
        let mut plugin = plugin("backoff").await?;
        plugin.grafana.answer_every(json(500, "{}")).await;
        plugin.configure()?;
        plugin.appear("a", firing(""))?;
        assert_eq!(
            plugin.sent(2).await?,
            [title("a", "Grafana"), title("a", "Grafana\nHTTP 500")]
        );
        assert_eq!(plugin.requests().await?, [ALERTS]);
        // Each failure in turn a 503 or a 500, so each round shows.
        for (pause, status) in [
            (5, 503),
            (10, 500),
            (20, 503),
            (40, 500),
            (60, 503),
            (60, 500),
        ] {
            plugin.grafana.answer_every(json(status, "{}")).await;
            tokio::time::sleep(Duration::from_millis(pause * 1000 - 1)).await;
            plugin.quiet().await?;
            tokio::time::sleep(Duration::from_millis(1)).await;
            assert_eq!(
                plugin.sent(1).await?,
                [title("a", &format!("Grafana\nHTTP {status}"))],
                "after {pause} s"
            );
            assert_eq!(plugin.requests().await?, [ALERTS], "after {pause} s");
        }
        // Answered again: back to every 30 s.
        plugin.grafana.answer(&[], &[]).await;
        tokio::time::sleep(Duration::from_secs(60)).await;
        assert_eq!(plugin.sent(1).await?, [title("a", "All\nclear")]);
        assert_eq!(plugin.requests().await?, [ALERTS]);
        plugin.grafana.answer(&[alert("A", "critical")], &[]).await;
        tokio::time::sleep(Duration::from_millis(29_999)).await;
        plugin.quiet().await?;
        tokio::time::sleep(Duration::from_millis(1)).await;
        assert_eq!(
            plugin.sent(2).await?,
            [title("a", "1\nfiring"), blink("a", Blink::On)]
        );
        assert_eq!(plugin.requests().await?, [ALERTS]);
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn an_interval_below_ten_seconds_polls_every_ten() -> Result<()> {
        let mut plugin = plugin("floor").await?;
        plugin.globals.insert("interval".to_owned(), Value::from(2));
        plugin.configure()?;
        plugin.appear("a", firing(""))?;
        assert_eq!(
            plugin.sent(2).await?,
            [title("a", "Grafana"), title("a", "All\nclear")]
        );
        assert_eq!(plugin.requests().await?, [ALERTS]);
        // One alert more each time, so each round shows.
        let mut alerts = Vec::new();
        for count in 1..=3 {
            alerts.push(alert("A", "critical"));
            plugin.grafana.answer(&alerts, &[]).await;
            tokio::time::sleep(Duration::from_millis(9_999)).await;
            plugin.quiet().await?;
            tokio::time::sleep(Duration::from_millis(1)).await;
            let mut shown = vec![title("a", &format!("{count}\nfiring"))];
            if count == 1 {
                shown.push(blink("a", Blink::On));
            }
            assert_eq!(plugin.sent(shown.len()).await?, shown);
            assert_eq!(plugin.requests().await?, [ALERTS]);
        }
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn a_rule_key_new_to_the_deck_is_fetched_at_once_with_the_others() -> Result<()> {
        let mut plugin = plugin("new-rule").await?;
        plugin
            .grafana
            .answer(
                &[],
                &[
                    rule("a", "Alpha", "pending", "ok"),
                    rule("b", "Beta", "inactive", "nodata"),
                ],
            )
            .await;
        plugin.configure()?;
        plugin.appear("1", Key::Rule("a".to_owned()))?;
        assert_eq!(
            plugin.sent(2).await?,
            [title("1", "Grafana"), title("1", "Pending\nAlpha")]
        );
        assert_eq!(
            plugin.requests().await?,
            [format!("{RULES} rule_uid=a&limit_alerts=0")]
        );
        plugin.quiet().await?;
        plugin.appear("2", Key::Rule("b".to_owned()))?;
        assert_eq!(
            plugin.sent(2).await?,
            [title("2", "Grafana"), title("2", "No data\nBeta")]
        );
        assert_eq!(
            plugin.requests().await?,
            [format!("{RULES} rule_uid=a&rule_uid=b&limit_alerts=0")]
        );
        plugin.quiet().await?;
        // A uid Grafana doesn't list is asked for once, not again and again.
        plugin.appear("3", Key::Rule("gone".to_owned()))?;
        assert_eq!(
            plugin.sent(2).await?,
            [title("3", "Grafana"), title("3", "Grafana\nNO RULE")]
        );
        assert_eq!(plugin.requests().await?.len(), 1);
        plugin.quiet().await?;
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn a_403_on_one_request_leaves_the_other_to_show_its_figure() -> Result<()> {
        let mut plugin = plugin("forbidden").await?;
        // A token that may read alert rules but not alert instances.
        plugin
            .grafana
            .answer_with(
                json(403, r#"{"message":"Permission denied"}"#),
                json(200, &rules_reply(&[rule("disk", "Disk", "firing", "ok")])),
            )
            .await;
        plugin.appear("a", firing(""))?;
        plugin.appear("r", Key::Rule("disk".to_owned()))?;
        plugin.configure()?;
        assert_eq!(
            plugin.sent(5).await?,
            [
                title("a", "Grafana"),
                title("r", "Grafana"),
                title("a", "Grafana\nNO ACCESS"),
                title("r", "FIRING\nDisk"),
                blink("r", Blink::On),
            ]
        );
        // The alert list first, then the rule list all the same.
        assert_eq!(
            plugin.requests().await?,
            [
                ALERTS.to_owned(),
                format!("{RULES} rule_uid=disk&limit_alerts=0")
            ]
        );
        plugin.quiet().await?;
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn a_missing_token_file_is_shown_and_read_again_on_a_press() -> Result<()> {
        let mut plugin = plugin("token").await?;
        std::fs::remove_file(&plugin.token_file)?;
        plugin.configure()?;
        plugin.appear("a", firing(""))?;
        assert_eq!(
            plugin.sent(2).await?,
            [title("a", "Grafana"), title("a", "Grafana\nNO TOKEN")]
        );
        plugin.quiet().await?;

        std::fs::write(&plugin.token_file, TOKEN)?;
        plugin.send(Event::Down {
            context: "a".into(),
        })?;
        plugin.send(Event::Up {
            context: "a".into(),
        })?;
        assert_eq!(plugin.sent(1).await?, [title("a", "All\nclear")]);
        assert_eq!(plugin.requests().await?, [ALERTS]);
        Ok(())
    }
}
