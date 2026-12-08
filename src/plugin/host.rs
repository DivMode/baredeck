//! Runs the plugins that a deck's keys use (ADR 0006 decisions 2, 3 and 11).
//!
//! The host is a task on the deck's runtime, started only while the deck has
//! a key whose plugin can run; until then there is no socket, process or
//! timer. It listens on a loopback port and starts each plugin with
//! OpenAction's arguments. A connection that carries an `Origin` header (a
//! web page) is refused, and only a plugin BareDeck has just started can
//! register, once. A plugin that stops is started again after 1 s, 2 s, and
//! so on up to 30 s; one whose keys have all gone is told so and stopped.
//! One whose program a lookup finds replaced, as an update replaces it, is
//! stopped, and the new program started at once; so is one whose Restart is
//! pressed in the window.
//!
//! What plugins show reaches the deck through `faces`, at most 10 times a
//! second for a key and 30 key faces a second for the deck. Faster updates
//! are coalesced, the newest face wins, and waiting keys are served in turn.
//! Which plugins run, and each one's process ID for the window, reach it
//! through `in_use`, only when one starts, connects or stops.
//! The host sleeps while nothing changes: it wakes only for a message, a
//! press, a process that exits, or a deadline it set itself.

use std::{
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    fs::{self, File, OpenOptions},
    net::Ipv4Addr,
    path::PathBuf,
    process::Stdio,
    sync::Arc,
    time::Duration,
};

use anyhow::{Context, Result, anyhow};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Map, Value};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::{mpsc, oneshot, watch},
    time::{self, Instant},
};
use tokio_tungstenite::tungstenite::{
    Error as WsError, Message,
    handshake::server::{ErrorResponse, Request, Response},
    http::StatusCode,
    protocol::WebSocketConfig,
};

use super::{
    Action, Condition, Image, InUse, Plugin, protocol,
    store::{Saved, Store},
};
use crate::{
    config::KEYS,
    device::Press,
    state::{Alert, PluginFace, PluginNote, Shown},
};

/// What each key's plugin shows; `None` for keys with no running plugin.
pub type Faces = [Option<PluginFace>; KEYS];

/// The largest message BareDeck takes from a plugin.
const MAX_MESSAGE: usize = 4 * 1024 * 1024;
/// How long a started plugin has to connect and register.
const REGISTER_WITHIN: Duration = Duration::from_secs(30);
/// The first pause before a stopped plugin is started again; it doubles each
/// time, up to `LONGEST_PAUSE`.
const FIRST_PAUSE: Duration = Duration::from_secs(1);
const LONGEST_PAUSE: Duration = Duration::from_secs(30);
/// A plugin that ran this long before it stopped starts again after
/// `FIRST_PAUSE`.
const STEADY: Duration = Duration::from_secs(30);
/// How long `showAlert` and `showOk` show.
const ALERT: Duration = Duration::from_millis(1500);
/// At most 10 faces a second for one key, and 30 for the whole deck.
const KEY_INTERVAL: Duration = Duration::from_millis(100);
const DECK_FACES: usize = 30;
const SECOND: Duration = Duration::from_secs(1);
/// How long the host waits after the system refuses a connection.
const ACCEPT_AGAIN: Duration = Duration::from_millis(100);
/// A plugin's log keeps earlier runs, so the reason it crashed survives its
/// restart, until it passes this size and starts over.
const LOG_LIMIT: u64 = 1024 * 1024;

/// A plugin key whose plugin can run.
#[derive(Clone)]
pub struct Slot {
    pub action: String,
    /// The settings deck.toml gives the key.
    pub settings: Map<String, Value>,
    pub plugin: Arc<Plugin>,
    pub info: Arc<Action>,
}

/// Starts a plugin's program, given the port and the `-info` argument.
pub type Launcher = Arc<dyn Fn(&Plugin, u16, &str) -> Result<Process> + Send + Sync>;

/// A plugin's running program.
pub struct Process {
    /// Resolves once the program has exited.
    pub exited: oneshot::Receiver<()>,
    /// Sent or dropped: the program is to stop.
    pub stop: oneshot::Sender<()>,
    /// Its process ID, when the system gave one.
    pub pid: Option<u32>,
}

/// The running plugin host. Dropping it tells every plugin its keys have
/// gone and stops them.
pub struct Host {
    orders: mpsc::UnboundedSender<Order>,
    pub faces: watch::Receiver<Faces>,
    /// The plugins the host runs and what each is doing, by UUID. It
    /// changes only when one starts, connects or stops.
    pub in_use: watch::Receiver<Vec<InUse>>,
}

enum Order {
    Show {
        slots: Box<[Option<Slot>; KEYS]>,
        globals: BTreeMap<String, Map<String, Value>>,
        deck: String,
    },
    Press {
        index: usize,
        press: Press,
    },
    /// The window's Restart for plugin `uuid`.
    Restart {
        uuid: String,
    },
}

impl Host {
    pub fn start(store: Store) -> Self {
        Self::with_launcher(Arc::new(launch), store)
    }

    pub fn with_launcher(launcher: Launcher, store: Store) -> Self {
        let (orders, received) = mpsc::unbounded_channel();
        let (publish, faces) = watch::channel(Faces::default());
        let (list, in_use) = watch::channel(Vec::new());
        tokio::spawn(async move {
            if let Err(error) = run(received, publish, list, launcher, store).await {
                eprintln!("The plugin host stopped: {error:#}");
            }
        });
        Self {
            orders,
            faces,
            in_use,
        }
    }

    /// Runs the plugins `slots` need, with `globals` from deck.toml's
    /// `[plugins."<uuid>"]` tables, for the keys of the deck file `deck`.
    pub fn show(
        &self,
        slots: [Option<Slot>; KEYS],
        globals: BTreeMap<String, Map<String, Value>>,
        deck: &std::path::Path,
    ) {
        #[expect(
            clippy::let_underscore_must_use,
            reason = "the send fails only once the host task has stopped, which it reported then"
        )]
        let _ = self.orders.send(Order::Show {
            slots: Box::new(slots),
            globals,
            deck: deck.to_string_lossy().into_owned(),
        });
    }

    pub fn press(&self, index: usize, press: Press) {
        #[expect(
            clippy::let_underscore_must_use,
            reason = "the send fails only once the host task has stopped, which it reported then"
        )]
        let _ = self.orders.send(Order::Press { index, press });
    }

    /// Stops plugin `uuid` and starts it again at once, without the pause
    /// after a stop. A plugin the host does not run is left alone.
    pub fn restart(&self, uuid: &str) {
        #[expect(
            clippy::let_underscore_must_use,
            reason = "the send fails only once the host task has stopped, which it reported then"
        )]
        let _ = self.orders.send(Order::Restart {
            uuid: uuid.to_owned(),
        });
    }
}

async fn run(
    mut orders: mpsc::UnboundedReceiver<Order>,
    publish: watch::Sender<Faces>,
    list: watch::Sender<Vec<InUse>>,
    launcher: Launcher,
    store: Store,
) -> Result<()> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .context("open the plugin socket")?;
    let port = listener.local_addr()?.port();
    let (events, mut received) = mpsc::unbounded_channel();
    let mut host = State::new(port, launcher, store, events);
    loop {
        let wake = host.deadline();
        tokio::select! {
            order = orders.recv() => match order {
                Some(Order::Show { slots, globals, deck }) => {
                    host.deck = deck;
                    host.show(*slots, globals, Instant::now());
                }
                Some(Order::Press { index, press }) => host.press(index, press),
                Some(Order::Restart { uuid }) => {
                    host.restart(&uuid, "was restarted from the window", Instant::now());
                }
                None => break,
            },
            accepted = listener.accept() => match accepted {
                Ok((stream, _)) => {
                    tokio::spawn(connection(stream, host.events.clone()));
                }
                // Out of file descriptors, say: accepting again at once
                // would fail at once, spinning on the deck's thread.
                Err(_) => time::sleep(ACCEPT_AGAIN).await,
            },
            Some(event) = received.recv() => host.handle(event, Instant::now()),
            () = sleep(wake) => host.tick(Instant::now()),
        }
        if host.flush(Instant::now()) {
            publish.send_replace(host.limiter.published.clone());
        }
        list.send_if_modified(|listed| {
            let now = host.in_use();
            let changed = *listed != now;
            if changed {
                *listed = now;
            }
            changed
        });
    }
    // Every key has gone: each plugin hears so before it is stopped.
    host.show(Default::default(), BTreeMap::new(), Instant::now());
    Ok(())
}

async fn sleep(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

/// What the host's other tasks tell it.
enum Event {
    /// A connection asks to register as plugin `uuid`. The host answers on
    /// `accepted` with the connection's number, or drops it to refuse.
    Register {
        uuid: String,
        outbox: mpsc::UnboundedSender<String>,
        accepted: oneshot::Sender<u64>,
    },
    Message {
        uuid: String,
        connection: u64,
        text: String,
    },
    Closed {
        uuid: String,
        connection: u64,
    },
    /// A plugin's saved settings, read just before its program starts, so
    /// they are in before it can register.
    Loaded {
        uuid: String,
        run: u64,
        saved: Saved,
    },
    Launched {
        uuid: String,
        run: u64,
        result: Result<Process, String>,
    },
    Exited {
        uuid: String,
        run: u64,
    },
    /// A `setImage` image, read or parsed off the deck's loop (`Load`);
    /// `None` when its file could not be read.
    ImageReady {
        uuid: String,
        context: String,
        number: u64,
        run: u64,
        /// The file it came from, if any, for the log.
        file: Option<String>,
        image: Option<Image>,
    },
}

/// A `setImage` image to make off the deck's loop: a file to read, or bytes
/// that are not a raster image, to parse as SVG.
struct Load {
    source: protocol::ImageSource,
    /// The `setImage`'s number: it sets the states it is still the newest
    /// `setImage` for.
    number: u64,
    /// The plugin's run that asked; an image for an earlier run is dropped.
    run: u64,
}

/// A plugin's WebSocket: the handshake, which refuses browsers, the
/// registration, then messages both ways until either side closes it.
async fn connection(stream: TcpStream, events: mpsc::UnboundedSender<Event>) {
    let config = WebSocketConfig::default()
        .max_message_size(Some(MAX_MESSAGE))
        .max_frame_size(Some(MAX_MESSAGE));
    // Browsers always send Origin; native clients such as the openaction
    // crate do not.
    let refuse_web_pages = |request: &Request, response: Response| {
        if request.headers().contains_key("origin") {
            let mut refusal = ErrorResponse::new(Some("BareDeck refuses web pages".to_owned()));
            *refusal.status_mut() = StatusCode::FORBIDDEN;
            return Err(refusal);
        }
        Ok(response)
    };
    let handshake =
        tokio_tungstenite::accept_hdr_async_with_config(stream, refuse_web_pages, Some(config));
    let Ok(Ok(socket)) = time::timeout(REGISTER_WITHIN, handshake).await else {
        return;
    };
    let (mut write, mut read) = socket.split();
    let Ok(Some(Ok(Message::Text(text)))) = time::timeout(REGISTER_WITHIN, read.next()).await
    else {
        return;
    };
    let Ok(registration) = serde_json::from_str::<protocol::Registration>(&text) else {
        return;
    };
    if registration.event != "registerPlugin" {
        return;
    }
    let uuid = registration.uuid;
    let (outbox, mut outgoing) = mpsc::unbounded_channel::<String>();
    let (accept, accepted) = oneshot::channel();
    let register = Event::Register {
        uuid: uuid.clone(),
        outbox,
        accepted: accept,
    };
    if events.send(register).is_err() {
        return;
    }
    let Ok(connection) = accepted.await else {
        return;
    };
    loop {
        tokio::select! {
            message = read.next() => match message {
                Some(Ok(Message::Text(text))) => {
                    let message = Event::Message { uuid: uuid.clone(), connection, text: text.to_string() };
                    if events.send(message).is_err() {
                        return;
                    }
                }
                Some(Ok(Message::Close(_))) | None => break,
                Some(Ok(_)) => {}
                Some(Err(WsError::Capacity(_))) => {
                    eprintln!("The plugin {uuid} sent a message over 4 MB, so BareDeck closed its connection.");
                    break;
                }
                Some(Err(_)) => break,
            },
            outgoing = outgoing.recv() => match outgoing {
                Some(text) => {
                    if write.send(Message::text(text)).await.is_err() {
                        break;
                    }
                }
                None => {
                    #[expect(
                        clippy::let_underscore_must_use,
                        reason = "the host has dropped this connection, which ends here whether or not the close frame goes out"
                    )]
                    let _ = write.close().await;
                    break;
                }
            },
        }
    }
    #[expect(
        clippy::let_underscore_must_use,
        reason = "the send fails only once the host has stopped, and then nothing waits for the plugin"
    )]
    let _ = events.send(Event::Closed { uuid, connection });
}

/// One plugin key while its plugin is wanted.
struct Instance {
    slot: Slot,
    context: String,
    /// The state shown, an index into the action's states.
    state: usize,
    /// What the plugin set for each state; `None` shows the manifest's.
    titles: Vec<Option<String>>,
    images: Vec<Option<Image>>,
    /// For each state, the number of the newest `setImage` for it, so an
    /// image made after a newer `setImage` is dropped.
    asked: Vec<Option<u64>>,
    /// The number of the image being made off the loop. Images are made one
    /// at a time, so a read stuck on a stalled volume (ADR 0004) holds one
    /// thread and a flood of SVGs one parse.
    loading: Option<u64>,
    /// The images waiting their turn: only those still the newest for some
    /// state or for the blink, so at most one per state and one for the blink.
    queued: VecDeque<Load>,
    /// What the plugin stored with `setSettings`.
    written: Map<String, Value>,
    alert: Option<(Alert, Instant)>,
    /// Whether the plugin asked the key to blink (`setAttention`).
    attention: bool,
    /// The image the blink alternates with, from `setAttention`; `None`
    /// flashes amber.
    flash: Option<Image>,
    /// The number of the `setAttention` whose image is being made, as
    /// `asked` is for `setImage`, so an older one is dropped when done.
    flash_asked: Option<u64>,
    /// Whether the plugin was sent keyDown and not yet keyUp.
    pressed: bool,
}

impl Instance {
    fn new(index: usize, slot: Slot, saved: Option<&Saved>, deck: &str) -> Self {
        let states = slot.info.states.len();
        let context = format!("{index}.{}", slot.action);
        Self {
            written: saved
                .map(|saved| stored(saved, deck, &context))
                .unwrap_or_default(),
            context,
            slot,
            state: 0,
            titles: vec![None; states],
            images: vec![None; states],
            asked: vec![None; states],
            loading: None,
            queued: VecDeque::new(),
            alert: None,
            attention: false,
            flash: None,
            flash_asked: None,
            pressed: false,
        }
    }

    /// The settings the plugin is given: what it stored, with deck.toml's
    /// over them.
    fn settings(&self) -> Map<String, Value> {
        let mut settings = self.written.clone();
        settings.extend(self.slot.settings.clone());
        settings
    }

    fn event(&self, event: &str, index: usize) -> String {
        protocol::key_event(
            event,
            &self.slot.action,
            &self.context,
            index,
            self.state,
            &self.settings(),
        )
    }

    fn shown(&self) -> Shown {
        let state = &self.slot.info.states[self.state];
        Shown {
            image: self.images[self.state]
                .clone()
                .or_else(|| state.image.clone()),
            title: self.titles[self.state]
                .clone()
                .or_else(|| state.title.clone())
                .filter(|_| state.show_title),
            alert: self.alert.map(|(alert, _)| alert),
            attention: self.attention,
            flash: self.flash.clone(),
        }
    }

    /// Drops the waiting images no longer the newest asked for a state or
    /// for the blink.
    fn drop_unwanted(&mut self) {
        let (asked, flash) = (&self.asked, self.flash_asked);
        self.queued
            .retain(|queued| asked.contains(&Some(queued.number)) || flash == Some(queued.number));
    }

    /// Makes `load`'s image off the deck's loop, now or once the image being
    /// made is done. Call it after `asked` or `flash_asked` names `load`.
    fn load(&mut self, events: &mpsc::UnboundedSender<Event>, load: Load) {
        self.drop_unwanted();
        if self.loading.is_some() {
            self.queued.push_back(load);
        } else {
            self.start(events, load);
        }
    }

    /// The image being made is done: makes the next one still wanted.
    fn loaded(&mut self, events: &mpsc::UnboundedSender<Event>) {
        self.loading = None;
        self.drop_unwanted();
        if let Some(next) = self.queued.pop_front() {
            self.start(events, next);
        }
    }

    fn start(&mut self, events: &mpsc::UnboundedSender<Event>, load: Load) {
        self.loading = Some(load.number);
        let (events, uuid, context, folder) = (
            events.clone(),
            self.slot.plugin.uuid.clone(),
            self.context.clone(),
            self.slot.plugin.folder.clone(),
        );
        tokio::task::spawn_blocking(move || {
            let Load {
                source,
                number,
                run,
            } = load;
            let (file, image) = match source {
                protocol::ImageSource::File(path) => {
                    let image = super::read_image(&folder, &path);
                    (Some(path), image)
                }
                protocol::ImageSource::Bytes(bytes) => (None, Some(Image::parse(bytes))),
            };
            #[expect(
                clippy::let_underscore_must_use,
                reason = "the send fails only once the host has stopped, and then no key shows the image"
            )]
            let _ = events.send(Event::ImageReady {
                uuid,
                context,
                number,
                run,
                file,
                image,
            });
        });
    }
}

/// One plugin's program, while a key uses it.
struct Running {
    plugin: Arc<Plugin>,
    /// The number of the current start; events from earlier ones are stale.
    run: u64,
    phase: Phase,
    /// Stops since it last ran steadily.
    failures: u32,
    stop: Option<oneshot::Sender<()>>,
    /// The process of the current start, from its launch until it stops.
    pid: Option<u32>,
    /// What the plugin stored, for every deck; empty until read.
    saved: Saved,
}

enum Phase {
    /// Started, and not registered yet.
    Starting { since: Instant },
    Connected {
        connection: u64,
        outbox: mpsc::UnboundedSender<String>,
        since: Instant,
    },
    /// Stopped; started again at `until`.
    Paused { until: Instant },
}

struct State {
    port: u16,
    launcher: Launcher,
    store: Store,
    /// The deck file whose keys these are.
    deck: String,
    events: mpsc::UnboundedSender<Event>,
    keys: [Option<Instance>; KEYS],
    plugins: HashMap<String, Running>,
    /// Plugins whose start, which reads files and can block for as long as
    /// a stalled volume does (ADR 0004), has not returned. Each is started
    /// again only once it has, so a stuck start holds one thread. Also the
    /// plugins with a copy `retiring`.
    starting: HashSet<String>,
    /// Copies told to stop before they registered, by plugin, with their
    /// run. Such a copy may still register before it goes, and would pass
    /// for the copy started next, so its plugin stays in `starting` until it
    /// has exited.
    retiring: HashMap<String, u64>,
    globals: BTreeMap<String, Map<String, Value>>,
    next: u64,
    limiter: Limiter,
    /// What has been logged once and need not be again.
    logged: HashSet<String>,
}

impl State {
    fn new(
        port: u16,
        launcher: Launcher,
        store: Store,
        events: mpsc::UnboundedSender<Event>,
    ) -> Self {
        Self {
            port,
            launcher,
            store,
            deck: String::new(),
            events,
            keys: Default::default(),
            plugins: HashMap::new(),
            starting: HashSet::new(),
            retiring: HashMap::new(),
            globals: BTreeMap::new(),
            next: 0,
            limiter: Limiter::default(),
            logged: HashSet::new(),
        }
    }

    fn number(&mut self) -> u64 {
        self.next += 1;
        self.next
    }

    fn log_once(&mut self, message: String) {
        if self.logged.insert(message.clone()) {
            eprintln!("{message}");
        }
    }

    /// Sends `text` to plugin `uuid` if it is connected.
    fn send(&self, uuid: &str, text: String) {
        if let Some(Running {
            phase: Phase::Connected { outbox, .. },
            ..
        }) = self.plugins.get(uuid)
        {
            #[expect(
                clippy::let_underscore_must_use,
                reason = "the send fails only when the connection has ended, and the host hears that as Event::Closed and stops the plugin"
            )]
            let _ = outbox.send(text);
        }
    }

    fn globals(&self, uuid: &str) -> Map<String, Value> {
        let mut globals = self
            .plugins
            .get(uuid)
            .map(|running| running.saved.global.clone())
            .unwrap_or_default();
        if let Some(chosen) = self.globals.get(uuid) {
            globals.extend(chosen.clone());
        }
        globals
    }

    fn show(
        &mut self,
        mut slots: [Option<Slot>; KEYS],
        globals: BTreeMap<String, Map<String, Value>>,
        now: Instant,
    ) {
        let before: BTreeMap<String, Map<String, Value>> = self
            .plugins
            .keys()
            .map(|uuid| (uuid.clone(), self.globals(uuid)))
            .collect();
        self.globals = globals;
        for (index, slot) in slots.iter_mut().enumerate() {
            let mut next = slot.take();
            if let Some(instance) = self.keys[index].as_mut()
                && let Some(next) = next.take_if(|new| {
                    instance.slot.action == new.action
                        && instance.slot.plugin.uuid == new.plugin.uuid
                })
            {
                let settings_changed = instance.slot.settings != next.settings;
                if instance.slot.info.states.len() != next.info.states.len() {
                    instance.state = 0;
                    instance.titles = vec![None; next.info.states.len()];
                    instance.images = vec![None; next.info.states.len()];
                    instance.asked = vec![None; next.info.states.len()];
                }
                instance.slot = next;
                if settings_changed {
                    let text = instance.event("didReceiveSettings", index);
                    let uuid = instance.slot.plugin.uuid.clone();
                    self.send(&uuid, text);
                }
                continue;
            }
            if let Some(old) = self.keys[index].take() {
                if old.pressed {
                    self.send(&old.slot.plugin.uuid, old.event("keyUp", index));
                }
                self.send(&old.slot.plugin.uuid, old.event("willDisappear", index));
            }
            if let Some(next) = next {
                let saved = self
                    .plugins
                    .get(&next.plugin.uuid)
                    .map(|running| &running.saved);
                let instance = Instance::new(index, next, saved, &self.deck);
                self.send(
                    &instance.slot.plugin.uuid,
                    instance.event("willAppear", index),
                );
                let troubles: Vec<String> = instance
                    .slot
                    .info
                    .states
                    .iter()
                    .filter_map(|state| state.image.as_ref()?.trouble())
                    .map(|reason| {
                        format!(
                            "The plugin {} has a manifest image for {} that BareDeck can't \
                             draw: {reason}.",
                            instance.slot.plugin.uuid, instance.slot.action
                        )
                    })
                    .collect();
                for message in troubles {
                    self.log_once(message);
                }
                self.keys[index] = Some(instance);
            }
        }
        // Start the plugins now wanted, with the newest manifest; stop the
        // ones no key uses.
        let mut wanted: HashMap<String, Arc<Plugin>> = HashMap::new();
        for instance in self.keys.iter().flatten() {
            wanted.insert(
                instance.slot.plugin.uuid.clone(),
                Arc::clone(&instance.slot.plugin),
            );
        }
        self.plugins.retain(|uuid, running| {
            let keep = wanted.contains_key(uuid);
            if !keep && let Some(stop) = running.stop.take() {
                // A copy started and not yet registered: a new one starts
                // once it has gone.
                if matches!(running.phase, Phase::Starting { .. }) {
                    self.retiring.insert(uuid.clone(), running.run);
                    self.starting.insert(uuid.clone());
                }
                #[expect(
                    clippy::let_underscore_must_use,
                    reason = "the send fails only when the program has already exited"
                )]
                let _ = stop.send(());
            }
            keep
        });
        for (uuid, plugin) in wanted {
            match self.plugins.get_mut(&uuid) {
                Some(running) => {
                    let replaced = replaced(&running.plugin, &plugin);
                    running.plugin = plugin;
                    if replaced {
                        self.restart(&uuid, "was replaced on disk", now);
                    }
                }
                None => {
                    self.plugins.insert(
                        uuid.clone(),
                        Running {
                            plugin,
                            run: 0,
                            phase: Phase::Paused { until: now },
                            failures: 0,
                            stop: None,
                            pid: None,
                            saved: Saved::default(),
                        },
                    );
                    self.launch(&uuid, now);
                }
            }
        }
        for (uuid, globals) in before {
            if self.plugins.contains_key(&uuid) && self.globals(&uuid) != globals {
                self.send(&uuid, protocol::global_settings(&self.globals(&uuid)));
            }
        }
        let uuids: Vec<String> = self.plugins.keys().cloned().collect();
        for uuid in uuids {
            self.tell_overridden(&uuid);
        }
    }

    /// Says, once, each field plugin `uuid` saved that deck.toml sets.
    fn tell_overridden(&mut self, uuid: &str) {
        let mut told = Vec::new();
        for (index, instance) in self.keys.iter().enumerate() {
            if let Some(instance) = instance
                && instance.slot.plugin.uuid == uuid
                && let Some(field) = overridden(&instance.written, &instance.slot.settings)
            {
                told.push(format!(
                    "The plugin {uuid} saved `{field}` for key {index}, but deck.toml sets it for \
                     that key, so deck.toml's value is the one used."
                ));
            }
        }
        if let (Some(running), Some(chosen)) = (self.plugins.get(uuid), self.globals.get(uuid))
            && let Some(field) = overridden(&running.saved.global, chosen)
        {
            told.push(format!(
                "The plugin {uuid} saved the global setting `{field}`, but deck.toml sets it in \
                 [plugins.\"{uuid}\"], so deck.toml's value is the one used."
            ));
        }
        for message in told {
            self.log_once(message);
        }
    }

    fn launch(&mut self, uuid: &str, now: Instant) {
        // Its last start has not returned: it is started once that has.
        if self.starting.contains(uuid) {
            return;
        }
        let run = self.number();
        let Some(running) = self.plugins.get_mut(uuid) else {
            return;
        };
        running.run = run;
        running.phase = Phase::Starting { since: now };
        let plugin = Arc::clone(&running.plugin);
        let launcher = Arc::clone(&self.launcher);
        let store = self.store.clone();
        let events = self.events.clone();
        let port = self.port;
        let uuid = uuid.to_owned();
        self.starting.insert(uuid.clone());
        // Reading the saved settings and starting a program read files, which
        // can block.
        tokio::task::spawn_blocking(move || {
            let saved = store.load(&uuid);
            let loaded = Event::Loaded {
                uuid: uuid.clone(),
                run,
                saved,
            };
            #[expect(
                clippy::let_underscore_must_use,
                reason = "the send fails only once the host has stopped, and then no plugin needs its settings"
            )]
            let _ = events.send(loaded);
            let info = protocol::info(&plugin.uuid, &plugin.version);
            let result = launcher(&plugin, port, &info).map_err(|error| format!("{error:#}"));
            #[expect(
                clippy::let_underscore_must_use,
                reason = "the send fails only once the host has stopped; dropping the result drops its stop sender, which stops the program"
            )]
            let _ = events.send(Event::Launched { uuid, run, result });
        });
    }

    /// Sends `Event::Exited` for run `run` of plugin `uuid` once its program
    /// has exited.
    fn watch(&self, uuid: String, run: u64, exited: oneshot::Receiver<()>) {
        let events = self.events.clone();
        tokio::spawn(async move {
            #[expect(
                clippy::let_underscore_must_use,
                reason = "an error means the watcher ended without a send; either way the program is gone"
            )]
            let _ = exited.await;
            #[expect(
                clippy::let_underscore_must_use,
                reason = "the send fails only once the host has stopped, and then nothing waits for the plugin"
            )]
            let _ = events.send(Event::Exited { uuid, run });
        });
    }

    /// Plugin `uuid` stopped or must stop: it is started again after a
    /// pause that doubles with each stop in a row.
    fn down(&mut self, uuid: &str, why: &str, now: Instant) {
        let run = self.number();
        let Some(running) = self.plugins.get_mut(uuid) else {
            return;
        };
        if let Some(stop) = running.stop.take() {
            #[expect(
                clippy::let_underscore_must_use,
                reason = "the send fails only when the program has already exited"
            )]
            let _ = stop.send(());
        }
        // Its ID may soon belong to another process.
        running.pid = None;
        let steady = matches!(running.phase, Phase::Connected { since, .. } if now.duration_since(since) >= STEADY);
        running.failures = if steady { 1 } else { running.failures + 1 };
        let pause = FIRST_PAUSE
            .saturating_mul(1 << running.failures.saturating_sub(1).min(5))
            .min(LONGEST_PAUSE);
        running.run = run;
        running.phase = Phase::Paused { until: now + pause };
        eprintln!(
            "The plugin {} stopped ({why}); BareDeck starts it again in {} s.",
            running.plugin.name,
            pause.as_secs()
        );
        self.forget_run(uuid);
    }

    /// Stops plugin `uuid`, running, starting or paused, and starts it again
    /// at once with no pause to come: its program was replaced on disk, as an
    /// update replaces it, or the window's Restart was pressed. `why` says
    /// which, for the log.
    fn restart(&mut self, uuid: &str, why: &str, now: Instant) {
        let run = self.number();
        let Some(running) = self.plugins.get_mut(uuid) else {
            return;
        };
        // A copy started and not yet registered: the new one starts once it
        // has gone.
        if matches!(running.phase, Phase::Starting { .. }) && running.stop.is_some() {
            self.retiring.insert(uuid.to_owned(), running.run);
            self.starting.insert(uuid.to_owned());
        }
        if let Some(stop) = running.stop.take() {
            #[expect(
                clippy::let_underscore_must_use,
                reason = "the send fails only when the program has already exited"
            )]
            let _ = stop.send(());
        }
        running.pid = None;
        running.failures = 0;
        // Events of the old copy's run are stale from now on. A start still
        // under way is stopped once it returns, and this one launched then.
        running.run = run;
        running.phase = Phase::Paused { until: now };
        eprintln!(
            "The plugin {} {why}; BareDeck starts version {}.",
            running.plugin.name, running.plugin.version
        );
        self.forget_run(uuid);
        self.launch(uuid, now);
    }

    /// What plugin `uuid`'s keys had from the run that stopped.
    fn forget_run(&mut self, uuid: &str) {
        for instance in self.keys.iter_mut().flatten() {
            if instance.slot.plugin.uuid == uuid {
                instance.pressed = false;
                instance.attention = false;
                instance.flash = None;
                instance.flash_asked = None;
                // Images the stopped run sent but are not yet being made
                // are never made; one being made is dropped when done.
                instance.queued.clear();
            }
        }
    }

    fn handle(&mut self, event: Event, now: Instant) {
        match event {
            Event::Register {
                uuid,
                outbox,
                accepted,
            } => {
                let connection = self.number();
                let Some(running) = self.plugins.get_mut(&uuid) else {
                    eprintln!("Refused a plugin connection for {uuid}: no key uses it.");
                    return;
                };
                if !matches!(running.phase, Phase::Starting { .. }) {
                    eprintln!(
                        "Refused a plugin connection for {uuid}: BareDeck did not just start it."
                    );
                    return;
                }
                if accepted.send(connection).is_err() {
                    return;
                }
                running.phase = Phase::Connected {
                    connection,
                    outbox,
                    since: now,
                };
                self.send(&uuid, protocol::device_did_connect());
                for (index, instance) in self.keys.iter().enumerate() {
                    if let Some(instance) = instance
                        && instance.slot.plugin.uuid == uuid
                    {
                        self.send(&uuid, instance.event("willAppear", index));
                    }
                }
            }
            Event::Message {
                uuid,
                connection,
                text,
            } => {
                let current = matches!(
                    self.plugins.get(&uuid),
                    Some(Running { phase: Phase::Connected { connection: open, .. }, .. }) if *open == connection
                );
                if current {
                    self.command(&uuid, &text, now);
                }
            }
            Event::Closed { uuid, connection } => {
                let current = matches!(
                    self.plugins.get(&uuid),
                    Some(Running { phase: Phase::Connected { connection: open, .. }, .. }) if *open == connection
                );
                if current {
                    self.down(&uuid, "its connection closed", now);
                }
            }
            Event::Loaded { uuid, run, saved } => {
                let Some(running) = self
                    .plugins
                    .get_mut(&uuid)
                    .filter(|running| running.run == run)
                else {
                    return;
                };
                for instance in self.keys.iter_mut().flatten() {
                    if instance.slot.plugin.uuid == uuid {
                        instance.written = stored(&saved, &self.deck, &instance.context);
                    }
                }
                running.saved = saved;
                self.tell_overridden(&uuid);
            }
            Event::Launched { uuid, run, result } => {
                self.starting.remove(&uuid);
                let Some(running) = self
                    .plugins
                    .get_mut(&uuid)
                    .filter(|running| running.run == run)
                else {
                    // Its keys went, or it was restarted, while it started.
                    // Stopped before it registered, it is retiring.
                    if let Ok(process) = result {
                        #[expect(
                            clippy::let_underscore_must_use,
                            reason = "the send fails only when the program has already exited"
                        )]
                        let _ = process.stop.send(());
                        self.retiring.insert(uuid.clone(), run);
                        self.starting.insert(uuid.clone());
                        self.watch(uuid, run, process.exited);
                    }
                    return;
                };
                match result {
                    Ok(Process { exited, stop, pid }) => {
                        running.stop = Some(stop);
                        running.pid = pid;
                        self.watch(uuid, run, exited);
                    }
                    Err(reason) => self.down(&uuid, &format!("it could not start: {reason}"), now),
                }
            }
            Event::Exited { uuid, run } => {
                if self.retiring.get(&uuid) == Some(&run) {
                    // Gone without a stop counted: the next copy may start.
                    self.retiring.remove(&uuid);
                    self.starting.remove(&uuid);
                } else if self
                    .plugins
                    .get(&uuid)
                    .is_some_and(|running| running.run == run)
                {
                    self.down(&uuid, "it exited", now);
                }
            }
            Event::ImageReady {
                uuid,
                context,
                number,
                run,
                file,
                image,
            } => {
                let current = self
                    .plugins
                    .get(&uuid)
                    .is_some_and(|running| running.run == run);
                // The key may have gone, or another taken its place.
                let Some((_, instance)) = own_key(&mut self.keys, &uuid, &context)
                    .filter(|(_, instance)| instance.loading == Some(number))
                else {
                    return;
                };
                instance.loaded(&self.events);
                if !current {
                    return;
                }
                if instance.flash_asked == Some(number) {
                    instance.flash_asked = None;
                    // One that can't be read or drawn is refused, below, and
                    // the key flashes amber instead.
                    instance.flash = image.clone().filter(|image| image.trouble().is_none());
                }
                let what =
                    file.map_or_else(|| "an image".to_owned(), |path| format!("the image {path}"));
                let Some(image) = image else {
                    return self.log_once(format!(
                        "The plugin {uuid} sent {what}, which BareDeck can't read: it is \
                         missing, unreadable or over 1 MB."
                    ));
                };
                // Each state this setImage is still the newest for.
                for (shown, asked) in instance.images.iter_mut().zip(&instance.asked) {
                    if *asked == Some(number) {
                        *shown = Some(image.clone());
                    }
                }
                if let Some(reason) = image.trouble() {
                    self.log_once(format!(
                        "The plugin {uuid} sent {what}, which BareDeck can't draw: {reason}."
                    ));
                }
            }
        }
    }

    /// Carries out a message from plugin `uuid`.
    fn command(&mut self, uuid: &str, text: &str, now: Instant) {
        use protocol::{Command, ImageSource};
        let command = match protocol::command(text) {
            Ok(command) => command,
            Err(event) => {
                return self.log_once(format!(
                    "The plugin {uuid} sent {event}, which BareDeck does not support."
                ));
            }
        };
        match command {
            Command::SetTitle { context, payload } => {
                if let Some((_, instance)) = own_key(&mut self.keys, uuid, &context) {
                    set(&mut instance.titles, payload.state, payload.title);
                }
            }
            Command::SetImage { context, payload } => {
                let source = match image_source(uuid, payload.image) {
                    Ok(source) => source,
                    Err(refused) => return self.log_once(refused),
                };
                let number = self.number();
                let run = self.plugins.get(uuid).map_or(0, |running| running.run);
                // A state the key doesn't have is ignored, before anything
                // is read or drawn for it.
                let Some((_, instance)) =
                    own_key(&mut self.keys, uuid, &context).filter(|(_, instance)| {
                        payload
                            .state
                            .is_none_or(|state| state < instance.asked.len())
                    })
                else {
                    return;
                };
                set(&mut instance.asked, payload.state, Some(number));
                let source = match source {
                    None => return set(&mut instance.images, payload.state, None),
                    // A PNG or JPEG is shown at once: it is decoded only
                    // when drawn, within the face caps.
                    Some(ImageSource::Bytes(bytes)) => match Image::raster(bytes) {
                        Ok(image) => return set(&mut instance.images, payload.state, Some(image)),
                        Err(bytes) => ImageSource::Bytes(bytes),
                    },
                    Some(file) => file,
                };
                // A file, or an SVG to parse: made off the deck's loop, and
                // shown once made.
                instance.load(
                    &self.events,
                    Load {
                        source,
                        number,
                        run,
                    },
                );
            }
            Command::SetState { context, payload } => {
                if let Some((_, instance)) = own_key(&mut self.keys, uuid, &context)
                    && payload.state < instance.slot.info.states.len()
                {
                    instance.state = payload.state;
                }
            }
            Command::ShowAlert { context } => {
                if let Some((_, instance)) = own_key(&mut self.keys, uuid, &context) {
                    instance.alert = Some((Alert::Warning, now + ALERT));
                }
            }
            Command::ShowOk { context } => {
                if let Some((_, instance)) = own_key(&mut self.keys, uuid, &context) {
                    instance.alert = Some((Alert::Ok, now + ALERT));
                }
            }
            Command::SetAttention { context, payload } => {
                // The blink's image is taken as setImage's is, within the
                // same caps; one refused leaves the amber flash.
                let image = payload.image.filter(|_| payload.on);
                let source = image_source(uuid, image).unwrap_or_else(|refused| {
                    self.log_once(refused);
                    None
                });
                let number = self.number();
                let run = self.plugins.get(uuid).map_or(0, |running| running.run);
                let Some((_, instance)) = own_key(&mut self.keys, uuid, &context) else {
                    return;
                };
                instance.attention = payload.on;
                // An image still being made for an earlier setAttention is
                // dropped when done.
                instance.flash_asked = None;
                let source = match source {
                    None => {
                        instance.flash = None;
                        return;
                    }
                    // A PNG or JPEG is kept at once, as setImage's is.
                    Some(ImageSource::Bytes(bytes)) => match Image::raster(bytes) {
                        Ok(image) => {
                            instance.flash = Some(image);
                            return;
                        }
                        Err(bytes) => ImageSource::Bytes(bytes),
                    },
                    Some(file) => file,
                };
                // A file, or an SVG to parse: made off the deck's loop in the
                // key's image queue. Until then the blink keeps the image it
                // had, as a key keeps its image while a setImage is made.
                instance.flash_asked = Some(number);
                instance.load(
                    &self.events,
                    Load {
                        source,
                        number,
                        run,
                    },
                );
            }
            Command::SetSettings { context, payload } => {
                let Some((_, instance)) = own_key(&mut self.keys, uuid, &context) else {
                    return;
                };
                let written = object(payload);
                instance.written = written.clone();
                let deck = self.deck.clone();
                if let Some(running) = self.plugins.get_mut(uuid) {
                    running
                        .saved
                        .keys
                        .entry(deck)
                        .or_default()
                        .insert(context, written);
                    self.store.save(uuid, running.saved.clone());
                }
                self.tell_overridden(uuid);
            }
            Command::GetSettings { context } => {
                if let Some((index, instance)) = own_key(&mut self.keys, uuid, &context) {
                    let text = instance.event("didReceiveSettings", index);
                    self.send(uuid, text);
                }
            }
            Command::SetGlobalSettings { payload } => {
                let Some(running) = self.plugins.get_mut(uuid) else {
                    return;
                };
                running.saved.global = object(payload);
                self.store.save(uuid, running.saved.clone());
                self.tell_overridden(uuid);
            }
            Command::GetGlobalSettings {} => {
                self.send(uuid, protocol::global_settings(&self.globals(uuid)));
            }
            Command::OpenUrl { payload } => {
                if payload.url.starts_with("https://") || payload.url.starts_with("http://") {
                    crate::deck::open_link(payload.url);
                } else {
                    self.log_once(format!(
                        "The plugin {uuid} asked to open a link that is not http or https."
                    ));
                }
            }
            Command::LogMessage { payload } => {
                let message: String = payload.message.chars().take(500).collect();
                eprintln!("{uuid}: {message}");
            }
        }
    }

    fn press(&mut self, index: usize, press: Press) {
        let Some(instance) = self.keys[index].as_mut() else {
            return;
        };
        let connected = matches!(
            self.plugins.get(&instance.slot.plugin.uuid),
            Some(Running {
                phase: Phase::Connected { .. },
                ..
            })
        );
        if !connected {
            return;
        }
        let event = if press == Press::Down {
            instance.pressed = true;
            "keyDown"
        } else if instance.pressed {
            instance.pressed = false;
            let states = instance.slot.info.states.len();
            if states == 2 && instance.slot.info.automatic_states {
                instance.state = (instance.state + 1) % states;
            }
            "keyUp"
        } else {
            return;
        };
        let text = instance.event(event, index);
        let uuid = instance.slot.plugin.uuid.clone();
        self.send(&uuid, text);
    }

    /// The next time the host has something to do by itself.
    fn deadline(&self) -> Option<Instant> {
        let plugins = self
            .plugins
            .iter()
            .map(|(uuid, running)| match running.phase {
                Phase::Starting { since } => Some(since + REGISTER_WITHIN),
                // Due once its last start returns, which wakes the host.
                Phase::Paused { .. } if self.starting.contains(uuid) => None,
                Phase::Paused { until } => Some(until),
                Phase::Connected { .. } => None,
            });
        let alerts = self
            .keys
            .iter()
            .flatten()
            .map(|instance| instance.alert.map(|(_, until)| until));
        plugins
            .chain(alerts)
            .chain([self.limiter.next])
            .flatten()
            .min()
    }

    fn tick(&mut self, now: Instant) {
        let due: Vec<(String, bool)> = self
            .plugins
            .iter()
            .filter_map(|(uuid, running)| match running.phase {
                Phase::Paused { until } if until <= now => Some((uuid.clone(), true)),
                Phase::Starting { since } if since + REGISTER_WITHIN <= now => {
                    Some((uuid.clone(), false))
                }
                _ => None,
            })
            .collect();
        for (uuid, paused) in due {
            if paused {
                self.launch(&uuid, now);
            } else {
                // A copy started and not yet registered: the next one starts
                // once it has gone.
                if let Some(running) = self.plugins.get(&uuid)
                    && matches!(running.phase, Phase::Starting { .. })
                    && running.stop.is_some()
                {
                    self.retiring.insert(uuid.clone(), running.run);
                    self.starting.insert(uuid.clone());
                }
                self.down(&uuid, "it did not connect within 30 s", now);
            }
        }
        for instance in self.keys.iter_mut().flatten() {
            if instance.alert.is_some_and(|(_, until)| until <= now) {
                instance.alert = None;
            }
        }
    }

    /// What each key shows now.
    fn faces(&self) -> Faces {
        std::array::from_fn(|index| {
            let instance = self.keys[index].as_ref()?;
            let running = self.plugins.get(&instance.slot.plugin.uuid)?;
            let (note, shown) = match running.phase {
                Phase::Connected { .. } => (PluginNote::Running, Some(instance.shown())),
                Phase::Starting { .. } => (PluginNote::Starting, None),
                Phase::Paused { .. } => (PluginNote::NotRunning, None),
            };
            Some(PluginFace {
                action: instance.slot.action.clone(),
                name: instance.slot.info.name.clone(),
                note,
                shown,
            })
        })
    }

    /// The plugins wanted now and what each is doing, by UUID.
    fn in_use(&self) -> Vec<InUse> {
        let mut listed: Vec<InUse> = self
            .plugins
            .iter()
            .map(|(uuid, running)| InUse {
                uuid: uuid.clone(),
                name: running.plugin.name.clone(),
                condition: match running.phase {
                    Phase::Starting { .. } => Condition::Starting { pid: running.pid },
                    Phase::Connected { .. } => Condition::Running { pid: running.pid },
                    Phase::Paused { .. } => Condition::NotRunning,
                },
            })
            .collect();
        listed.sort_by(|a, b| a.uuid.cmp(&b.uuid));
        listed
    }

    /// Passes the faces that changed to the deck, within its limits. True
    /// when any did.
    fn flush(&mut self, now: Instant) -> bool {
        let faces = self.faces();
        self.limiter.flush(&faces, now)
    }
}

/// Whether `new`, the plugin as looked up again, is no longer the program
/// `old` runs: another version, another program, or the program's file
/// written since, as an update does. A lookup that finds the plugin as it
/// was changes none of these.
fn replaced(old: &Plugin, new: &Plugin) -> bool {
    old.version != new.version || old.program != new.program || old.written != new.written
}

/// The key with `context`, when it belongs to plugin `uuid`: a plugin can only
/// change its own keys.
fn own_key<'a>(
    keys: &'a mut [Option<Instance>; KEYS],
    uuid: &str,
    context: &str,
) -> Option<(usize, &'a mut Instance)> {
    keys.iter_mut().enumerate().find_map(|(index, instance)| {
        instance
            .as_mut()
            .filter(|instance| instance.context == context && instance.slot.plugin.uuid == uuid)
            .map(|instance| (index, instance))
    })
}

/// What the image a `setImage` or `setAttention` from plugin `uuid` names
/// is: `None` for none, or why BareDeck refuses it, for the log.
fn image_source(
    uuid: &str,
    image: Option<String>,
) -> Result<Option<protocol::ImageSource>, String> {
    let Some(image) = image.filter(|image| !image.trim().is_empty()) else {
        return Ok(None);
    };
    match protocol::image(&image) {
        Ok(protocol::ImageSource::File(path)) if !super::inside(&path) => Err(format!(
            "The plugin {uuid} sent the image {path}, which is outside its folder, \
             so BareDeck did not read it."
        )),
        Ok(source) => Ok(Some(source)),
        Err(reason) => Err(format!(
            "The plugin {uuid} sent an image BareDeck can't use: {reason}."
        )),
    }
}

/// Sets what a plugin gave for `state`, or for every state.
fn set<T: Clone>(values: &mut [Option<T>], state: Option<usize>, value: Option<T>) {
    match state {
        Some(state) => {
            if let Some(slot) = values.get_mut(state) {
                *slot = value;
            }
        }
        None => values.fill(value),
    }
}

fn object(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(map) => map,
        _ => Map::new(),
    }
}

/// What a plugin saved for key `context` of deck file `deck`.
fn stored(saved: &Saved, deck: &str, context: &str) -> Map<String, Value> {
    saved
        .keys
        .get(deck)
        .and_then(|keys| keys.get(context))
        .cloned()
        .unwrap_or_default()
}

/// A field a plugin saved with a value deck.toml replaces.
fn overridden(written: &Map<String, Value>, chosen: &Map<String, Value>) -> Option<String> {
    written
        .iter()
        .find(|(field, value)| chosen.get(*field).is_some_and(|chosen| chosen != *value))
        .map(|(field, _)| field.clone())
}

/// Keeps plugins from flooding the deck (ADR 0006 decision 11).
#[derive(Default)]
struct Limiter {
    /// What the deck was last given.
    published: Faces,
    /// When each key's face was last passed on.
    last: [Option<Instant>; KEYS],
    /// When faces were passed on in the last second.
    recent: VecDeque<Instant>,
    /// The key served first next time, so every waiting key gets its turn.
    cursor: usize,
    /// When a face held back may be passed on.
    next: Option<Instant>,
}

impl Limiter {
    fn flush(&mut self, faces: &Faces, now: Instant) -> bool {
        while self
            .recent
            .front()
            .is_some_and(|sent| now.duration_since(*sent) >= SECOND)
        {
            self.recent.pop_front();
        }
        self.next = None;
        let mut changed = false;
        let start = self.cursor;
        for step in 0..KEYS {
            let index = (start + step) % KEYS;
            if faces[index] == self.published[index] {
                continue;
            }
            let key_ready = self.last[index].map(|last| last + KEY_INTERVAL);
            if let Some(ready) = key_ready.filter(|ready| *ready > now) {
                self.next = Some(self.next.map_or(ready, |next| next.min(ready)));
                continue;
            }
            if self.recent.len() >= DECK_FACES {
                let ready = self.recent[0] + SECOND;
                self.next = Some(self.next.map_or(ready, |next| next.min(ready)));
                continue;
            }
            self.published[index] = faces[index].clone();
            self.last[index] = Some(now);
            self.recent.push_back(now);
            self.cursor = (index + 1) % KEYS;
            changed = true;
        }
        changed
    }
}

/// Where plugin logs and saved settings go: `plugin-state/` beside the
/// plugins folder.
pub(super) fn state_directory() -> Result<PathBuf> {
    Ok(super::directory()?.with_file_name("plugin-state"))
}

/// Starts a plugin's program, its output going to `plugin-state/<uuid>.log`.
fn launch(plugin: &Plugin, port: u16, info: &str) -> Result<Process> {
    let program = plugin
        .program
        .as_ref()
        .map_err(|reason| anyhow!("{reason}"))?;
    let log = log_file(&plugin.uuid)?;
    executable(program)?;
    let mut command = tokio::process::Command::new(program);
    command
        .current_dir(&plugin.folder)
        .args(["-port", &port.to_string(), "-pluginUUID", &plugin.uuid])
        .args(["-registerEvent", "registerPlugin", "-info", info])
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log)
        .kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    let mut child = command
        .spawn()
        .with_context(|| format!("start {}", program.display()))?;
    let pid = child.id();
    let (stop, stopping) = oneshot::channel::<()>();
    let (exit, exited) = oneshot::channel();
    tokio::spawn(async move {
        let stopped = tokio::select! {
            _ = child.wait() => false,
            _ = stopping => true,
        };
        // Its socket has closed, so an OpenAction plugin is on its way out.
        if stopped
            && time::timeout(Duration::from_secs(2), child.wait())
                .await
                .is_err()
        {
            #[expect(
                clippy::let_underscore_must_use,
                reason = "nothing more can be done here; kill_on_drop tries again when the child is dropped at the end of this task"
            )]
            let _ = child.kill().await;
        }
        #[expect(
            clippy::let_underscore_must_use,
            reason = "the send fails only when the host no longer watches this run"
        )]
        let _ = exit.send(());
    });
    Ok(Process { exited, stop, pid })
}

fn log_file(uuid: &str) -> Result<File> {
    let directory = state_directory()?;
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder
        .create(&directory)
        .with_context(|| format!("create {}", directory.display()))?;
    let path = directory.join(format!("{uuid}.log"));
    let full = fs::metadata(&path).is_ok_and(|metadata| metadata.len() > LOG_LIMIT);
    let mut options = OpenOptions::new();
    options.create(true);
    if full {
        options.write(true).truncate(true);
    } else {
        options.append(true);
    }
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options
        .open(&path)
        .with_context(|| format!("open {}", path.display()))
}

/// Archives often drop the program's executable bit; OpenDeck sets it too.
fn executable(program: &std::path::Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(program)?.permissions().mode();
        if mode & 0o111 == 0 {
            fs::set_permissions(program, fs::Permissions::from_mode(mode | 0o755))
                .with_context(|| format!("make {} executable", program.display()))?;
        }
    }
    #[cfg(not(unix))]
    let _ = program;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use base64::Engine;
    use serde_json::json;
    use tokio::net::TcpStream;
    use tokio_tungstenite::{
        MaybeTlsStream, WebSocketStream, connect_async, tungstenite::client::IntoClientRequest,
    };

    use super::*;
    use crate::plugin::State as ManifestState;

    type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

    /// A plugin program as the test plays it: it has connected and
    /// registered; the test reads and writes its socket.
    struct Fake {
        socket: Socket,
        port: u16,
        info: Value,
        /// Send or drop to make the "program" exit.
        exit: oneshot::Sender<()>,
        /// Resolves when the host stops the program.
        stopped: oneshot::Receiver<()>,
    }

    /// A launcher whose programs connect and register as the plugin, then
    /// hand their socket to the test.
    fn fakes() -> (Launcher, mpsc::UnboundedReceiver<Fake>) {
        held_fakes(None)
    }

    /// `fakes`, whose programs, with `held`, each hand the test a sender
    /// there once started and connect only when it is sent or dropped: a
    /// program slow to register.
    fn held_fakes(
        held: Option<mpsc::UnboundedSender<oneshot::Sender<()>>>,
    ) -> (Launcher, mpsc::UnboundedReceiver<Fake>) {
        let (send, received) = mpsc::unbounded_channel();
        let launcher: Launcher = Arc::new(move |plugin: &Plugin, port: u16, info: &str| {
            let (exit, exited_by_test) = oneshot::channel::<()>();
            let (stop, stopped) = oneshot::channel::<()>();
            let (exited, exited_here) = oneshot::channel();
            let info: Value = serde_json::from_str(info)?;
            let uuid = plugin.uuid.clone();
            let send = send.clone();
            let held = held.clone();
            tokio::spawn(async move {
                if let Some(held) = held {
                    let (go, wait) = oneshot::channel();
                    #[expect(
                        clippy::let_underscore_must_use,
                        reason = "a test that stopped listening lets the program connect at once"
                    )]
                    let _ = held.send(go);
                    #[expect(
                        clippy::let_underscore_must_use,
                        reason = "the test sends or drops go; both mean connect"
                    )]
                    let _ = wait.await;
                }
                let (mut socket, _) = connect_async(format!("ws://127.0.0.1:{port}"))
                    .await
                    .expect("connect to the host");
                let registration = json!({ "event": "registerPlugin", "uuid": uuid });
                socket
                    .send(Message::text(registration.to_string()))
                    .await
                    .expect("register");
                let fake = Fake {
                    socket,
                    port,
                    info,
                    exit,
                    stopped,
                };
                #[expect(
                    clippy::let_underscore_must_use,
                    reason = "the test may stop listening before every fake has registered"
                )]
                let _ = send.send(fake);
                #[expect(
                    clippy::let_underscore_must_use,
                    reason = "the test sends or drops exit to end the fake; both mean exit"
                )]
                let _ = exited_by_test.await;
                #[expect(
                    clippy::let_underscore_must_use,
                    reason = "the host may no longer watch this run"
                )]
                let _ = exited.send(());
            });
            Ok(Process {
                exited: exited_here,
                stop,
                pid: Some(FAKE_PID),
            })
        });
        (launcher, received)
    }

    /// The process ID the fakes give; no process is ever read by it.
    const FAKE_PID: u32 = 4_000_123;

    fn plugin() -> Arc<Plugin> {
        plugin_in(std::env::temp_dir())
    }

    fn plugin_in(folder: PathBuf) -> Arc<Plugin> {
        Arc::new(Plugin {
            uuid: "com.example.net".to_owned(),
            folder,
            name: "Example".to_owned(),
            version: "1.2.0".to_owned(),
            program: Ok(PathBuf::from("unused")),
            written: None,
            actions: BTreeMap::new(),
        })
    }

    fn slot(action: &str, settings: Value) -> Slot {
        let state = |title: &str| ManifestState {
            image: None,
            title: Some(title.to_owned()),
            show_title: true,
        };
        Slot {
            action: action.to_owned(),
            settings: object(settings),
            plugin: plugin(),
            info: Arc::new(Action {
                name: "Clients".to_owned(),
                states: vec![state("Idle"), state("On")],
                automatic_states: true,
            }),
        }
    }

    fn keys(at: &[(usize, Slot)]) -> [Option<Slot>; KEYS] {
        let mut keys: [Option<Slot>; KEYS] = Default::default();
        for (index, slot) in at {
            keys[*index] = Some(slot.clone());
        }
        keys
    }

    const WAIT: Duration = Duration::from_secs(5);
    const DECK: &str = "/decks/deck.toml";

    /// An empty folder for one test's saved settings.
    fn scratch() -> Result<PathBuf> {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let number = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let directory = std::env::temp_dir()
            .join(format!("baredeck-host-{}", std::process::id()))
            .join(number.to_string());
        #[expect(
            clippy::let_underscore_must_use,
            reason = "a folder left by an earlier run may or may not be there"
        )]
        let _ = fs::remove_dir_all(&directory);
        Ok(directory)
    }

    fn store() -> Result<Store> {
        Ok(Store::new(Ok(scratch()?)))
    }

    async fn next(socket: &mut Socket) -> Result<Value> {
        loop {
            let message = time::timeout(WAIT, socket.next())
                .await
                .context("no message from the host")?
                .context("the host closed the socket")??;
            if let Message::Text(text) = message {
                return Ok(serde_json::from_str(&text)?);
            }
        }
    }

    async fn send(socket: &mut Socket, message: Value) -> Result<()> {
        Ok(socket.send(Message::text(message.to_string())).await?)
    }

    async fn launched(fakes: &mut mpsc::UnboundedReceiver<Fake>) -> Result<Fake> {
        time::timeout(WAIT, fakes.recv())
            .await
            .context("the plugin was not started")?
            .context("the launcher went away")
    }

    /// Waits until key `index` shows a face that passes `check`.
    async fn face(
        host: &mut Host,
        index: usize,
        check: impl Fn(&PluginFace) -> bool,
    ) -> Result<PluginFace> {
        time::timeout(WAIT, async {
            loop {
                if let Some(face) = host.faces.borrow_and_update()[index].clone()
                    && check(&face)
                {
                    return Ok(face);
                }
                host.faces.changed().await?;
            }
        })
        .await
        .with_context(|| {
            format!(
                "key {index} never showed the face: {:?}",
                host.faces.borrow()[index]
            )
        })?
    }

    fn title(face: &PluginFace) -> Option<&str> {
        face.shown.as_ref()?.title.as_deref()
    }

    fn png() -> Result<Vec<u8>> {
        let mut png = Vec::new();
        image::ImageEncoder::write_image(
            image::codecs::png::PngEncoder::new(&mut png),
            &[255, 0, 0, 255].repeat(4),
            2,
            2,
            image::ExtendedColorType::Rgba8,
        )?;
        Ok(png)
    }

    #[tokio::test]
    async fn a_plugin_baredeck_started_drives_its_key() -> Result<()> {
        let (launcher, mut fakes) = fakes();
        let mut host = Host::with_launcher(launcher, store()?);
        let action = "com.example.net.clients";
        let globals = BTreeMap::from([(
            "com.example.net".to_owned(),
            object(json!({ "token_file": "~/token" })),
        )]);
        host.show(
            keys(&[(7, slot(action, json!({ "site": "default" })))]),
            globals,
            Path::new(DECK),
        );
        let Fake {
            mut socket,
            info,
            exit: _exit,
            ..
        } = launched(&mut fakes).await?;
        // What the openaction crate needs to start, and what tells a plugin
        // the host is BareDeck.
        assert!(
            info["application"]["version"]
                .as_str()
                .is_some_and(|version| version.starts_with("BareDeck "))
        );
        assert_eq!(
            info["plugin"],
            json!({ "uuid": "com.example.net", "version": "1.2.0" })
        );
        assert_eq!(
            info["devices"][0]["size"],
            json!({ "columns": 5, "rows": 3 })
        );
        assert_eq!(info["devices"][0]["type"], json!(0));

        assert_eq!(next(&mut socket).await?["event"], "deviceDidConnect");
        let appear = next(&mut socket).await?;
        assert_eq!(appear["event"], "willAppear");
        assert_eq!(appear["action"], action);
        let context = appear["context"].as_str().context("a context")?.to_owned();
        assert_eq!(
            appear["payload"],
            json!({
                "settings": { "site": "default" },
                "coordinates": { "column": 2, "row": 1 },
                "controller": "Keypad",
                "state": 0,
                "isInMultiAction": false,
            })
        );
        // Until the plugin sets anything, the manifest's state shows.
        let shown = face(&mut host, 7, |face| face.note == PluginNote::Running).await?;
        assert_eq!(title(&shown), Some("Idle"));

        // A press and a release; a two-state key switches state on release.
        host.press(7, Press::Down);
        let down = next(&mut socket).await?;
        assert_eq!(
            (down["event"].as_str(), down["context"].as_str()),
            (Some("keyDown"), Some(&*context))
        );
        host.press(7, Press::Up);
        let up = next(&mut socket).await?;
        assert_eq!(
            (up["event"].as_str(), up["payload"]["state"].as_u64()),
            (Some("keyUp"), Some(1))
        );
        face(&mut host, 7, |face| title(face) == Some("On")).await?;

        send(&mut socket, json!({ "event": "setTitle", "context": context, "payload": { "title": "42\nclients" } })).await?;
        face(&mut host, 7, |face| title(face) == Some("42\nclients")).await?;
        let png = png()?;
        let url = format!(
            "data:image/png;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(&png)
        );
        send(
            &mut socket,
            json!({ "event": "setImage", "context": context, "payload": { "image": url } }),
        )
        .await?;
        face(&mut host, 7, |face| {
            face.shown
                .as_ref()
                .and_then(|shown| shown.image.as_ref())
                .is_some_and(|image| image.bytes() == png)
        })
        .await?;
        send(
            &mut socket,
            json!({ "event": "showOk", "context": context }),
        )
        .await?;
        face(&mut host, 7, |face| {
            face.shown
                .as_ref()
                .is_some_and(|shown| shown.alert == Some(Alert::Ok))
        })
        .await?;
        // The alert goes by itself.
        face(&mut host, 7, |face| {
            face.shown
                .as_ref()
                .is_some_and(|shown| shown.alert.is_none())
        })
        .await?;

        // Settings: what the plugin stores, with deck.toml's over it.
        send(&mut socket, json!({ "event": "setSettings", "context": context, "payload": { "site": "other", "count": 3 } })).await?;
        send(
            &mut socket,
            json!({ "event": "getSettings", "context": context }),
        )
        .await?;
        let settings = next(&mut socket).await?;
        assert_eq!(settings["event"], "didReceiveSettings");
        assert_eq!(
            settings["payload"]["settings"],
            json!({ "site": "default", "count": 3 })
        );
        send(&mut socket, json!({ "event": "setGlobalSettings", "context": "com.example.net", "payload": { "polls": 2 } })).await?;
        send(
            &mut socket,
            json!({ "event": "getGlobalSettings", "context": "com.example.net" }),
        )
        .await?;
        let globals = next(&mut socket).await?;
        assert_eq!(globals["event"], "didReceiveGlobalSettings");
        assert_eq!(
            globals["payload"]["settings"],
            json!({ "token_file": "~/token", "polls": 2 })
        );
        Ok(())
    }

    #[tokio::test]
    async fn only_the_plugin_baredeck_started_can_register_and_only_once() -> Result<()> {
        let (launcher, mut fakes) = fakes();
        let host = Host::with_launcher(launcher, store()?);
        host.show(
            keys(&[(0, slot("com.example.net.clients", json!({})))]),
            BTreeMap::new(),
            Path::new(DECK),
        );
        let Fake {
            mut socket,
            port,
            exit: _exit,
            ..
        } = launched(&mut fakes).await?;
        assert_eq!(next(&mut socket).await?["event"], "deviceDidConnect");
        let url = format!("ws://127.0.0.1:{port}");

        // A web page: browsers always send Origin.
        let mut request = url.as_str().into_client_request()?;
        request
            .headers_mut()
            .insert("origin", "https://example.com".parse()?);
        assert!(
            connect_async(request).await.is_err(),
            "a web page connected"
        );

        // A plugin BareDeck did not start, and a second registration of the
        // one it did: both are closed without a word.
        for uuid in ["com.example.other", "com.example.net"] {
            let (mut intruder, _) = connect_async(&url).await?;
            send(
                &mut intruder,
                json!({ "event": "registerPlugin", "uuid": uuid }),
            )
            .await?;
            let answer = time::timeout(WAIT, intruder.next()).await?;
            assert!(
                matches!(answer, None | Some(Ok(Message::Close(_))) | Some(Err(_))),
                "{uuid} got {answer:?}"
            );
        }
        // The real plugin still gets its key.
        assert_eq!(next(&mut socket).await?["event"], "willAppear");
        Ok(())
    }

    #[tokio::test]
    async fn a_plugin_that_exits_is_started_again_after_a_pause_that_grows() -> Result<()> {
        let (launcher, mut fakes) = fakes();
        let mut host = Host::with_launcher(launcher, store()?);
        host.show(
            keys(&[(3, slot("com.example.net.clients", json!({})))]),
            BTreeMap::new(),
            Path::new(DECK),
        );
        let mut pauses = Vec::new();
        let mut fake = launched(&mut fakes).await?;
        for _ in 0..2 {
            face(&mut host, 3, |face| face.note == PluginNote::Running).await?;
            let exited = Instant::now();
            drop(fake.exit);
            face(&mut host, 3, |face| face.note == PluginNote::NotRunning).await?;
            fake = launched(&mut fakes).await?;
            pauses.push(exited.elapsed());
        }
        assert!(pauses[0] >= Duration::from_millis(900), "{pauses:?}");
        assert!(pauses[1] >= Duration::from_millis(1900), "{pauses:?}");
        Ok(())
    }

    /// Waits until the host's list of plugins passes `check`.
    async fn listed(host: &mut Host, check: impl Fn(&[InUse]) -> bool) -> Result<()> {
        time::timeout(WAIT, async {
            while !check(&host.in_use.borrow_and_update()) {
                host.in_use.changed().await?;
            }
            Ok(())
        })
        .await
        .with_context(|| format!("the list never matched: {:?}", host.in_use.borrow()))?
    }

    fn example(condition: Condition) -> InUse {
        InUse {
            uuid: "com.example.net".to_owned(),
            name: "Example".to_owned(),
            condition,
        }
    }

    #[tokio::test]
    async fn the_list_of_plugins_has_each_running_ones_process_until_it_stops() -> Result<()> {
        let (launcher, mut fakes) = fakes();
        let mut host = Host::with_launcher(launcher, store()?);
        assert!(host.in_use.borrow().is_empty());
        host.show(
            keys(&[(3, slot("com.example.net.clients", json!({})))]),
            BTreeMap::new(),
            Path::new(DECK),
        );
        let Fake {
            mut socket, exit, ..
        } = launched(&mut fakes).await?;
        let running = example(Condition::Running {
            pid: Some(FAKE_PID),
        });
        listed(&mut host, |list| list == [running.clone()]).await?;

        // What the plugin shows changes; the list does not, so it is not
        // published again.
        assert_eq!(next(&mut socket).await?["event"], "deviceDidConnect");
        let context = next(&mut socket).await?["context"]
            .as_str()
            .context("a context")?
            .to_owned();
        send(
            &mut socket,
            json!({ "event": "setTitle", "context": context, "payload": { "title": "7" } }),
        )
        .await?;
        face(&mut host, 3, |face| title(face) == Some("7")).await?;
        assert!(!host.in_use.has_changed()?, "{:?}", host.in_use.borrow());

        // It exits: its process ID leaves the list at once.
        drop(exit);
        listed(&mut host, |list| list == [example(Condition::NotRunning)]).await?;

        // Its keys go: so does it.
        host.show(Default::default(), BTreeMap::new(), Path::new(DECK));
        listed(&mut host, <[InUse]>::is_empty).await?;
        Ok(())
    }

    /// Turns of the scheduler, which never move the paused clock, for the
    /// host to act on what it was told.
    async fn settle() {
        for _ in 0..1000 {
            tokio::task::yield_now().await;
        }
    }

    /// A start that never returns, as one reading a stalled volume's files
    /// does (ADR 0004), holds one thread: the plugin is not started again
    /// beside it, however long it takes, and is started again once it ends.
    #[tokio::test(start_paused = true)]
    async fn a_start_stuck_on_the_disk_is_not_started_again_beside_it() -> Result<()> {
        let starts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (release, released) = std::sync::mpsc::channel::<()>();
        let released = Arc::new(std::sync::Mutex::new(released));
        let launcher: Launcher = {
            let starts = Arc::clone(&starts);
            Arc::new(move |_: &Plugin, _: u16, _: &str| {
                starts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                // Blocks until the test releases it, or ends.
                #[expect(
                    clippy::let_underscore_must_use,
                    reason = "released or not, the start then fails"
                )]
                let _ = released
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .recv();
                Err(anyhow!("the volume did not answer"))
            })
        };
        let started = || starts.load(std::sync::atomic::Ordering::SeqCst);
        let host = Host::with_launcher(launcher, store()?);
        host.show(
            keys(&[(3, slot("com.example.net.clients", json!({})))]),
            BTreeMap::new(),
            Path::new(DECK),
        );
        // The start runs on a blocking thread, outside the paused clock.
        time::timeout(WAIT, async {
            while started() == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .context("the plugin was not started")?;
        // Ten minutes of registration timeouts and pauses.
        for _ in 0..20 {
            time::advance(Duration::from_secs(31)).await;
            settle().await;
        }
        assert_eq!(started(), 1, "started again beside the stuck start");

        // The stuck start ends: the plugin is started again.
        release.send(())?;
        time::timeout(WAIT, async {
            while started() < 2 {
                time::advance(Duration::from_secs(1)).await;
                settle().await;
            }
        })
        .await
        .context("the plugin was not started again")?;
        drop(release);
        Ok(())
    }

    #[tokio::test]
    async fn a_plugin_whose_keys_go_hears_so_and_is_stopped() -> Result<()> {
        let (launcher, mut fakes) = fakes();
        let host = Host::with_launcher(launcher, store()?);
        host.show(
            keys(&[(1, slot("com.example.net.clients", json!({})))]),
            BTreeMap::new(),
            Path::new(DECK),
        );
        let Fake {
            mut socket,
            stopped,
            exit,
            ..
        } = launched(&mut fakes).await?;
        assert_eq!(next(&mut socket).await?["event"], "deviceDidConnect");
        assert_eq!(next(&mut socket).await?["event"], "willAppear");
        host.show(Default::default(), BTreeMap::new(), Path::new(DECK));
        assert_eq!(next(&mut socket).await?["event"], "willDisappear");
        time::timeout(WAIT, stopped).await?.ok();
        assert!(
            matches!(
                time::timeout(WAIT, socket.next()).await?,
                None | Some(Ok(Message::Close(_))) | Some(Err(_))
            ),
            "the socket stayed open"
        );
        drop(exit);
        Ok(())
    }

    /// An update replaces a plugin's folder while the host runs the old
    /// copy, whose files are then gone. Once a lookup finds the new one,
    /// even of the same version, the old copy is stopped and the new one
    /// started; a lookup that finds the plugin as it was leaves it running.
    #[tokio::test]
    async fn a_plugin_replaced_on_disk_is_stopped_and_the_new_one_started() -> Result<()> {
        let (launcher, mut fakes) = fakes();
        let mut host = Host::with_launcher(launcher, store()?);
        let with = |plugin: Arc<Plugin>| {
            let mut slot = slot("com.example.net.clients", json!({}));
            slot.plugin = plugin;
            keys(&[(3, slot)])
        };
        host.show(with(plugin()), BTreeMap::new(), Path::new(DECK));
        let Fake {
            mut socket,
            stopped,
            exit,
            ..
        } = launched(&mut fakes).await?;
        assert_eq!(next(&mut socket).await?["event"], "deviceDidConnect");
        assert_eq!(next(&mut socket).await?["event"], "willAppear");

        // Found as it was: still connected, so a press reaches it.
        host.show(with(plugin()), BTreeMap::new(), Path::new(DECK));
        host.press(3, Press::Down);
        assert_eq!(next(&mut socket).await?["event"], "keyDown");

        // Its program written anew, by an update of the same version.
        let updated = Plugin {
            written: Some(std::time::SystemTime::UNIX_EPOCH),
            ..Arc::into_inner(plugin()).context("a plugin of its own")?
        };
        host.show(with(Arc::new(updated)), BTreeMap::new(), Path::new(DECK));
        time::timeout(WAIT, stopped)
            .await
            .context("the old copy was not stopped")?
            .ok();
        let Fake {
            socket: mut new,
            exit: new_exit,
            ..
        } = launched(&mut fakes).await?;
        assert_eq!(next(&mut new).await?["event"], "deviceDidConnect");
        assert_eq!(next(&mut new).await?["event"], "willAppear");
        face(&mut host, 3, |face| face.note == PluginNote::Running).await?;
        drop((exit, new_exit));
        Ok(())
    }

    /// Restart, pressed while a plugin waits out its pause after stopping,
    /// starts it at once, and its next stop pauses for the first pause
    /// again, not the longer one its stops so far had earned.
    #[tokio::test]
    async fn a_restart_starts_a_paused_plugin_at_once_and_forgets_its_stops() -> Result<()> {
        let (launcher, mut fakes) = fakes();
        let mut host = Host::with_launcher(launcher, store()?);
        host.show(
            keys(&[(3, slot("com.example.net.clients", json!({})))]),
            BTreeMap::new(),
            Path::new(DECK),
        );
        // Two stops in a row: the next start is 2 s away.
        let first = launched(&mut fakes).await?;
        face(&mut host, 3, |face| face.note == PluginNote::Running).await?;
        drop(first.exit);
        face(&mut host, 3, |face| face.note == PluginNote::NotRunning).await?;
        let second = launched(&mut fakes).await?;
        face(&mut host, 3, |face| face.note == PluginNote::Running).await?;
        drop(second.exit);
        face(&mut host, 3, |face| face.note == PluginNote::NotRunning).await?;
        let paused = Instant::now();
        host.restart("com.example.net");
        let fake = launched(&mut fakes).await?;
        let waited = paused.elapsed();
        assert!(waited < Duration::from_millis(1500), "{waited:?}");

        // A stop now pauses 1 s, as a first stop does; without the restart
        // it would be the third in a row, 4 s.
        face(&mut host, 3, |face| face.note == PluginNote::Running).await?;
        let exited = Instant::now();
        drop(fake.exit);
        face(&mut host, 3, |face| face.note == PluginNote::NotRunning).await?;
        let _again = launched(&mut fakes).await?;
        let pause = exited.elapsed();
        assert!(
            pause >= Duration::from_millis(900) && pause < Duration::from_millis(3000),
            "{pause:?}"
        );
        Ok(())
    }

    /// Restart, pressed while a plugin runs: the old copy's exit, which
    /// comes once the new copy has connected, is of a run that is over and
    /// does not stop the new one.
    #[tokio::test]
    async fn an_old_copys_late_exit_leaves_the_restarted_plugin_running() -> Result<()> {
        let (launcher, mut fakes) = fakes();
        let mut host = Host::with_launcher(launcher, store()?);
        host.show(
            keys(&[(3, slot("com.example.net.clients", json!({})))]),
            BTreeMap::new(),
            Path::new(DECK),
        );
        let Fake {
            mut socket, exit, ..
        } = launched(&mut fakes).await?;
        assert_eq!(next(&mut socket).await?["event"], "deviceDidConnect");
        assert_eq!(next(&mut socket).await?["event"], "willAppear");

        host.restart("com.example.net");
        let Fake {
            socket: mut new,
            exit: new_exit,
            ..
        } = launched(&mut fakes).await?;
        assert_eq!(next(&mut new).await?["event"], "deviceDidConnect");
        assert_eq!(next(&mut new).await?["event"], "willAppear");
        face(&mut host, 3, |face| face.note == PluginNote::Running).await?;

        // The old copy exits, as told.
        drop(exit);
        let stopped_new = time::timeout(
            Duration::from_millis(500),
            face(&mut host, 3, |face| face.note != PluginNote::Running),
        )
        .await;
        assert!(
            stopped_new.is_err(),
            "the old copy's exit stopped the new one"
        );
        drop(new_exit);
        Ok(())
    }

    async fn started(
        held: &mut mpsc::UnboundedReceiver<oneshot::Sender<()>>,
    ) -> Result<oneshot::Sender<()>> {
        time::timeout(WAIT, held.recv())
            .await
            .context("the plugin was not started")?
            .context("the launcher went away")
    }

    /// Restart, pressed while a plugin is starting and has not registered,
    /// as a second press of Restart is: the old copy, told to stop, may
    /// still register before it goes. It is refused; the new copy starts
    /// once it has gone, and is the one that drives the keys, with no stop
    /// counted.
    #[tokio::test]
    async fn a_restart_while_starting_refuses_the_old_copy_and_counts_no_stop() -> Result<()> {
        let (hold, mut held) = mpsc::unbounded_channel();
        let (launcher, mut fakes) = held_fakes(Some(hold));
        let mut host = Host::with_launcher(launcher, store()?);
        host.show(
            keys(&[(3, slot("com.example.net.clients", json!({})))]),
            BTreeMap::new(),
            Path::new(DECK),
        );
        let old = started(&mut held).await?;
        // Its start has returned: BareDeck has its process.
        let starting = example(Condition::Starting {
            pid: Some(FAKE_PID),
        });
        listed(&mut host, |list| list == [starting.clone()]).await?;

        host.restart("com.example.net");
        listed(&mut host, |list| list != [starting.clone()]).await?;
        // The old copy registers before it goes.
        old.send(()).map_err(|()| anyhow!("the old copy went"))?;
        let Fake {
            socket: mut old,
            stopped,
            exit,
            ..
        } = launched(&mut fakes).await?;
        let answer = time::timeout(WAIT, old.next()).await?;
        assert!(
            matches!(answer, None | Some(Ok(Message::Close(_))) | Some(Err(_))),
            "the old copy was accepted: {answer:?}"
        );
        time::timeout(WAIT, stopped)
            .await
            .context("the old copy was not stopped")?
            .ok();
        drop(exit);

        // The new copy, started once the old one has gone, drives the keys.
        started(&mut held)
            .await?
            .send(())
            .map_err(|()| anyhow!("the new copy went"))?;
        let Fake {
            socket: mut new,
            exit: new_exit,
            ..
        } = launched(&mut fakes).await?;
        assert_eq!(next(&mut new).await?["event"], "deviceDidConnect");
        let context = next(&mut new).await?["context"]
            .as_str()
            .context("a context")?
            .to_owned();
        send(
            &mut new,
            json!({ "event": "setTitle", "context": context, "payload": { "title": "new" } }),
        )
        .await?;
        face(&mut host, 3, |face| title(face) == Some("new")).await?;

        // No stop was counted: a stop now pauses 1 s, as a first does, not
        // the 2 s of a second.
        let exited = Instant::now();
        drop(new_exit);
        let _again = started(&mut held).await?;
        let pause = exited.elapsed();
        assert!(
            pause >= Duration::from_millis(900) && pause < Duration::from_millis(1900),
            "{pause:?}"
        );
        Ok(())
    }

    /// A plugin whose keys go and return while it is starting and has not
    /// registered: the old copy, told to stop, may still register before it
    /// goes. It is refused; the new copy starts once it has gone, and is the
    /// one that drives the keys, with no stop counted.
    #[tokio::test]
    async fn a_plugin_whose_keys_go_and_return_while_starting_refuses_the_old_copy() -> Result<()> {
        let (hold, mut held) = mpsc::unbounded_channel();
        let (launcher, mut fakes) = held_fakes(Some(hold));
        let mut host = Host::with_launcher(launcher, store()?);
        let deck = || keys(&[(3, slot("com.example.net.clients", json!({})))]);
        host.show(deck(), BTreeMap::new(), Path::new(DECK));
        let old = started(&mut held).await?;
        // Its start has returned: BareDeck has its process.
        let starting = example(Condition::Starting {
            pid: Some(FAKE_PID),
        });
        listed(&mut host, |list| list == [starting.clone()]).await?;

        host.show(Default::default(), BTreeMap::new(), Path::new(DECK));
        listed(&mut host, <[InUse]>::is_empty).await?;
        host.show(deck(), BTreeMap::new(), Path::new(DECK));
        listed(&mut host, |list| !list.is_empty()).await?;
        // The old copy registers before it goes.
        old.send(()).map_err(|()| anyhow!("the old copy went"))?;
        let Fake {
            socket: mut old,
            stopped,
            exit,
            ..
        } = launched(&mut fakes).await?;
        let answer = time::timeout(WAIT, old.next()).await?;
        assert!(
            matches!(answer, None | Some(Ok(Message::Close(_))) | Some(Err(_))),
            "the old copy was accepted: {answer:?}"
        );
        time::timeout(WAIT, stopped)
            .await
            .context("the old copy was not stopped")?
            .ok();
        drop(exit);

        // The new copy, started once the old one has gone, drives the keys.
        started(&mut held)
            .await?
            .send(())
            .map_err(|()| anyhow!("the new copy went"))?;
        let Fake {
            socket: mut new,
            exit: new_exit,
            ..
        } = launched(&mut fakes).await?;
        assert_eq!(next(&mut new).await?["event"], "deviceDidConnect");
        let context = next(&mut new).await?["context"]
            .as_str()
            .context("a context")?
            .to_owned();
        send(
            &mut new,
            json!({ "event": "setTitle", "context": context, "payload": { "title": "new" } }),
        )
        .await?;
        face(&mut host, 3, |face| title(face) == Some("new")).await?;

        // No stop was counted: a stop now pauses 1 s, as a first does, not
        // the 2 s of a second.
        let exited = Instant::now();
        drop(new_exit);
        let _again = started(&mut held).await?;
        let pause = exited.elapsed();
        assert!(
            pause >= Duration::from_millis(900) && pause < Duration::from_millis(1900),
            "{pause:?}"
        );
        Ok(())
    }

    /// A copy that did not register within 30 s is told to stop, and may
    /// still register during its stop grace, after the 1 s pause would
    /// otherwise have started the next copy. It is refused; the new copy
    /// starts once it has gone and drives the keys.
    #[tokio::test]
    async fn a_plugin_that_times_out_starting_is_refused_if_it_then_registers() -> Result<()> {
        let (hold, mut held) = mpsc::unbounded_channel();
        let (launcher, mut fakes) = held_fakes(Some(hold));
        let mut host = Host::with_launcher(launcher, store()?);
        host.show(
            keys(&[(3, slot("com.example.net.clients", json!({})))]),
            BTreeMap::new(),
            Path::new(DECK),
        );
        let old = started(&mut held).await?;
        // Its start has returned: BareDeck has its process.
        let starting = example(Condition::Starting {
            pid: Some(FAKE_PID),
        });
        listed(&mut host, |list| list == [starting.clone()]).await?;

        // Past the 30 s registration timeout, then past the 1 s pause before
        // the next start would otherwise run.
        time::pause();
        time::advance(REGISTER_WITHIN + Duration::from_secs(1)).await;
        settle().await;
        assert_eq!(*host.in_use.borrow(), [example(Condition::NotRunning)]);
        time::advance(FIRST_PAUSE + Duration::from_secs(1)).await;
        settle().await;
        time::resume();

        // The old copy registers before it goes.
        old.send(()).map_err(|()| anyhow!("the old copy went"))?;
        let Fake {
            socket: mut old,
            stopped,
            exit,
            ..
        } = launched(&mut fakes).await?;
        let answer = time::timeout(WAIT, old.next()).await?;
        assert!(
            matches!(answer, None | Some(Ok(Message::Close(_))) | Some(Err(_))),
            "the old copy was accepted: {answer:?}"
        );
        time::timeout(WAIT, stopped)
            .await
            .context("the old copy was not stopped")?
            .ok();
        drop(exit);

        // The new copy, started once the old one has gone, drives the keys.
        started(&mut held)
            .await?
            .send(())
            .map_err(|()| anyhow!("the new copy went"))?;
        let Fake {
            socket: mut new,
            exit: new_exit,
            ..
        } = launched(&mut fakes).await?;
        assert_eq!(next(&mut new).await?["event"], "deviceDidConnect");
        let context = next(&mut new).await?["context"]
            .as_str()
            .context("a context")?
            .to_owned();
        send(
            &mut new,
            json!({ "event": "setTitle", "context": context, "payload": { "title": "new" } }),
        )
        .await?;
        face(&mut host, 3, |face| title(face) == Some("new")).await?;

        // Only the timeout counted as a stop, not the retiring copy's exit:
        // a stop now is the second (2 s), not a third (4 s).
        drop(new_exit);
        listed(&mut host, |list| list == [example(Condition::NotRunning)]).await?;
        time::pause();
        time::advance(Duration::from_secs(3)).await;
        settle().await;
        let restarted = *host.in_use.borrow() != [example(Condition::NotRunning)];
        time::resume();
        assert!(restarted, "the retiring copy's exit counted as a stop");
        let _again = started(&mut held).await?;
        Ok(())
    }

    #[tokio::test]
    async fn a_message_over_4_mb_closes_the_plugins_connection() -> Result<()> {
        let (launcher, mut fakes) = fakes();
        let mut host = Host::with_launcher(launcher, store()?);
        host.show(
            keys(&[(1, slot("com.example.net.clients", json!({})))]),
            BTreeMap::new(),
            Path::new(DECK),
        );
        let Fake {
            mut socket, exit, ..
        } = launched(&mut fakes).await?;
        face(&mut host, 1, |face| face.note == PluginNote::Running).await?;
        #[expect(
            clippy::let_underscore_must_use,
            reason = "the host may close the connection while the oversized message is still being sent"
        )]
        let _ = socket
            .send(Message::text("x".repeat(MAX_MESSAGE + 1)))
            .await;
        face(&mut host, 1, |face| face.note == PluginNote::NotRunning).await?;
        drop(exit);
        Ok(())
    }

    /// A host whose key 2 belongs to the plugin in `folder`, which has
    /// connected; `context` is the key's.
    struct Connected {
        host: Host,
        socket: Socket,
        exit: oneshot::Sender<()>,
        context: String,
        fakes: mpsc::UnboundedReceiver<Fake>,
    }

    async fn connect(folder: PathBuf) -> Result<Connected> {
        let (launcher, mut fakes) = fakes();
        let host = Host::with_launcher(launcher, store()?);
        let mut slot = slot("com.example.net.clients", json!({}));
        slot.plugin = plugin_in(folder);
        host.show(keys(&[(2, slot)]), BTreeMap::new(), Path::new(DECK));
        let Fake {
            mut socket, exit, ..
        } = launched(&mut fakes).await?;
        assert_eq!(next(&mut socket).await?["event"], "deviceDidConnect");
        let appear = next(&mut socket).await?;
        let context = appear["context"].as_str().context("a context")?.to_owned();
        Ok(Connected {
            host,
            socket,
            exit,
            context,
            fakes,
        })
    }

    async fn set_image(
        socket: &mut Socket,
        context: &str,
        image: &str,
        state: Option<usize>,
    ) -> Result<()> {
        let mut payload = json!({ "image": image });
        if let Some(state) = state {
            payload["state"] = json!(state);
        }
        let message = json!({ "event": "setImage", "context": context, "payload": payload });
        send(socket, message).await
    }

    async fn set_state(socket: &mut Socket, context: &str, state: usize) -> Result<()> {
        let message =
            json!({ "event": "setState", "context": context, "payload": { "state": state } });
        send(socket, message).await
    }

    fn image_bytes(face: &PluginFace) -> Option<&[u8]> {
        Some(face.shown.as_ref()?.image.as_ref()?.bytes())
    }

    /// A face check: the key shows exactly `bytes`.
    fn showing(bytes: &[u8]) -> impl Fn(&PluginFace) -> bool + '_ {
        move |face| image_bytes(face) == Some(bytes)
    }

    /// A one-colour SVG.
    fn svg(fill: &str) -> String {
        format!(
            r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 1 1"><rect width="1" height="1" fill="{fill}"/></svg>"#
        )
    }

    #[tokio::test]
    async fn set_image_takes_svg_strings_and_files_inside_the_plugins_folder() -> Result<()> {
        let folder = scratch()?;
        fs::create_dir_all(folder.join("imgs"))?;
        let blue = svg("#00f");
        let png = png()?;
        fs::write(folder.join("imgs/key.svg"), &blue)?;
        fs::write(folder.join("imgs/key.png"), &png)?;
        let yellow = svg("#ff0");
        fs::write(folder.join("imgs/other.svg"), &yellow)?;
        // Beside the plugin's folder, where the plugin must not reach.
        let secret = svg("#0f0");
        fs::write(folder.with_file_name("secret.svg"), &secret)?;
        let Connected {
            mut host,
            mut socket,
            exit: _exit,
            context,
            ..
        } = connect(folder).await?;

        let red = svg("#f00");
        set_image(&mut socket, &context, &red, None).await?;
        let shown = face(&mut host, 2, showing(red.as_bytes())).await?;
        assert!(
            shown
                .shown
                .as_ref()
                .and_then(|shown| shown.image.as_ref())
                .is_some_and(|image| matches!(image.kind(), crate::plugin::ImageKind::Svg(_)))
        );

        // A file, with no extension found as a manifest image is: SVG first.
        set_image(&mut socket, &context, "imgs/key", None).await?;
        face(&mut host, 2, showing(blue.as_bytes())).await?;
        set_image(&mut socket, &context, "imgs/key.png", Some(0)).await?;
        face(&mut host, 2, showing(&png)).await?;

        // A path out of the folder is refused. A file for state 1 is read
        // after anything asked before it, so once state 1 shows it, any read
        // of the secret would have been done too.
        set_image(&mut socket, &context, "../secret.svg", Some(0)).await?;
        set_image(&mut socket, &context, "imgs/other.svg", Some(1)).await?;
        set_state(&mut socket, &context, 1).await?;
        face(&mut host, 2, showing(yellow.as_bytes())).await?;
        set_state(&mut socket, &context, 0).await?;
        let shown = face(&mut host, 2, |face| title(face) == Some("Idle")).await?;
        assert_eq!(image_bytes(&shown), Some(&png[..]));
        Ok(())
    }

    /// An image file whose read is held: a FIFO, whose open waits for a
    /// writer, given `late` once released, or once the test ends early, so
    /// the read never holds the runtime.
    #[cfg(unix)]
    struct Held {
        release: std::sync::mpsc::Sender<()>,
        writer: std::thread::JoinHandle<std::io::Result<()>>,
    }

    #[cfg(unix)]
    fn hold(path: &Path, late: String) -> Result<Held> {
        let made = std::process::Command::new("mkfifo").arg(path).status()?;
        anyhow::ensure!(made.success(), "mkfifo failed");
        let (release, released) = std::sync::mpsc::channel::<()>();
        let path = path.to_owned();
        let writer = std::thread::spawn(move || {
            #[expect(
                clippy::let_underscore_must_use,
                reason = "released or dropped, the image is written"
            )]
            let _ = released.recv();
            fs::write(&path, late)
        });
        Ok(Held { release, writer })
    }

    #[cfg(unix)]
    impl Held {
        fn release(&self) -> Result<()> {
            Ok(self.release.send(())?)
        }

        fn written(self) -> Result<()> {
            Ok(self
                .writer
                .join()
                .map_err(|_| anyhow!("the FIFO writer panicked"))??)
        }
    }

    /// A `setImage` file still being read when a newer `setImage` for the
    /// same state arrives never replaces it.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_newer_set_image_wins_over_a_file_still_being_read() -> Result<()> {
        let folder = scratch()?;
        fs::create_dir_all(&folder)?;
        let held = hold(&folder.join("slow.svg"), svg("#0f0"))?;
        let blue = svg("#00f");
        fs::write(folder.join("fast.svg"), &blue)?;
        let Connected {
            mut host,
            mut socket,
            exit: _exit,
            context,
            ..
        } = connect(folder).await?;

        set_image(&mut socket, &context, "slow.svg", Some(0)).await?;
        // A PNG shows at once, while the file is still held.
        let png = png()?;
        let url = format!(
            "data:image/png;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(&png)
        );
        set_image(&mut socket, &context, &url, Some(0)).await?;
        face(&mut host, 2, showing(&png)).await?;

        // Read after the slow file, so once state 1 shows it the slow read
        // has been handled.
        set_image(&mut socket, &context, "fast.svg", Some(1)).await?;
        held.release()?;
        set_state(&mut socket, &context, 1).await?;
        face(&mut host, 2, showing(blue.as_bytes())).await?;
        set_state(&mut socket, &context, 0).await?;
        let shown = face(&mut host, 2, |face| title(face) == Some("Idle")).await?;
        assert_eq!(image_bytes(&shown), Some(&png[..]));
        held.written()
    }

    /// SVGs sent inline are parsed off the deck's loop, one at a time per
    /// key: while an image is being made, those that follow wait, and only
    /// the newest for each state is shown.
    #[cfg(unix)]
    #[tokio::test]
    async fn inline_svgs_wait_their_turn_and_only_the_newest_is_shown() -> Result<()> {
        let folder = scratch()?;
        fs::create_dir_all(&folder)?;
        let held = hold(&folder.join("slow.svg"), svg("#0f0"))?;
        let Connected {
            mut host,
            mut socket,
            exit: _exit,
            context,
            ..
        } = connect(folder).await?;

        set_image(&mut socket, &context, "slow.svg", Some(0)).await?;
        let (first, second, third) = (svg("#100"), svg("#200"), svg("#300"));
        set_image(&mut socket, &context, &first, Some(1)).await?;
        set_image(&mut socket, &context, &second, Some(0)).await?;
        let url = format!(
            "data:image/svg+xml;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(&third)
        );
        set_image(&mut socket, &context, &url, Some(0)).await?;
        let marker =
            json!({ "event": "setTitle", "context": context, "payload": { "title": "sent" } });
        send(&mut socket, marker).await?;
        // All taken in, none parsed on the loop: the key shows none of them.
        let shown = face(&mut host, 2, |face| title(face) == Some("sent")).await?;
        assert_eq!(image_bytes(&shown), None);

        held.release()?;
        face(&mut host, 2, showing(third.as_bytes())).await?;
        // The newest for another state is kept, not dropped for state 0's.
        set_state(&mut socket, &context, 1).await?;
        face(&mut host, 2, showing(first.as_bytes())).await?;
        held.written()
    }

    #[tokio::test]
    async fn set_attention_blinks_a_key_until_it_is_off_or_the_plugin_stops() -> Result<()> {
        let Connected {
            mut host,
            mut socket,
            exit,
            context,
            mut fakes,
        } = connect(std::env::temp_dir()).await?;
        let attention = |on: bool| json!({ "event": "setAttention", "context": context, "payload": { "on": on } });
        let blinking = |face: &PluginFace| crate::state::Face::Plugin(face.clone()).blinks();
        let shown = face(&mut host, 2, |face| face.note == PluginNote::Running).await?;
        assert!(!blinking(&shown));

        send(&mut socket, attention(true)).await?;
        face(&mut host, 2, blinking).await?;
        send(&mut socket, attention(false)).await?;
        face(&mut host, 2, |face| {
            face.note == PluginNote::Running && !blinking(face)
        })
        .await?;

        // A plugin that stops takes its attention with it.
        send(&mut socket, attention(true)).await?;
        face(&mut host, 2, blinking).await?;
        drop(exit);
        face(&mut host, 2, |face| face.note == PluginNote::NotRunning).await?;
        let _restarted = launched(&mut fakes).await?;
        let shown = face(&mut host, 2, |face| face.note == PluginNote::Running).await?;
        assert!(!blinking(&shown));
        Ok(())
    }

    fn flash_bytes(face: &PluginFace) -> Option<&[u8]> {
        Some(face.shown.as_ref()?.flash.as_ref()?.bytes())
    }

    fn blinks(face: &PluginFace) -> bool {
        crate::state::Face::Plugin(face.clone()).blinks()
    }

    fn data_url(png: &[u8]) -> String {
        format!(
            "data:image/png;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(png)
        )
    }

    #[tokio::test]
    async fn set_attention_with_an_image_blinks_between_the_face_and_that_image() -> Result<()> {
        let Connected {
            mut host,
            mut socket,
            exit: _exit,
            context,
            ..
        } = connect(std::env::temp_dir()).await?;
        let attention = |payload: Value| json!({ "event": "setAttention", "context": context, "payload": payload });
        let face_svg = svg("#00f");
        set_image(&mut socket, &context, &face_svg, None).await?;
        face(&mut host, 2, showing(face_svg.as_bytes())).await?;

        // A PNG is kept at once; the face stays the plugin's.
        let png = png()?;
        send(
            &mut socket,
            attention(json!({ "on": true, "image": data_url(&png) })),
        )
        .await?;
        let shown = face(&mut host, 2, |face| flash_bytes(face) == Some(&png[..])).await?;
        assert!(blinks(&shown));
        assert_eq!(image_bytes(&shown), Some(face_svg.as_bytes()));

        // A new face while blinking keeps the second image.
        let next = svg("#f0f");
        set_image(&mut socket, &context, &next, None).await?;
        let shown = face(&mut host, 2, showing(next.as_bytes())).await?;
        assert!(blinks(&shown));
        assert_eq!(flash_bytes(&shown), Some(&png[..]));

        // An SVG string is parsed off the deck's loop, then blinks.
        let flash_svg = svg("#0f0");
        send(
            &mut socket,
            attention(json!({ "on": true, "image": flash_svg })),
        )
        .await?;
        let shown = face(&mut host, 2, |face| {
            flash_bytes(face) == Some(flash_svg.as_bytes())
        })
        .await?;
        assert!(blinks(&shown));

        // Off stops the blink and forgets the image: on again without one
        // blinks the default way.
        send(&mut socket, attention(json!({ "on": false }))).await?;
        let shown = face(&mut host, 2, |face| !blinks(face)).await?;
        assert_eq!(flash_bytes(&shown), None);
        send(&mut socket, attention(json!({ "on": true }))).await?;
        let shown = face(&mut host, 2, blinks).await?;
        assert_eq!(flash_bytes(&shown), None);
        assert_eq!(image_bytes(&shown), Some(next.as_bytes()));
        Ok(())
    }

    #[tokio::test]
    async fn a_second_image_baredeck_refuses_leaves_the_default_blink() -> Result<()> {
        let Connected {
            mut host,
            mut socket,
            exit: _exit,
            context,
            ..
        } = connect(std::env::temp_dir()).await?;
        let attention = |image: &str| json!({ "event": "setAttention", "context": context, "payload": { "on": true, "image": image } });
        let png = png()?;
        let has_png = |face: &PluginFace| flash_bytes(face) == Some(&png[..]);

        // Over 1 MB, though the message is under 4 MB: refused, and the key
        // still blinks, the default way.
        send(&mut socket, attention(&data_url(&png))).await?;
        face(&mut host, 2, has_png).await?;
        // A real PNG, padded past the cap: without the cap it would be kept.
        let mut padded = png.clone();
        padded.resize(crate::plugin::MAX_IMAGE + 1, 0);
        let huge = data_url(&padded);
        send(&mut socket, attention(&huge)).await?;
        let shown = face(&mut host, 2, |face| !has_png(face)).await?;
        assert!(blinks(&shown));
        assert_eq!(flash_bytes(&shown), None);

        // An SVG that doesn't parse is refused once made.
        send(&mut socket, attention(&data_url(&png))).await?;
        face(&mut host, 2, has_png).await?;
        send(
            &mut socket,
            attention(r#"<svg xmlns="http://www.w3.org/2000/svg"><rect"#),
        )
        .await?;
        let shown = face(&mut host, 2, |face| !has_png(face)).await?;
        assert!(blinks(&shown));
        assert_eq!(flash_bytes(&shown), None);
        Ok(())
    }

    /// A BareDeck run, its settings saved in `directory`, with the plugin of
    /// one key of deck file `deck` connected. Returns the host, the plugin's
    /// socket, the settings its key appeared with and its global settings.
    async fn start(
        directory: &Path,
        deck: &str,
    ) -> Result<(Host, Socket, oneshot::Sender<()>, Value, Value)> {
        let (launcher, mut fakes) = fakes();
        let host = Host::with_launcher(launcher, Store::new(Ok(directory.to_owned())));
        let slot = slot("com.example.net.clients", json!({ "site": "default" }));
        host.show(keys(&[(4, slot)]), BTreeMap::new(), Path::new(deck));
        let Fake {
            mut socket, exit, ..
        } = launched(&mut fakes).await?;
        assert_eq!(next(&mut socket).await?["event"], "deviceDidConnect");
        let settings = next(&mut socket).await?["payload"]["settings"].clone();
        let ask = json!({ "event": "getGlobalSettings", "context": "com.example.net" });
        send(&mut socket, ask).await?;
        let globals = next(&mut socket).await?["payload"]["settings"].clone();
        Ok((host, socket, exit, settings, globals))
    }

    #[tokio::test]
    async fn what_a_plugin_saves_outlasts_baredeck_and_stays_with_its_deck() -> Result<()> {
        let directory = scratch()?;
        let (host, mut socket, exit, settings, globals) = start(&directory, DECK).await?;
        assert_eq!(
            (settings, globals),
            (json!({ "site": "default" }), json!({}))
        );
        let saving = [
            json!({ "event": "setSettings", "context": "4.com.example.net.clients",
                    "payload": { "token": "abc", "site": "other" } }),
            json!({ "event": "setGlobalSettings", "context": "com.example.net",
                    "payload": { "polls": 2 } }),
        ];
        for message in saving {
            send(&mut socket, message).await?;
        }
        // Written in the background: wait for the file.
        let file = directory.join("com.example.net.json");
        time::timeout(WAIT, async {
            while !fs::read_to_string(&file).is_ok_and(|text| text.contains("polls")) {
                time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .context("the settings were never saved")?;
        drop((host, socket, exit));

        // The next run: the key gets what the plugin saved, deck.toml's
        // `site` over it.
        let (host, socket, exit, settings, globals) = start(&directory, DECK).await?;
        assert_eq!(settings, json!({ "token": "abc", "site": "default" }));
        assert_eq!(globals, json!({ "polls": 2 }));
        drop((host, socket, exit));

        // The same key of another deck file starts afresh; global settings
        // are the plugin's own.
        let (_host, _socket, _exit, settings, globals) =
            start(&directory, "/decks/other.toml").await?;
        assert_eq!(settings, json!({ "site": "default" }));
        assert_eq!(globals, json!({ "polls": 2 }));
        Ok(())
    }

    fn titled(text: &str) -> Option<PluginFace> {
        Some(PluginFace {
            action: "a".to_owned(),
            name: "A".to_owned(),
            note: PluginNote::Running,
            shown: Some(Shown {
                image: None,
                title: Some(text.to_owned()),
                alert: None,
                attention: false,
                flash: None,
            }),
        })
    }

    #[test]
    fn faces_reach_the_deck_at_most_10_a_second_per_key_and_30_for_the_deck() {
        let start = Instant::now();
        let at = |ms: u64| start + Duration::from_millis(ms);
        let mut limiter = Limiter::default();
        let all = |text: &str| -> Faces { std::array::from_fn(|_| titled(text)) };

        let mut faces: Faces = Default::default();
        faces[0] = titled("1");
        assert!(limiter.flush(&faces, at(0)));
        // Unchanged: nothing to pass on.
        assert!(!limiter.flush(&faces, at(5)));
        // Too soon for key 0: held back, and only the newest face is kept.
        faces[0] = titled("2");
        assert!(!limiter.flush(&faces, at(10)));
        faces[0] = titled("3");
        assert!(!limiter.flush(&faces, at(20)));
        assert_eq!(limiter.next, Some(at(100)));
        assert!(limiter.flush(&faces, at(100)));
        assert_eq!(limiter.published[0], titled("3"));

        // 2 faces so far this second; the deck takes 28 more.
        assert!(limiter.flush(&all("a"), at(200))); // keys 0..15: 15 more, 17
        assert!(limiter.flush(&all("b"), at(300))); // 13 of 15, 30
        let held: Vec<usize> = (0..KEYS)
            .filter(|index| limiter.published[*index] != titled("b"))
            .collect();
        assert_eq!(held.len(), 2);
        // The keys held back are served first once the deck has room, and
        // every key gets a turn before any key gets a second.
        assert!(!limiter.flush(&all("c"), at(400)));
        assert_eq!(limiter.next, Some(at(1000)));
        // At 1.1 s the sends at 0 and 0.1 s have aged out: room for 2.
        assert!(limiter.flush(&all("c"), at(1100)));
        for index in &held {
            assert_eq!(
                limiter.published[*index],
                titled("c"),
                "key {index} was starved"
            );
        }
        let served = (0..KEYS)
            .filter(|index| limiter.published[*index] == titled("c"))
            .count();
        assert_eq!(served, 2, "the deck went over 30 faces a second");
    }

    /// Measures the host's share of key latency over the loopback OpenAction
    /// WebSocket (ADR 0006 decision 11): `press -> plugin` and `setImage -> face`.
    ///
    /// Run with:
    /// `cargo test --release --locked -- --ignored --nocapture host_latency`
    #[tokio::test]
    #[ignore]
    async fn host_latency() -> Result<()> {
        const SAMPLES: usize = 500;
        const KEY: usize = 7;
        const ACTION: &str = "com.example.net.clients";

        // 1. press -> plugin: from just before Press::Up (after Press::Down was
        //    read by the fake) until the fake reads keyUp off its socket.
        let mut press_samples = Vec::with_capacity(SAMPLES);
        {
            let (launcher, mut fakes) = fakes();
            let mut host = Host::with_launcher(launcher, store()?);
            host.show(
                keys(&[(KEY, slot(ACTION, json!({})))]),
                BTreeMap::new(),
                Path::new(DECK),
            );
            let Fake {
                mut socket,
                exit: _exit,
                ..
            } = launched(&mut fakes).await?;
            assert_eq!(next(&mut socket).await?["event"], "deviceDidConnect");
            assert_eq!(next(&mut socket).await?["event"], "willAppear");
            face(&mut host, KEY, |face| face.note == PluginNote::Running).await?;

            for _ in 0..SAMPLES {
                host.press(KEY, Press::Down);
                let down = next(&mut socket).await?;
                assert_eq!(down["event"], "keyDown");

                let started = std::time::Instant::now();
                host.press(KEY, Press::Up);
                let up = next(&mut socket).await?;
                press_samples.push(started.elapsed());
                assert_eq!(up["event"], "keyUp");
            }
        }

        // 2. setImage -> face: from just before the fake writes a 216x216 PNG
        //    setImage until host.faces observes the new image, spaced >= 150 ms
        //    apart so the 10-per-second-per-key cap never delays a sample.
        let pngs = crate::tests::plugin_faces(SAMPLES)?;

        let mut image_samples = Vec::with_capacity(SAMPLES);
        {
            let (launcher, mut fakes) = fakes();
            let mut host = Host::with_launcher(launcher, store()?);
            host.show(
                keys(&[(KEY, slot(ACTION, json!({})))]),
                BTreeMap::new(),
                Path::new(DECK),
            );
            let Fake {
                mut socket,
                exit: _exit,
                ..
            } = launched(&mut fakes).await?;
            assert_eq!(next(&mut socket).await?["event"], "deviceDidConnect");
            let appear = next(&mut socket).await?;
            assert_eq!(appear["event"], "willAppear");
            let context = appear["context"].as_str().context("a context")?.to_owned();
            face(&mut host, KEY, |face| face.note == PluginNote::Running).await?;

            for png in &pngs {
                let message = json!({
                    "event": "setImage",
                    "context": &context,
                    "payload": { "image": data_url(png) },
                })
                .to_string();
                time::sleep(Duration::from_millis(150)).await;
                let started = std::time::Instant::now();
                socket.send(Message::text(message)).await?;
                face(&mut host, KEY, showing(png)).await?;
                image_samples.push(started.elapsed());
            }
        }

        crate::tests::report_latency("press -> plugin", &mut press_samples);
        crate::tests::report_latency("setImage -> face", &mut image_samples);
        Ok(())
    }
}
