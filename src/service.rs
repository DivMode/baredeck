//! Start BareDeck at login (ADR 0004 decision 7). The app makes its login item
//! match `start_at_login` whenever it loads deck.toml and whenever the
//! window's switch is flipped. The login item starts
//! `baredeck --hidden --config <deck>`: the deck and the icon, no window. It
//! starts BareDeck again 30 seconds after a crash, never after Quit
//! (decision 8).
//!
//! Each system has its own login item, behind the same plain functions:
//! a launchd agent on macOS, a systemd user unit on Linux, and a `Run` registry
//! value on Windows.

use std::{
    fs,
    path::{Component, Path, PathBuf},
};

use anyhow::{Context, Result};

#[cfg(target_os = "macos")]
mod launchd;
#[cfg(target_os = "linux")]
mod systemd;
#[cfg(windows)]
mod windows;

#[cfg(target_os = "macos")]
use launchd as platform;
#[cfg(all(target_os = "macos", test))]
pub use launchd::{LABEL, agent_plist};
#[cfg(target_os = "linux")]
use systemd as platform;
#[cfg(windows)]
use windows as platform;
#[cfg(windows)]
pub use windows::{Handle, leave_own_console, supervise, wide};

/// The login item, as `apply` left it.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum LoginItem {
    /// BareDeck does not start at login.
    Off,
    /// BareDeck starts this deck file at login.
    On,
    /// Something else starts BareDeck at login: BareDeck's login item for
    /// another deck file, or a login item BareDeck did not write (a
    /// Nix-managed agent, say). It is left as it is.
    Other(String),
}

/// Whether BareDeck should start at login: the deck file's `start_at_login`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StartAtLogin {
    On,
    Off,
}

/// What the login item there now starts: the app, or 0.3's `baredeck run`,
/// whose deck is stopped before its login item is rewritten or removed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Previous {
    App,
    Headless,
}

/// Installs, rewrites or removes BareDeck's login item so it matches
/// `wanted`, the deck file's `start_at_login`, for `program`. A login item
/// BareDeck wrote for this deck file in another form, such as 0.3's
/// `baredeck run`, is rewritten; 0.3's deck is stopped first, since it would
/// fight the app over the Stream Deck.
pub fn apply(program: &Path, config: &Path, wanted: StartAtLogin) -> Result<LoginItem> {
    // Absolute, not canonical: a relative token_file resolves beside
    // the config path as given, which may be a symlink.
    let config = std::path::absolute(config)
        .with_context(|| format!("find the config at {}", config.display()))?;
    let program = lasting_program(program);
    let installed = platform::installed_definition()?;
    if installed.is_none()
        && let Some(other) = platform::other_agent()?
    {
        return Ok(LoginItem::Other(other));
    }
    let desired = platform::definition(&program, &config)?;
    let previous = if installed.as_deref().is_some_and(platform::runs_headless) {
        Previous::Headless
    } else {
        Previous::App
    };
    let item = match plan(installed.as_deref(), &desired, &config, wanted) {
        Plan::Other => LoginItem::Other("its login item for another deck file".into()),
        Plan::Remove => {
            platform::uninstall(previous)?;
            LoginItem::Off
        }
        Plan::Write => {
            platform::install(&desired, previous)?;
            LoginItem::On
        }
        Plan::Keep if wanted == StartAtLogin::On => LoginItem::On,
        Plan::Keep => LoginItem::Off,
    };
    Ok(item)
}

/// Replaces BareDeck 0.3's login item for this deck file before the app
/// takes its lock: it starts `baredeck run`, which since an upgrade is this
/// binary and holds that lock. `baredeck service install` wrote that item
/// without `start_at_login`, so the item is the user's choice: `record` writes
/// `start_at_login = true` to the deck file first, or the app would remove the
/// item the next time it loads the file. Any other login item is left for the
/// app, which applies `start_at_login` whenever it loads the file.
pub fn replace_headless(
    program: &Path,
    config: &Path,
    record: impl FnOnce() -> Result<()>,
) -> Result<()> {
    let absolute = std::path::absolute(config)
        .with_context(|| format!("find the config at {}", config.display()))?;
    let Some(installed) = platform::installed_definition()? else {
        return Ok(());
    };
    if !platform::runs_headless(&installed) || !platform::runs_config(&installed, &absolute) {
        return Ok(());
    }
    if let Err(error) = record() {
        eprintln!(
            "Could not write start_at_login = true to {}: {error:#}",
            config.display()
        );
    }
    apply(program, config, StartAtLogin::On).map(drop)
}

/// The path the login item names for `program`. Homebrew installs each
/// version in `<prefix>/Cellar/<name>/<version>`, links `<prefix>/opt/<name>`
/// to the current one, and deletes the old version on `brew upgrade`; a login
/// item naming the Cellar would then start nothing. A program in the Cellar is
/// named by its `opt` path instead, when that path is the same file.
fn lasting_program(program: &Path) -> PathBuf {
    let parts: Vec<Component> = program.components().collect();
    for (index, part) in parts.iter().enumerate() {
        // Cellar, then the name, the version and at least one more part.
        if part.as_os_str() != "Cellar" || parts.len() < index + 4 {
            continue;
        }
        let mut opt: PathBuf = parts[..index].iter().collect();
        opt.push("opt");
        opt.push(parts[index + 1]);
        opt.extend(&parts[index + 3..]);
        if fs::canonicalize(&opt)
            .is_ok_and(|same| fs::canonicalize(program).is_ok_and(|program| program == same))
        {
            return opt;
        }
    }
    program.to_owned()
}

/// What `apply` does about BareDeck's own login item.
#[derive(Debug, PartialEq, Eq)]
enum Plan {
    Keep,
    Write,
    Remove,
    /// It starts another deck file.
    Other,
}

/// `installed` is BareDeck's login item, if there is one; `desired` is the
/// one it would write for `config`.
fn plan(installed: Option<&str>, desired: &str, config: &Path, wanted: StartAtLogin) -> Plan {
    match installed {
        Some(definition) if !platform::runs_config(definition, config) => Plan::Other,
        Some(_) if wanted == StartAtLogin::Off => Plan::Remove,
        Some(definition) if definition != desired => Plan::Write,
        Some(_) => Plan::Keep,
        None if wanted == StartAtLogin::On => Plan::Write,
        None => Plan::Keep,
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::symlink;

    use super::*;

    #[test]
    fn a_homebrew_program_is_named_by_its_opt_path_that_outlives_upgrades() -> Result<()> {
        let prefix = std::env::temp_dir().join(format!("baredeck-homebrew-{}", std::process::id()));
        if prefix.exists() {
            fs::remove_dir_all(&prefix)?;
        }
        let inside = Path::new("BareDeck.app/Contents/MacOS/baredeck");
        let version = |version: &str| prefix.join("Cellar/baredeck").join(version);
        for installed in ["0.4.1", "0.5.0"] {
            let program = version(installed).join(inside);
            fs::create_dir_all(program.parent().context("program has a directory")?)?;
            fs::write(&program, "")?;
        }
        let running = version("0.5.0").join(inside);
        let opt = prefix.join("opt/baredeck");

        // Before Homebrew links opt, the Cellar path is all there is.
        assert_eq!(lasting_program(&running), running);

        fs::create_dir_all(prefix.join("opt"))?;
        symlink("../Cellar/baredeck/0.5.0", &opt)?;
        assert_eq!(lasting_program(&running), opt.join(inside));

        // opt links another version: the running program stays as it is.
        let older = version("0.4.1").join(inside);
        assert_eq!(lasting_program(&older), older);

        // Any program outside a Cellar is unchanged.
        let elsewhere = prefix.join("bin/baredeck");
        assert_eq!(lasting_program(&elsewhere), elsewhere);
        Ok(())
    }
}
