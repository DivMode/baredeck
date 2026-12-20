//! The plugin's keys: what each shows, and what a press on it does. It
//! connects to T3 Code only while one of its keys is on the deck and the
//! plugin-wide settings can be used, as BareDeck's core does (`t3::wanted`),
//! and drops the connection when the last key goes. Each key is sent its
//! face only when the face changes, and a press acts on what the face it was
//! last sent shows: a control key, on the thread its face was drawn for when
//! the key went down.

use std::{
    collections::{BTreeMap, BTreeSet},
    future,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Instant,
};

use serde_json::{Map, Value};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

use crate::{
    config::{self, Config},
    controls::Control,
    protocol::Stamp,
    render::{Phase, Renderer},
    state::{Face, Key, Offline, View},
    t3::{self, Connection, Controls, Input, ThreadLink, UsageLimits},
    token::{Issued, Tokens},
};

/// What the actions and the host tell the plugin.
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
    Down {
        context: String,
    },
    Up {
        context: String,
    },
    /// The plugin-wide settings, from `didReceiveGlobalSettings`.
    Globals(Map<String, Value>),
}

/// The OpenAction host: where faces go, what the plugin keeps, and the
/// system's handler for T3 Code's links.
pub trait Host: Send + 'static {
    /// `setImage`: the key's face, a PNG.
    fn image(&mut self, context: &str, png: &[u8]) -> impl Future<Output = ()> + Send;
    /// BareDeck's `setAttention`: the key blinks between its face and
    /// `flash`, a PNG; with `None` it stops.
    fn attention(&mut self, context: &str, flash: Option<&[u8]>)
    -> impl Future<Output = ()> + Send;
    /// `setGlobalSettings`: what the plugin keeps across runs.
    fn keep(&mut self, settings: Value) -> impl Future<Output = ()> + Send;
    /// Opens a `t3code://` link with the system's handler.
    fn open(&mut self, url: &str) -> impl Future<Output = ()> + Send;
}

/// Where T3 Code keeps its command line and its runtime file: in the home
/// directory outside tests.
#[derive(Clone)]
pub struct Places {
    pub t3: Result<PathBuf, String>,
    pub runtime_file: Result<PathBuf, String>,
}

/// What a press on a key does, as its face last sent shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Target {
    /// Opens the thread the key shows.
    Open { environment: String, thread: String },
    /// Asks T3 Code to rescan the usage limits.
    Refresh,
    /// A control key, and the thread its face was drawn for.
    Control(Control, Option<String>),
}

/// What the plugin connects to T3 Code for: its settings, whether a
/// weekly-limit key is shown, and whether a control key is.
type Wanted = (Config, UsageLimits, Controls);

/// A key down now: when it went down, and for a control key the control and
/// the thread its face showed then.
type Down = (Instant, Option<(Control, Option<String>)>);

pub async fn run(
    mut events: UnboundedReceiver<Event>,
    host: impl Host,
    places: Places,
    now: impl Fn() -> Stamp,
) {
    let renderer = match Renderer::new() {
        Ok(renderer) => renderer,
        Err(error) => {
            eprintln!("Could not start: {error:#}");
            return;
        }
    };
    let (keep, mut issued) = unbounded_channel();
    let mut plugin = Plugin {
        host,
        renderer,
        places,
        keep,
        keys: BTreeMap::new(),
        config: None,
        tokens: None,
        connection: None,
        shown: BTreeMap::new(),
        blinking: BTreeSet::new(),
        targets: BTreeMap::new(),
        pressed: BTreeMap::new(),
        told: None,
    };
    let mut wake = None;
    loop {
        tokio::select! {
            // A press goes before a newer view, so it acts on the face the
            // key showed when it was pressed.
            biased;
            event = events.recv() => match event {
                Some(event) => plugin.handle(event).await,
                None => break,
            },
            heard = hear(plugin.connection.as_mut()) => {
                if let Some(launched) = heard {
                    plugin.host.open(&thread_url(&launched)).await;
                }
            }
            Some(token) = issued.recv() => plugin.host.keep(config::keep(&token)).await,
            () = wait_for_reset_text(wake, &now) => {}
        }
        plugin.follow();
        wake = plugin.show(now()).await;
    }
}

/// A single timer for all visible keys. Recheck the wall clock after drawing
/// and sending the faces so that work doesn't add to the wait.
async fn wait_for_reset_text(wake: Option<Stamp>, now: impl Fn() -> Stamp) {
    match wake {
        Some(at) => tokio::time::sleep(now().until(at)).await,
        None => future::pending().await,
    }
}

/// Waits for the connection's view to change, or for a thread the New key
/// launched, to open; forever while there is no connection.
async fn hear(connection: Option<&mut (Wanted, Connection)>) -> Option<ThreadLink> {
    let Some((_, connection)) = connection else {
        return future::pending().await;
    };
    tokio::select! {
        changed = connection.views.changed() => {
            // Its thread ends only once the connection is dropped.
            if changed.is_err() {
                future::pending::<()>().await;
            }
            None
        }
        Some(launched) = connection.opens.recv() => Some(launched),
    }
}

/// The link T3 Code's desktop app opens a thread with.
fn thread_url(link: &ThreadLink) -> String {
    // Turnkey (MIT), src/core/commands.ts. The desktop handles this link.
    format!(
        "t3code://threads/{}/{}",
        t3::url_component(&link.environment_id),
        t3::url_component(&link.thread_id)
    )
}

struct Plugin<H> {
    host: H,
    renderer: Renderer,
    places: Places,
    /// Where `Tokens` sends each token it issues, to keep its hash and time.
    keep: UnboundedSender<Issued>,
    keys: BTreeMap<String, Key>,
    /// `None` until the plugin-wide settings arrive.
    config: Option<Result<Config, String>>,
    /// The whole run's, made with the first settings, which carry the
    /// SHA-256 of the token issued before; connections share it.
    tokens: Option<Arc<Mutex<Tokens>>>,
    connection: Option<(Wanted, Connection)>,
    /// The face each key was last sent, and the keys sent blinking.
    shown: BTreeMap<String, Face>,
    blinking: BTreeSet<String>,
    /// What a press on each key does, as the face it was last sent shows.
    targets: BTreeMap<String, Target>,
    /// The keys down now.
    pressed: BTreeMap<String, Down>,
    /// The settings' problem last told, so it is told once.
    told: Option<String>,
}

impl<H: Host> Plugin<H> {
    async fn handle(&mut self, event: Event) {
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
                self.targets.remove(&context);
                self.pressed.remove(&context);
            }
            Event::Down { context } => {
                let target = self.targets.get(&context).cloned();
                let control = match &target {
                    Some(Target::Control(control, thread)) => Some((*control, thread.clone())),
                    _ => None,
                };
                self.pressed.insert(context, (Instant::now(), control));
                if let Some(Target::Open {
                    environment,
                    thread,
                }) = target
                {
                    let link = ThreadLink {
                        environment_id: environment,
                        thread_id: thread,
                    };
                    self.host.open(&thread_url(&link)).await;
                    if let Some((_, connection)) = &self.connection {
                        #[expect(
                            clippy::let_underscore_must_use,
                            reason = "the thread opens either way; selecting it for the controls is extra"
                        )]
                        let _ = connection.commands.send(Input::Select(link));
                    }
                }
            }
            Event::Up { context } => {
                let Some((down, control)) = self.pressed.remove(&context) else {
                    return;
                };
                let input = match control {
                    Some((control, thread)) => Some(Input::Press {
                        context,
                        control,
                        thread,
                        held: down.elapsed(),
                    }),
                    None => (self.targets.get(&context) == Some(&Target::Refresh))
                        .then_some(Input::Refresh),
                };
                if let Some(input) = input
                    && let Some((_, connection)) = &self.connection
                    && let Err(error) = connection.commands.send(input)
                {
                    eprintln!("{error:#}");
                }
            }
            Event::Globals(globals) => {
                let config = Config::from_settings(&globals);
                if let Err(problem) = &config
                    && self.told.as_ref() != Some(problem)
                {
                    eprintln!("{problem}");
                    self.told = Some(problem.clone());
                }
                if config.is_ok() {
                    self.told = None;
                }
                self.config = Some(config);
                self.tokens.get_or_insert_with(|| {
                    Arc::new(Mutex::new(Tokens::new(
                        self.places.t3.clone(),
                        config::issued(&globals),
                        self.keep.clone(),
                    )))
                });
            }
        }
    }

    /// Connects to T3 Code while a key is on the deck and the settings can
    /// be used, connecting again when they, the usage limits' subscription
    /// or the controls change; otherwise drops the connection, which ends
    /// its thread and closes its socket.
    fn follow(&mut self) {
        let limits = if self
            .keys
            .values()
            .any(|key| matches!(key, Key::WeeklyLimit(..)))
        {
            UsageLimits::Shown
        } else {
            UsageLimits::Hidden
        };
        let controls = if self
            .keys
            .values()
            .any(|key| Control::for_key(*key).is_some())
        {
            Controls::Shown
        } else {
            Controls::Hidden
        };
        let wanted = match (&self.config, &self.tokens) {
            (Some(Ok(config)), Some(tokens)) if !self.keys.is_empty() => {
                Some(((config.clone(), limits, controls), tokens))
            }
            _ => None,
        };
        let now = self.connection.as_ref().map(|(wanted, _)| wanted);
        if wanted.as_ref().map(|(wanted, _)| wanted) == now {
            return;
        }
        self.connection = None;
        let Some(((config, limits, controls), tokens)) = wanted else {
            return;
        };
        match t3::watch(
            config.clone(),
            limits,
            controls,
            self.places.runtime_file.clone(),
            Arc::clone(tokens),
        ) {
            Ok(connection) => self.connection = Some(((config, limits, controls), connection)),
            Err(error) => eprintln!("Could not connect to T3 Code: {error:#}"),
        }
    }

    /// Sends each key its face when it changed, blinking or not, and then
    /// what a press on it does: a press acts only on what its face shows.
    async fn show(&mut self, now: Stamp) -> Option<Stamp> {
        let state = match (&self.config, &self.connection) {
            (Some(Err(_)), _) => Err(Offline::Settings),
            (_, Some((_, connection))) => connection.views.borrow().clone(),
            _ => Err(Offline::Unknown),
        };
        let view = state.as_ref().ok();
        let mut wake = None;
        let changed: Vec<(String, Face)> = self
            .keys
            .iter()
            .map(|(context, key)| {
                let state = state.as_ref().map_err(|reason| *reason);
                let (face, next) = Face::for_key(context, *key, state, now);
                wake = wake.into_iter().chain(next).min();
                (context.clone(), face)
            })
            .filter(|(context, face)| self.shown.get(context) != Some(face))
            .collect();
        // A key whose face can't be drawn keeps its face, and its target.
        let mut kept = BTreeMap::new();
        for (context, face) in changed {
            let frames = self
                .renderer
                .png_bytes(&face, Phase::Normal)
                .and_then(|png| {
                    let flash = face
                        .blinks()
                        .then(|| self.renderer.png_bytes(&face, Phase::Alternate))
                        .transpose()?;
                    Ok((png, flash))
                });
            let (png, flash) = match frames {
                Ok(frames) => frames,
                Err(error) => {
                    eprintln!("Could not draw a key: {error:#}");
                    let target = self.targets.get(&context).cloned();
                    kept.insert(context, target);
                    continue;
                }
            };
            self.host.image(&context, &png).await;
            match flash {
                Some(flash) => {
                    self.host.attention(&context, Some(&flash)).await;
                    self.blinking.insert(context.clone());
                }
                None if self.blinking.remove(&context) => {
                    self.host.attention(&context, None).await;
                }
                None => {}
            }
            self.shown.insert(context, face);
        }
        let mut targets: BTreeMap<String, Target> = self
            .keys
            .iter()
            .filter(|(context, _)| {
                self.shown.contains_key(*context) && !kept.contains_key(*context)
            })
            .filter_map(|(context, key)| Some((context.clone(), target(*key, view)?)))
            .collect();
        targets.extend(
            kept.into_iter()
                .filter_map(|(context, target)| Some((context, target?))),
        );
        self.targets = targets;
        wake
    }
}

/// What a press on `key` does while it shows `view`.
fn target(key: Key, view: Option<&View>) -> Option<Target> {
    let view = view?;
    match key {
        Key::Unseen | Key::MostUrgent => view.target(key).map(|target| Target::Open {
            environment: view.environment_id.clone(),
            thread: target.id.clone(),
        }),
        Key::WeeklyLimit(..) => Some(Target::Refresh),
        Key::Count(_) | Key::Overview => None,
        Key::New | Key::Model | Key::Effort | Key::Send(_) | Key::Plan => {
            let control = Control::for_key(key)?;
            let controls = view.controls.as_ref()?;
            Some(Target::Control(control, controls.thread_id.clone()))
        }
    }
}

// The tests' stand-in for `t3` is a shell script.
#[cfg(test)]
#[cfg(unix)]
mod tests {
    use std::{net::TcpStream, path::Path, sync::atomic::Ordering, time::Duration};

    use anyhow::{Context, Result, bail, ensure};
    use serde_json::{Map, Value, json};
    use tokio::{
        sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel},
        task::JoinHandle,
        time::timeout,
    };
    use tungstenite::{Message, WebSocket};

    use super::{Event, Host, Places, Stamp, run};
    use crate::{
        config,
        controls::{ControlFace, Icon},
        render::{Phase, Renderer},
        state::{
            Attention, Count, Face, Key, Offline, Provider, ResetDisplay, SendTemplate, View,
            WindowFace, Windows,
        },
        testing::{FakeT3, ISSUED, TIMEOUT, issued, scratch, write_token},
        token::{self, Issued, digest, read_token_file},
    };

    /// How long the tests wait to see that nothing happens.
    const QUIET: Duration = Duration::from_millis(300);

    /// What the plugin asked of its host.
    #[derive(Debug, PartialEq)]
    enum Record {
        Image(String, Vec<u8>),
        Attention(String, Option<Vec<u8>>),
        Keep(Value),
        Open(String),
    }

    struct Recorder(UnboundedSender<Record>);

    impl Recorder {
        fn record(&self, record: Record) {
            self.0.send(record).expect("the test is listening");
        }
    }

    impl Host for Recorder {
        async fn image(&mut self, context: &str, png: &[u8]) {
            self.record(Record::Image(context.to_owned(), png.to_vec()));
        }

        async fn attention(&mut self, context: &str, flash: Option<&[u8]>) {
            self.record(Record::Attention(
                context.to_owned(),
                flash.map(<[u8]>::to_vec),
            ));
        }

        async fn keep(&mut self, settings: Value) {
            self.record(Record::Keep(settings));
        }

        async fn open(&mut self, url: &str) {
            self.record(Record::Open(url.to_owned()));
        }
    }

    /// The plugin's loop, run as `main` runs it, with the fake `t3`.
    struct Plugin {
        events: UnboundedSender<Event>,
        records: UnboundedReceiver<Record>,
        task: JoinHandle<()>,
    }

    impl Plugin {
        fn start(t3: &Path) -> Self {
            Self::start_with(Places {
                t3: Ok(t3.to_owned()),
                runtime_file: Err("the tests give T3 Code's address".to_owned()),
            })
        }

        fn start_with(places: Places) -> Self {
            Self::start_with_clock(places, Stamp::now)
        }

        fn start_with_clock(
            places: Places,
            now: impl Fn() -> Stamp + Send + Sync + 'static,
        ) -> Self {
            let (events, received) = unbounded_channel();
            let (record, records) = unbounded_channel();
            let task = tokio::spawn(run(received, Recorder(record), places, now));
            Self {
                events,
                records,
                task,
            }
        }

        fn tell(&self, event: Event) {
            self.events.send(event).expect("the plugin is running");
        }

        /// The next record that `matches`, skipping the others.
        async fn next(&mut self, matches: impl Fn(&Record) -> bool) -> Result<Record> {
            loop {
                let record = timeout(TIMEOUT, self.records.recv())
                    .await?
                    .context("the plugin stopped")?;
                if matches(&record) {
                    return Ok(record);
                }
            }
        }

        /// Stops the plugin as the host closing its events does.
        async fn stop(self) -> Result<()> {
            drop(self.events);
            Ok(self.task.await?)
        }
    }

    fn globals(origin: &str, token_file: &Path, issued: Option<&Issued>) -> Result<Event> {
        let mut globals: Map<String, Value> = serde_json::from_value(json!({
            "origin": origin,
            "token_file": token_file.to_str().context("a UTF-8 path")?,
        }))?;
        if let Some(Value::Object(kept)) = issued.map(config::keep) {
            globals.extend(kept);
        }
        Ok(Event::Globals(globals))
    }

    fn appear(context: &str, key: Key) -> Event {
        Event::Appear {
            context: context.to_owned(),
            key,
        }
    }

    async fn received<T>(receiver: &mut UnboundedReceiver<T>) -> Result<T> {
        timeout(TIMEOUT, receiver.recv())
            .await?
            .context("the fake T3 Code stopped")
    }

    async fn quiet<T>(receiver: &mut UnboundedReceiver<T>) -> bool {
        timeout(QUIET, receiver.recv()).await.is_err()
    }

    /// Reads T3 Code's side of a socket until the plugin's side goes.
    fn closes(mut peer: WebSocket<TcpStream>) -> Result<()> {
        loop {
            match peer.read() {
                Ok(_) => {}
                Err(tungstenite::Error::Io(error))
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    bail!("the plugin kept its socket open");
                }
                Err(_) => return Ok(()),
            }
        }
    }

    fn read_json(peer: &mut WebSocket<TcpStream>) -> Result<Value> {
        Ok(serde_json::from_str(&peer.read()?.into_text()?)?)
    }

    /// Sends one chunk on a subscription and reads the plugin's Ack, which
    /// it sends once it has applied the chunk.
    fn chunk(peer: &mut WebSocket<TcpStream>, id: &str, item: Value) -> Result<()> {
        let frame = json!({ "_tag": "Chunk", "requestId": id, "values": [item] });
        peer.send(Message::Text(frame.to_string().into()))?;
        assert_eq!(read_json(peer)?, json!({ "_tag": "Ack", "requestId": id }));
        Ok(())
    }

    /// A shell snapshot of one thread waiting on the user's approval.
    fn approval(id: &str, title: &str, sequence: u64) -> Value {
        json!({
            "kind": "snapshot",
            "snapshot": {
                "snapshotSequence": sequence,
                "threads": [{
                    "id": id,
                    "title": title,
                    "status": "waiting",
                    "lineage": {},
                    "interactionMode": "default",
                    "hasActionableProposedPlan": false,
                    "latestRunId": "run",
                    "activeRunId": "run",
                    "pendingRuntimeRequest": { "kind": "command", "blocking": true },
                    "updatedAt": "2026-12-03T10:10:00.000Z",
                    "lastVisitedAt": "2026-12-03T10:10:00.000Z"
                }]
            }
        })
    }

    #[tokio::test]
    async fn the_plugin_connects_only_while_one_of_its_keys_is_on_the_deck() -> Result<()> {
        let (directory, t3) = scratch("on-demand")?;
        let mut fake = FakeT3::start()?;
        let plugin = Plugin::start(&t3);

        plugin.tell(globals(&fake.origin, &directory.join("token"), None)?);
        assert!(quiet(&mut fake.tickets).await, "no key, so no connection");
        assert_eq!(issued(&directory), 0, "no key, so no `t3` run");

        plugin.tell(appear("overview", Key::Overview));
        assert_eq!(received(&mut fake.tickets).await?, ISSUED);
        let peer = received(&mut fake.sockets).await?;
        assert_eq!(issued(&directory), 1);

        plugin.tell(Event::Disappear {
            context: "overview".to_owned(),
        });
        tokio::task::spawn_blocking(move || closes(peer)).await??;
        assert!(
            quiet(&mut fake.tickets).await,
            "the last key is gone, so no reconnection"
        );
        Ok(())
    }

    #[tokio::test]
    async fn the_issued_tokens_hash_outlives_a_restart_and_the_token_stays_in_its_file()
    -> Result<()> {
        let (directory, t3) = scratch("restart")?;
        let token_file = directory.join("token");
        let mut fake = FakeT3::start()?;
        let hash = digest(ISSUED);
        // What a run kept: only the token's hash, and when it was issued.
        let kept = |record: Record| -> Result<Issued> {
            let Record::Keep(Value::Object(kept)) = record else {
                bail!("not kept settings: {record:?}");
            };
            ensure!(
                kept.len() == 2,
                "kept more than the hash and its time: {kept:?}"
            );
            config::issued(&kept).context("no hash and time kept")
        };
        let is_keep = |record: &Record| matches!(record, Record::Keep(_));

        // The token file is missing: the plugin issues a token into it and
        // keeps only the token's hash and when it issued it.
        let mut first = Plugin::start(&t3);
        first.tell(globals(&fake.origin, &token_file, None)?);
        first.tell(appear("overview", Key::Overview));
        assert_eq!(received(&mut fake.tickets).await?, ISSUED);
        let issued_first = kept(first.next(is_keep).await?)?;
        assert_eq!(issued_first.digest, hash);
        assert!(
            token::now().saturating_sub(issued_first.at) < 60,
            "issued now"
        );
        assert_eq!(read_token_file(&token_file)?, ISSUED);
        first.stop().await?;
        assert_eq!(issued(&directory), 1);

        // T3 Code now rejects it. The next run is given what the first kept,
        // so it knows the token is the one it issued and does not replace it
        // again: it waits and tries again.
        fake.accepting.store(false, Ordering::SeqCst);
        let mut second = Plugin::start(&t3);
        second.tell(globals(&fake.origin, &token_file, Some(&issued_first))?);
        second.tell(appear("overview", Key::Overview));
        assert_eq!(received(&mut fake.tickets).await?, ISSUED);
        assert_eq!(received(&mut fake.tickets).await?, ISSUED);
        assert_eq!(
            issued(&directory),
            1,
            "a rejected token the plugin issued is not replaced again"
        );

        // A token put in the file since is replaced once it is rejected.
        write_token(&token_file, "other-token", 0o600)?;
        assert_eq!(received(&mut fake.tickets).await?, "other-token");
        assert_eq!(received(&mut fake.tickets).await?, ISSUED);
        assert_eq!(issued(&directory), 2);
        assert_eq!(kept(second.next(is_keep).await?)?.digest, hash);
        second.stop().await?;

        // A day after it was issued, a token T3 Code still rejects (revoked,
        // or past its lifetime) is replaced once.
        let day_old = Issued {
            digest: hash.clone(),
            at: token::now() - token::NOT_REPLACED_FOR - 1,
        };
        let mut third = Plugin::start(&t3);
        third.tell(globals(&fake.origin, &token_file, Some(&day_old))?);
        third.tell(appear("overview", Key::Overview));
        assert_eq!(received(&mut fake.tickets).await?, ISSUED);
        assert_eq!(received(&mut fake.tickets).await?, ISSUED);
        assert_eq!(
            issued(&directory),
            3,
            "a day-old rejected token is replaced"
        );
        assert!(kept(third.next(is_keep).await?)?.at > day_old.at);
        Ok(())
    }

    #[tokio::test]
    async fn a_visible_countdown_ticks_without_another_server_frame() -> Result<()> {
        use std::sync::{Arc, Mutex};

        let (directory, t3) = scratch("countdown")?;
        let token_file = directory.join("token");
        write_token(&token_file, ISSUED, 0o600)?;
        let mut fake = FakeT3::start()?;
        let start = Stamp::from_iso("2026-12-22T09:41:36Z").context("start")?;
        let clock = Arc::new(Mutex::new(start));
        let read = Arc::clone(&clock);
        let mut plugin = Plugin::start_with_clock(
            Places {
                t3: Ok(t3),
                runtime_file: Err("test address".into()),
            },
            move || *read.lock().unwrap(),
        );
        plugin.tell(globals(&fake.origin, &token_file, None)?);
        // Always keeps the countdown visible even on this old report.
        let display =
            ResetDisplay::from_settings(&json!({"weekly_time":"always","weekly_date":"never"}));
        plugin.tell(appear(
            "limits",
            Key::WeeklyLimit(Provider::Antigravity, display),
        ));
        let mut peer = received(&mut fake.sockets).await?;
        assert_eq!(read_json(&mut peer)?["tag"], "orchestration.subscribeShell");
        assert_eq!(read_json(&mut peer)?["tag"], "subscribeServerConfig");
        chunk(&mut peer, "shell", approval("thread", "Review", 1))?;
        chunk(
            &mut peer,
            "config",
            json!({ "type": "snapshot", "config": {
                "environment": { "environmentId": "test-environment" },
                "providers": [{
                    "instanceId": "gemini", "driver": "antigravity", "enabled": true,
                    "installed": true, "status": "ready", "auth": {"status": "authenticated"},
                    "usageLimits": {"checkedAt": "2026-12-01T00:00:00Z", "windows": [{
                        "id": "gemini-weekly", "kind": "weekly", "usedPercent": 100,
                        "resetsAt": "2026-12-22T09:41:38Z"
                    }]}
                }]
            }}),
        )?;
        let renderer = Renderer::new()?;
        for (seconds, text) in [(0, "0m 02s"), (1, "0m 01s"), (2, "0m 00s")] {
            *clock.lock().unwrap() = start.after(Duration::from_secs(seconds));
            let face = Face::Limits(
                Provider::Antigravity,
                Some(Windows {
                    five_hour: None,
                    weekly: Some(WindowFace {
                        left: 0,
                        stale: true,
                        reset_date: None,
                        reset_time: Some(text.into()),
                    }),
                }),
            );
            let image = Record::Image("limits".into(), renderer.png_bytes(&face, Phase::Normal)?);
            plugin.next(|record| *record == image).await?;
            if seconds == 0 {
                // The socket has delivered its one view. Only the timer can
                // send the next two images, on Tokio's paused clock.
                tokio::time::pause();
            }
        }
        plugin.stop().await
    }

    #[tokio::test]
    async fn a_press_opens_the_thread_its_key_showed_not_a_newer_one() -> Result<()> {
        let (directory, t3) = scratch("press")?;
        let token_file = directory.join("token");
        write_token(&token_file, ISSUED, 0o600)?;
        let mut fake = FakeT3::start()?;
        let mut plugin = Plugin::start(&t3);
        plugin.tell(globals(&fake.origin, &token_file, None)?);
        plugin.tell(appear("urgent", Key::MostUrgent));

        let mut peer = received(&mut fake.sockets).await?;
        assert_eq!(read_json(&mut peer)?["tag"], "orchestration.subscribeShell");
        assert_eq!(read_json(&mut peer)?["tag"], "subscribeServerConfig");
        chunk(
            &mut peer,
            "shell",
            approval("thread-a", "Approve the migration", 1),
        )?;
        chunk(
            &mut peer,
            "config",
            json!({ "type": "snapshot", "config": {
                "environment": { "environmentId": "test-environment" },
                "providers": []
            }}),
        )?;
        let shown = Renderer::new()?.png_bytes(
            &Face::Urgent(Some((
                "Approve the migration".to_owned(),
                Attention::Approval,
                true,
            ))),
            Phase::Normal,
        )?;
        plugin
            .next(|record| *record == Record::Image("urgent".to_owned(), shown.clone()))
            .await?;

        // Another thread becomes the most urgent, and its view is published
        // before the press reaches the plugin: the connection publishes a
        // view before it reads the next frame, so the second Ack comes after
        // it. Nothing here yields to the plugin until the press is sent.
        chunk(
            &mut peer,
            "shell",
            approval("thread-b", "Answer the question", 2),
        )?;
        chunk(&mut peer, "config", json!({ "type": "ignored" }))?;
        plugin.tell(Event::Down {
            context: "urgent".to_owned(),
        });
        assert_eq!(
            plugin
                .next(|record| matches!(record, Record::Open(_)))
                .await?,
            Record::Open("t3code://threads/test-environment/thread-a".to_owned())
        );
        Ok(())
    }

    /// A control face with `icon` and `label` and nothing else.
    fn control_face(icon: Icon, label: &str) -> ControlFace {
        ControlFace {
            icon,
            label: label.to_owned(),
            color: None,
            disabled: None,
            cue: None,
            active: false,
            ultrathink: false,
            badge: None,
        }
    }

    #[tokio::test]
    async fn a_control_press_acts_only_on_the_thread_its_published_face_showed() -> Result<()> {
        let (directory, t3) = scratch("guard")?;
        let token_file = directory.join("token");
        write_token(&token_file, ISSUED, 0o600)?;
        let mut fake = FakeT3::start()?;
        let mut plugin = Plugin::start(&t3);
        plugin.tell(globals(&fake.origin, &token_file, None)?);
        plugin.tell(appear("plan", Key::Plan));
        let press = |plugin: &Plugin| {
            plugin.tell(Event::Down {
                context: "plan".to_owned(),
            });
            plugin.tell(Event::Up {
                context: "plan".to_owned(),
            });
        };
        let renderer = Renderer::new()?;
        let png = |face: &Face| renderer.png_bytes(face, Phase::Normal);
        let image =
            |face: &Face| -> Result<Record> { Ok(Record::Image("plan".to_owned(), png(face)?)) };
        // Thread A, "selected", builds; thread B, "urgent", plans.
        let on_a = image(&Face::Control(control_face(Icon::Build, "Build")))?;
        let on_b = image(&Face::Control(ControlFace {
            active: true,
            ..control_face(Icon::Plan, "Plan")
        }))?;
        let changed = image(&Face::ControlResult("Thread changed"))?;

        let mut peer = received(&mut fake.sockets).await?;
        assert_eq!(read_json(&mut peer)?["tag"], "orchestration.subscribeShell");
        assert_eq!(read_json(&mut peer)?["tag"], "subscribeServerConfig");
        let fixture: Value = serde_json::from_str(include_str!("../tests/fixtures/controls.json"))?;
        chunk(
            &mut peer,
            "shell",
            json!({ "kind": "snapshot", "snapshot": fixture["snapshot"] }),
        )?;
        chunk(
            &mut peer,
            "config",
            json!({ "type": "snapshot", "config": fixture["serverConfig"] }),
        )?;
        plugin.next(|record| *record == on_a).await?;

        // T3 Code's desktop opens B, and the board moves to it before the
        // plugin publishes B's face: the connection publishes a view before
        // it reads the next frame, so the second Ack comes after it. Nothing
        // here yields to the plugin until the press is sent.
        let mut urgent = fixture["snapshot"]["threads"][1].clone();
        urgent["opens"] = json!({ "openedAt": 1796296200000i64 });
        urgent["modelSelection"] = json!({ "instanceId": "codex", "model": "atlas" });
        chunk(
            &mut peer,
            "shell",
            json!({ "kind": "thread.updated", "sequence": 11, "location": "active", "thread": urgent }),
        )?;
        chunk(&mut peer, "config", json!({ "type": "ignored" }))?;
        press(&plugin);
        plugin.next(|record| *record == changed).await?;
        // The press sent nothing: the next frame is the Ack of this chunk.
        chunk(&mut peer, "config", json!({ "type": "ignored" }))?;

        // Once B's face is back on the key, the same press acts on B.
        plugin.next(|record| *record == on_b).await?;
        press(&plugin);
        // Read off the runtime, which the plugin needs to handle the press.
        let request = tokio::task::spawn_blocking(move || read_json(&mut peer)).await??;
        assert_eq!(request["tag"], "orchestration.dispatchCommand");
        assert_eq!(
            request["payload"]["type"], "thread.interaction-mode.set",
            "{request}"
        );
        assert_eq!(request["payload"]["threadId"], "urgent");
        assert_eq!(request["payload"]["interactionMode"], "default");
        Ok(())
    }

    /// Waits until every key in `contexts` has received `expected`'s face,
    /// reporting the last offline face each key received on timeout.
    async fn expect_offline(
        plugin: &mut Plugin,
        renderer: &Renderer,
        contexts: &[&str],
        expected: Offline,
    ) -> Result<()> {
        let want = renderer.png_bytes(&Face::Offline(expected), Phase::Normal)?;
        let known = [
            Offline::Unknown,
            Offline::NotRunning,
            Offline::OpenT3Code,
            Offline::BadToken,
            Offline::Settings,
        ]
        .into_iter()
        .map(|reason| {
            Ok((
                reason,
                renderer.png_bytes(&Face::Offline(reason), Phase::Normal)?,
            ))
        })
        .collect::<Result<Vec<_>>>()?;
        let mut last: std::collections::BTreeMap<&str, Option<Offline>> = contexts
            .iter()
            .copied()
            .map(|context| (context, None))
            .collect();
        let mut remaining: std::collections::BTreeSet<&str> = contexts.iter().copied().collect();
        let result = timeout(TIMEOUT, async {
            while !remaining.is_empty() {
                let record = plugin.records.recv().await.context("the plugin stopped")?;
                if let Record::Image(seen_context, png) = record
                    && let Some(&key) = contexts.iter().find(|&&name| name == seen_context)
                {
                    let shown = known
                        .iter()
                        .find(|(_, bytes)| *bytes == png)
                        .map(|(reason, _)| *reason);
                    last.insert(key, shown);
                    if png == want {
                        remaining.remove(key);
                    }
                }
            }
            Ok(())
        })
        .await;
        match result {
            Ok(inner) => inner,
            Err(_) => bail!(
                "keys {remaining:?} never received {expected:?}; last offline faces: {last:?}"
            ),
        }
    }

    #[tokio::test]
    async fn offline_face_says_not_running_when_the_runtime_file_is_missing() -> Result<()> {
        let (directory, t3) = scratch("offline-not-running")?;
        let token_file = directory.join("token");
        let renderer = Renderer::new()?;
        let mut plugin = Plugin::start_with(Places {
            t3: Ok(t3),
            runtime_file: Ok(directory.join("server-runtime.json")),
        });
        let settings: Map<String, Value> = serde_json::from_value(json!({
            "token_file": token_file.to_str().context("a UTF-8 path")?,
        }))?;
        plugin.tell(Event::Globals(settings));
        plugin.tell(appear("overview", Key::Overview));
        plugin.tell(appear("plan", Key::Plan));

        expect_offline(
            &mut plugin,
            &renderer,
            &["overview", "plan"],
            Offline::NotRunning,
        )
        .await?;
        // While connected and controls are not ready yet, a control key stays
        // plain OFFLINE.
        assert_eq!(
            Face::for_key(
                "plan",
                Key::Plan,
                Ok(&View::default()),
                Stamp::from_millis(0)
            )
            .0,
            Face::Offline(Offline::Unknown)
        );
        plugin.stop().await
    }

    #[tokio::test]
    async fn offline_face_says_open_t3_code_when_the_t3_command_is_missing() -> Result<()> {
        let (directory, _) = scratch("offline-open-t3")?;
        let missing_t3 = directory.join("missing-t3");
        let token_file = directory.join("token");
        let fake = FakeT3::start()?;
        let renderer = Renderer::new()?;
        let mut plugin = Plugin::start(&missing_t3);
        plugin.tell(globals(&fake.origin, &token_file, None)?);
        plugin.tell(appear("overview", Key::Overview));

        expect_offline(&mut plugin, &renderer, &["overview"], Offline::OpenT3Code).await?;
        plugin.stop().await
    }

    #[tokio::test]
    async fn offline_face_says_bad_token_when_a_kept_token_is_rejected_and_does_not_resend_on_retry()
    -> Result<()> {
        let (directory, t3) = scratch("offline-bad-token-kept")?;
        let token_file = directory.join("token");
        write_token(&token_file, ISSUED, 0o600)?;
        let mut fake = FakeT3::start()?;
        fake.accepting.store(false, Ordering::SeqCst);
        let renderer = Renderer::new()?;
        let recent = Issued {
            digest: digest(ISSUED),
            at: token::now(),
        };
        let mut plugin = Plugin::start(&t3);
        plugin.tell(globals(&fake.origin, &token_file, Some(&recent))?);
        plugin.tell(appear("overview", Key::Overview));

        assert_eq!(received(&mut fake.tickets).await?, ISSUED);
        expect_offline(&mut plugin, &renderer, &["overview"], Offline::BadToken).await?;

        // A reconnect attempt that fails for the same reason sends nothing new.
        assert_eq!(received(&mut fake.tickets).await?, ISSUED);
        assert!(
            quiet(&mut plugin.records).await,
            "a retry failing for the same reason must not send another image"
        );
        plugin.stop().await
    }

    #[tokio::test]
    async fn offline_face_says_bad_token_for_a_link_or_unreadable_token_file() -> Result<()> {
        let (directory, t3) = scratch("offline-bad-token-file")?;
        let renderer = Renderer::new()?;
        let fake = FakeT3::start()?;
        fake.accepting.store(false, Ordering::SeqCst);

        // A token file that is a symbolic link is refused when rejected.
        let target = directory.join("managed-token");
        write_token(&target, "managed-token", 0o600)?;
        let link = directory.join("token-link");
        std::os::unix::fs::symlink(&target, &link)?;
        let mut plugin = Plugin::start(&t3);
        plugin.tell(globals(&fake.origin, &link, None)?);
        plugin.tell(appear("overview", Key::Overview));
        expect_offline(&mut plugin, &renderer, &["overview"], Offline::BadToken).await?;
        plugin.stop().await?;

        // A token file with wrong permissions cannot be read.
        let open_mode = directory.join("open-token");
        write_token(&open_mode, ISSUED, 0o644)?;
        let mut plugin = Plugin::start(&t3);
        plugin.tell(globals(&fake.origin, &open_mode, None)?);
        plugin.tell(appear("overview", Key::Overview));
        expect_offline(&mut plugin, &renderer, &["overview"], Offline::BadToken).await?;
        plugin.stop().await?;

        // A token path that is a directory (not a file) cannot be read.
        let folder = directory.join("token-dir");
        std::fs::create_dir(&folder)?;
        let mut plugin = Plugin::start(&t3);
        plugin.tell(globals(&fake.origin, &folder, None)?);
        plugin.tell(appear("overview", Key::Overview));
        expect_offline(&mut plugin, &renderer, &["overview"], Offline::BadToken).await?;
        plugin.stop().await
    }

    #[tokio::test]
    async fn offline_face_says_settings_when_the_settings_cannot_be_used() -> Result<()> {
        let (_directory, t3) = scratch("offline-settings")?;
        let renderer = Renderer::new()?;
        let mut plugin = Plugin::start(&t3);
        let bad: Map<String, Value> = serde_json::from_value(json!({
            "token_file": "relative-token",
        }))?;
        plugin.tell(Event::Globals(bad.clone()));
        plugin.tell(appear("overview", Key::Overview));
        plugin.tell(appear("plan", Key::Plan));

        expect_offline(
            &mut plugin,
            &renderer,
            &["overview", "plan"],
            Offline::Settings,
        )
        .await?;

        // Repeating the same bad settings sends no extra image.
        plugin.tell(Event::Globals(bad));
        assert!(
            quiet(&mut plugin.records).await,
            "unchanged bad settings must not resend the SETTINGS face"
        );
        plugin.stop().await
    }

    #[tokio::test]
    async fn control_feedback_repaints_only_the_key_that_was_refused() -> Result<()> {
        let (directory, t3) = scratch("feedback-repaint")?;
        let token_file = directory.join("token");
        write_token(&token_file, ISSUED, 0o600)?;
        let mut fake = FakeT3::start()?;
        let renderer = Renderer::new()?;
        let offline = renderer.png_bytes(&Face::Offline(Offline::Unknown), Phase::Normal)?;
        let read_only = renderer.png_bytes(&Face::ControlResult("Read-only"), Phase::Normal)?;

        let mut plugin = Plugin::start(&t3);
        let deck = [
            ("overview", Key::Overview),
            ("new", Key::New),
            ("model", Key::Model),
            ("effort", Key::Effort),
            ("send", Key::Send(SendTemplate::Continue)),
            ("plan", Key::Plan),
        ];
        for (context, key) in deck {
            plugin.tell(appear(context, key));
        }
        plugin.tell(globals(&fake.origin, &token_file, None)?);

        let mut peer = received(&mut fake.sockets).await?;
        assert_eq!(read_json(&mut peer)?["tag"], "orchestration.subscribeShell");
        assert_eq!(read_json(&mut peer)?["tag"], "subscribeServerConfig");
        let fixture: Value = serde_json::from_str(include_str!("../tests/fixtures/controls.json"))?;
        chunk(
            &mut peer,
            "shell",
            json!({ "kind": "snapshot", "snapshot": fixture["snapshot"] }),
        )?;
        chunk(
            &mut peer,
            "config",
            json!({ "type": "snapshot", "config": fixture["serverConfig"] }),
        )?;

        // Wait until every key has received its initial live face.
        let mut live: std::collections::BTreeSet<&str> = deck.iter().map(|(c, _)| *c).collect();
        timeout(TIMEOUT, async {
            while !live.is_empty() {
                let record = plugin.records.recv().await.context("the plugin stopped")?;
                if let Record::Image(context, png) = record
                    && png != offline
                {
                    live.remove(context.as_str());
                }
            }
            Ok::<(), anyhow::Error>(())
        })
        .await??;

        // Press Plan, then refuse the RPC with a scope error.
        plugin.tell(Event::Down {
            context: "plan".to_owned(),
        });
        plugin.tell(Event::Up {
            context: "plan".to_owned(),
        });
        let refused: Value =
            serde_json::from_str(include_str!("../tests/fixtures/operate-refused.json"))?;
        let mut peer = tokio::task::spawn_blocking(move || -> Result<WebSocket<TcpStream>> {
            let request = read_json(&mut peer)?;
            assert_eq!(request["tag"], "orchestration.dispatchCommand");
            let id = request["id"].as_str().context("request id")?.to_owned();
            let exit = json!({ "_tag": "Exit", "requestId": id, "exit": refused });
            peer.send(Message::Text(exit.to_string().into()))?;
            chunk(&mut peer, "config", json!({ "type": "ignored" }))?;
            Ok(peer)
        })
        .await??;

        let mut repainted = Vec::new();
        let mut saw_read_only = false;
        timeout(TIMEOUT, async {
            while !saw_read_only {
                let record = plugin.records.recv().await.context("the plugin stopped")?;
                if let Record::Image(context, png) = record {
                    if context == "plan" && png == read_only {
                        saw_read_only = true;
                    }
                    repainted.push(context);
                }
            }
            Ok::<(), anyhow::Error>(())
        })
        .await??;
        assert!(
            quiet(&mut plugin.records).await,
            "a refusal flash on one control key must not repaint other keys"
        );
        assert_eq!(repainted, ["plan"]);
        peer.close(None)?;
        plugin.stop().await
    }

    #[tokio::test]
    async fn waiting_arms_the_blink_and_clearing_waiting_disarms_it() -> Result<()> {
        let (directory, t3) = scratch("blink")?;
        let token_file = directory.join("token");
        write_token(&token_file, ISSUED, 0o600)?;
        let mut fake = FakeT3::start()?;
        let renderer = Renderer::new()?;
        let plan_one = renderer.png_bytes(&Face::Count(Count::Plan, 1), Phase::Normal)?;
        let needs_zero = renderer.png_bytes(&Face::Count(Count::Needs, 0), Phase::Normal)?;
        let needs_flash = renderer.png_bytes(&Face::Count(Count::Needs, 1), Phase::Alternate)?;

        let mut plugin = Plugin::start(&t3);
        plugin.tell(globals(&fake.origin, &token_file, None)?);
        plugin.tell(appear("needs", Key::Count(Count::Needs)));
        plugin.tell(appear("plan", Key::Count(Count::Plan)));

        let mut peer = received(&mut fake.sockets).await?;
        assert_eq!(read_json(&mut peer)?["tag"], "orchestration.subscribeShell");
        assert_eq!(read_json(&mut peer)?["tag"], "subscribeServerConfig");

        // Initial snapshot: one thread with a proposed plan, none waiting.
        let plan_thread = json!({
            "id": "plan-thread",
            "title": "Review plan",
            "status": "completed",
            "lineage": {},
            "interactionMode": "plan",
            "hasActionableProposedPlan": true,
            "latestRunId": "run",
            "updatedAt": "2026-12-03T10:10:00.000Z",
            "lastVisitedAt": "2026-12-03T10:10:00.000Z"
        });
        let waiting_thread = approval("thread-a", "Approve", 2)["snapshot"]["threads"][0].clone();
        let snapshot = |sequence: u64, threads: Vec<Value>| {
            json!({
                "kind": "snapshot",
                "snapshot": { "snapshotSequence": sequence, "threads": threads }
            })
        };
        chunk(&mut peer, "shell", snapshot(1, vec![plan_thread.clone()]))?;
        chunk(
            &mut peer,
            "config",
            json!({ "type": "snapshot", "config": {
                "environment": { "environmentId": "test-environment" },
                "providers": []
            }}),
        )?;

        let mut saw_needs = false;
        let mut saw_plan = false;
        timeout(TIMEOUT, async {
            while !(saw_needs && saw_plan) {
                let record = plugin.records.recv().await.context("the plugin stopped")?;
                match record {
                    Record::Image(context, png) if context == "needs" && png == needs_zero => {
                        saw_needs = true;
                    }
                    Record::Image(context, png) if context == "plan" && png == plan_one => {
                        saw_plan = true;
                    }
                    Record::Attention(context, _) => {
                        bail!("no key should blink yet, got attention for {context}");
                    }
                    _ => {}
                }
            }
            Ok(())
        })
        .await??;
        assert!(quiet(&mut plugin.records).await);

        // Waiting thread arms the blink on `needs` with its alternate image.
        chunk(
            &mut peer,
            "shell",
            snapshot(2, vec![plan_thread.clone(), waiting_thread.clone()]),
        )?;
        assert_eq!(
            plugin
                .next(|record| matches!(record, Record::Attention(_, _)))
                .await?,
            Record::Attention("needs".to_owned(), Some(needs_flash.clone()))
        );
        assert!(quiet(&mut plugin.records).await);

        // Clearing waiting disarms the blink.
        chunk(&mut peer, "shell", snapshot(3, vec![plan_thread.clone()]))?;
        assert_eq!(
            plugin
                .next(|record| matches!(record, Record::Attention(_, _)))
                .await?,
            Record::Attention("needs".to_owned(), None)
        );
        assert!(quiet(&mut plugin.records).await);

        // Arm again, then drop T3 Code: going offline disarms the blink too.
        chunk(
            &mut peer,
            "shell",
            snapshot(4, vec![plan_thread, waiting_thread]),
        )?;
        assert_eq!(
            plugin
                .next(|record| matches!(record, Record::Attention(_, _)))
                .await?,
            Record::Attention("needs".to_owned(), Some(needs_flash))
        );
        peer.close(None)?;
        drop(peer);
        assert_eq!(
            plugin
                .next(|record| matches!(record, Record::Attention(_, _)))
                .await?,
            Record::Attention("needs".to_owned(), None)
        );
        plugin.stop().await
    }

    fn report_latency(name: &str, mut samples: Vec<Duration>) {
        samples.sort();
        let count = samples.len();
        let percentile = |pct: usize| samples[(count * pct).div_ceil(100) - 1].as_micros();
        println!(
            "{name} (n={count}): p50={}us p99={}us max={}us",
            percentile(50),
            percentile(99),
            samples[count - 1].as_micros(),
        );
    }

    #[tokio::test]
    #[ignore = "manual latency measurement: cargo test --release -p baredeck-t3code --locked -- --ignored --nocapture latency"]
    async fn latency() -> Result<()> {
        use std::time::Instant;

        const PRESS_SAMPLES: usize = 500;
        const REPLY_SAMPLES: usize = 500;
        const SNAPSHOT_SAMPLES: usize = 20;

        let renderer = Renderer::new()?;
        let controls_fixture: Value =
            serde_json::from_str(include_str!("../tests/fixtures/controls.json"))?;
        let snapshot_fixture: Value =
            serde_json::from_str(include_str!("../tests/fixtures/snapshot.json"))?;

        // 1. press -> RPC: Event::Up on a Plan key to FakeT3 reading dispatchCommand.
        {
            let (directory, t3) = scratch("latency-press")?;
            let token_file = directory.join("token");
            write_token(&token_file, ISSUED, 0o600)?;
            let mut fake = FakeT3::start()?;
            let mut plugin = Plugin::start(&t3);
            plugin.tell(appear("plan", Key::Plan));
            plugin.tell(globals(&fake.origin, &token_file, None)?);

            let build_face = Record::Image(
                "plan".to_owned(),
                renderer.png_bytes(
                    &Face::Control(control_face(Icon::Build, "Build")),
                    Phase::Normal,
                )?,
            );
            let plan_face = Record::Image(
                "plan".to_owned(),
                renderer.png_bytes(
                    &Face::Control(ControlFace {
                        active: true,
                        ..control_face(Icon::Plan, "Plan")
                    }),
                    Phase::Normal,
                )?,
            );

            let mut peer = received(&mut fake.sockets).await?;
            peer.get_mut().set_nodelay(true)?;
            assert_eq!(read_json(&mut peer)?["tag"], "orchestration.subscribeShell");
            assert_eq!(read_json(&mut peer)?["tag"], "subscribeServerConfig");
            chunk(
                &mut peer,
                "shell",
                json!({ "kind": "snapshot", "snapshot": controls_fixture["snapshot"] }),
            )?;
            chunk(
                &mut peer,
                "config",
                json!({ "type": "snapshot", "config": controls_fixture["serverConfig"] }),
            )?;
            plugin.next(|record| *record == build_face).await?;

            let mut base_thread = controls_fixture["snapshot"]["threads"][0].clone();
            let (read_tx, mut read_rx) = unbounded_channel::<Result<Instant>>();
            let peer_thread = std::thread::spawn(move || -> Result<()> {
                for index in 0..PRESS_SAMPLES {
                    let expected_mode = if index % 2 == 0 { "plan" } else { "default" };
                    let request = read_json(&mut peer)?;
                    let read_at = Instant::now();
                    ensure!(
                        request["tag"] == "orchestration.dispatchCommand",
                        "expected dispatchCommand, got {request}"
                    );
                    ensure!(
                        request["payload"]["interactionMode"] == expected_mode,
                        "expected interactionMode {expected_mode}, got {request}"
                    );
                    let id = request["id"].as_str().context("request id")?;
                    let sequence = 11 + u64::try_from(index)?;
                    let exit = json!({
                        "_tag": "Exit",
                        "requestId": id,
                        "exit": { "_tag": "Success", "value": { "sequence": sequence } }
                    });
                    peer.send(Message::Text(exit.to_string().into()))?;
                    base_thread["interactionMode"] = json!(expected_mode);
                    chunk(
                        &mut peer,
                        "shell",
                        json!({
                            "kind": "thread.updated",
                            "sequence": sequence,
                            "location": "active",
                            "thread": base_thread,
                        }),
                    )?;
                    read_tx
                        .send(Ok(read_at))
                        .map_err(|_| anyhow::anyhow!("test stopped"))?;
                }
                peer.close(None)?;
                Ok(())
            });

            let mut samples = Vec::with_capacity(PRESS_SAMPLES);
            for index in 0..PRESS_SAMPLES {
                let expected_face = if index % 2 == 0 {
                    &plan_face
                } else {
                    &build_face
                };
                plugin.tell(Event::Down {
                    context: "plan".to_owned(),
                });
                tokio::task::yield_now().await;
                let sent_at = Instant::now();
                plugin.tell(Event::Up {
                    context: "plan".to_owned(),
                });
                let read_at = timeout(TIMEOUT, read_rx.recv())
                    .await?
                    .context("press peer thread stopped")??;
                samples.push(read_at.saturating_duration_since(sent_at));
                plugin.next(|record| record == expected_face).await?;
            }
            peer_thread.join().expect("press peer thread panicked")?;
            plugin.stop().await?;
            report_latency("press -> RPC", samples);
        }

        // 2. reply -> face: FakeT3 writing thread.updated to Recorder receiving new image.
        {
            let (directory, t3) = scratch("latency-reply")?;
            let token_file = directory.join("token");
            write_token(&token_file, ISSUED, 0o600)?;
            let mut fake = FakeT3::start()?;
            let mut plugin = Plugin::start(&t3);
            plugin.tell(appear("overview", Key::Overview));
            plugin.tell(globals(&fake.origin, &token_file, None)?);

            let idle_img = Record::Image(
                "overview".to_owned(),
                renderer.png_bytes(
                    &Face::Overview {
                        working: 0,
                        needs: 0,
                        done: 0,
                        failed: 0,
                    },
                    Phase::Normal,
                )?,
            );
            let working_img = Record::Image(
                "overview".to_owned(),
                renderer.png_bytes(
                    &Face::Overview {
                        working: 1,
                        needs: 0,
                        done: 0,
                        failed: 0,
                    },
                    Phase::Normal,
                )?,
            );

            let mut peer = received(&mut fake.sockets).await?;
            peer.get_mut().set_nodelay(true)?;
            assert_eq!(read_json(&mut peer)?["tag"], "orchestration.subscribeShell");
            assert_eq!(read_json(&mut peer)?["tag"], "subscribeServerConfig");
            let mut thread = json!({
                "id": "worker",
                "title": "Latency thread",
                "status": "completed",
                "lineage": {},
                "interactionMode": "default",
                "hasActionableProposedPlan": false,
                "latestRunId": "run",
                "activeRunId": "run",
                "updatedAt": "2026-12-03T10:10:00.000Z",
                "lastVisitedAt": "2026-12-03T10:10:00.000Z"
            });
            chunk(
                &mut peer,
                "shell",
                json!({
                    "kind": "snapshot",
                    "snapshot": { "snapshotSequence": 1, "threads": [thread] }
                }),
            )?;
            chunk(
                &mut peer,
                "config",
                json!({ "type": "snapshot", "config": {
                    "environment": { "environmentId": "test-environment" },
                    "providers": []
                }}),
            )?;
            plugin.next(|record| *record == idle_img).await?;

            let (go_tx, go_rx) = std::sync::mpsc::channel::<(u64, &'static str)>();
            let (wrote_tx, mut wrote_rx) = unbounded_channel::<Result<Instant>>();
            let (ack_tx, mut ack_rx) = unbounded_channel::<Result<()>>();
            let peer_thread = std::thread::spawn(move || -> Result<()> {
                while let Ok((sequence, status)) = go_rx.recv() {
                    thread["status"] = json!(status);
                    let frame = json!({
                        "_tag": "Chunk",
                        "requestId": "shell",
                        "values": [{
                            "kind": "thread.updated",
                            "sequence": sequence,
                            "location": "active",
                            "thread": thread,
                        }]
                    })
                    .to_string();
                    let wrote_at = Instant::now();
                    peer.send(Message::Text(frame.into()))?;
                    wrote_tx
                        .send(Ok(wrote_at))
                        .map_err(|_| anyhow::anyhow!("test stopped"))?;
                    ensure!(
                        read_json(&mut peer)? == json!({ "_tag": "Ack", "requestId": "shell" }),
                        "expected shell Ack"
                    );
                    ack_tx
                        .send(Ok(()))
                        .map_err(|_| anyhow::anyhow!("test stopped"))?;
                }
                peer.close(None)?;
                Ok(())
            });

            let mut samples = Vec::with_capacity(REPLY_SAMPLES);
            for index in 0..REPLY_SAMPLES {
                if index > 0 {
                    tokio::time::sleep(Duration::from_millis(150)).await;
                }
                let (status, expected) = if index % 2 == 0 {
                    ("running", &working_img)
                } else {
                    ("completed", &idle_img)
                };
                go_tx
                    .send((2 + u64::try_from(index)?, status))
                    .map_err(|_| anyhow::anyhow!("reply peer thread stopped"))?;
                plugin.next(|record| record == expected).await?;
                let received_at = Instant::now();
                let wrote_at = timeout(TIMEOUT, wrote_rx.recv())
                    .await?
                    .context("reply peer thread stopped")??;
                timeout(TIMEOUT, ack_rx.recv())
                    .await?
                    .context("reply peer thread stopped")??;
                samples.push(received_at.saturating_duration_since(wrote_at));
            }
            drop(go_tx);
            peer_thread.join().expect("reply peer thread panicked")?;
            plugin.stop().await?;
            report_latency("reply -> face", samples);
        }

        // 3. snapshot -> all faces: initial snapshot + config to all 14 live faces.
        {
            let (directory, t3) = scratch("latency-snapshot")?;
            let token_file = directory.join("token");
            write_token(&token_file, ISSUED, 0o600)?;
            let mut fake = FakeT3::start()?;
            let offline = renderer.png_bytes(&Face::Offline(Offline::Unknown), Phase::Normal)?;
            let deck = [
                ("working", Key::Count(Count::Working)),
                ("needs", Key::Count(Count::Needs)),
                ("plan-count", Key::Count(Count::Plan)),
                ("unseen", Key::Unseen),
                ("failed", Key::Count(Count::Failed)),
                ("overview", Key::Overview),
                ("urgent", Key::MostUrgent),
                ("new", Key::New),
                ("model", Key::Model),
                ("effort", Key::Effort),
                ("send", Key::Send(SendTemplate::Continue)),
                ("plan", Key::Plan),
                (
                    "weekly-codex",
                    Key::WeeklyLimit(Provider::Codex, Default::default()),
                ),
                (
                    "weekly-claude",
                    Key::WeeklyLimit(Provider::ClaudeAgent, Default::default()),
                ),
            ];
            let shell_frame = json!({
                "_tag": "Chunk",
                "requestId": "shell",
                "values": [{ "kind": "snapshot", "snapshot": snapshot_fixture["snapshot"] }]
            })
            .to_string();
            let config_frame = json!({
                "_tag": "Chunk",
                "requestId": "config",
                "values": [{ "type": "snapshot", "config": snapshot_fixture["serverConfig"] }]
            })
            .to_string();

            let mut samples = Vec::with_capacity(SNAPSHOT_SAMPLES);
            for _ in 0..SNAPSHOT_SAMPLES {
                let mut plugin = Plugin::start(&t3);
                for (context, key) in deck {
                    plugin.tell(appear(context, key));
                }
                plugin.tell(globals(&fake.origin, &token_file, None)?);

                assert_eq!(received(&mut fake.tickets).await?, ISSUED);
                let mut peer = received(&mut fake.sockets).await?;

                // Drain every key's initial OFFLINE face before writing the snapshot.
                let mut pending_offline: std::collections::BTreeSet<&str> =
                    deck.iter().map(|(c, _)| *c).collect();
                timeout(TIMEOUT, async {
                    while !pending_offline.is_empty() {
                        let record = plugin.records.recv().await.context("the plugin stopped")?;
                        if let Record::Image(context, png) = record
                            && png == offline
                        {
                            pending_offline.remove(context.as_str());
                        }
                    }
                    Ok::<(), anyhow::Error>(())
                })
                .await??;

                let (wrote_tx, mut wrote_rx) = unbounded_channel::<Result<Instant>>();
                let shell_msg = shell_frame.clone();
                let config_msg = config_frame.clone();
                let peer_thread = std::thread::spawn(move || -> Result<()> {
                    peer.get_mut().set_nodelay(true)?;
                    ensure!(read_json(&mut peer)?["tag"] == "orchestration.subscribeShell");
                    ensure!(read_json(&mut peer)?["tag"] == "subscribeServerConfig");
                    let wrote_at = Instant::now();
                    peer.send(Message::Text(shell_msg.into()))?;
                    peer.send(Message::Text(config_msg.into()))?;
                    wrote_tx
                        .send(Ok(wrote_at))
                        .map_err(|_| anyhow::anyhow!("test stopped"))?;
                    let mut acks = 0;
                    while acks < 2 {
                        let frame = read_json(&mut peer)?;
                        if frame["_tag"] == "Ack" {
                            acks += 1;
                        }
                    }
                    Ok(())
                });

                let mut remaining: std::collections::BTreeSet<&str> =
                    deck.iter().map(|(c, _)| *c).collect();
                timeout(TIMEOUT, async {
                    while !remaining.is_empty() {
                        let record = plugin.records.recv().await.context("the plugin stopped")?;
                        if let Record::Image(context, png) = record
                            && png != offline
                        {
                            remaining.remove(context.as_str());
                        }
                    }
                    Ok::<(), anyhow::Error>(())
                })
                .await??;
                let done_at = Instant::now();
                let wrote_at = timeout(TIMEOUT, wrote_rx.recv())
                    .await?
                    .context("snapshot peer thread stopped")??;
                samples.push(done_at.saturating_duration_since(wrote_at));
                peer_thread.join().expect("snapshot peer thread panicked")?;
                plugin.stop().await?;
            }
            report_latency("snapshot -> all faces", samples);
        }

        Ok(())
    }
}
