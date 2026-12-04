//! First run: sign in to T3 Code and write a starting deck.toml.

use std::{
    fs::{self, DirBuilder, File, OpenOptions},
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use anyhow::{Context, Result, bail, ensure};
use toml_edit::DocumentMut;

use crate::deck::{self, DeckFile};

/// The layout every new deck starts from, the same file the README points to.
const EXAMPLE: &str = include_str!("../../examples/t3-deck.toml");
/// The token file a new deck names, beside deck.toml.
pub const TOKEN_FILE: &str = "token";

/// T3 Code's own command line, which the desktop app installs (launcherPath
/// in T3 Code's apps/desktop/src/app/DesktopCliShim.ts).
pub fn t3_command() -> Result<PathBuf> {
    let home = std::env::home_dir().context("the home directory is unknown")?;
    let name = if cfg!(windows) { "t3.cmd" } else { "t3" };
    Ok(home.join(".t3").join("bin").join(name))
}

/// Shown when T3 Code's command line is not installed yet.
pub const NO_T3: &str = "Open T3 Code once, then try again.";

/// Asks T3 Code for a token and writes it to `token`, mode 0600. The token
/// goes from t3's standard output straight into the file: it is never held in
/// Studio's memory, shown, logged or passed as an argument.
pub fn issue_token(t3: &Path, token: &Path) -> Result<()> {
    if !t3.is_file() {
        bail!(NO_T3);
    }
    let directory = token.parent().context("token path has no directory")?;
    let mut builder = DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder
        .create(directory)
        .with_context(|| format!("create {}", directory.display()))?;
    let name = token.file_name().context("token path has no file name")?;
    let mut partial = name.to_owned();
    partial.push(".new");
    let partial = token.with_file_name(partial);
    let result = write_token(t3, &partial).and_then(|()| {
        fs::rename(&partial, token).with_context(|| format!("write {}", token.display()))
    });
    if result.is_err() {
        let _ = fs::remove_file(&partial);
    }
    result
}

fn write_token(t3: &Path, partial: &Path) -> Result<()> {
    let mut options = OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let file = options
        .open(partial)
        .with_context(|| format!("create {}", partial.display()))?;
    // A leftover file from an earlier attempt keeps its old mode; reset it.
    // On Windows the user profile is private to its owner already.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(0o600))
            .context("make the token file private")?;
    }
    let mut command = Command::new(t3);
    // t3.cmd is a console script: without this, Windows opens a console window.
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(&mut command, 0x0800_0000);
    let status = command
        .args([
            "auth",
            "session",
            "issue",
            "--label",
            "baredeck",
            "--ttl",
            "365d",
            "--scope",
            "orchestration:read",
            "--scope",
            "orchestration:operate",
            "--token-only",
        ])
        .stdin(Stdio::null())
        .stdout(file)
        .stderr(Stdio::null())
        .status()
        .context("run T3 Code's t3 command")?;
    ensure!(
        status.success(),
        "T3 Code did not issue a token ({status}). Is T3 Code running?"
    );
    ensure!(
        File::open(partial)?.metadata()?.len() > 0,
        "T3 Code issued an empty token"
    );
    Ok(())
}

/// Writes a new deck.toml with the example layout, its comments, and the
/// token file beside it.
pub fn write_default_config(path: &Path, start_at_login: bool) -> Result<DeckFile> {
    ensure!(!path.exists(), "{} already exists", path.display());
    let mut document: DocumentMut = EXAMPLE.parse().context("parse the example deck")?;
    let token_file = document["token_file"]
        .as_value_mut()
        .context("the example deck has no token_file")?;
    let decor = token_file.decor().clone();
    *token_file = TOKEN_FILE.into();
    *token_file.decor_mut() = decor;
    if start_at_login {
        document["start_at_login"] = toml_edit::value(true);
    }
    deck::write_atomically(path, &document.to_string())?;
    DeckFile::load(path)
}

#[cfg(test)]
mod tests {
    use baredeck::config::Config;

    use super::*;

    fn scratch(name: &str) -> Result<PathBuf> {
        let directory =
            std::env::temp_dir().join(format!("baredeck-studio-{name}-{}", std::process::id()));
        if directory.exists() {
            fs::remove_dir_all(&directory)?;
        }
        fs::create_dir_all(&directory)?;
        Ok(directory)
    }

    /// A stand-in for T3 Code's `t3` that prints a fake token.
    #[cfg(unix)]
    fn fake_t3(directory: &Path) -> Result<PathBuf> {
        use std::os::unix::fs::PermissionsExt;
        let t3 = directory.join("t3");
        fs::write(&t3, "#!/bin/sh\nprintf 'fake-token-for-tests\\n'\n")?;
        fs::set_permissions(&t3, fs::Permissions::from_mode(0o755))?;
        Ok(t3)
    }

    /// A stand-in for T3 Code's `t3.cmd` that prints a fake token.
    #[cfg(windows)]
    fn fake_t3(directory: &Path) -> Result<PathBuf> {
        let t3 = directory.join("t3.cmd");
        fs::write(&t3, "@echo fake-token-for-tests\r\n")?;
        Ok(t3)
    }

    #[test]
    fn issued_token_is_private_to_its_owner() -> Result<()> {
        let directory = scratch("token")?;
        let t3 = fake_t3(&directory)?;
        let token = directory.join("deck/token");
        issue_token(&t3, &token)?;

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(fs::metadata(&token)?.permissions().mode() & 0o777, 0o600);
            assert_eq!(
                fs::metadata(directory.join("deck"))?.permissions().mode() & 0o777,
                0o700
            );
        }
        assert!(!directory.join("deck/token.new").exists());
        // The daemon's own reader accepts it.
        assert_eq!(
            baredeck::t3::read_token_file(&token)?,
            "fake-token-for-tests"
        );
        Ok(())
    }

    #[test]
    fn a_missing_t3_asks_to_open_t3_code_and_writes_nothing() -> Result<()> {
        let directory = scratch("no-t3")?;
        let token = directory.join("token");
        let error = issue_token(&directory.join("t3"), &token).unwrap_err();
        assert_eq!(error.to_string(), NO_T3);
        assert!(!token.exists());
        Ok(())
    }

    #[test]
    fn default_config_loads_and_keeps_the_example_comments() -> Result<()> {
        let directory = scratch("default")?;
        let path = directory.join("deck.toml");
        write_default_config(&path, true)?;
        let text = fs::read_to_string(&path)?;
        assert!(text.contains("# Five keys per row, left to right."));
        let config = Config::load(&path)?;
        assert_eq!(config.token_file, directory.join(TOKEN_FILE));
        assert!(config.start_at_login);
        Ok(())
    }
}
