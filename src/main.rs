use std::{
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use tokio::sync::{mpsc, watch};

mod config;
mod controls;
mod deck;
mod device;
mod instance;
mod plugin;
mod render;
mod service;
mod state;
mod t3;
mod window;

use config::{Config, ConfigFile};
use render::{Phase, Renderer};
use serde::Deserialize;
use state::{Face, View};
use t3::protocol::{ServerConfig, Shell, Snapshot, Stamp};

// Without a command, baredeck is the app: the deck, its menu bar or tray icon,
// and the window that shows the deck and edits deck.toml.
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
    /// Start the deck and the icon without opening the window, as the login
    /// item does.
    #[arg(long)]
    hidden: bool,
    /// Run BareDeck hidden as a child and start it again after it fails: the
    /// Windows login item.
    #[cfg(windows)]
    #[arg(long, hide = true, requires = "hidden", requires = "config")]
    keep_alive: bool,
    #[command(subcommand)]
    command: Option<Mode>,
}

#[derive(Subcommand)]
enum Mode {
    /// Show live T3 Code state on a Stream Deck MK.2, with no window or icon:
    /// for a machine without a desktop, under its own service manager.
    Run {
        #[arg(long)]
        config: PathBuf,
        /// BareDeck 0.3's Windows login item, `run --config <deck> --keep-alive`:
        /// it starts the supervisor, which runs the app, which then rewrites
        /// that login item.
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
    /// Install or update a plugin from a GitHub release.
    Plugin {
        #[command(subcommand)]
        command: PluginCommand,
    },
}

#[derive(Subcommand)]
enum PluginCommand {
    /// Install the plugin in a GitHub repository's latest release, or in the
    /// release with the given tag, once you confirm.
    Install {
        /// github.com/<owner>/<repo>, optionally followed by /<plugin UUID>,
        /// for a release that holds several plugins, and @<tag>.
        repository: String,
    },
    /// Install the latest release of the repository a plugin was installed
    /// from, once you confirm.
    Update {
        /// The plugin's UUID, its folder's name without .sdPlugin.
        uuid: String,
    },
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let Some(command) = cli.command else {
        #[cfg(windows)]
        if cli.keep_alive
            && let Some(config) = &cli.config
        {
            return service::supervise(config);
        }
        let start = if cli.hidden {
            window::Start::Hidden
        } else {
            window::Start::WithWindow
        };
        return open_app(cli.config, start);
    };
    match command {
        #[cfg(windows)]
        Mode::Run {
            config,
            keep_alive: true,
        } => service::supervise(&config),
        Mode::Run { config, .. } => run(config),
        Mode::Preview {
            config,
            snapshot,
            out,
        } => preview(&Config::load(&config)?, &snapshot, &out),
        Mode::Plugin {
            command: PluginCommand::Install { repository },
        } => plugin::install::install(&repository),
        Mode::Plugin {
            command: PluginCommand::Update { uuid },
        } => plugin::install::update(&uuid),
    }
}

/// GPUI runs on the main thread; the deck runs on its own.
fn open_app(config: Option<PathBuf>, start: window::Start) -> Result<()> {
    let path = match config {
        Some(path) => path,
        None => window::default_config()?,
    };
    #[cfg(windows)]
    service::leave_own_console();
    window::open(path, start)
}

/// The deck alone, reading deck.toml every 500 ms.
fn run(path: PathBuf) -> Result<()> {
    let Some(_lock) = instance::lock()? else {
        bail!("BareDeck is already running");
    };
    plugin::bundled::start();
    let (file, config) = ConfigFile::open(path)?;
    // Nothing sends commands or reads the state; the open sender keeps the
    // deck running.
    let (_commands, received) = mpsc::unbounded_channel();
    let (state, _) = watch::channel(deck::State::default());
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("start the deck's runtime")?
        .block_on(deck::run(config, Some(file), received, state))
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
    let actions = plugin::actions(&config.keys);
    let lookups = if actions.is_empty() {
        Default::default()
    } else {
        plugin::find(&plugin::directory()?, &actions)
    };
    let renderer = Renderer::new()?;
    fs::create_dir_all(out).context("create preview directory")?;
    for (index, key) in config.keys.iter().enumerate() {
        let number = index + 1;
        let face = match key {
            config::Key::Plugin { action, .. } => {
                Face::Plugin(plugin::face(action, lookups.get(action)))
            }
            key => Face::for_key(index, key, Some(&view)),
        };
        renderer.png(
            &face,
            Phase::Normal,
            &out.join(format!("key-{number:02}.png")),
        )?;
        let alternate = out.join(format!("key-{number:02}-blink.png"));
        if face.blinks() {
            renderer.png(&face, Phase::Alternate, &alternate)?;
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
