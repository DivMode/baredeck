//! The plugin's connection to T3 Code, as BareDeck's core makes it
//! (`src/t3.rs`): a thread of its own that reads T3 Code's WebSocket with a
//! blocking poller, keeps the shell and server config, and publishes what
//! the keys show. It asks T3 Code to rescan usage limits while a
//! weekly-limit key is shown, runs the control keys' presses while one is
//! shown, and connects again after 1 s, doubling to 30 s.

mod control_rpc;

use std::{
    fmt,
    fs::File,
    io::{self, ErrorKind, Read, Write},
    net::{SocketAddr, TcpStream},
    num::NonZeroUsize,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use polling::{Event, Events, Poller};
use serde::Deserialize;
use serde_json::{Value, json, value::RawValue};
use tokio::sync::{mpsc as async_mpsc, watch};
use tungstenite::{self as ws, Message, WebSocket, protocol::WebSocketConfig};

use crate::{
    config::Config,
    controls::{Board, Control},
    protocol::{ConfigItem, ServerConfig, Shell, ShellItem, Stamp},
    state::{Offline, View},
    token::{BadToken, NoT3, Rejected, Tokens},
};
use control_rpc::ControlSession;

const IO_TIMEOUT: Duration = Duration::from_secs(10);
const SYNC_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_RECONNECT_DELAY: Duration = Duration::from_secs(30);
// Match T3 Code's socketHeartbeat.ts and allow three missed server heartbeats.
const SERVER_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(20);
const IDLE_TIMEOUT: Duration = SERVER_HEARTBEAT_INTERVAL.saturating_mul(3);
// T3 Code rescans usage limits only when a client asks. Its own client asks at
// most every five minutes while limits are shown (refreshUsageLimits in
// packages/client-runtime/src/state/usage.ts), and so did Turnkey
// (src/core/usage/refresh.ts). Without it the reports age past the 15-minute
// freshness limit and the weekly-limit keys go stale.
const LIMITS_REFRESH_INTERVAL: Duration = Duration::from_secs(5 * 60);
// A provider's health (installed, signed in, ready) arrives only with a full
// server.refreshProviders. limitsOnly skips the health checks, so every third
// scheduled refresh is a full one: a health check every 15 minutes, as
// Turnkey's refresh-when-stale effectively did.
const FULL_REFRESH_EVERY: u64 = 3;
// A press shares a refresh still in flight instead of starting another, so a
// hammered key cannot run provider health checks back to back.
const PRESS_REFRESH_WAIT: Duration = Duration::from_secs(15);
/// The Stream Deck MK.2's keys: the most presses handled between two looks
/// at T3 Code's state, and half the command queue.
const KEYS: usize = 15;

type Socket = WebSocket<DeadlineStream>;

/// The socket's registration with the poller that a key press wakes.
const SOCKET_KEY: usize = 0;

/// Wakes the socket reader for a key press. `pending` says a command is
/// queued; the poller's notification only interrupts a wait already under way.
struct Wake {
    poller: Poller,
    pending: AtomicBool,
}

impl Wake {
    fn new() -> io::Result<Self> {
        Ok(Self {
            poller: Poller::new()?,
            pending: AtomicBool::new(false),
        })
    }

    fn ring(&self) -> io::Result<()> {
        self.pending.store(true, Ordering::SeqCst);
        self.poller.notify()
    }
}

struct DeadlineStream {
    stream: TcpStream,
    read_deadline: Instant,
    /// Set by `wake_on`: the poller this stream is registered with.
    wake: Option<Arc<Wake>>,
    /// Room for the one event this stream waits for, kept between reads.
    events: Events,
}

impl DeadlineStream {
    fn new(stream: TcpStream, read_deadline: Instant) -> Self {
        Self {
            stream,
            read_deadline,
            wake: None,
            events: Events::with_capacity(NonZeroUsize::MIN),
        }
    }

    /// From now on a key press interrupts a read, which returns WouldBlock.
    #[expect(
        unsafe_code,
        reason = "polling's Poller::add is unsafe; Drop upholds its contract"
    )]
    fn wake_on(&mut self, wake: Arc<Wake>) -> io::Result<()> {
        // SAFETY: Drop deletes the stream from this poller before the stream
        // is closed, and the stream is not registered anywhere else.
        unsafe { wake.poller.add(&self.stream, Event::none(SOCKET_KEY))? };
        self.wake = Some(wake);
        Ok(())
    }

    fn remaining(&self) -> io::Result<Duration> {
        self.read_deadline
            .checked_duration_since(Instant::now())
            .filter(|remaining| !remaining.is_zero())
            .ok_or_else(|| ErrorKind::TimedOut.into())
    }
}

impl Drop for DeadlineStream {
    fn drop(&mut self) {
        if let Some(wake) = &self.wake {
            #[expect(
                clippy::let_underscore_must_use,
                reason = "Drop has no caller to tell, and the stream closes right after"
            )]
            let _ = wake.poller.delete(&self.stream);
        }
    }
}

impl Read for DeadlineStream {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        // Tungstenite can resume a partial frame after WouldBlock. Check for a
        // key press on every underlying read, including mid-frame reads.
        if let Some(wake) = &self.wake {
            loop {
                if wake.pending.swap(false, Ordering::SeqCst) {
                    return Err(ErrorKind::WouldBlock.into());
                }
                let remaining = self.remaining()?;
                // Registrations are one-shot: arm it again for this wait.
                wake.poller
                    .modify(&self.stream, Event::readable(SOCKET_KEY))?;
                self.events.clear();
                wake.poller.wait(&mut self.events, Some(remaining))?;
                // A press that arrived with data still goes first; the data
                // waits in the socket for the next read.
                if wake.pending.swap(false, Ordering::SeqCst) {
                    return Err(ErrorKind::WouldBlock.into());
                }
                if !self.events.is_empty() {
                    break;
                }
                // Timed out, or woken with nothing to do: check the deadline.
            }
        }
        // A read timeout bounds a read without a poller, and a spurious
        // readiness report with one.
        self.stream.set_read_timeout(Some(self.remaining()?))?;
        match self.stream.read(buffer) {
            // Unix reports an expired read timeout as WouldBlock, Windows as
            // TimedOut. WouldBlock here would read as a key press.
            Err(error) if error.kind() == ErrorKind::WouldBlock => Err(ErrorKind::TimedOut.into()),
            result => result,
        }
    }
}

impl Write for DeadlineStream {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        self.stream.write(buffer)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
    }
}

/// A thread in a T3 Code environment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ThreadLink {
    pub environment_id: String,
    pub thread_id: String,
}

/// What a key press asks of T3 Code.
pub enum Input {
    /// A control key, `context`: `thread` is the thread its face showed when
    /// it went down, and `held` how long it was held.
    Press {
        context: String,
        control: Control,
        thread: Option<String>,
        held: Duration,
    },
    /// A key opened this thread: the controls act on it now.
    Select(ThreadLink),
    /// A weekly-limit key: rescan the usage limits now.
    Refresh,
}

pub struct Commands {
    sender: mpsc::SyncSender<Input>,
    wake: Arc<Wake>,
}

impl Commands {
    pub fn send(&self, command: Input) -> Result<()> {
        self.sender
            .try_send(command)
            .map_err(|_| anyhow!("T3 Code command queue is unavailable"))?;
        self.wake.ring().context("wake T3 Code socket")
    }
}

impl Drop for Commands {
    /// Wakes the reader so it sees that nobody is listening any more.
    fn drop(&mut self) {
        #[expect(
            clippy::let_underscore_must_use,
            reason = "a reader that already stopped needs no wake"
        )]
        let _ = self.wake.ring();
    }
}

/// The connection to T3 Code. Dropping it ends its thread and closes its
/// socket.
pub struct Connection {
    /// What T3 Code shows now, or why it is offline.
    pub views: watch::Receiver<Result<View, Offline>>,
    pub commands: Commands,
    /// The threads the New key launched, to open in T3 Code.
    pub opens: async_mpsc::UnboundedReceiver<ThreadLink>,
}

struct CommandQueue {
    receiver: mpsc::Receiver<Input>,
    wake: Arc<Wake>,
}

fn command_channel() -> io::Result<(Commands, CommandQueue)> {
    let wake = Arc::new(Wake::new()?);
    let (sender, receiver) = mpsc::sync_channel(2 * KEYS);
    Ok((
        Commands {
            sender,
            wake: Arc::clone(&wake),
        },
        CommandQueue { receiver, wake },
    ))
}

/// Whether the deck shows weekly usage limits, so T3 Code reports them and
/// the plugin asks it to rescan them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UsageLimits {
    Shown,
    Hidden,
}

/// Whether the deck shows a control key, so the connection runs the
/// controls: their thread, their faces and their presses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Controls {
    Shown,
    Hidden,
}

/// With no `origin` set, while T3 Code has never started or its runtime
/// file is gone.
pub const NOT_RUNNING: &str = "T3 Code isn't running. BareDeck connects when it starts.";

/// T3 Code's runtime file is missing (`NOT_RUNNING`).
#[derive(Debug)]
pub struct NotRunning;

impl fmt::Display for NotRunning {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(NOT_RUNNING)
    }
}

impl std::error::Error for NotRunning {}

/// The most of T3 Code's runtime file the plugin reads; it is a few hundred
/// bytes.
const RUNTIME_FILE_LIMIT: u64 = 64 * 1024;

/// What the plugin takes from T3 Code's runtime file.
#[derive(Deserialize)]
struct ServerRuntime {
    origin: String,
}

/// T3 Code's address as its runtime file at `path` gives it, checked as the
/// `origin` setting is. Opens the file for reading only. A missing file
/// means T3 Code isn't running (`NOT_RUNNING`); any other problem says what
/// is wrong with the file.
fn discover(path: &Path) -> Result<String> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => {
            return Err(anyhow::Error::new(NotRunning));
        }
        Err(error) => {
            return Err(error).context(format!("read T3 Code's {}", path.display()));
        }
    };
    let mut bytes = Vec::new();
    file.take(RUNTIME_FILE_LIMIT)
        .read_to_end(&mut bytes)
        .with_context(|| format!("read T3 Code's {}", path.display()))?;
    let runtime: ServerRuntime = serde_json::from_slice(&bytes).map_err(|_| {
        anyhow!(
            "T3 Code's {} has no address BareDeck can read",
            path.display()
        )
    })?;
    crate::config::loopback_origin(&runtime.origin).with_context(|| {
        format!(
            "T3 Code's {} names an address BareDeck won't use",
            path.display()
        )
    })
}

/// Where to connect this time: the `origin` setting, or the one in T3
/// Code's runtime file, read again at each attempt so the plugin follows T3
/// Code to a new port.
fn address(config: &Config, runtime_file: &Result<PathBuf, String>) -> Result<String> {
    match &config.origin {
        Some(origin) => Ok(origin.clone()),
        None => match runtime_file {
            Ok(path) => discover(path),
            Err(error) => bail!("{error}"),
        },
    }
}

/// Connects to T3 Code for `config` on a thread of its own. `runtime_file`
/// is where T3 Code says where it is (`token::server_runtime_file()` outside
/// tests). `tokens` is the whole plugin's, so a connection started again
/// does not forget which token was issued already.
pub fn watch(
    config: Config,
    limits: UsageLimits,
    controls: Controls,
    runtime_file: Result<PathBuf, String>,
    tokens: Arc<Mutex<Tokens>>,
) -> Result<Connection> {
    let (sender, receiver) = watch::channel(Err(Offline::Unknown));
    let (commands, queue) = command_channel().context("create T3 Code command channel")?;
    let (open_sender, opens) = async_mpsc::unbounded_channel();
    thread::Builder::new()
        .name("T3 Code socket".into())
        .spawn(move || {
            reconnect(
                &config,
                (limits, controls),
                &runtime_file,
                &sender,
                &queue,
                &open_sender,
                &tokens,
            );
        })
        .context("start T3 Code socket reader")?;
    Ok(Connection {
        views: receiver,
        commands,
        opens,
    })
}

fn reconnect(
    config: &Config,
    (limits, show_controls): (UsageLimits, Controls),
    runtime_file: &Result<PathBuf, String>,
    sender: &watch::Sender<Result<View, Offline>>,
    queue: &CommandQueue,
    opens: &async_mpsc::UnboundedSender<ThreadLink>,
    tokens: &Mutex<Tokens>,
) {
    let agent = agent();
    let mut delay = Duration::from_secs(1);
    let mut last_error = String::new();
    let mut board = Board::default();
    while !sender.is_closed() {
        let result = address(config, runtime_file).and_then(|origin| {
            connect(&agent, &origin, &config.token_file, tokens).and_then(|mut socket| {
                // Never replay an input across a disconnect.
                queue.wake.pending.store(false, Ordering::SeqCst);
                while queue.receiver.try_recv().is_ok() {}
                socket.get_mut().wake_on(Arc::clone(&queue.wake))?;
                let controls = (show_controls == Controls::Shown)
                    .then(|| ControlSession::new(&mut board, opens));
                subscribe(&mut socket, sender, limits, queue, controls)
            })
        });
        match result {
            Ok(()) => return,
            Err(error) => {
                let reason = offline_reason(&error);
                let mut was_connected = false;
                sender.send_if_modified(|previous| {
                    was_connected = previous.is_ok();
                    if previous.as_ref().err() == Some(&reason) {
                        return false;
                    }
                    *previous = Err(reason);
                    true
                });
                if was_connected {
                    delay = Duration::from_secs(1);
                    last_error.clear();
                }
                let message = error.to_string();
                if message != last_error {
                    eprintln!("T3 Code offline. {message}");
                    last_error = message;
                }
            }
        }
        if !back_off(queue, delay) {
            return;
        }
        delay = (delay * 2).min(MAX_RECONNECT_DELAY);
    }
}

fn offline_reason(error: &anyhow::Error) -> Offline {
    if error.downcast_ref::<NotRunning>().is_some() {
        Offline::NotRunning
    } else if error.downcast_ref::<NoT3>().is_some() {
        Offline::OpenT3Code
    } else if error.downcast_ref::<Rejected>().is_some()
        || error.downcast_ref::<BadToken>().is_some()
    {
        Offline::BadToken
    } else {
        Offline::Unknown
    }
}

/// Waits `delay` before the next attempt to connect. Returns false at once
/// when the plugin drops the connection, which disconnects the command
/// queue, so a stopped connection's thread ends now rather than after up to
/// 30 s. A press while offline is dropped, as every connect drops one.
fn back_off(queue: &CommandQueue, delay: Duration) -> bool {
    let until = Instant::now() + delay;
    loop {
        let Some(left) = until.checked_duration_since(Instant::now()) else {
            return true;
        };
        match queue.receiver.recv_timeout(left) {
            Ok(_) => {}
            Err(mpsc::RecvTimeoutError::Timeout) => return true,
            Err(mpsc::RecvTimeoutError::Disconnected) => return false,
        }
    }
}

#[derive(Deserialize)]
struct Ticket {
    ticket: String,
}

fn agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .max_redirects(0)
        .proxy(None)
        .timeout_global(Some(IO_TIMEOUT))
        .build()
        .into()
}

/// A WebSocket ticket for the token in `token_file`, which `tokens` issues
/// when it is missing or T3 Code rejects it.
fn ticket(
    agent: &ureq::Agent,
    origin: &str,
    token_file: &Path,
    tokens: &mut Tokens,
) -> Result<String> {
    tokens.ticket(token_file, |token| request_ticket(agent, origin, token))
}

fn request_ticket(agent: &ureq::Agent, origin: &str, token: &str) -> Result<String> {
    let mut reply = agent
        .post(format!("{origin}/api/auth/websocket-ticket"))
        .header("Authorization", format!("Bearer {token}"))
        .send_empty()
        .map_err(|error| match error {
            ureq::Error::StatusCode(status @ (401 | 403)) => anyhow::Error::new(Rejected(status)),
            ureq::Error::StatusCode(status) => {
                anyhow!("websocket-ticket POST returned HTTP {status}")
            }
            _ => anyhow!("T3 Code didn't answer"),
        })?;
    let body = reply
        .body_mut()
        .with_config()
        .limit(16 * 1024)
        .read_to_vec()
        .map_err(|_| anyhow!("could not read the T3 Code ticket response"))?;
    let ticket: Ticket =
        serde_json::from_slice(&body).map_err(|_| anyhow!("invalid T3 Code ticket response"))?;
    ensure!(!ticket.ticket.is_empty(), "empty T3 Code WebSocket ticket");
    Ok(ticket.ticket)
}

fn connect(
    agent: &ureq::Agent,
    origin: &str,
    token_file: &Path,
    tokens: &Mutex<Tokens>,
) -> Result<Socket> {
    // Held while a token is issued, so an old connection still winding down
    // and its replacement never run t3 at once.
    let ticket = ticket(
        agent,
        origin,
        token_file,
        &mut tokens.lock().unwrap_or_else(PoisonError::into_inner),
    )?;

    let authority = origin
        .strip_prefix("http://")
        .context("invalid T3 Code origin")?;
    // T3 Code Status (MIT), t3-live-client.ts and t3-protocol.ts.
    let url = format!(
        "ws://{authority}/ws?wsTicket={}&orchestrationProtocol=2",
        url_component(&ticket)
    );
    let address: SocketAddr = authority
        .parse()
        .context("invalid T3 Code socket address")?;
    let stream =
        TcpStream::connect_timeout(&address, IO_TIMEOUT).context("connect to T3 Code WebSocket")?;
    stream.set_write_timeout(Some(IO_TIMEOUT))?;
    let stream = DeadlineStream::new(stream, Instant::now() + IO_TIMEOUT);
    // The peer is the loopback T3 Code server this token authenticates. Its
    // initial shell snapshot carries every retained settled thread
    // (apps/server/src/orchestration-v2/ShellStream.ts) and has no fixed bound,
    // so a cap would strand the plugin offline, retrying the same snapshot.
    let options = WebSocketConfig::default()
        .max_message_size(None)
        .max_frame_size(None);
    // The socket has one dedicated reader thread, with Tungstenite's
    // synchronous API.
    let (socket, _) = ws::client::client_with_config(url, stream, Some(options))
        .map_err(|_| anyhow!("T3 Code WebSocket upgrade failed"))?;
    Ok(socket)
}

pub fn url_component(value: &str) -> String {
    let mut result = String::new();
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
            result.push(char::from(byte));
        } else {
            result.push_str(&format!("%{byte:02X}"));
        }
    }
    result
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Frame<'a> {
    #[serde(rename = "_tag")]
    tag: &'a str,
    request_id: Option<&'a str>,
    #[serde(borrow)]
    values: Option<Vec<&'a RawValue>>,
    #[serde(borrow)]
    exit: Option<&'a RawValue>,
}

fn request(id: &str, tag: &str, payload: Value) -> Value {
    json!({ "_tag": "Request", "id": id, "tag": tag, "payload": payload, "headers": [] })
}

/// How much a provider refresh rescans.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RefreshScope {
    /// Usage limits, provider health and model discovery.
    Full,
    LimitsOnly,
}

fn refresh_request(id: &str, scope: RefreshScope) -> Value {
    // The config stream above carries the refreshed providers and limits, so
    // the reply is unused: omitProviders keeps it small. limitsOnly skips
    // health checks and model discovery.
    let payload = if scope == RefreshScope::Full {
        json!({ "workspaceSnapshotsOnDemand": true, "omitProviders": true })
    } else {
        json!({ "limitsOnly": true, "omitProviders": true, "workspaceSnapshotsOnDemand": true })
    };
    request(id, "server.refreshProviders", payload)
}

/// When to ask T3 Code to rescan usage limits and provider health.
struct Refresher {
    next: Option<Instant>,
    reset: Option<Stamp>,
    scheduled: u64,
    resets: u64,
    pressed: u64,
    in_flight: Option<(String, Instant)>,
}

impl Refresher {
    fn new(start: Option<Instant>) -> Self {
        Self {
            next: start,
            reset: None,
            scheduled: 0,
            resets: 0,
            pressed: 0,
            in_flight: None,
        }
    }

    fn deadline(&self) -> Option<Instant> {
        self.next
    }

    /// The regular scan (full first, then every third) covers a coincident
    /// reset. Otherwise rescan limits once when the fresh reading expires.
    fn due(&mut self, now: Instant, stamp: Stamp) -> Option<Value> {
        let reset = self.reset.take_if(|at| *at <= stamp);
        if self.next? > now {
            reset?;
            // A press still in flight may have sampled the pre-reset limits.
            self.resets += 1;
            return Some(refresh_request(
                &format!("reset-{}", self.resets),
                RefreshScope::LimitsOnly,
            ));
        }
        let scope = if self.scheduled.is_multiple_of(FULL_REFRESH_EVERY) {
            RefreshScope::Full
        } else {
            RefreshScope::LimitsOnly
        };
        self.scheduled += 1;
        self.next = Some(now + LIMITS_REFRESH_INTERVAL);
        Some(refresh_request(
            &format!("limits-{}", self.scheduled),
            scope,
        ))
    }

    /// A press on a weekly-limit key: a full refresh at once (Turnkey's
    /// refreshAll), unless one the key started is still in flight.
    fn press(&mut self, now: Instant) -> Option<Value> {
        self.next?;
        if self
            .in_flight
            .as_ref()
            .is_some_and(|(_, until)| now < *until)
        {
            return None;
        }
        self.pressed += 1;
        let id = format!("refresh-{}", self.pressed);
        self.in_flight = Some((id.clone(), now + PRESS_REFRESH_WAIT));
        Some(refresh_request(&id, RefreshScope::Full))
    }

    fn answered(&mut self, id: &str) {
        if self
            .in_flight
            .as_ref()
            .is_some_and(|(pending, _)| pending == id)
        {
            self.in_flight = None;
        }
    }
}

fn send(socket: &mut Socket, message: Value) -> Result<()> {
    socket
        .send(Message::Text(message.to_string().into()))
        .map_err(|_| anyhow!("could not send a T3 Code RPC frame"))
}

fn subscribe(
    socket: &mut Socket,
    sender: &watch::Sender<Result<View, Offline>>,
    limits: UsageLimits,
    queue: &CommandQueue,
    mut controls: Option<ControlSession<'_>>,
) -> Result<()> {
    send(
        socket,
        request("shell", "orchestration.subscribeShell", json!({})),
    )?;
    // Turnkey consumes this stream for native and hub usage reports.
    send(
        socket,
        request(
            "config",
            "subscribeServerConfig",
            json!({
                "omitKeybindings": true,
                "workspaceSnapshotsOnDemand": true,
                "usageLimitSources": limits == UsageLimits::Shown
            }),
        ),
    )?;
    let mut shell = Shell::default();
    let mut config: Option<ServerConfig> = None;
    let mut wake = None;
    let mut dirty = false;
    let started = Instant::now();
    let mut idle_by = started + IDLE_TIMEOUT;
    let sync_by = started + SYNC_TIMEOUT;
    // The first refresh goes out as soon as both snapshots have arrived.
    let mut refresher = Refresher::new((limits == UsageLimits::Shown).then_some(started));
    while !sender.is_closed() {
        let now = Instant::now();
        let stamp = Stamp::now();
        let synced = shell.sequence.is_some() && config.is_some();
        ensure!(
            synced || now < sync_by,
            "T3 Code did not send its initial snapshots"
        );
        ensure!(
            now < idle_by,
            "T3 Code sent no WebSocket frames for 60 seconds"
        );
        if synced && let Some(frame) = refresher.due(now, stamp) {
            send(socket, frame)?;
        }
        if synced && (dirty || wake.is_some_and(|wake| wake <= stamp)) {
            let (mut view, next_wake) = View::derive(&shell.threads, config.as_ref(), stamp);
            // The existing freshness deadline wakes us at the reset. A
            // repeat of the expired report is stale and cannot rearm it.
            refresher.reset = view.next_reset;
            wake = next_wake;
            if let (Some(controls), Some(config)) = (&mut controls, &config) {
                wake = wake
                    .into_iter()
                    .chain(controls.refresh(&shell, config, stamp))
                    .min();
                view.controls = Some(controls.view(&shell, config));
            }
            dirty = false;
            sender.send_if_modified(|previous| {
                if previous.as_ref().ok() == Some(&view) {
                    return false;
                }
                *previous = Ok(view);
                true
            });
        }

        if let (true, Some(config)) = (synced, &config) {
            if let Some(controls) = &mut controls {
                dirty |= controls.expire(now);
            }
            // Recompute the visible state between batches of button input.
            for input in queue.receiver.try_iter().take(KEYS) {
                if matches!(input, Input::Refresh) {
                    if let Some(frame) = refresher.press(now) {
                        send(socket, frame)?;
                    }
                } else if let Some(controls) = &mut controls {
                    controls.input(socket, input, &shell, config)?;
                    dirty = true;
                }
            }
        } else {
            while queue.receiver.try_recv().is_ok() {}
        }
        if dirty && synced {
            continue;
        }
        let mut deadline = if synced {
            idle_by
        } else {
            idle_by.min(sync_by)
        };
        if let Some(wake) = wake {
            deadline = deadline.min(now + stamp.until(wake));
        }
        if let Some(refresh) = refresher.deadline().filter(|_| synced) {
            deadline = deadline.min(refresh);
        }
        if let Some(control_deadline) = controls.as_ref().and_then(ControlSession::deadline) {
            deadline = deadline.min(control_deadline);
        }
        socket.get_mut().read_deadline = deadline;
        let message = match socket.read() {
            Ok(message) => {
                let received = Instant::now();
                if received >= idle_by || (!synced && received >= sync_by) {
                    continue;
                }
                idle_by = received + IDLE_TIMEOUT;
                message
            }
            Err(ws::Error::Io(error))
                if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) =>
            {
                continue;
            }
            Err(_) => bail!("T3 Code WebSocket disconnected"),
        };
        let text = match message {
            Message::Text(text) => text,
            Message::Close(_) => bail!("T3 Code closed the WebSocket"),
            Message::Ping(_) => {
                socket
                    .flush()
                    .map_err(|_| anyhow!("could not send WebSocket Pong"))?;
                continue;
            }
            _ => continue,
        };
        let frames = if text.trim_start().starts_with('[') {
            serde_json::from_str::<Vec<Frame>>(&text)
        } else {
            serde_json::from_str::<Frame>(&text).map(|frame| vec![frame])
        }
        .map_err(|_| anyhow!("invalid T3 Code RPC frame"))?;

        for frame in frames {
            match (frame.tag, frame.request_id) {
                ("Chunk", Some(id)) => {
                    let values = frame.values.context("T3 Code RPC chunk has no values")?;
                    for item in values {
                        match id {
                            "shell" => {
                                let item: ShellItem = serde_json::from_str(item.get())
                                    .map_err(|_| anyhow!("invalid T3 Code shell item"))?;
                                dirty |= shell.apply(item)?;
                            }
                            "config" => {
                                let item: ConfigItem = serde_json::from_str(item.get())
                                    .map_err(|_| anyhow!("invalid T3 Code config item"))?;
                                dirty |= item.apply(&mut config)?;
                            }
                            _ => {}
                        }
                    }
                    send(socket, json!({ "_tag": "Ack", "requestId": id }))?;
                }
                ("Exit", Some("shell")) => bail!("T3 Code ended the shell subscription"),
                ("Exit", Some("config")) => bail!("T3 Code ended the config subscription"),
                ("Exit", Some(id)) => {
                    refresher.answered(id);
                    if let (Some(controls), Some(config), Some(exit)) =
                        (&mut controls, &config, frame.exit)
                    {
                        dirty |= controls.reply(socket, id, exit, &shell, config)?;
                    }
                }
                ("Defect" | "ClientProtocolError", _) => bail!("T3 Code RPC protocol error"),
                _ => {}
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use std::net::{Ipv4Addr, TcpListener};

    #[cfg(unix)]
    use tokio::sync::mpsc::unbounded_channel;

    use super::*;
    use crate::testing::TIMEOUT;
    #[cfg(unix)]
    use crate::{
        state::{Face, Key, SendTemplate},
        testing::{FakeT3, ISSUED, answer_ticket, issued, scratch, write_token},
        token::read_token_file,
    };

    #[cfg(unix)]
    const FIXTURE: &str = include_str!("../tests/fixtures/controls.json");
    #[cfg(unix)]
    const REFUSED: &str = include_str!("../tests/fixtures/operate-refused.json");

    #[cfg(unix)]
    fn read_json(peer: &mut WebSocket<TcpStream>) -> Result<Value> {
        Ok(serde_json::from_str(&peer.read()?.into_text()?)?)
    }

    #[cfg(unix)]
    fn write_json(peer: &mut WebSocket<TcpStream>, data: Value) -> Result<()> {
        peer.send(Message::Text(data.to_string().into()))?;
        Ok(())
    }

    #[cfg(unix)]
    fn chunk(id: &str, item: Value) -> Value {
        json!({ "_tag": "Chunk", "requestId": id, "values": [item] })
    }

    #[cfg(unix)]
    fn success(id: &str, value: Value) -> Value {
        json!({ "_tag": "Exit", "requestId": id, "exit": { "_tag": "Success", "value": value } })
    }

    /// `actual` is the request `expected` describes, where each `"<uuid>"`
    /// in it stands for a random version 4 UUID.
    #[cfg(unix)]
    fn assert_request(actual: &Value, id: &str, tag: &str, expected: Value) {
        let mut expected =
            json!({ "_tag": "Request", "id": id, "tag": tag, "headers": [], "payload": expected });
        for field in ["commandId", "threadId", "messageId"] {
            let value = &actual["payload"][field];
            if expected["payload"][field] == "<uuid>" {
                let uuid = value.as_str().expect("UUID is a string");
                assert_eq!(
                    uuid.split('-').map(str::len).collect::<Vec<_>>(),
                    [8, 4, 4, 4, 12]
                );
                assert!(
                    uuid.bytes()
                        .all(|byte| byte == b'-' || byte.is_ascii_hexdigit())
                );
                assert_eq!(uuid.as_bytes()[14], b'4');
                assert!(matches!(uuid.as_bytes()[19], b'8' | b'9' | b'a' | b'b'));
                expected["payload"][field] = value.clone();
            }
        }
        assert_eq!(actual, &expected);
    }

    #[cfg(unix)]
    async fn current_view(
        updates: &mut watch::Receiver<Result<View, Offline>>,
        matches: impl Fn(&View) -> bool,
    ) -> Result<View> {
        tokio::time::timeout(
            TIMEOUT,
            updates.wait_for(|value| value.as_ref().ok().is_some_and(&matches)),
        )
        .await??
        .clone()
        .ok()
        .context("expected a view")
    }

    #[cfg(unix)]
    fn feedback<'a>(view: &'a View, context: &str) -> Option<&'a str> {
        view.controls
            .as_ref()
            .and_then(|controls| controls.feedback.get(context).copied())
    }

    /// The core's control test (`src/t3/tests.rs`) on the plugin's
    /// connection: each press sends the core's RPC, a second Model or Effort
    /// press waits for the shell to report the first, Send reviews before
    /// it sends, New launches and opens, and a refusal flashes on its key.
    #[cfg(unix)]
    #[tokio::test]
    async fn control_presses_send_the_cores_rpcs_and_report_a_correlated_refusal() -> Result<()> {
        let (directory, t3) = scratch("controls")?;
        let token_file = directory.join("token");
        write_token(&token_file, ISSUED, 0o600)?;
        let mut fake = FakeT3::start()?;
        let (keep, _kept) = unbounded_channel();
        let Connection {
            views: mut updates,
            commands,
            mut opens,
        } = watch(
            Config {
                origin: Some(fake.origin.clone()),
                token_file,
            },
            UsageLimits::Hidden,
            Controls::Shown,
            Err("the test gives T3 Code's address".to_owned()),
            Arc::new(Mutex::new(Tokens::new(Ok(t3), None, keep))),
        )?;
        let mut peer = tokio::time::timeout(TIMEOUT, fake.sockets.recv())
            .await?
            .context("the plugin connects")?;

        let fixture: Value = serde_json::from_str(FIXTURE)?;
        assert_eq!(read_json(&mut peer)?["tag"], "orchestration.subscribeShell");
        assert_eq!(read_json(&mut peer)?["tag"], "subscribeServerConfig");
        let send_snapshot = |peer: &mut WebSocket<TcpStream>, snapshot: Value| -> Result<()> {
            write_json(
                peer,
                chunk("shell", json!({"kind": "snapshot", "snapshot": snapshot})),
            )?;
            assert_eq!(read_json(peer)?, json!({"_tag":"Ack","requestId":"shell"}));
            Ok(())
        };
        send_snapshot(&mut peer, fixture["snapshot"].clone())?;
        write_json(
            &mut peer,
            chunk(
                "config",
                json!({"type":"snapshot", "config":fixture["serverConfig"]}),
            ),
        )?;
        assert_eq!(
            read_json(&mut peer)?,
            json!({"_tag":"Ack","requestId":"config"})
        );
        let view = current_view(&mut updates, |_| true).await?;
        let controls = view.controls.context("controls should be visible")?;
        assert_eq!(controls.thread_id.as_deref(), Some("selected"));

        let press = |context: &str, control, thread: Option<&str>, held| {
            commands.send(Input::Press {
                context: context.to_owned(),
                control,
                thread: thread.map(str::to_owned),
                held,
            })
        };
        let tap = Duration::ZERO;
        let selected = Some("selected");
        let dispatch = "orchestration.dispatchCommand";

        // A partial server frame forces the connection into another
        // underlying read. The press must wake that read without a heartbeat
        // or deadline; a missed wake fails on the peer's read timeout.
        peer.get_mut().write_all(&[0x81])?;
        press("model", Control::Model, selected, tap)?;
        assert_request(
            &read_json(&mut peer)?,
            "control-1",
            dispatch,
            json!({
                "type":"thread.model-selection.set", "commandId":"<uuid>", "threadId":"selected",
                "modelSelection":{"instanceId":"claudeAgent","model":"cinder","options":[
                    {"id":"fastMode","value":true}, {"id":"effort","value":"medium"}
                ]}
            }),
        );
        // Complete the interrupted frame with an ignored diagnostic message.
        let remainder = br#"{"_tag":"Pong"}"#;
        peer.get_mut()
            .write_all(&[u8::try_from(remainder.len())?])?;
        peer.get_mut().write_all(remainder)?;
        write_json(&mut peer, success("control-1", json!({"sequence":11})))?;
        // Round-trip a frame so the reply is handled before the next press.
        write_json(&mut peer, chunk("config", json!({"type":"ignored"})))?;
        assert_eq!(read_json(&mut peer)?["requestId"], "config");

        // Accepted at sequence 11, but the shell still reports atlas: an
        // Effort press now would resend atlas and undo the Model press.
        press("effort", Control::Effort, selected, tap)?;
        current_view(&mut updates, |view| {
            feedback(view, "effort") == Some("Waiting")
        })
        .await?;
        write_json(&mut peer, chunk("config", json!({"type":"ignored"})))?;
        assert_eq!(
            read_json(&mut peer)?,
            json!({"_tag":"Ack","requestId":"config"}),
            "Effort must not dispatch before the shell reports the new model"
        );
        let mut switched = fixture["snapshot"]["threads"][0].clone();
        switched["modelSelection"] = json!({"instanceId":"claudeAgent","model":"cinder","options":[
            {"id":"fastMode","value":true}, {"id":"effort","value":"medium"}
        ]});
        write_json(
            &mut peer,
            chunk(
                "shell",
                json!({"kind":"thread.updated", "sequence":11, "location":"active", "thread":switched}),
            ),
        )?;
        assert_eq!(read_json(&mut peer)?["requestId"], "shell");
        current_view(&mut updates, |view| {
            view.controls
                .as_ref()
                .is_some_and(|controls| controls.faces[1].label.contains("Cinder"))
        })
        .await?;

        press("effort", Control::Effort, selected, tap)?;
        assert_request(
            &read_json(&mut peer)?,
            "control-2",
            dispatch,
            json!({
                "type":"thread.model-selection.set", "commandId":"<uuid>", "threadId":"selected",
                "modelSelection":{"instanceId":"claudeAgent","model":"cinder","options":[
                    {"id":"fastMode","value":true}, {"id":"effort","value":"high"}
                ]}
            }),
        );
        write_json(&mut peer, success("control-2", json!({"sequence":12})))?;
        // The owner switches the thread back to Atlas in T3 Code; Claude here
        // has no Plan mode, and the Plan press below needs one.
        write_json(
            &mut peer,
            chunk(
                "shell",
                json!({"kind":"thread.updated", "sequence":13, "location":"active", "thread":fixture["snapshot"]["threads"][0]}),
            ),
        )?;
        assert_eq!(read_json(&mut peer)?["requestId"], "shell");
        current_view(&mut updates, |view| {
            view.controls
                .as_ref()
                .is_some_and(|controls| controls.faces[1].label.contains("Atlas"))
        })
        .await?;

        // A tap reviews "Continue." and a press held half a second reviews a
        // restart; the second press within the review sends it.
        let send = Control::Send(SendTemplate::Continue);
        for (held_ms, intent, id) in [(499, "auto", "control-3"), (500, "restart", "control-4")] {
            press("send", send, selected, Duration::from_millis(held_ms))?;
            let view = current_view(&mut updates, |view| {
                view.controls
                    .as_ref()
                    .is_some_and(|controls| controls.review.is_some())
            })
            .await?;
            let Face::ControlReview(card) = Face::for_key(
                "send",
                Key::Send(SendTemplate::Continue),
                Ok(&view),
                Stamp::from_millis(0),
            )
            .0
            else {
                panic!("the first press shows the Send review");
            };
            assert_eq!(card.restart, intent == "restart");
            assert_eq!(card.title, "Opened in T3 Code");
            assert_eq!(card.text, "Continue.");
            // Another send key shows its own face, not this key's review.
            assert!(matches!(
                Face::for_key(
                    "other send",
                    Key::Send(SendTemplate::Continue),
                    Ok(&view),
                    Stamp::from_millis(0)
                )
                .0,
                Face::Control(_)
            ));
            tokio::time::sleep(Duration::from_millis(750)).await;
            press("send", send, selected, Duration::from_millis(999 - held_ms))?;
            let frame = read_json(&mut peer)?;
            assert_request(
                &frame,
                id,
                dispatch,
                json!({
                    "type":"message.dispatch", "commandId":"<uuid>", "messageId":"<uuid>", "threadId":"selected",
                    "text":"Continue.", "createdBy":"user", "creationSource":"mobile", "attachments":[],
                    "dispatchMode":{"type":"start_immediately"}, "deliveryIntent":intent
                }),
            );
            assert_ne!(frame["payload"]["commandId"], frame["payload"]["messageId"]);
            write_json(&mut peer, success(id, json!({"sequence":13})))?;
            // Round-trip an incoming frame before pressing the same key again.
            write_json(&mut peer, chunk("config", json!({"type":"ignored"})))?;
            assert_eq!(read_json(&mut peer)?["requestId"], "config");
            current_view(&mut updates, |view| {
                view.controls
                    .as_ref()
                    .is_some_and(|controls| controls.review.is_none())
            })
            .await?;
        }

        press("plan", Control::Plan, selected, tap)?;
        assert_request(
            &read_json(&mut peer)?,
            "control-5",
            dispatch,
            json!({
                "type":"thread.interaction-mode.set", "commandId":"<uuid>", "threadId":"selected", "interactionMode":"plan"
            }),
        );
        let mut urgent = fixture["snapshot"]["threads"][1].clone();
        urgent["opens"] = json!({"openedAt":1796296200000i64});
        urgent["modelSelection"] = json!({"instanceId":"codex","model":"atlas"});
        urgent["interactionMode"] = json!("plan");
        write_json(
            &mut peer,
            chunk(
                "shell",
                json!({"kind":"thread.updated", "sequence":15, "location":"active", "thread":urgent}),
            ),
        )?;
        assert_eq!(read_json(&mut peer)?["requestId"], "shell");
        current_view(&mut updates, |view| {
            view.controls
                .as_ref()
                .is_some_and(|controls| controls.thread_id.as_deref() == Some("urgent"))
        })
        .await?;
        press("plan", Control::Plan, Some("urgent"), tap)?;
        assert_request(
            &read_json(&mut peer)?,
            "control-6",
            dispatch,
            json!({
                "type":"thread.interaction-mode.set", "commandId":"<uuid>", "threadId":"urgent", "interactionMode":"default"
            }),
        );
        write_json(&mut peer, success("control-6", json!({"sequence":16})))?;
        // A refusal for a request the plugin never sent flashes nothing.
        let refused: Value = serde_json::from_str(REFUSED)?;
        write_json(
            &mut peer,
            json!([
                {"_tag":"Exit","requestId":"control-999","exit":refused},
                chunk("config", json!({"type":"ignored"}))
            ]),
        )?;
        assert_eq!(read_json(&mut peer)?["requestId"], "config");
        assert!(
            updates
                .borrow()
                .as_ref()
                .ok()
                .and_then(|view| view.controls.as_ref())
                .is_some_and(|controls| controls.feedback.is_empty())
        );
        write_json(
            &mut peer,
            json!({"_tag":"Exit","requestId":"control-5","exit":refused}),
        )?;
        let view = current_view(&mut updates, |view| feedback(view, "plan").is_some()).await?;
        assert_eq!(
            Face::for_key("plan", Key::Plan, Ok(&view), Stamp::from_millis(0)).0,
            Face::ControlResult("Read-only")
        );
        assert!(matches!(
            Face::for_key("model", Key::Model, Ok(&view), Stamp::from_millis(0)).0,
            Face::Control(_)
        ));

        commands.send(Input::Select(ThreadLink {
            environment_id: "test-environment".into(),
            thread_id: "selected".into(),
        }))?;
        current_view(&mut updates, |view| {
            view.controls
                .as_ref()
                .is_some_and(|controls| controls.thread_id.as_deref() == selected)
        })
        .await?;
        press("new", Control::New, selected, tap)?;
        let actual = read_json(&mut peer)?;
        assert_request(
            &actual,
            "control-7",
            "orchestration.launchThread",
            json!({
                "commandId":"<uuid>", "creationSource":"mobile", "threadId":"<uuid>", "projectId":"project-focus",
                "title":"New thread", "generateTitle":false,
                "modelSelection":{"instanceId":"claudeAgent","model":"cinder"},
                "runtimeMode":"approval-required", "interactionMode":"default", "workspaceStrategy":{"type":"root"}
            }),
        );
        let new_thread = actual["payload"]["threadId"]
            .as_str()
            .context("new thread ID")?;
        let mut row = fixture["snapshot"]["threads"][0].clone();
        row["id"] = json!(new_thread);
        row["opens"] = Value::Null;
        write_json(
            &mut peer,
            json!([
                chunk(
                    "shell",
                    json!({"kind":"thread.updated", "sequence":20, "location":"active", "thread":row})
                ),
                success("control-7", json!({"threadId":new_thread}))
            ]),
        )?;
        assert_eq!(read_json(&mut peer)?["requestId"], "shell");
        assert_request(
            &read_json(&mut peer)?,
            "control-8",
            dispatch,
            json!({
                "type":"thread.visit", "threadId":new_thread, "commandId":"<uuid>",
                "visitedAt":"2026-12-03T10:00:00.000Z", "opened":true
            }),
        );
        let link = tokio::time::timeout(TIMEOUT, opens.recv())
            .await?
            .context("the launched thread is opened")?;
        assert_eq!(
            link,
            ThreadLink {
                environment_id: "test-environment".into(),
                thread_id: new_thread.into(),
            }
        );
        current_view(&mut updates, |view| {
            view.controls
                .as_ref()
                .is_some_and(|controls| controls.thread_id.as_deref() == Some(new_thread))
        })
        .await?;

        send_snapshot(
            &mut peer,
            json!({"threads":[], "projects":[], "snapshotSequence":21}),
        )?;
        current_view(&mut updates, |view| {
            view.controls
                .as_ref()
                .is_some_and(|controls| controls.thread_id.is_none())
        })
        .await?;
        press("new", Control::New, None, tap)?;
        assert_request(
            &read_json(&mut peer)?,
            "control-9",
            "projects.ensureScratch",
            json!({}),
        );
        write_json(
            &mut peer,
            success("control-9", json!({"projectId":"scratch"})),
        )?;
        assert_request(
            &read_json(&mut peer)?,
            "control-10",
            "orchestration.launchThread",
            json!({
                "commandId":"<uuid>", "creationSource":"mobile", "threadId":"<uuid>", "projectId":"scratch",
                "title":"New thread", "generateTitle":false, "modelSelection":{"instanceId":"codex","model":"nova"},
                "runtimeMode":"full-access", "interactionMode":"default", "workspaceStrategy":{"type":"root"}
            }),
        );

        // No server activity is needed for the 1.2-second result face to
        // expire.
        current_view(&mut updates, |view| {
            view.controls
                .as_ref()
                .is_some_and(|controls| controls.feedback.is_empty())
        })
        .await?;
        Ok(())
    }

    fn refresh_frame(id: &str, payload: Value) -> Value {
        json!({ "_tag": "Request", "id": id, "tag": "server.refreshProviders", "payload": payload, "headers": [] })
    }

    fn full() -> Value {
        json!({ "workspaceSnapshotsOnDemand": true, "omitProviders": true })
    }

    fn limits_only() -> Value {
        json!({ "limitsOnly": true, "omitProviders": true, "workspaceSnapshotsOnDemand": true })
    }

    #[test]
    fn only_every_third_scheduled_refresh_checks_provider_health() {
        let start = Instant::now();
        let stamp = Stamp::now();
        let mut refresher = Refresher::new(Some(start));
        let mut at = start;
        for number in 1..=7 {
            assert_eq!(refresher.deadline(), Some(at));
            assert!(
                refresher
                    .due(at - Duration::from_millis(1), stamp)
                    .is_none()
            );
            // Health checks are a full refresh: the first after connect, then
            // every 15 minutes. The ones between only rescan limits.
            let payload = if number % 3 == 1 {
                full()
            } else {
                limits_only()
            };
            assert_eq!(
                refresher.due(at, stamp),
                Some(refresh_frame(&format!("limits-{number}"), payload)),
                "scheduled refresh {number}"
            );
            at += Duration::from_secs(5 * 60);
        }
        assert!(Refresher::new(None).due(start, stamp).is_none());
        assert!(Refresher::new(None).press(start).is_none());
    }

    #[test]
    fn a_fresh_reset_rescans_once_without_shifting_the_regular_scan() -> Result<()> {
        let mut recorded: Value =
            serde_json::from_str(include_str!("../tests/fixtures/snapshot.json"))?;
        recorded["serverConfig"]["providers"][2]["usageLimits"]["windows"][0]["resetsAt"] =
            "2026-12-03T13:10:01.000Z".into();
        let config = serde_json::from_value(recorded["serverConfig"].clone())?;
        let start = Instant::now();
        let stamp = Stamp::from_iso("2026-12-03T13:10:00.000Z").context("start")?;
        let reset = stamp.after(Duration::from_secs(1));
        let (view, wake) = View::derive(&Default::default(), Some(&config), stamp);
        assert_eq!(wake, Some(reset));
        let mut refresher = Refresher::new(Some(start));
        assert_eq!(
            refresher.due(start, stamp),
            Some(refresh_frame("limits-1", full()))
        );
        refresher.reset = view.next_reset;
        assert!(refresher.due(start, stamp).is_none());
        let at = start + Duration::from_secs(1);
        assert_eq!(
            refresher.press(start),
            Some(refresh_frame("refresh-1", full()))
        );
        assert_eq!(
            refresher.due(at, reset),
            Some(refresh_frame("reset-1", limits_only()))
        );
        assert!(refresher.press(at).is_none());
        refresher.answered("refresh-1");
        // T3 Code returns the old reading: it stays stale, without a retry loop.
        let (stale, _) = View::derive(&Default::default(), Some(&config), reset);
        let weekly = stale.claude.context("Claude")?.weekly.context("weekly")?;
        assert!(weekly.stale);
        assert_eq!(weekly.reset, Some(reset));
        refresher.reset = stale.next_reset;
        assert!(refresher.due(at, reset).is_none());
        assert_eq!(refresher.deadline(), Some(start + LIMITS_REFRESH_INTERVAL));
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_weekly_key_press_sends_one_full_refresh_while_the_last_is_in_flight() -> Result<()> {
        let (directory, t3) = scratch("weekly-refresh")?;
        let token_file = directory.join("token");
        write_token(&token_file, ISSUED, 0o600)?;
        let mut fake = FakeT3::start()?;
        let (keep, _kept) = unbounded_channel();
        let Connection {
            views: mut updates,
            commands,
            ..
        } = watch(
            Config {
                origin: Some(fake.origin.clone()),
                token_file,
            },
            UsageLimits::Shown,
            Controls::Hidden,
            Err("the test gives T3 Code's address".to_owned()),
            Arc::new(Mutex::new(Tokens::new(Ok(t3), None, keep))),
        )?;
        let mut peer = tokio::time::timeout(TIMEOUT, fake.sockets.recv())
            .await?
            .context("the plugin connects")?;
        let fixture: Value = serde_json::from_str(FIXTURE)?;
        assert_eq!(read_json(&mut peer)?["tag"], "orchestration.subscribeShell");
        let config = read_json(&mut peer)?;
        assert_eq!(config["tag"], "subscribeServerConfig");
        assert_eq!(config["payload"]["usageLimitSources"], true);
        write_json(
            &mut peer,
            chunk(
                "shell",
                json!({"kind":"snapshot", "snapshot":fixture["snapshot"]}),
            ),
        )?;
        assert_eq!(read_json(&mut peer)?["requestId"], "shell");
        write_json(
            &mut peer,
            chunk(
                "config",
                json!({"type":"snapshot", "config":fixture["serverConfig"]}),
            ),
        )?;
        assert_eq!(read_json(&mut peer)?["requestId"], "config");
        // The first scheduled refresh goes out once both snapshots are in.
        assert_eq!(read_json(&mut peer)?, refresh_frame("limits-1", full()));
        current_view(&mut updates, |_| true).await?;

        commands.send(Input::Refresh)?;
        assert_eq!(read_json(&mut peer)?, refresh_frame("refresh-1", full()));
        // A second press while the first is unanswered starts nothing.
        commands.send(Input::Refresh)?;
        write_json(&mut peer, success("refresh-1", json!({})))?;
        write_json(&mut peer, chunk("config", json!({"type":"ignored"})))?;
        assert_eq!(read_json(&mut peer)?["requestId"], "config");
        commands.send(Input::Refresh)?;
        assert_eq!(read_json(&mut peer)?, refresh_frame("refresh-2", full()));

        peer.close(None)?;
        Ok(())
    }

    #[cfg(unix)]
    fn ticket_server(status: u16) -> Result<String> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let origin = format!("http://{}", listener.local_addr()?);
        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                answer_ticket(&mut stream, status, |_| {});
            }
        });
        Ok(origin)
    }

    #[cfg(unix)]
    fn mode(path: &Path) -> Result<u32> {
        use std::os::unix::fs::PermissionsExt;
        Ok(std::fs::metadata(path)?.permissions().mode() & 0o777)
    }

    #[cfg(unix)]
    #[test]
    fn other_token_failures_never_issue_or_touch_the_file() -> Result<()> {
        let (directory, t3) = scratch("other-failures")?;
        let (keep, _kept) = unbounded_channel();
        let mut tokens = Tokens::new(Ok(t3), None, keep);
        let token_file = directory.join("token");
        let refusing = ticket_server(500)?;
        let rejecting = ticket_server(401)?;
        let closed = {
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
            format!("http://{}", listener.local_addr()?)
        };
        let ask =
            |tokens: &mut Tokens, origin: &str, path: &Path| ticket(&agent(), origin, path, tokens);

        // A token file others can read is refused, even where T3 Code would
        // reject the token, and left as it is.
        write_token(&token_file, "shared-token", 0o644)?;
        assert!(ask(&mut tokens, &rejecting, &token_file).is_err());
        assert_eq!(std::fs::read_to_string(&token_file)?, "shared-token");
        assert_eq!(mode(&token_file)?, 0o644);

        // T3 Code not running, and any status but 401 and 403.
        write_token(&token_file, "good-token", 0o600)?;
        assert!(ask(&mut tokens, &closed, &token_file).is_err());
        assert!(ask(&mut tokens, &refusing, &token_file).is_err());
        assert_eq!(read_token_file(&token_file)?, "good-token");

        // A link to a token file that is not there stays a link.
        let linked = directory.join("linked-token");
        std::os::unix::fs::symlink(directory.join("absent"), &linked)?;
        assert!(ask(&mut tokens, &rejecting, &linked).is_err());
        assert!(std::fs::symlink_metadata(&linked)?.file_type().is_symlink());

        // A link to a token T3 Code rejects belongs to what manages it: it stays
        // a link to the same file.
        let managed = directory.join("managed");
        write_token(&managed, "managed-token", 0o600)?;
        std::fs::remove_file(&linked)?;
        std::os::unix::fs::symlink(&managed, &linked)?;
        assert!(ask(&mut tokens, &rejecting, &linked).is_err());
        assert!(std::fs::symlink_metadata(&linked)?.file_type().is_symlink());
        assert_eq!(read_token_file(&managed)?, "managed-token");

        assert_eq!(issued(&directory), 0);
        Ok(())
    }

    /// A scratch directory for one runtime-file test.
    fn runtime_scratch(name: &str) -> Result<PathBuf> {
        let directory = std::env::temp_dir().join(format!(
            "baredeck-t3code-runtime-{name}-{}",
            std::process::id()
        ));
        if directory.exists() {
            std::fs::remove_dir_all(&directory)?;
        }
        std::fs::create_dir_all(&directory)?;
        Ok(directory)
    }

    #[test]
    fn the_address_is_found_in_t3_codes_runtime_file_and_only_a_loopback_one() -> Result<()> {
        let directory = runtime_scratch("discover")?;
        let path = directory.join("server-runtime.json");

        // As T3 Code 0.1.13 writes it.
        let written = r#"{"version":1,"pid":5503,"host":"127.0.0.1","port":3773,"origin":"http://127.0.0.1:3773","startedAt":"2026-12-05T10:00:00.000Z","serverVersion":"0.1.13"}"#;
        std::fs::write(&path, written)?;
        assert_eq!(discover(&path)?, "http://127.0.0.1:3773");
        assert_eq!(std::fs::read_to_string(&path)?, written);

        // No file: T3 Code has not started.
        let missing = discover(&directory.join("absent.json")).unwrap_err();
        assert_eq!(missing.to_string(), NOT_RUNNING);

        // A file that isn't what T3 Code writes says so, and isn't "not running".
        for malformed in ["", "{", r#"{"port":3773}"#, r#"{"origin":3773}"#] {
            std::fs::write(&path, malformed)?;
            let error = format!("{:#}", discover(&path).unwrap_err());
            assert!(error.contains("server-runtime.json"), "{error}");
            assert_ne!(error, NOT_RUNNING);
        }

        // An address off this computer is never used.
        for origin in [
            "http://192.168.1.20:3773",
            "https://127.0.0.1:3773",
            "http://example.com:3773",
        ] {
            std::fs::write(&path, format!(r#"{{"origin":"{origin}"}}"#))?;
            let error = format!("{:#}", discover(&path).unwrap_err());
            assert!(error.contains("won't use"), "{origin}: {error}");
        }
        Ok(())
    }

    /// A connection the deck dropped stops waiting to retry at once, so its
    /// thread ends now; one still wanted waits out its delay.
    #[test]
    fn the_retry_wait_ends_when_the_deck_drops_the_connection() -> Result<()> {
        let (commands, queue) = command_channel()?;
        assert!(back_off(&queue, Duration::from_millis(50)));

        drop(commands);
        let started = Instant::now();
        assert!(!back_off(&queue, MAX_RECONNECT_DELAY));
        assert!(started.elapsed() < TIMEOUT);
        Ok(())
    }
}
