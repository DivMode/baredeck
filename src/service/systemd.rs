//! Linux: a systemd user unit. systemd starts it when you log in and starts
//! it again 30 seconds after it exits. Its output goes to the journal.

use std::{
    env, fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use anyhow::{Context, Result, bail, ensure};

use super::Agent;

const UNIT: &str = "baredeck.service";

fn unit_path() -> Result<PathBuf> {
    let config = match env::var_os("XDG_CONFIG_HOME").filter(|value| !value.is_empty()) {
        Some(config) => PathBuf::from(config),
        None => PathBuf::from(env::var_os("HOME").context("HOME is not set")?).join(".config"),
    };
    Ok(config.join("systemd/user").join(UNIT))
}

/// Writes, enables and (re)starts the unit for an absolute, loadable `config`.
pub fn install(program: &Path, config: &Path) -> Result<Agent> {
    let path = unit_path()?;
    fs::create_dir_all(path.parent().context("systemd user unit path")?)
        .context("create the systemd user unit directory")?;
    fs::write(&path, unit(program, config)?)
        .with_context(|| format!("write {}", path.display()))?;
    systemctl(&["daemon-reload"])?;
    systemctl(&["enable", UNIT])?;
    // Replace a running copy so it picks up the new config or binary.
    systemctl(&["restart", UNIT])?;
    Ok(Agent {
        definition: path.display().to_string(),
        log: format!("journalctl --user -u {UNIT}"),
    })
}

pub fn uninstall() -> Result<bool> {
    let path = unit_path()?;
    if installed_definition()?.is_none() {
        return Ok(false);
    }
    // Keep the unit while the service still runs, so uninstall can be retried.
    systemctl(&["disable", "--now", UNIT])?;
    fs::remove_file(&path).with_context(|| format!("remove {}", path.display()))?;
    systemctl(&["daemon-reload"])?;
    Ok(true)
}

/// The unit `install` wrote. A unit of the same name that is a link, such as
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

/// Whether a unit written by `install` runs this absolute config.
pub fn runs_config(unit: &str, config: &Path) -> bool {
    quote(config).is_ok_and(|config| {
        unit.lines().any(|line| {
            line.starts_with("ExecStart=") && line.ends_with(&format!(" run --config {config}"))
        })
    })
}

pub fn restart() -> Result<bool> {
    if installed_definition()?.is_none() {
        return Ok(false);
    }
    systemctl(&["restart", UNIT])?;
    Ok(true)
}

/// A `baredeck.service` that is not ours: a link into a configuration manager.
pub fn other_agent() -> Result<Option<String>> {
    let path = unit_path()?;
    Ok(fs::symlink_metadata(&path)
        .is_ok_and(|meta| meta.file_type().is_symlink())
        .then(|| path.display().to_string()))
}

/// The unit file. systemd reads `ExecStart` with its own quoting rules.
pub fn unit(program: &Path, config: &Path) -> Result<String> {
    Ok(format!(
        "# Written by baredeck service install; baredeck service uninstall removes it.
[Unit]
Description=baredeck: T3 Code on a Stream Deck

[Service]
ExecStart={program} run --config {config}
Restart=always
RestartSec=30

[Install]
WantedBy=default.target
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

    #[test]
    fn the_unit_runs_only_the_deck_it_was_installed_with() -> Result<()> {
        let program = Path::new("/home/me/.cargo/bin/baredeck");
        let deck = Path::new("/home/me/R&D \"decks\" 100% $HOME/deck.toml");
        let unit = unit(program, deck)?;
        assert!(unit.contains(
            "ExecStart=\"/home/me/.cargo/bin/baredeck\" run --config \"/home/me/R&D \\\"decks\\\" 100%% $$HOME/deck.toml\"\n"
        ));
        assert!(runs_config(&unit, deck));
        assert!(!runs_config(&unit, Path::new("/home/me/other.toml")));
        assert!(!runs_config(
            &unit,
            Path::new("/home/me/R&D \"decks\" 100% $HOME")
        ));
        Ok(())
    }
}
