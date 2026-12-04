mod control_rpc;
pub mod protocol;
#[cfg(test)]
mod tests;

use std::{
    fs::File,
    io::{self, ErrorKind, Read, Write},
    net::{SocketAddr, TcpStream},
    os::{
        fd::AsRawFd,
        unix::{fs::PermissionsExt, net::UnixStream},
    },
    path::Path,
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, bail, ensure};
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

struct DeadlineStream {
    stream: TcpStream,
    read_deadline: Instant,
    wake: Option<UnixStream>,
}

impl Read for DeadlineStream {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        // Tungstenite can resume a partial frame after WouldBlock. Poll both
        // descriptors on every underlying read, including mid-frame reads.
        let mut fds = [
            libc::pollfd {
                fd: self.stream.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: self.wake.as_ref().map_or(-1, AsRawFd::as_raw_fd),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        loop {
            let remaining = self
                .read_deadline
                .checked_duration_since(Instant::now())
                .filter(|remaining| !remaining.is_zero())
                .ok_or(ErrorKind::TimedOut)?;
            let millis = remaining.as_millis().clamp(1, i32::MAX as u128) as i32;
            // SAFETY: fds is initialized, live and exclusively borrowed for poll.
            match unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, millis) } {
                0 => return Err(ErrorKind::TimedOut.into()),
                result if result < 0 => {
                    let error = io::Error::last_os_error();
                    if error.kind() != ErrorKind::Interrupted {
                        return Err(error);
                    }
                }
                _ if fds[1].revents != 0 => return Err(ErrorKind::WouldBlock.into()),
                _ => return self.stream.read(buffer),
            }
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
    wake: UnixStream,
}

impl Commands {
    pub fn send(&self, command: Input) -> Result<()> {
        self.sender
            .try_send(command)
            .map_err(|_| anyhow!("T3 Code command queue is unavailable"))?;
        loop {
            match (&self.wake).write(&[1]) {
                Ok(_) => return Ok(()),
                Err(error) if error.kind() == ErrorKind::WouldBlock => return Ok(()),
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                Err(error) => return Err(error).context("wake T3 Code socket"),
            }
        }
    }
}

pub struct Connection {
    pub views: watch::Receiver<Option<View>>,
    pub commands: Commands,
    pub opens: async_mpsc::UnboundedReceiver<ThreadLink>,
}

struct CommandQueue {
    receiver: mpsc::Receiver<Input>,
    wake: UnixStream,
}

fn command_channel() -> io::Result<(Commands, CommandQueue)> {
    let (writer, reader) = UnixStream::pair()?;
    writer.set_nonblocking(true)?;
    reader.set_nonblocking(true)?;
    let (sender, receiver) = mpsc::sync_channel(2 * crate::config::KEYS);
    Ok((
        Commands {
            sender,
            wake: writer,
        },
        CommandQueue {
            receiver,
            wake: reader,
        },
    ))
}

impl CommandQueue {
    fn drain_wake(&self) -> io::Result<()> {
        let mut buffer = [0; 256];
        loop {
            match (&self.wake).read(&mut buffer) {
                Ok(0) => return Err(ErrorKind::BrokenPipe.into()),
                Ok(_) => {}
                Err(error) if error.kind() == ErrorKind::WouldBlock => return Ok(()),
                Err(error) if error.kind() == ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
    }
}

/// Who is watching: the deck, which acts on key presses and keeps weekly
/// limits fresh, or a viewer such as Studio, which only reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    Deck,
    /// Subscribes to everything any key can show, so a preview of any key
    /// type is live, and never asks T3 Code to refresh providers: the deck
    /// already does.
    Viewer,
}

pub fn watch(config: Config, role: Role) -> Result<Connection> {
    let (sender, receiver) = watch::channel(None);
    let (commands, queue) = command_channel().context("create T3 Code command channel")?;
    let (open_sender, opens) = async_mpsc::unbounded_channel();
    thread::Builder::new()
        .name("T3 Code socket".into())
        .spawn(move || reconnect(&config, role, &sender, &queue, &open_sender))
        .context("start T3 Code socket reader")?;
    Ok(Connection {
        views: receiver,
        commands,
        opens,
    })
}

fn reconnect(
    config: &Config,
    role: Role,
    sender: &watch::Sender<Option<View>>,
    queue: &CommandQueue,
    opens: &async_mpsc::UnboundedSender<ThreadLink>,
) {
    let show_limits = role == Role::Viewer
        || config
            .keys
            .iter()
            .any(|key| matches!(key, Key::WeeklyLimit { .. }));
    let show_controls = role == Role::Viewer
        || config
            .keys
            .iter()
            .any(|key| Control::for_key(*key).is_some());
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .max_redirects(0)
        .proxy(None)
        .timeout_global(Some(IO_TIMEOUT))
        .build()
        .into();
    let mut delay = Duration::from_secs(1);
    let mut last_error = String::new();
    let mut board = Board::default();
    while !sender.is_closed() {
        let result = connect(&agent, &config.origin, &config.token_file).and_then(|mut socket| {
            // Never replay an input across a disconnect.
            queue.drain_wake()?;
            while queue.receiver.try_recv().is_ok() {}
            socket.get_mut().wake = Some(queue.wake.try_clone()?);
            let controls = show_controls.then(|| ControlSession::new(&mut board, opens));
            subscribe(&mut socket, sender, show_limits, role, queue, controls)
        });
        if sender.send_if_modified(|previous| previous.take().is_some()) {
            delay = Duration::from_secs(1);
            last_error.clear();
        }
        match result {
            Ok(()) => return,
            Err(error) => {
                let message = error.to_string();
                if message != last_error {
                    eprintln!("T3 Code offline. {message}");
                    last_error = message;
                }
            }
        }
        thread::sleep(delay);
        delay = (delay * 2).min(MAX_RECONNECT_DELAY);
    }
}

#[derive(Deserialize)]
struct Ticket {
    ticket: String,
}

pub fn read_token_file(token_file: &Path) -> Result<String> {
    let mut file = File::open(token_file).context("open the configured T3 Code token file")?;
    let permissions = file
        .metadata()
        .context("read permissions of the open T3 Code token file")?
        .permissions();
    ensure!(
        permissions.mode() & 0o077 == 0,
        "T3 Code token file must be private to its owner (mode 0600)"
    );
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

fn connect(agent: &ureq::Agent, origin: &str, token_file: &Path) -> Result<Socket> {
    let token = read_token_file(token_file)?;
    let mut reply = agent
        .post(format!("{origin}/api/auth/websocket-ticket"))
        .header("Authorization", format!("Bearer {token}"))
        .send_empty()
        .map_err(|error| match error {
            ureq::Error::StatusCode(status) => {
                anyhow!("websocket-ticket POST returned HTTP {status}")
            }
            _ => anyhow!("websocket-ticket POST failed"),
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

    let authority = origin
        .strip_prefix("http://")
        .context("invalid T3 Code origin")?;
    // T3 Code Status (MIT), t3-live-client.ts and t3-protocol.ts.
    let url = format!(
        "ws://{authority}/ws?wsTicket={}&orchestrationProtocol=2",
        url_component(&ticket.ticket)
    );
    let address: SocketAddr = authority
        .parse()
        .context("invalid T3 Code socket address")?;
    let stream =
        TcpStream::connect_timeout(&address, IO_TIMEOUT).context("connect to T3 Code WebSocket")?;
    stream.set_write_timeout(Some(IO_TIMEOUT))?;
    let stream = DeadlineStream {
        stream,
        read_deadline: Instant::now() + IO_TIMEOUT,
        wake: None,
    };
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
    use std::fmt::Write;
    let mut result = String::new();
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
            result.push(char::from(byte));
        } else {
            write!(result, "%{byte:02X}").expect("writing to a string");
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

fn refresh_request(id: &str, full: bool) -> Value {
    // The config stream above carries the refreshed providers and limits, so
    // the reply is unused: omitProviders keeps it small. limitsOnly skips
    // health checks and model discovery.
    let payload = if full {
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
        let full = self.scheduled.is_multiple_of(FULL_REFRESH_EVERY);
        self.scheduled += 1;
        self.next = Some(now + LIMITS_REFRESH_INTERVAL);
        Some(refresh_request(&format!("limits-{}", self.scheduled), full))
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
        Some(refresh_request(&id, true))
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
    show_limits: bool,
    role: Role,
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
                "usageLimitSources": show_limits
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
    let mut refresher = Refresher::new((show_limits && role == Role::Deck).then_some(started));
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

        queue.drain_wake()?;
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
