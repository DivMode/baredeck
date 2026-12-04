//! macOS: a launchd agent. launchd starts it when you log in and starts it
//! again within 30 seconds if it exits.

use std::{
    env, fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};

use super::Agent;

pub const LABEL: &str = "io.github.divmode.baredeck";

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

/// Writes and loads the agent for an absolute, loadable `config`.
pub fn install(program: &Path, config: &Path) -> Result<Agent> {
    let home = home()?;
    let plist = plist_path(&home);
    let domain = domain()?;
    let log = home.join("Library/Logs/baredeck.log");
    fs::create_dir_all(plist.parent().context("LaunchAgents path")?)
        .context("create ~/Library/LaunchAgents")?;
    fs::write(&plist, agent_plist(program, config, &log))
        .with_context(|| format!("write {}", plist.display()))?;
    // Replace a running copy so it picks up the new config or binary.
    stop(&domain)?;
    launchctl(&["bootstrap", &domain, path_str(&plist)?])?;
    Ok(Agent {
        definition: plist.display().to_string(),
        log: log.display().to_string(),
    })
}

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

/// The plist of our agent when launchd has it loaded.
pub fn installed_definition() -> Result<Option<String>> {
    if !loaded(&format!("{}/{LABEL}", domain()?)) {
        return Ok(None);
    }
    // A loaded agent whose plist cannot be read is not known to be ours.
    Ok(Some(
        fs::read_to_string(plist_path(&home()?)).unwrap_or_default(),
    ))
}

/// Whether an agent plist written by `install` runs this absolute config.
pub fn runs_config(plist: &str, config: &Path) -> bool {
    let argument = format!(
        "<string>--config</string>\n    <string>{}</string>",
        xml_escape(&config.to_string_lossy())
    );
    plist.contains(&argument)
}

pub fn restart() -> Result<bool> {
    let target = format!("{}/{LABEL}", domain()?);
    if !loaded(&target) {
        return Ok(false);
    }
    launchctl(&["kickstart", "-k", &target])?;
    Ok(true)
}

/// Another launchd job that starts baredeck, such as a Nix-managed agent.
pub fn other_agent() -> Result<Option<String>> {
    Ok(other_label(&launchctl_list()?).map(str::to_owned))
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

/// Another job that starts baredeck, from `launchctl list` output (columns
/// PID, Status, Label).
fn other_label(list: &str) -> Option<&str> {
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
        assert_eq!(other_label(nix), Some("org.nix-community.home.baredeck"));

        let ours = format!("PID\tStatus\tLabel\n412\t0\t{LABEL}\n-\t0\tcom.apple.progressd\n");
        assert_eq!(other_label(&ours), None);
        assert_eq!(other_label("PID\tStatus\tLabel\n"), None);
    }

    #[test]
    fn the_agent_runs_only_the_deck_it_was_installed_with() -> Result<()> {
        let program = Path::new("/opt/bin/baredeck");
        let log = Path::new("/Users/me/Library/Logs/baredeck.log");
        let deck = Path::new("/Users/me/R&D <decks>/deck.toml");
        let plist = agent_plist(program, deck, log);
        assert!(runs_config(&plist, deck));
        assert!(!runs_config(
            &plist,
            Path::new("/Users/me/R&D <decks>/other.toml")
        ));
        assert!(!runs_config(&plist, Path::new("/Users/me/R&D <decks>")));
        Ok(())
    }
}
