//! macOS: a launchd agent. launchd loads it when you log in and starts it
//! again 30 seconds after it exits with an error.

use std::{
    env, fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};

use super::Previous;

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

/// The agent plist for an absolute `config`.
pub fn definition(program: &Path, config: &Path) -> Result<String> {
    let log = home()?.join("Library/Logs/baredeck.log");
    Ok(agent_plist(program, config, &log))
}

/// Writes the agent; launchd loads it at the next login.
/// `Previous::Headless` says the agent there now runs 0.3's `baredeck run`,
/// which is stopped first.
pub fn install(plist: &str, previous: Previous) -> Result<()> {
    let path = plist_path(&home()?);
    if previous == Previous::Headless {
        stop(&domain()?)?;
    }
    fs::create_dir_all(path.parent().context("LaunchAgents path")?)
        .context("create ~/Library/LaunchAgents")?;
    fs::write(&path, plist).with_context(|| format!("write {}", path.display()))
}

/// Removes the agent. A job launchd already loaded is booted out only when it
/// is 0.3's `baredeck run`: the app's own job is this process.
pub fn uninstall(previous: Previous) -> Result<()> {
    let path = plist_path(&home()?);
    // Keep the plist while 0.3's job still runs, so this can be retried.
    if previous == Previous::Headless {
        stop(&domain()?)?;
    }
    match fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).with_context(|| format!("remove {}", path.display())),
    }
}

/// The plist of our agent, loaded or waiting for the next login.
pub fn installed_definition() -> Result<Option<String>> {
    let path = plist_path(&home()?);
    match fs::read_to_string(&path) {
        Ok(plist) => Ok(Some(plist)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("read {}", path.display())),
    }
}

/// Whether an agent plist BareDeck wrote runs this absolute config.
pub fn runs_config(plist: &str, config: &Path) -> bool {
    let argument = format!(
        "<string>--config</string>\n    <string>{}</string>",
        xml_escape(&config.to_string_lossy())
    );
    plist.contains(&argument)
}

/// Whether an agent plist runs 0.3's `baredeck run` rather than the app.
pub fn runs_headless(plist: &str) -> bool {
    plist.contains("\n    <string>run</string>\n")
}

/// Another launchd job that starts BareDeck, such as a Nix-managed agent.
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

/// Another job that starts BareDeck, from `launchctl list` output (columns
/// PID, Status, Label).
fn other_label(list: &str) -> Option<&str> {
    list.lines()
        .filter_map(|line| line.split_whitespace().nth(2))
        // macOS lists every app opened from Finder, the Dock or Spotlight as
        // `application.<bundle id>.<n>.<n>`: that is BareDeck itself.
        .find(|label| {
            label.contains("baredeck") && *label != LABEL && !label.starts_with("application.")
        })
}

/// The launchd agent definition. Paths are XML-escaped: a home directory or
/// config path may contain `&` or `<`. An exit with status 0 is Quit, so
/// launchd starts BareDeck again only after any other exit.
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
    <string>--hidden</string>
    <string>--config</string>
    {config}
  </array>
  <key>RunAtLoad</key>
  <true/>
  <key>KeepAlive</key>
  <dict>
    <key>SuccessfulExit</key>
    <false/>
  </dict>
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

/// Boots the agent out and waits until launchd no longer lists it, so its
/// deck has let go of the Stream Deck.
fn stop(domain: &str) -> Result<()> {
    let target = format!("{domain}/{LABEL}");
    if !loaded(&target) {
        return Ok(());
    }
    // Its own error is not decisive; whether launchd still lists the job is.
    #[expect(
        clippy::let_underscore_must_use,
        reason = "whether launchd still lists the job, checked below, decides the outcome"
    )]
    let _ = launchctl(&["bootout", &target]);
    for _ in 0..50 {
        if !loaded(&target) {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(100));
    }
    bail!("BareDeck 0.3 is still running after launchctl bootout {target}; try again")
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
    use crate::service::{Plan, StartAtLogin, plan};

    #[test]
    fn another_agent_that_starts_baredeck_blocks_install_but_ours_does_not() {
        let nix = "PID\tStatus\tLabel\n-\t0\tcom.apple.SafariHistoryServiceAgent\n78871\t0\torg.nix-community.home.baredeck\n-\t-9\tcom.apple.progressd\n";
        assert_eq!(other_label(nix), Some("org.nix-community.home.baredeck"));

        let ours = format!("PID\tStatus\tLabel\n412\t0\t{LABEL}\n-\t0\tcom.apple.progressd\n");
        assert_eq!(other_label(&ours), None);
        // BareDeck.app itself, opened from Finder, as this Mac listed it.
        let app = "PID\tStatus\tLabel\n46400\t0\tapplication.io.github.divmode.baredeck.1891264596.1909794292\n";
        assert_eq!(other_label(app), None);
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

    /// The agent `baredeck service install` wrote in 0.3.
    const AGENT_0_3: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>io.github.divmode.baredeck</string>
  <key>ProgramArguments</key>
  <array>
    <string>/opt/bin/baredeck</string>
    <string>run</string>
    <string>--config</string>
    <string>/Users/me/deck.toml</string>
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
  <string>/Users/me/Library/Logs/baredeck.log</string>
  <key>StandardErrorPath</key>
  <string>/Users/me/Library/Logs/baredeck.log</string>
</dict>
</plist>
"#;

    #[test]
    fn the_0_3_agent_is_rewritten_to_start_the_app_and_stopped_first() {
        let deck = Path::new("/Users/me/deck.toml");
        let plist = agent_plist(
            Path::new("/opt/bin/baredeck"),
            deck,
            Path::new("/Users/me/Library/Logs/baredeck.log"),
        );
        assert!(runs_headless(AGENT_0_3));
        assert!(!runs_headless(&plist));
        assert_eq!(
            plan(Some(AGENT_0_3), &plist, deck, StartAtLogin::On),
            Plan::Write
        );
        assert_eq!(
            plan(Some(AGENT_0_3), &plist, deck, StartAtLogin::Off),
            Plan::Remove
        );
        assert_eq!(
            plan(Some(&plist), &plist, deck, StartAtLogin::On),
            Plan::Keep
        );
        assert_eq!(
            plan(
                Some(AGENT_0_3),
                &plist,
                Path::new("/Users/me/other.toml"),
                StartAtLogin::On
            ),
            Plan::Other
        );
    }
}
