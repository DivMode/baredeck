use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use tokio::sync::{mpsc, watch};

mod config;
mod deck;
mod device;
mod instance;
mod plugin;
mod render;
mod service;
mod signature;
mod state;
mod window;

use config::ConfigFile;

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
    /// Internal child mode. Require the host's release and its inherited pipes.
    #[arg(long, hide = true, requires = "config", conflicts_with = "hidden")]
    editor: Option<String>,
    #[command(subcommand)]
    command: Option<Mode>,
}

#[derive(Subcommand)]
enum Mode {
    /// Drive a Stream Deck MK.2 with no window or icon: for a machine without
    /// a desktop, under its own service manager.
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
    // Before anything reads a file: macOS asks about files per signature.
    signature::check()?;
    let cli = Cli::parse();
    let Some(command) = cli.command else {
        if let Some(version) = cli.editor {
            anyhow::ensure!(
                version == env!("CARGO_PKG_VERSION"),
                "BareDeck was updated. Quit and reopen it."
            );
            return window::editor(cli.config.context("missing editor config")?);
        }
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
        Mode::Plugin {
            command: PluginCommand::Install { repository },
        } => plugin::install::install(&repository),
        Mode::Plugin {
            command: PluginCommand::Update { uuid },
        } => plugin::install::update(&uuid),
    }
}

/// Only the background host detaches from a Windows console.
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

#[cfg(test)]
mod tests;
