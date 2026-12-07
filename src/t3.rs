mod control_rpc;
pub mod protocol;
#[cfg(test)]
pub(crate) mod tests;
pub mod token;

use std::{
    fs::File,
    io::{self, ErrorKind, Read, Write},
    net::{SocketAddr, TcpStream},
    num::NonZeroUsize,
    path::Path,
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
use tokio_tungstenite::tungstenite::{self as ws, Message, WebSocket, protocol::WebSocketConfig};

use crate::{
    config::{Config, Key},
    controls::{Board, Control},
    device::ThreadLink,
    state::View,
};
use control_rpc::ControlSession;
use protocol::{ConfigItem, ServerConfig, Shell, ShellItem, Stamp};
use token::Rejected;
pub use token::Tokens;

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

pub enum Input {
    Press {
        index: usize,
        control: Control,
        thread: Option<String>,
        held: Duration,
    },
    Select(ThreadLink),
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

pub struct Connection {
    pub views: watch::Receiver<Option<View>>,
    /// Where the connection reaches T3 Code, and why it can't when it can't.
    pub links: watch::Receiver<Link>,
    pub commands: Commands,
    pub opens: async_mpsc::UnboundedReceiver<ThreadLink>,
}

struct CommandQueue {
    receiver: mpsc::Receiver<Input>,
    wake: Arc<Wake>,
}

fn command_channel() -> io::Result<(Commands, CommandQueue)> {
    let wake = Arc::new(Wake::new()?);
    let (sender, receiver) = mpsc::sync_channel(2 * crate::config::KEYS);
    Ok((
        Commands {
            sender,
            wake: Arc::clone(&wake),
        },
        CommandQueue { receiver, wake },
    ))
}

/// Whether the deck shows weekly usage limits, so T3 Code reports them and
/// BareDeck asks it to rescan them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UsageLimits {
    Shown,
    Hidden,
}

/// Whether any of the deck's keys shows or acts on T3 Code. The deck connects
/// to T3 Code only then: a deck of plugin and empty keys opens no socket,
/// starts no thread and never runs `t3` (#59; ADR 0005 decision 3).
pub fn wanted(config: &Config) -> bool {
    config.keys.iter().any(|key| match key {
        Key::Count { .. }
        | Key::Unseen
        | Key::MostUrgent
        | Key::Overview
        | Key::WeeklyLimit { .. }
        | Key::New
        | Key::Model
        | Key::Effort
        | Key::Send { .. }
        | Key::Plan => true,
        Key::Empty | Key::Plugin { .. } => false,
    })
}

/// What the deck's keys need from T3 Code: usage limits, and the controls.
pub fn subscriptions(config: &Config) -> (bool, bool) {
    let show_limits = config
        .keys
        .iter()
        .any(|key| matches!(key, Key::WeeklyLimit { .. }));
    let show_controls = config
        .keys
        .iter()
        .any(|key| Control::for_key(key).is_some());
    (show_limits, show_controls)
}

/// Where the deck's connection reaches T3 Code, for the window and the icon.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Link {
    /// The address of the last attempt to connect, once there is one.
    pub address: Option<Address>,
    /// Why the last attempt failed or the connection ended, until an attempt
    /// connects; `None` before the first failure.
    pub problem: Option<String>,
}

/// An address the deck connects to T3 Code at.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Address {
    /// As `config::loopback_origin` makes it: `http://127.0.0.1:3773`.
    pub origin: String,
    /// Found in T3 Code's runtime file, rather than set in deck.toml.
    pub automatic: bool,
    /// The T3 Code version the runtime file names.
    pub version: Option<String>,
}

/// With no `origin` in deck.toml, while T3 Code has never started or its
/// runtime file is gone.
pub const NOT_RUNNING: &str = "T3 Code isn't running. BareDeck connects when it starts.";

/// The most of T3 Code's runtime file BareDeck reads; it is a few hundred
/// bytes.
const RUNTIME_FILE_LIMIT: u64 = 64 * 1024;

/// What BareDeck takes from T3 Code's runtime file.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ServerRuntime {
    origin: String,
    server_version: Option<String>,
}

/// T3 Code's address as its runtime file at `path` gives it, checked as
/// deck.toml's `origin` is. Opens the file for reading only. A missing file
/// means T3 Code isn't running (`NOT_RUNNING`); any other problem says what
/// is wrong with the file.
pub fn discover(path: &Path) -> Result<Address> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => bail!(NOT_RUNNING),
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
    let origin = crate::config::loopback_origin(&runtime.origin).with_context(|| {
        format!(
            "T3 Code's {} names an address BareDeck won't use",
            path.display()
        )
    })?;
    Ok(Address {
        origin,
        automatic: true,
        version: runtime
            .server_version
            .map(|version| version.trim().to_owned())
            .filter(|version| !version.is_empty()),
    })
}

/// Where to connect this time: deck.toml's `origin`, or the one in T3
/// Code's runtime file, read again at each attempt so the deck follows T3
/// Code to a new port. A set `origin` that is the runtime file's takes its
/// version from there; a file that can't be read only leaves it unknown.
fn address(config: &Config, runtime_file: &Result<std::path::PathBuf>) -> Result<Address> {
    match &config.origin {
        Some(origin) => Ok(Address {
            origin: origin.clone(),
            automatic: false,
            version: runtime_file
                .as_ref()
                .ok()
                .and_then(|path| discover(path).ok())
                .filter(|found| found.origin == *origin)
                .and_then(|found| found.version),
        }),
        None => match runtime_file {
            Ok(path) => discover(path),
            Err(error) => bail!("{error:#}"),
        },
    }
}

/// Connects to T3 Code for `config` on a thread of its own. `tokens` is the
/// whole app's, so a reconnect for a changed deck does not forget which token
/// was issued already.
pub fn watch(config: Config, tokens: Arc<Mutex<Tokens>>) -> Result<Connection> {
    let (sender, receiver) = watch::channel(None);
    let (link_sender, links) = watch::channel(Link::default());
    let (commands, queue) = command_channel().context("create T3 Code command channel")?;
    let (open_sender, opens) = async_mpsc::unbounded_channel();
    thread::Builder::new()
        .name("T3 Code socket".into())
        .spawn(move || {
            reconnect(
                &config,
                &sender,
                &link_sender,
                &queue,
                &open_sender,
                &tokens,
            )
        })
        .context("start T3 Code socket reader")?;
    Ok(Connection {
        views: receiver,
        links,
        commands,
        opens,
    })
}

fn reconnect(
    config: &Config,
    sender: &watch::Sender<Option<View>>,
    links: &watch::Sender<Link>,
    queue: &CommandQueue,
    opens: &async_mpsc::UnboundedSender<ThreadLink>,
    tokens: &Mutex<Tokens>,
) {
    let (show_limits, show_controls) = subscriptions(config);
    let limits = if show_limits {
        UsageLimits::Shown
    } else {
        UsageLimits::Hidden
    };
    let agent = agent();
    let runtime_file = token::server_runtime_file();
    let mut delay = Duration::from_secs(1);
    let mut last_error = String::new();
    let mut board = Board::default();
    while !sender.is_closed() {
        let address = address(config, &runtime_file);
        let found = address.as_ref().ok().cloned();
        links.send_if_modified(|link| {
            let changed = link.address != found;
            link.address = found;
            changed
        });
        let result = address.and_then(|address| {
            connect(&agent, &address.origin, &config.token_file, tokens).and_then(|mut socket| {
                links.send_if_modified(|link| link.problem.take().is_some());
                // Never replay an input across a disconnect.
                queue.wake.pending.store(false, Ordering::SeqCst);
                while queue.receiver.try_recv().is_ok() {}
                socket.get_mut().wake_on(Arc::clone(&queue.wake))?;
                let controls = show_controls.then(|| ControlSession::new(&mut board, opens));
                subscribe(&mut socket, sender, limits, queue, controls)
            })
        });
        if sender.send_if_modified(|previous| previous.take().is_some()) {
            delay = Duration::from_secs(1);
            last_error.clear();
        }
        match result {
            Ok(()) => return,
            Err(error) => {
                let problem = Some(format!("{error:#}"));
                links.send_if_modified(|link| {
                    let changed = link.problem != problem;
                    link.problem = problem;
                    changed
                });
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

/// Waits `delay` before the next attempt to connect. Returns false at once
/// when the deck drops the connection, which disconnects the command queue,
/// so a stopped connection's thread ends now rather than after up to 30 s.
/// A press while offline is dropped, as every connect drops one.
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

pub fn read_token_file(token_file: &Path) -> Result<String> {
    let mut file = File::open(token_file).context("open the configured T3 Code token file")?;
    // On Windows the token lives in the user profile, which only its owner
    // (and administrators) can read by default.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let permissions = file
            .metadata()
            .context("read permissions of the open T3 Code token file")?
            .permissions();
        ensure!(
            permissions.mode() & 0o077 == 0,
            "T3 Code token file must be private to its owner (mode 0600)"
        );
    }
    let mut token = String::new();
    file.read_to_string(&mut token)
        .context("read the configured T3 Code token file")?;
    let token = token.trim();
    ensure!(
        !token.is_empty() && token.bytes().all(|byte| byte.is_ascii_graphic()),
        "invalid T3 Code token file"
    );
    Ok(token.to_owned())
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
    // so a cap would strand the deck offline, retrying the same snapshot.
    let options = WebSocketConfig::default()
        .max_message_size(None)
        .max_frame_size(None);
    // The socket has one dedicated reader thread. The synchronous Tungstenite
    // API, re-exported by tokio-tungstenite, avoids a separate stream/sink crate.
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
    scheduled: u64,
    pressed: u64,
    in_flight: Option<(String, Instant)>,
}

impl Refresher {
    fn new(start: Option<Instant>) -> Self {
        Self {
            next: start,
            scheduled: 0,
            pressed: 0,
            in_flight: None,
        }
    }

    fn deadline(&self) -> Option<Instant> {
        self.next
    }

    /// The scheduled refresh, if one is due: full first, then every third.
    fn due(&mut self, now: Instant) -> Option<Value> {
        if self.next.is_none_or(|at| at > now) {
            return None;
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
    sender: &watch::Sender<Option<View>>,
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
        if synced && let Some(frame) = refresher.due(now) {
            send(socket, frame)?;
        }
        if synced && (dirty || wake.is_some_and(|wake| wake <= stamp)) {
            let (mut view, next_wake) = View::derive(&shell.threads, config.as_ref(), stamp);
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
                if previous.as_ref() == Some(&view) {
                    return false;
                }
                *previous = Some(view);
                true
            });
        }

        if let (true, Some(config)) = (synced, &config) {
            if let Some(controls) = &mut controls {
                dirty |= controls.expire(now);
            }
            // Recompute the visible state between batches of button input.
            for input in queue.receiver.try_iter().take(crate::config::KEYS) {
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
