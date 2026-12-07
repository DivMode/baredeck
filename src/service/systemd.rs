//! Linux: a systemd user unit. systemd starts it when you log in and starts
//! it again 30 seconds after it exits with an error. Its output goes to the
//! journal.

use std::{
    env, fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use anyhow::{Context, Result, bail, ensure};

use super::Previous;

const UNIT: &str = "baredeck.service";

fn unit_path() -> Result<PathBuf> {
    let config = match env::var_os("XDG_CONFIG_HOME").filter(|value| !value.is_empty()) {
        Some(config) => PathBuf::from(config),
        None => PathBuf::from(env::var_os("HOME").context("HOME is not set")?).join(".config"),
    };
    Ok(config.join("systemd/user").join(UNIT))
}

/// The unit for an absolute `config`.
pub fn definition(program: &Path, config: &Path) -> Result<String> {
    unit(program, config)
}

/// Writes and enables the unit; systemd starts it at the next login.
/// `Previous::Headless` says the unit there now runs 0.3's `baredeck run`,
/// whose running deck is stopped first.
pub fn install(unit: &str, previous: Previous) -> Result<()> {
    let path = unit_path()?;
    if previous == Previous::Headless {
        systemctl(&["stop", UNIT])?;
    }
    fs::create_dir_all(path.parent().context("systemd user unit path")?)
        .context("create the systemd user unit directory")?;
    fs::write(&path, unit).with_context(|| format!("write {}", path.display()))?;
    // reenable drops the links of the unit written before, such as 0.3's
    // default.target one, and makes those its [Install] section asks for.
    let enabled = systemctl(&["daemon-reload"]).and_then(|()| systemctl(&["reenable", UNIT]));
    // A unit systemd did not take would read back as installed and starting
    // at login.
    if enabled.is_err() {
        #[expect(
            clippy::let_underscore_must_use,
            reason = "best-effort cleanup: the systemctl error is the one returned"
        )]
        let _ = fs::remove_file(&path);
    }
    enabled
}

/// Disables and removes the unit. A running unit is stopped only when it is
/// 0.3's `baredeck run`: the app's own is this process.
pub fn uninstall(previous: Previous) -> Result<()> {
    let path = unit_path()?;
    // Keep the unit while 0.3's deck still runs, so this can be retried.
    if previous == Previous::Headless {
        systemctl(&["disable", "--now", UNIT])?;
    } else {
        systemctl(&["disable", UNIT])?;
    }
    fs::remove_file(&path).with_context(|| format!("remove {}", path.display()))?;
    systemctl(&["daemon-reload"])
}

/// The unit BareDeck wrote. A unit of the same name that is a link, such as
/// one Home Manager manages, is another login item, not ours.
pub fn installed_definition() -> Result<Option<String>> {
    let path = unit_path()?;
    match fs::symlink_metadata(&path) {
        Ok(meta) if meta.is_file() => Ok(Some(
            fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))?,
        )),
        Ok(_) => Ok(None),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("read {}", path.display())),
    }
}

/// Whether a unit BareDeck wrote, in this form or 0.3's, runs this absolute
/// config.
pub fn runs_config(unit: &str, config: &Path) -> bool {
    quote(config).is_ok_and(|config| {
        exec_start(unit).is_some_and(|line| line.ends_with(&format!(" --config {config}")))
    })
}

/// Whether a unit runs 0.3's `baredeck run` rather than the app.
pub fn runs_headless(unit: &str) -> bool {
    exec_start(unit).is_some_and(|line| line.contains("\" run --config \""))
}

fn exec_start(unit: &str) -> Option<&str> {
    unit.lines().find(|line| line.starts_with("ExecStart="))
}

/// A `baredeck.service` that is not ours: a link into a configuration manager.
pub fn other_agent() -> Result<Option<String>> {
    let path = unit_path()?;
    Ok(fs::symlink_metadata(&path)
        .is_ok_and(|meta| meta.file_type().is_symlink())
        .then(|| path.display().to_string()))
}

/// The unit file. systemd reads `ExecStart` with its own quoting rules. An exit
/// with status 0 is Quit, so systemd starts BareDeck again only after a
/// failure.
pub fn unit(program: &Path, config: &Path) -> Result<String> {
    Ok(format!(
        "# Written by BareDeck for \"Start when I log in\"; turning that off removes it.
[Unit]
Description=BareDeck: T3 Code on a Stream Deck
# A desktop app: it starts with the graphical session and stops with it.
PartOf=graphical-session.target
After=graphical-session.target

[Service]
ExecStart={program} --hidden --config {config}
Restart=on-failure
RestartSec=30

[Install]
WantedBy=graphical-session.target
",
        program = quote(program)?,
        config = quote(config)?,
    ))
}

/// One `ExecStart` argument (systemd.service(5), "Command lines"): double
/// quotes with C-style escapes, `%` doubled so it is not a specifier, and `$`
/// doubled so it is not a variable.
fn quote(path: &Path) -> Result<String> {
    let text = path
        .to_str()
        .with_context(|| format!("{} is not valid UTF-8", path.display()))?;
    ensure!(
        !text.contains(['\n', '\r']),
        "{} contains a line break",
        path.display()
    );
    let mut quoted = String::from("\"");
    for character in text.chars() {
        match character {
            '\\' => quoted.push_str("\\\\"),
            '"' => quoted.push_str("\\\""),
            '%' => quoted.push_str("%%"),
            '$' => quoted.push_str("$$"),
            other => quoted.push(other),
        }
    }
    quoted.push('"');
    Ok(quoted)
}

fn systemctl(args: &[&str]) -> Result<()> {
    let status = Command::new("systemctl")
        .arg("--user")
        .args(args)
        .stdin(Stdio::null())
        .status()
        .context("run systemctl --user")?;
    if !status.success() {
        bail!("systemctl --user {} failed ({status})", args.join(" "));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::{Plan, StartAtLogin, plan};

    #[test]
    fn the_unit_runs_only_the_deck_it_was_installed_with() -> Result<()> {
        let program = Path::new("/home/me/.cargo/bin/baredeck");
        let deck = Path::new("/home/me/R&D \"decks\" 100% $HOME/deck.toml");
        let unit = unit(program, deck)?;
        assert!(unit.contains(
            "ExecStart=\"/home/me/.cargo/bin/baredeck\" --hidden --config \"/home/me/R&D \\\"decks\\\" 100%% $$HOME/deck.toml\"\nRestart=on-failure\nRestartSec=30\n"
        ));
        // A desktop app: started with the graphical session, not before it.
        assert!(unit.contains("PartOf=graphical-session.target\n"));
        assert!(unit.contains("[Install]\nWantedBy=graphical-session.target\n"));
        assert!(runs_config(&unit, deck));
        assert!(!runs_config(&unit, Path::new("/home/me/other.toml")));
        assert!(!runs_config(
            &unit,
            Path::new("/home/me/R&D \"decks\" 100% $HOME")
        ));
        Ok(())
    }

    #[test]
    fn the_0_3_unit_is_rewritten_to_start_the_app_and_stopped() -> Result<()> {
        let deck = Path::new("/home/me/deck.toml");
        let old = "# Written by baredeck service install; baredeck service uninstall removes it.
[Unit]
Description=BareDeck: T3 Code on a Stream Deck

[Service]
ExecStart=\"/home/me/.cargo/bin/baredeck\" run --config \"/home/me/deck.toml\"
Restart=always
RestartSec=30

[Install]
WantedBy=default.target
";
        let unit = unit(Path::new("/home/me/.cargo/bin/baredeck"), deck)?;
        assert!(runs_headless(old));
        assert!(!runs_headless(&unit));
        assert_eq!(plan(Some(old), &unit, deck, StartAtLogin::On), Plan::Write);
        assert_eq!(
            plan(Some(old), &unit, deck, StartAtLogin::Off),
            Plan::Remove
        );
        assert_eq!(plan(Some(&unit), &unit, deck, StartAtLogin::On), Plan::Keep);
        Ok(())
    }
}
