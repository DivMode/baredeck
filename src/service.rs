//! `baredeck service install|uninstall|apply`: start baredeck at login, the
//! way `brew services` does, and start it again 30 seconds after it exits, for
//! example while the Stream Deck is unplugged.
//!
//! Each system has its own login item, behind the same plain functions:
//! a launchd agent on macOS, a systemd user unit on Linux, and a `Run` registry
//! value on Windows.

use std::{
    env,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use clap::Subcommand;

use crate::config::Config;

#[cfg(target_os = "macos")]
mod launchd;
#[cfg(target_os = "linux")]
mod systemd;
#[cfg(windows)]
mod windows;

#[cfg(target_os = "macos")]
use launchd as platform;
#[cfg(target_os = "macos")]
pub use launchd::{LABEL, agent_plist};
#[cfg(target_os = "linux")]
use systemd as platform;
#[cfg(windows)]
use windows as platform;
#[cfg(windows)]
pub use windows::supervise;

#[derive(Subcommand)]
pub enum Service {
    /// Start baredeck now and at every login, with this config.
    Install {
        #[arg(long)]
        config: PathBuf,
    },
    /// Stop baredeck and remove it from login.
    Uninstall,
    /// Install or uninstall so the login item matches the config's start_at_login.
    Apply {
        #[arg(long)]
        config: PathBuf,
    },
}

pub fn handle(service: Service) -> Result<()> {
    match service {
        Service::Install { config } => {
            let program = env::current_exe().context("find the baredeck executable")?;
            print_installed(&install(&program, &config)?);
            Ok(())
        }
        Service::Uninstall => {
            if uninstall()? {
                println!("baredeck is stopped and no longer starts at login.");
            } else {
                println!("baredeck was not installed as a service.");
            }
            Ok(())
        }
        Service::Apply { config } => {
            let program = || env::current_exe().context("find the baredeck executable");
            match apply(program, &config)? {
                Applied::Installed(agent) => print_installed(&agent),
                Applied::OtherDeck => {
                    println!(
                        "Something else starts baredeck at login (another deck file or login item); left it as it is."
                    );
                }
                Applied::Uninstalled => {
                    println!("baredeck is stopped and no longer starts at login.");
                }
                Applied::Unchanged { running: true } => {
                    println!("baredeck already starts at login.");
                }
                Applied::Unchanged { running: false } => {
                    println!("baredeck does not start at login (start_at_login is off).");
                }
            }
            Ok(())
        }
    }
}

fn print_installed(agent: &Agent) {
    println!("baredeck runs now and at every login.");
    println!("  login item: {}", agent.definition);
    println!("  log:        {}", agent.log);
    println!("If you move the baredeck binary or the config, run install again.");
}

/// Where `install` put the login item, and where its output goes.
pub struct Agent {
    /// The launchd plist, the systemd unit, or the registry value.
    pub definition: String,
    /// A log file, or the command that shows the log.
    pub log: String,
}

/// What `apply` did to make the login item match `start_at_login`.
pub enum Applied {
    Installed(Agent),
    Uninstalled,
    /// The deck that starts at login is another file or another login item
    /// (a Nix-managed agent, say), so this one leaves it alone.
    OtherDeck,
    /// It already matched; `running` says whether the login item is installed.
    Unchanged {
        running: bool,
    },
}

/// Starts `program run --config <config>` now and at every login, replacing a
/// running copy so it picks up the new config or binary.
pub fn install(program: &Path, config: &Path) -> Result<Agent> {
    // Absolute, not canonical: a relative token_file resolves beside
    // the config path as given, which may be a symlink.
    let config = std::path::absolute(config)
        .with_context(|| format!("find the config at {}", config.display()))?;
    // A config that does not load would only show up as restarts.
    Config::load(&config)?;
    // Two daemons would fight over the deck.
    if let Some(other) = platform::other_agent()? {
        bail!(
            "Another login item already starts baredeck: {other}. Turn that one off first; two copies would fight over the deck."
        );
    }
    platform::install(program, &config)
}

/// Stops baredeck and removes it from login. False when it was not installed.
pub fn uninstall() -> Result<bool> {
    platform::uninstall()
}

/// Installs or uninstalls the login item so it matches the config's
/// `start_at_login`, the same whether the file was edited by hand or in Studio.
/// A login item that runs another deck file is left alone: saving one deck must
/// not stop or restart the deck that starts at login. `program` is asked for
/// only when installing.
pub fn apply(program: impl FnOnce() -> Result<PathBuf>, config: &Path) -> Result<Applied> {
    let wanted = Config::load(config)?.start_at_login;
    let config = std::path::absolute(config)
        .with_context(|| format!("find the config at {}", config.display()))?;
    let agent = if let Some(definition) = platform::installed_definition()? {
        Some(platform::runs_config(&definition, &config))
    } else if wanted && platform::other_agent()?.is_some() {
        // Another login item, such as a Nix-managed agent, owns the deck.
        Some(false)
    } else {
        None
    };
    Ok(match (wanted, agent) {
        (_, Some(false)) => Applied::OtherDeck,
        (true, None) => Applied::Installed(install(&program()?, &config)?),
        (false, Some(true)) => {
            uninstall()?;
            Applied::Uninstalled
        }
        (running, _) => Applied::Unchanged { running },
    })
}

/// Whether baredeck's own login item is installed.
pub fn installed() -> Result<bool> {
    Ok(platform::installed_definition()?.is_some())
}

/// Restarts baredeck so it reads its config again. False when it is not
/// installed.
pub fn restart() -> Result<bool> {
    platform::restart()
}
