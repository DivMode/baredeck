pub mod protocol;

use std::{
    fs::File,
    io::{self, ErrorKind, Read, Write},
    net::{SocketAddr, TcpStream},
    os::unix::fs::PermissionsExt,
    path::Path,
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use serde::Deserialize;
use serde_json::{Value, json, value::RawValue};
use tokio::sync::watch;
use tokio_tungstenite::tungstenite::{self as ws, Message, WebSocket, protocol::WebSocketConfig};

use crate::{
    config::{Config, Key},
    state::View,
};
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

type Socket = WebSocket<DeadlineStream>;

struct DeadlineStream {
    stream: TcpStream,
    read_deadline: Instant,
}

impl Read for DeadlineStream {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        // Tungstenite may need several TCP reads to decode one message.
        let remaining = self
            .read_deadline
            .checked_duration_since(Instant::now())
            .filter(|remaining| !remaining.is_zero())
            .ok_or(ErrorKind::TimedOut)?;
        self.stream
            .set_read_timeout(Some(remaining.max(Duration::from_millis(1))))?;
        self.stream.read(buffer)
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

pub fn watch(config: Config) -> Result<watch::Receiver<Option<View>>> {
    let (sender, receiver) = watch::channel(None);
    thread::Builder::new()
        .name("T3 Code socket".into())
        .spawn(move || reconnect(&config, &sender))
        .context("start T3 Code socket reader")?;
    Ok(receiver)
}

fn reconnect(config: &Config, sender: &watch::Sender<Option<View>>) {
    let show_limits = config
        .keys
        .iter()
        .any(|key| matches!(key, Key::WeeklyLimit { .. }));
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .max_redirects(0)
        .proxy(None)
        .timeout_global(Some(IO_TIMEOUT))
        .build()
        .into();
    let mut delay = Duration::from_secs(1);
    let mut last_error = String::new();
    while !sender.is_closed() {
        let result = connect(&agent, &config.origin, &config.token_file)
            .and_then(|mut socket| subscribe(&mut socket, sender, show_limits));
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

pub(crate) fn read_token_file(token_file: &Path) -> Result<String> {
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
}

fn request(id: &str, tag: &str, payload: Value) -> Value {
    json!({ "_tag": "Request", "id": id, "tag": tag, "payload": payload, "headers": [] })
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
    let mut refresh_by = show_limits.then_some(started);
    let mut refreshes: u64 = 0;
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
        if synced && refresh_by.is_some_and(|at| at <= now) {
            refreshes += 1;
            // limitsOnly skips health checks and model discovery; the config
            // stream above carries the rescanned limits, so the reply is unused.
            send(
                socket,
                request(
                    &format!("limits-{refreshes}"),
                    "server.refreshProviders",
                    json!({
                        "limitsOnly": true,
                        "omitProviders": true,
                        "workspaceSnapshotsOnDemand": true
                    }),
                ),
            )?;
            refresh_by = Some(now + LIMITS_REFRESH_INTERVAL);
        }
        if synced && (dirty || wake.is_some_and(|wake| wake <= stamp)) {
            let (view, next_wake) = View::derive(&shell.threads, config.as_ref(), stamp);
            wake = next_wake;
            dirty = false;
            sender.send_if_modified(|previous| {
                if previous.as_ref() == Some(&view) {
                    return false;
                }
                *previous = Some(view);
                true
            });
        }

        let mut deadline = if synced {
            idle_by
        } else {
            idle_by.min(sync_by)
        };
        if let Some(wake) = wake {
            deadline = deadline.min(now + stamp.until(wake));
        }
        if let Some(refresh) = refresh_by.filter(|_| synced) {
            deadline = deadline.min(refresh);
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
                ("Defect" | "ClientProtocolError", _) => bail!("T3 Code RPC protocol error"),
                _ => {}
            }
        }
    }
    Ok(())
}
