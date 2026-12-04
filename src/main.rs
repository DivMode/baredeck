use std::{
    fs,
    future::pending,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::Duration,
};

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use tokio::time::{self, Instant};

mod config;
mod controls;
mod device;
mod render;
mod service;
mod state;
mod t3;
mod window;

use config::{Config, ConfigFile};
use render::Renderer;
use serde::Deserialize;
use state::{Controller, Face, View};
use t3::protocol::{ServerConfig, Shell, Snapshot, Stamp};

// Without a command, baredeck opens its window, which shows the deck and
// edits deck.toml.
#[derive(Parser)]
#[command(
    version,
    about,
    display_name = "BareDeck",
    args_conflicts_with_subcommands = true
)]
struct Cli {
    /// The deck to open [default: ~/.config/baredeck/deck.toml].
    #[arg(long)]
    config: Option<PathBuf>,
    #[command(subcommand)]
    command: Option<Mode>,
}

#[derive(Subcommand)]
enum Mode {
    /// Show live T3 Code state on a Stream Deck MK.2.
    Run {
        #[arg(long)]
        config: PathBuf,
        /// Run the deck as a child and start it again after it exits: the
        /// Windows login item.
        #[cfg(windows)]
        #[arg(long, hide = true)]
        keep_alive: bool,
    },
    /// Render a recorded shell snapshot to PNGs.
    Preview {
        #[arg(long)]
        config: PathBuf,
        #[arg(long)]
        snapshot: PathBuf,
        #[arg(long)]
        out: PathBuf,
    },
    /// Start BareDeck at login: a launchd agent, systemd user unit or Run key.
    #[command(subcommand)]
    Service(service::Service),
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let Some(command) = cli.command else {
        return open_window(cli.config);
    };
    match command {
        #[cfg(windows)]
        Mode::Run {
            config,
            keep_alive: true,
        } => service::supervise(&config),
        Mode::Run { config, .. } => tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .context("start the deck's runtime")?
            .block_on(run(config)),
        Mode::Preview {
            config,
            snapshot,
            out,
        } => preview(&Config::load(&config)?, &snapshot, &out),
        Mode::Service(service) => service::handle(service),
    }
}

/// GPUI runs on the main thread; only the deck builds a Tokio runtime.
fn open_window(config: Option<PathBuf>) -> Result<()> {
    let path = match config {
        Some(path) => path,
        None => window::default_config()?,
    };
    #[cfg(windows)]
    service::leave_own_console();
    window::open(path);
    Ok(())
}

async fn run(path: PathBuf) -> Result<()> {
    const RELOAD_INTERVAL: Duration = Duration::from_millis(500);
    let (mut file, mut config) = ConfigFile::open(path)?;
    let targets = device::ButtonTargets::default();
    let (deck, mut buttons) = device::connect(config.brightness, targets.clone())?;
    let mut controller = Controller::new(deck, config.keys, targets)?;
    controller.update(None, Instant::now())?;
    let role = t3::Role::Deck;
    let mut t3 = t3::watch(config.clone(), role)?;
    let mut reload = time::interval(RELOAD_INTERVAL);
    reload.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            result = t3.views.changed() => {
                result.context("T3 Code socket reader stopped")?;
                let shown = t3.views.borrow_and_update().clone();
                controller.update(shown.as_ref(), Instant::now())?;
            }
            button = buttons.recv() => {
                match button.context("MK.2 button reader stopped")?? {
                    device::ButtonEvent::Open(target) => {
                        open_thread(&target.environment_id, &target.thread_id);
                        let _ = t3.commands.send(t3::Input::Select(target));
                    }
                    device::ButtonEvent::Refresh => {
                        if let Err(error) = t3.commands.send(t3::Input::Refresh) {
                            eprintln!("{error}");
                        }
                    }
                    device::ButtonEvent::Control { index, control, thread, held } => {
                        if let Err(error) = t3.commands.send(t3::Input::Press { index, control, thread, held }) {
                            eprintln!("{error}");
                        }
                    }
                }
            }
            target = t3.opens.recv() => {
                let target = target.context("T3 Code socket reader stopped")?;
                open_thread(&target.environment_id, &target.thread_id);
            }
            _ = reload.tick() => {
                match file.poll() {
                    Some(Ok(next)) => {
                        let reconnect = next.origin != config.origin
                            || next.token_file != config.token_file
                            || role.subscriptions(&next) != role.subscriptions(&config);
                        if reconnect {
                            t3 = t3::watch(next.clone(), role)?;
                        }
                        if next.brightness != config.brightness {
                            controller.set_brightness(next.brightness)?;
                        }
                        if reconnect || next.keys != config.keys {
                            let shown = t3.views.borrow_and_update().clone();
                            controller.set_keys(next.keys, shown.as_ref(), Instant::now())?;
                        }
                        config = next;
                        eprintln!("Loaded the changed deck.toml.");
                    }
                    Some(Err(error)) => {
                        let reason = format!("{error:#}").replace(['\r', '\n'], " ");
                        eprintln!("deck.toml changed but could not be used, so the deck keeps the last version that worked: {reason}");
                    }
                    None => {}
                }
            }
            () = blink_wait(controller.blink_deadline()) => controller.tick(Instant::now())?,
        }
    }
}

async fn blink_wait(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => time::sleep_until(deadline).await,
        None => pending().await,
    }
}

fn open_thread(environment: &str, thread: &str) {
    // Turnkey (MIT), src/core/commands.ts. The desktop handles this link.
    let url = format!(
        "t3code://threads/{}/{}",
        t3::url_component(environment),
        t3::url_component(thread)
    );
    tokio::task::spawn_blocking(move || {
        let result = open_command(&url)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        if !result.is_ok_and(|status| status.success()) {
            eprintln!("Could not open the T3 Code thread in the desktop app.");
        }
    });
}

/// The system's handler for a link: T3 Code registers itself for t3code:.
fn open_command(url: &str) -> Command {
    #[cfg(target_os = "macos")]
    let mut command = Command::new("/usr/bin/open");
    #[cfg(windows)]
    let mut command = {
        use std::os::windows::process::CommandExt;
        let mut command = Command::new("rundll32.exe");
        command
            .arg("url.dll,FileProtocolHandler")
            .creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        command
    };
    #[cfg(not(any(target_os = "macos", windows)))]
    let mut command = Command::new("xdg-open");
    command.arg(url);
    command
}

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

fn read_recording(bytes: &[u8]) -> Result<(Shell, Option<ServerConfig>)> {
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

fn preview(config: &Config, snapshot: &Path, out: &Path) -> Result<()> {
    let (shell, server) =
        read_recording(&fs::read(snapshot).context("read recorded T3 Code snapshot")?)?;
    let recorded_at = shell
        .threads
        .values()
        .map(|thread| thread.updated_at.stamp)
        .chain(server.as_ref().and_then(ServerConfig::latest_usage_check))
        .max()
        .unwrap_or_else(Stamp::now);
    let (mut view, _) = View::derive(&shell.threads, server.as_ref(), recorded_at);
    if let Some(server) = &server {
        let mut board = controls::Board::default();
        board.refresh(&shell, server, recorded_at);
        view.controls = Some(board.panel(&shell, server).view([None; config::KEYS]));
    }
    let renderer = Renderer::new()?;
    fs::create_dir_all(out).context("create preview directory")?;
    for (index, key) in config.keys.iter().enumerate() {
        let number = index + 1;
        let face = Face::for_key(index, *key, Some(&view));
        renderer.png(&face, false, &out.join(format!("key-{number:02}.png")))?;
        let alternate = out.join(format!("key-{number:02}-blink.png"));
        if face.blinks() {
            renderer.png(&face, true, &alternate)?;
        } else if let Err(error) = fs::remove_file(alternate)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            return Err(error).context("remove stale preview frame");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
