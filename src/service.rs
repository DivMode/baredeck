//! `baredeck service install|uninstall`: run baredeck at login as a launchd
//! agent, the way `brew services` does. launchd starts it when you log in and
//! starts it again within 30 seconds if it exits, for example while the
//! Stream Deck is unplugged.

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
}

pub fn handle(service: Service) -> Result<()> {
    let home = PathBuf::from(env::var_os("HOME").context("HOME is not set")?);
    let plist = home.join(format!("Library/LaunchAgents/{LABEL}.plist"));
    let domain = format!("gui/{}", user_id()?);
    match service {
        Service::Install { config } => {
            // Absolute, not canonical: a relative token_file resolves beside
            // the config path as given, which may be a symlink.
            let config = std::path::absolute(&config)
                .with_context(|| format!("find the config at {}", config.display()))?;
            // A config that does not load would only show up as restarts.
            Config::load(&config)?;
            let program = env::current_exe().context("find the baredeck executable")?;
            let log = home.join("Library/Logs/baredeck.log");
            fs::create_dir_all(plist.parent().context("LaunchAgents path")?)
                .context("create ~/Library/LaunchAgents")?;
            fs::write(&plist, agent_plist(&program, &config, &log))
                .with_context(|| format!("write {}", plist.display()))?;
            // Replace a running copy so it picks up the new config or binary.
            stop(&domain)?;
            launchctl(&["bootstrap", &domain, path_str(&plist)?])?;
            println!("baredeck runs now and at every login.");
            println!("  agent: {}", plist.display());
            println!("  log:   {}", log.display());
            println!("If you move the baredeck binary or the config, run install again.");
            Ok(())
        }
        Service::Uninstall => {
            // Keep the plist while the job still runs, so uninstall can be retried.
            stop(&domain)?;
            match fs::remove_file(&plist) {
                Ok(()) => println!("baredeck is stopped and no longer starts at login."),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    println!("baredeck was not installed as a service.");
                }
                Err(error) => {
                    return Err(error).with_context(|| format!("remove {}", plist.display()));
                }
            }
            Ok(())
        }
    }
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
    let loaded = || {
        Command::new("/bin/launchctl")
            .args(["print", &target])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    };
    if !loaded() {
        return Ok(());
    }
    // Its own error is not decisive; whether launchd still lists the job is.
    let _ = launchctl(&["bootout", &target]);
    for _ in 0..50 {
        if !loaded() {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(100));
    }
    bail!("baredeck is still running after launchctl bootout {target}; try again")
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
