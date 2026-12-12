//! Private, full-duplex inherited pipes. Only the host starts an editor.
//! The host publishes the latest view (including any outstanding Show).
//! Small, ordered commands travel back. No endpoint to discover or protect.

use std::{
    io::{self, BufRead, Write},
    path::Path,
    process::Stdio,
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines},
    process::{Child, ChildStdout, Command},
    sync::watch,
    task::JoinHandle,
    time::{Instant, timeout_at},
};

use crate::{deck, service::LoginItem};

#[derive(Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct View {
    pub host: u32,
    pub deck: deck::State,
    pub deck_error: Option<String>,
    pub login: Option<Result<LoginItem, String>>,
    pub tray_error: Option<String>,
    pub create_error: Option<String>,
    pub bundled: bool,
    pub show: u64,
    pub quit: bool,
}

impl View {
    /// A launch asks for window zero. Only a later unacknowledged request
    /// can start another process. Never respawn a failing editor in a loop.
    pub fn reopen(&self, shown: Option<u64>) -> bool {
        self.show != 0 && Some(self.show) != shown
    }
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(super) enum Event {
    Shown(u64),
    /// Reread the saved file immediately. No config or draft crosses this pipe.
    Reload,
    /// A committed switch must reach the login worker before a following Quit.
    Login(bool),
    Brightness(u8),
    Rescan,
    Restart(String),
    Quit,
}

// GPUI also writes diagnostics to stdout (for example, unrecognized
// AppKit appearances). Only JSON records with a record separator are ours.
const RECORD: char = '\x1e';
const QUIT_LIMIT: Duration = Duration::from_secs(3);

impl Event {
    pub fn send(self) {
        if let Err(error) = self.write(io::stdout().lock()) {
            eprintln!("Lost the BareDeck host: {error}");
        }
    }

    fn write(self, mut output: impl Write) -> Result<()> {
        writeln!(output, "{RECORD}{}", serde_json::to_string(&self)?)?;
        output.flush()?;
        Ok(())
    }

    fn read(line: &str) -> Result<Option<Self>> {
        line.strip_prefix(RECORD)
            .map(|json| serde_json::from_str(json).context("read an editor command"))
            .transpose()
    }
}

/// A stalled editor can hold at most the frame being written and the latest
/// view. It cannot stall USB, the tray or the host's command reader.
async fn publish(
    mut input: impl tokio::io::AsyncWrite + Unpin,
    mut views: watch::Receiver<View>,
) -> Result<()> {
    loop {
        let mut frame = serde_json::to_vec(&*views.borrow_and_update())?;
        frame.push(b'\n');
        input.write_all(&frame).await?;
        if views.changed().await.is_err() {
            return Ok(());
        }
    }
}

pub(super) struct Editor {
    child: Child,
    events: Lines<BufReader<ChildStdout>>,
    views: watch::Sender<View>,
    writer: JoinHandle<()>,
    /// A Show arriving as the window closes must survive the child's exit.
    shown: Option<u64>,
    deadline: Option<Instant>,
}

impl Editor {
    pub fn start(program: &Path, path: &Path, view: View) -> Result<Self> {
        // Linux can still run this exact image after a package upgrade.
        // Elsewhere use the absolute path captured at startup. The child
        // checks the release before opening any files or starting GPUI.
        let mut command = Command::new(if cfg!(target_os = "linux") {
            Path::new("/proc/self/exe")
        } else {
            program
        });
        #[cfg(windows)]
        command.creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
        let mut child = command
            .arg("--editor")
            .arg(env!("CARGO_PKG_VERSION"))
            .arg("--config")
            .arg(path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .context("launch BareDeck's editor")?;
        let input = child.stdin.take().context("open the editor's input")?;
        let output = child.stdout.take().context("open the editor's output")?;
        let (views, updates) = watch::channel(view);
        let writer = tokio::spawn(async move {
            if let Err(error) = publish(input, updates).await {
                eprintln!("Stopped sending BareDeck previews: {error:#}");
            }
        });
        Ok(Self {
            child,
            events: BufReader::new(output).lines(),
            views,
            writer,
            shown: None,
            deadline: Some(Instant::now() + Duration::from_secs(30)),
        })
    }

    pub fn update(&self, view: &View) {
        self.views.send_if_modified(|previous| {
            if previous == view {
                return false;
            }
            previous.clone_from(view);
            true
        });
    }

    pub fn shown(&mut self, serial: u64) {
        self.shown = Some(serial);
        if !self.views.borrow().quit {
            self.deadline = None;
        }
    }

    pub fn request_quit(&mut self) {
        self.views.send_modify(|view| view.quit = true);
        self.deadline = Some(Instant::now() + QUIT_LIMIT);
    }

    pub fn reopen(&self) -> bool {
        self.views.borrow().reopen(self.shown)
    }

    /// next_line is cancellation-safe across the host's select loop.
    pub async fn next(&mut self) -> Result<Option<Event>> {
        loop {
            let read = self.events.next_line();
            let line = match self.deadline {
                Some(deadline) => timeout_at(deadline, read)
                    .await
                    .context("the editor did not respond")??,
                None => read.await?,
            };
            let Some(line) = line else { return Ok(None) };
            if let Some(event) = Event::read(&line)? {
                return Ok(Some(event));
            }
        }
    }

    pub async fn stop(mut self) -> Result<()> {
        // EOF also closes the editor when the host dies unexpectedly.
        self.writer.abort();
        // A tray Quit already started the clock while draining commands.
        let limit = Instant::now() + QUIT_LIMIT;
        let deadline = self.deadline.map_or(limit, |prior| prior.min(limit));
        let status = match timeout_at(deadline, self.child.wait()).await {
            Ok(status) => status?,
            Err(_) => {
                self.child.kill().await?;
                anyhow::bail!("the editor did not close in time");
            }
        };
        ensure!(status.success(), "editor exited with {status}");
        ensure!(
            self.shown.is_some(),
            "the editor closed before opening a window"
        );
        Ok(())
    }
}

/// Read and decode away from GPUI. Closing the sender on EOF wakes the
/// window even when the deck and all plugin faces are idle.
pub(super) fn receive() -> Result<watch::Receiver<View>> {
    // Require a host frame before initializing any desktop facilities.
    use io::IsTerminal;
    ensure!(
        !io::stdin().is_terminal(),
        "the editor needs a BareDeck host"
    );
    let mut first = String::new();
    ensure!(
        io::stdin().read_line(&mut first)? > 0,
        "missing BareDeck host"
    );
    let first: View = serde_json::from_str(&first).context("read the initial BareDeck view")?;
    let (send, mut receive) = watch::channel(first);
    receive.mark_changed();
    std::thread::Builder::new()
        .name("deck previews".into())
        .spawn(move || {
            let result = read_views(io::stdin().lock(), send);
            if let Err(error) = result {
                eprintln!("Lost the BareDeck host: {error:#}");
            }
        })?;
    Ok(receive)
}

fn read_views(input: impl BufRead, send: watch::Sender<View>) -> Result<()> {
    for line in input.lines() {
        let view = serde_json::from_str(&line?)?;
        if send.send(view).is_err() {
            break;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        plugin::{Condition, Image, InUse},
        state::{Alert, PluginFace, PluginNote, Shown},
    };

    #[test]
    fn only_editor_records_can_control_the_host() -> Result<()> {
        let mut output = b"unknown appearance: custom\n\"Quit\"\n".to_vec();
        Event::Restart("com.example.net".into()).write(&mut output)?;
        Event::Quit.write(&mut output)?;
        let events = std::str::from_utf8(&output)?
            .lines()
            .filter_map(|line| Event::read(line).transpose())
            .collect::<Result<Vec<_>>>()?;
        assert_eq!(
            events,
            [Event::Restart("com.example.net".into()), Event::Quit]
        );
        Ok(())
    }

    #[test]
    fn show_racing_close_survives_an_older_ack_but_failure_does_not_loop() {
        let mut view = View::default();
        assert!(!view.reopen(None), "startup failed");
        assert!(!view.reopen(Some(0)), "normal close");
        view.show += 1;
        assert!(view.reopen(None), "Show while still starting");
        assert!(view.reopen(Some(0)), "Show during close");
        view.show += 1;
        assert!(view.reopen(Some(1)), "the first focus reply arrived late");
        assert!(!view.reopen(Some(2)), "the requested window was shown");
    }

    #[tokio::test]
    async fn preview_and_costs_survive_the_pipe_and_host_eof_closes_the_feed() -> Result<()> {
        let mut view = View {
            host: 42,
            bundled: true,
            ..View::default()
        };
        view.deck.in_use.push(InUse {
            uuid: "net".into(),
            name: "Network".into(),
            condition: Condition::Running { pid: Some(72) },
        });
        let svg = br#"<svg xmlns="http://www.w3.org/2000/svg" width="72" height="72"><rect width="72" height="72"/></svg>"#;
        view.deck.plugins[3] = Some(PluginFace {
            action: "net.rate".into(),
            name: "Rate".into(),
            note: PluginNote::Running,
            shown: Some(Shown {
                title: Some("Up\nDown".into()),
                image: Some(Image::parse(svg.to_vec())),
                alert: Some(Alert::Ok),
                attention: true,
                flash: None,
            }),
        });
        let (host, views) = watch::channel(view.clone());
        let mut wire = Vec::new();
        drop(host);
        publish(&mut wire, views).await?;
        let (send, mut editor) = watch::channel(View::default());
        read_views(wire.as_slice(), send)?;
        editor.changed().await?;
        let received = editor.borrow_and_update().clone();
        assert_eq!(received.host, 42);
        assert_eq!(received.deck.in_use[0].condition.pid(), Some(72));
        assert_eq!(received.deck.plugins, view.deck.plugins);
        let image = received.deck.plugins[3]
            .as_ref()
            .unwrap()
            .shown
            .as_ref()
            .unwrap()
            .image
            .as_ref()
            .unwrap();
        assert!(matches!(image.kind(), crate::plugin::ImageKind::Svg(_)));
        assert!(editor.changed().await.is_err());
        Ok(())
    }
}
