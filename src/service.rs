//! `baredeck service install|uninstall|apply`: run baredeck at login as a
//! launchd agent, the way `brew services` does. launchd starts it when you log
//! in and starts it again within 30 seconds if it exits, for example while the
//! Stream Deck is unplugged.
//!
//! Everything macOS-specific about starting at login lives here, behind plain
//! functions.

use std::{
    env, fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use clap::Subcommand;

use crate::config::Config;

pub const LABEL: &str = "io.github.divmode.baredeck";

#[derive(Subcommand)]
pub enum Service {
    /// Start baredeck now and at every login, with this config.
    Install {
        #[arg(long)]
        config: PathBuf,
    },
    /// Stop baredeck and remove it from login.
    Uninstall,
    /// Install or uninstall so the agent matches the config's start_at_login.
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
    println!("  agent: {}", agent.plist.display());
    println!("  log:   {}", agent.log.display());
    println!("If you move the baredeck binary or the config, run install again.");
}

/// Where `install` put the agent and its log.
pub struct Agent {
    pub plist: PathBuf,
    pub log: PathBuf,
}

/// What `apply` did to make the agent match `start_at_login`.
pub enum Applied {
    Installed(Agent),
    Uninstalled,
    /// The deck that starts at login is another file or another login item
    /// (a Nix-managed agent, say), so this one leaves it alone.
    OtherDeck,
    /// It already matched; `running` says whether the agent is installed.
    Unchanged {
        running: bool,
    },
}

fn home() -> Result<PathBuf> {
    Ok(PathBuf::from(
        env::var_os("HOME").context("HOME is not set")?,
    ))
}

fn plist_path(home: &Path) -> PathBuf {
    home.join(format!("Library/LaunchAgents/{LABEL}.plist"))
}

fn domain() -> Result<String> {
    Ok(format!("gui/{}", user_id()?))
}

/// Starts `program run --config <config>` now and at every login, replacing a
/// running copy so it picks up the new config or binary.
pub fn install(program: &Path, config: &Path) -> Result<Agent> {
    let home = home()?;
    let plist = plist_path(&home);
    let domain = domain()?;
    // Absolute, not canonical: a relative token_file resolves beside
    // the config path as given, which may be a symlink.
    let config = std::path::absolute(config)
        .with_context(|| format!("find the config at {}", config.display()))?;
    // A config that does not load would only show up as restarts.
    Config::load(&config)?;
    // Two daemons would fight over the deck.
    if let Some(other) = other_agent(&launchctl_list()?) {
        bail!(
            "Another login item already starts baredeck: {other}. Turn that one off first; two copies would fight over the deck."
        );
    }
    let log = home.join("Library/Logs/baredeck.log");
    fs::create_dir_all(plist.parent().context("LaunchAgents path")?)
        .context("create ~/Library/LaunchAgents")?;
    fs::write(&plist, agent_plist(program, &config, &log))
        .with_context(|| format!("write {}", plist.display()))?;
    // Replace a running copy so it picks up the new config or binary.
    stop(&domain)?;
    launchctl(&["bootstrap", &domain, path_str(&plist)?])?;
    Ok(Agent { plist, log })
}

/// Stops the agent and removes it from login. False when it was not installed.
pub fn uninstall() -> Result<bool> {
    let plist = plist_path(&home()?);
    // Keep the plist while the job still runs, so uninstall can be retried.
    stop(&domain()?)?;
    match fs::remove_file(&plist) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error).with_context(|| format!("remove {}", plist.display())),
    }
}

/// Installs or uninstalls the agent so it matches the config's
/// `start_at_login`, the same whether the file was edited by hand or in Studio.
/// An agent that runs another deck file is left alone: saving one deck must
/// not stop or restart the deck that starts at login. `program` is asked for
/// only when installing.
pub fn apply(program: impl FnOnce() -> Result<PathBuf>, config: &Path) -> Result<Applied> {
    let wanted = Config::load(config)?.start_at_login;
    let agent = if installed()? {
        let plist = plist_path(&home()?);
        // A loaded agent whose plist cannot be read is not known to be ours.
        let text = fs::read_to_string(&plist).unwrap_or_default();
        Some(runs_config(&text, config)?)
    } else if wanted && other_agent(&launchctl_list()?).is_some() {
        // Another login item, such as a Nix-managed agent, owns the deck.
        Some(false)
    } else {
        None
    };
    Ok(match (wanted, agent) {
        (_, Some(false)) => Applied::OtherDeck,
        (true, None) => Applied::Installed(install(&program()?, config)?),
        (false, Some(true)) => {
            uninstall()?;
            Applied::Uninstalled
        }
        (running, _) => Applied::Unchanged { running },
    })
}

/// Whether an agent plist written by `install` runs this config.
pub fn runs_config(plist: &str, config: &Path) -> Result<bool> {
    let config = std::path::absolute(config)
        .with_context(|| format!("find the config at {}", config.display()))?;
    let argument = format!(
        "<string>--config</string>\n    <string>{}</string>",
        xml_escape(&config.to_string_lossy())
    );
    Ok(plist.contains(&argument))
}

/// Whether launchd lists the agent, so it runs now and at every login.
pub fn installed() -> Result<bool> {
    Ok(loaded(&format!("{}/{LABEL}", domain()?)))
}

/// Restarts the agent so it reads its config again. False when it is not
/// installed.
pub fn restart() -> Result<bool> {
    let target = format!("{}/{LABEL}", domain()?);
    if !loaded(&target) {
        return Ok(false);
    }
    launchctl(&["kickstart", "-k", &target])?;
    Ok(true)
}

fn launchctl_list() -> Result<String> {
    let output = Command::new("/bin/launchctl")
        .arg("list")
        .stderr(Stdio::null())
        .output()
        .context("run /bin/launchctl list")?;
    ensure!(output.status.success(), "launchctl list failed");
    String::from_utf8(output.stdout).context("read launchctl list")
}

/// Another launchd job that starts baredeck, from `launchctl list` output
/// (columns PID, Status, Label), such as a Nix-managed agent.
pub fn other_agent(list: &str) -> Option<&str> {
    list.lines()
        .filter_map(|line| line.split_whitespace().nth(2))
        .find(|label| label.contains("baredeck") && *label != LABEL)
}

/// The launchd agent definition. Paths are XML-escaped: a home directory or
/// config path may contain `&` or `<`.
pub fn agent_plist(program: &Path, config: &Path, log: &Path) -> String {
    let string = |path: &Path| format!("<string>{}</string>", xml_escape(&path.to_string_lossy()));
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>{LABEL}</string>
  <key>ProgramArguments</key>
  <array>
    {program}
    <string>run</string>
    <string>--config</string>
    {config}
  </array>
  <key>RunAtLoad</key>
  <true/>
  <key>KeepAlive</key>
  <true/>
  <key>ThrottleInterval</key>
  <integer>30</integer>
  <key>ProcessType</key>
  <string>Interactive</string>
  <key>StandardOutPath</key>
  {log}
  <key>StandardErrorPath</key>
  {log}
</dict>
</plist>
"#,
        program = string(program),
        config = string(config),
        log = string(log),
    )
}

fn xml_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn path_str(path: &Path) -> Result<&str> {
    path.to_str().context("path is not valid UTF-8")
}

fn user_id() -> Result<String> {
    let output = Command::new("/usr/bin/id")
        .arg("-u")
        .output()
        .context("run /usr/bin/id")?;
    ensure!(output.status.success(), "/usr/bin/id -u failed");
    Ok(String::from_utf8(output.stdout)
        .context("read user id")?
        .trim()
        .to_owned())
}

/// Boots the agent out and waits until launchd no longer lists it: a
/// bootstrap issued while the old job is still exiting fails with
/// "Bootstrap failed: 5: Input/output error".
fn stop(domain: &str) -> Result<()> {
    let target = format!("{domain}/{LABEL}");
    if !loaded(&target) {
        return Ok(());
    }
    // Its own error is not decisive; whether launchd still lists the job is.
    let _ = launchctl(&["bootout", &target]);
    for _ in 0..50 {
        if !loaded(&target) {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(100));
    }
    bail!("baredeck is still running after launchctl bootout {target}; try again")
}

fn loaded(target: &str) -> bool {
    Command::new("/bin/launchctl")
        .args(["print", target])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

fn launchctl(args: &[&str]) -> Result<()> {
    let status = Command::new("/bin/launchctl")
        .args(args)
        .status()
        .context("run /bin/launchctl")?;
    if !status.success() {
        bail!("launchctl {} failed ({status})", args.join(" "));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn another_agent_that_starts_baredeck_blocks_install_but_ours_does_not() {
        let nix = "PID\tStatus\tLabel\n-\t0\tcom.apple.SafariHistoryServiceAgent\n78871\t0\torg.nix-community.home.baredeck\n-\t-9\tcom.apple.progressd\n";
        assert_eq!(other_agent(nix), Some("org.nix-community.home.baredeck"));

        let ours = format!("PID\tStatus\tLabel\n412\t0\t{LABEL}\n-\t0\tcom.apple.progressd\n");
        assert_eq!(other_agent(&ours), None);
        assert_eq!(other_agent("PID\tStatus\tLabel\n"), None);
    }

    #[test]
    fn the_agent_runs_only_the_deck_it_was_installed_with() -> Result<()> {
        let program = Path::new("/opt/bin/baredeck");
        let log = Path::new("/Users/me/Library/Logs/baredeck.log");
        let deck = Path::new("/Users/me/R&D <decks>/deck.toml");
        let plist = agent_plist(program, deck, log);
        assert!(runs_config(&plist, deck)?);
        assert!(!runs_config(
            &plist,
            Path::new("/Users/me/R&D <decks>/other.toml")
        )?);
        assert!(!runs_config(&plist, Path::new("/Users/me/R&D <decks>"))?);
        Ok(())
    }
}
