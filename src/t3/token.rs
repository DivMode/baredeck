//! BareDeck's T3 Code token: issued by T3 Code's own command line into the
//! deck's `token_file` when there is none, or when T3 Code rejects it; and
//! where T3 Code keeps its command line and its runtime file.

use std::{
    fmt,
    fs::{self, DirBuilder, File, OpenOptions},
    io,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use anyhow::{Context, Result, anyhow, bail, ensure};

use super::read_token_file;

/// T3 Code's own command line, which the desktop app installs (launcherPath
/// in T3 Code's apps/desktop/src/app/DesktopCliShim.ts).
pub fn t3_command() -> Result<PathBuf> {
    let home = std::env::home_dir().context("the home directory is unknown")?;
    let name = if cfg!(windows) { "t3.cmd" } else { "t3" };
    Ok(home.join(".t3").join("bin").join(name))
}

/// T3 Code's runtime file, which it writes each time it starts, with the
/// address it serves on. BareDeck only reads it.
pub fn server_runtime_file() -> Result<PathBuf> {
    let home = std::env::home_dir().context("the home directory is unknown")?;
    Ok(home
        .join(".t3")
        .join("userdata")
        .join("server-runtime.json"))
}

/// Shown when T3 Code's command line is not installed yet.
pub const NO_T3: &str = "Open T3 Code once so BareDeck can connect.";

/// T3 Code refused the token: HTTP 401 or 403 from its ticket endpoint.
#[derive(Debug)]
pub struct Rejected(pub u16);

impl fmt::Display for Rejected {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "websocket-ticket POST returned HTTP {}", self.0)
    }
}

impl std::error::Error for Rejected {}

/// Whether `error`, from reading `token_file`, says there is no token file
/// at all. A dangling link, a file that can't be opened or one that isn't
/// private is not missing, and is never replaced.
pub fn missing(error: &anyhow::Error, token_file: &Path) -> bool {
    error
        .root_cause()
        .downcast_ref::<io::Error>()
        .is_some_and(|error| error.kind() == io::ErrorKind::NotFound)
        && matches!(token_file.symlink_metadata(), Err(error) if error.kind() == io::ErrorKind::NotFound)
}

/// The T3 Code connection's tokens: it issues one when the token file is
/// missing, and one replacement for a token T3 Code rejects. A token it
/// issued that is rejected too is reported, not replaced, until the token
/// file changes.
pub struct Tokens {
    /// T3 Code's command line, `t3_command()` outside tests.
    t3: Result<PathBuf>,
    /// The token BareDeck issued last, which is not replaced again.
    issued: Option<String>,
}

impl Tokens {
    pub fn new(t3: Result<PathBuf>) -> Self {
        Self { t3, issued: None }
    }

    /// A WebSocket ticket from `request`, which T3 Code answers with
    /// `Rejected` for a token it refuses.
    pub fn ticket(
        &mut self,
        token_file: &Path,
        request: impl Fn(&str) -> Result<String>,
    ) -> Result<String> {
        let token = match read_token_file(token_file) {
            Ok(token) => token,
            Err(error) if missing(&error, token_file) => self.issue(token_file)?,
            Err(error) => return Err(error),
        };
        match request(&token) {
            Err(error)
                if error.downcast_ref::<Rejected>().is_some()
                    && self.issued.as_ref() != Some(&token) =>
            {
                let token = self.issue(token_file)?;
                request(&token)
            }
            result => result,
        }
    }

    fn issue(&mut self, token_file: &Path) -> Result<String> {
        // A link is managed elsewhere (a secrets manager, say): replacing it
        // with a plain file would cut it off from what writes it.
        if token_file
            .symlink_metadata()
            .is_ok_and(|metadata| metadata.file_type().is_symlink())
        {
            bail!(
                "T3 Code rejected the token, and {} is a link, so BareDeck leaves it to what manages it",
                token_file.display()
            );
        }
        let t3 = self.t3.as_ref().map_err(|error| anyhow!("{error:#}"))?;
        issue_token(t3, token_file)?;
        let token = read_token_file(token_file)?;
        self.issued = Some(token.clone());
        Ok(token)
    }
}

/// Asks T3 Code for a token and writes it to `token`, mode 0600. The token
/// goes from t3's standard output straight into the file: it is never passed
/// as an argument, shown or logged.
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
        #[expect(
            clippy::let_underscore_must_use,
            reason = "best-effort cleanup: the issue's own error is the one returned"
        )]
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
            "BareDeck",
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

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> Result<PathBuf> {
        let directory =
            std::env::temp_dir().join(format!("baredeck-token-{name}-{}", std::process::id()));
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
        assert_eq!(read_token_file(&token)?, "fake-token-for-tests");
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
}
