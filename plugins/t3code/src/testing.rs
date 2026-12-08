//! What the tests share, after BareDeck's own T3 Code tests: reading
//! recorded snapshots, a stand-in for T3 Code's `t3` command, and T3 Code on
//! a loopback port.

use std::time::Duration;

use anyhow::{Context, Result};
use serde::Deserialize;

use crate::protocol::{ServerConfig, Shell, Snapshot};

pub const TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Deserialize)]
#[serde(untagged)]
enum Recording {
    WithConfig {
        snapshot: Snapshot,
        #[serde(rename = "serverConfig")]
        server_config: Box<ServerConfig>,
    },
    Bare(Snapshot),
}

pub fn read_recording(bytes: &[u8]) -> Result<(Shell, Option<ServerConfig>)> {
    let (snapshot, config) =
        match serde_json::from_slice(bytes).context("parse recorded T3 Code snapshot")? {
            Recording::Bare(snapshot) => (snapshot, None),
            Recording::WithConfig {
                snapshot,
                server_config,
            } => (snapshot, Some(*server_config)),
        };
    let mut shell = Shell::default();
    shell.replace(snapshot)?;
    Ok((shell, config))
}

#[cfg(unix)]
mod unix {
    use std::{
        io::{Read, Write},
        net::{Ipv4Addr, TcpListener, TcpStream},
        path::{Path, PathBuf},
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        },
        thread,
    };

    use anyhow::Result;
    use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};
    use tungstenite::WebSocket;

    use super::TIMEOUT;

    /// The token the fake `t3` issues.
    pub const ISSUED: &str = "issued-token";

    /// A directory for one test, with a stand-in for T3 Code's `t3` that prints
    /// `ISSUED` and counts its runs in `issued`. Returns the directory and the
    /// stand-in.
    pub fn scratch(name: &str) -> Result<(PathBuf, PathBuf)> {
        use std::os::unix::fs::PermissionsExt;
        let directory =
            std::env::temp_dir().join(format!("baredeck-t3code-{name}-{}", std::process::id()));
        if directory.exists() {
            std::fs::remove_dir_all(&directory)?;
        }
        std::fs::create_dir_all(&directory)?;
        let t3 = directory.join("t3");
        std::fs::write(
            &t3,
            format!("#!/bin/sh\necho run >> \"$(dirname \"$0\")/issued\"\nprintf '{ISSUED}\\n'\n"),
        )?;
        std::fs::set_permissions(&t3, std::fs::Permissions::from_mode(0o755))?;
        Ok((directory, t3))
    }

    /// How many tokens the fake `t3` in `directory` has issued.
    pub fn issued(directory: &Path) -> usize {
        std::fs::read_to_string(directory.join("issued")).map_or(0, |runs| runs.lines().count())
    }

    pub fn write_token(path: &Path, token: &str, mode: u32) -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(path, token)?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))?;
        Ok(())
    }

    /// T3 Code on a loopback port: its ticket endpoint, which answers 200 while
    /// `accepting` and 403 after, and its WebSocket. It reports each bearer
    /// token it is sent and each socket it accepts.
    pub struct FakeT3 {
        pub origin: String,
        pub accepting: Arc<AtomicBool>,
        pub tickets: UnboundedReceiver<String>,
        pub sockets: UnboundedReceiver<WebSocket<TcpStream>>,
    }

    impl FakeT3 {
        pub fn start() -> Result<Self> {
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
            let origin = format!("http://{}", listener.local_addr()?);
            let accepting = Arc::new(AtomicBool::new(true));
            let (send_ticket, tickets) = unbounded_channel();
            let (send_socket, sockets) = unbounded_channel();
            let accepts = Arc::clone(&accepting);
            thread::spawn(move || {
                for stream in listener.incoming() {
                    let Ok(mut stream) = stream else { return };
                    let mut first = [0; 4];
                    if stream.peek(&mut first).is_err() {
                        continue;
                    }
                    if &first != b"POST" {
                        if stream.set_read_timeout(Some(TIMEOUT)).is_ok()
                            && let Ok(socket) = tungstenite::accept(stream)
                        {
                            #[expect(
                                clippy::let_underscore_must_use,
                                reason = "a socket the test no longer waits for needs no report"
                            )]
                            let _ = send_socket.send(socket);
                        }
                        continue;
                    }
                    let status = if accepts.load(Ordering::SeqCst) {
                        200
                    } else {
                        403
                    };
                    answer_ticket(&mut stream, status, |token| {
                        #[expect(
                            clippy::let_underscore_must_use,
                            reason = "a ticket the test no longer waits for needs no report"
                        )]
                        let _ = send_ticket.send(token);
                    });
                }
            });
            Ok(Self {
                origin,
                accepting,
                tickets,
                sockets,
            })
        }
    }

    /// Reads one ticket request from `stream` and answers it with `status`: a
    /// ticket for 200, an empty reply otherwise. The bearer token goes to
    /// `report` before the reply does.
    pub fn answer_ticket(stream: &mut TcpStream, status: u16, report: impl FnOnce(String)) {
        let mut head = Vec::new();
        let mut byte = [0];
        while !head.ends_with(b"\r\n\r\n") && matches!(stream.read(&mut byte), Ok(1)) {
            head.push(byte[0]);
        }
        let head = String::from_utf8_lossy(&head);
        let token = head
            .lines()
            .filter_map(|line| line.split_once(':'))
            .find(|(name, _)| name.eq_ignore_ascii_case("authorization"))
            .and_then(|(_, value)| value.trim().strip_prefix("Bearer "))
            .unwrap_or_default()
            .to_owned();
        let reply = match status {
            200 => {
                let body = r#"{"ticket":"ticket"}"#;
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
            }
            status => {
                format!(
                    "HTTP/1.1 {status} Refused\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                )
            }
        };
        report(token);
        #[expect(
            clippy::let_underscore_must_use,
            reason = "a client that hung up early fails its own assertions"
        )]
        let _ = stream.write_all(reply.as_bytes());
    }
}

#[cfg(unix)]
pub use unix::{FakeT3, ISSUED, answer_ticket, issued, scratch, write_token};
