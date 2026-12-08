//! The plugin's T3 Code token, as BareDeck's core handles it
//! (`src/t3/token.rs`): issued by T3 Code's own command line into
//! `token_file` when there is none, or when T3 Code rejects it. The SHA-256
//! of the token the plugin issued, and when, are kept in its global
//! settings, so a plugin started again does not issue another for the same
//! rejected token until a day after it was issued.
//! The token itself is written only to `token_file`.

use std::{
    fmt,
    fs::{self, DirBuilder, File, OpenOptions},
    io::{self, Read},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, anyhow, ensure};
use sha2::{Digest, Sha256};
use tokio::sync::mpsc::UnboundedSender;

/// T3 Code's own command line, which the desktop app installs (launcherPath
/// in T3 Code's apps/desktop/src/app/DesktopCliShim.ts).
pub fn t3_command() -> Result<PathBuf, String> {
    let home = std::env::home_dir().ok_or("the home directory is unknown")?;
    let name = if cfg!(windows) { "t3.cmd" } else { "t3" };
    Ok(home.join(".t3").join("bin").join(name))
}

/// T3 Code's runtime file, which it writes each time it starts, with the
/// address it serves on. The plugin only reads it.
pub fn server_runtime_file() -> Result<PathBuf, String> {
    let home = std::env::home_dir().ok_or("the home directory is unknown")?;
    Ok(home
        .join(".t3")
        .join("userdata")
        .join("server-runtime.json"))
}

/// Shown when T3 Code's command line is not installed yet.
pub const NO_T3: &str = "Open T3 Code once so BareDeck can connect.";

/// T3 Code's command line is not installed yet (`NO_T3`).
#[derive(Debug)]
pub struct NoT3;

impl fmt::Display for NoT3 {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(NO_T3)
    }
}

impl std::error::Error for NoT3 {}

/// The token file cannot be read, or is a link BareDeck will not replace.
#[derive(Debug)]
pub struct BadToken(anyhow::Error);

impl fmt::Display for BadToken {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0, formatter)
    }
}

impl std::error::Error for BadToken {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.0.source()
    }
}

/// T3 Code refused the token: HTTP 401 or 403 from its ticket endpoint.
#[derive(Debug)]
pub struct Rejected(pub u16);

impl fmt::Display for Rejected {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "websocket-ticket POST returned HTTP {}", self.0)
    }
}

impl std::error::Error for Rejected {}

/// The token's SHA-256, in lowercase hex: what the global settings keep.
pub fn digest(token: &str) -> String {
    Sha256::digest(token.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

pub fn read_token_file(token_file: &Path) -> Result<String> {
    let mut file = File::open(token_file).context("open the configured T3 Code token file")?;
    // On Windows the token lives in the user profile, which only its owner
    // (and administrators) can read by default.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let permissions = file
            .metadata()
            .context("read permissions of the open T3 Code token file")?
            .permissions();
        ensure!(
            permissions.mode() & 0o077 == 0,
            "T3 Code token file must be private to its owner (mode 0600)"
        );
    }
    let mut token = String::new();
    file.read_to_string(&mut token)
        .context("read the configured T3 Code token file")?;
    let token = token.trim();
    ensure!(
        !token.is_empty() && token.bytes().all(|byte| byte.is_ascii_graphic()),
        "invalid T3 Code token file"
    );
    Ok(token.to_owned())
}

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

/// A token the plugin issued: its SHA-256, and when, in seconds since the
/// Unix epoch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Issued {
    pub digest: String,
    pub at: u64,
}

/// How long a token the plugin issued is not replaced when T3 Code rejects
/// it: long enough that a plugin restarted over and over doesn't issue a
/// token each time, short enough that one T3 Code revoked or let expire is
/// replaced the next day.
pub const NOT_REPLACED_FOR: u64 = 24 * 60 * 60;

/// Seconds since the Unix epoch.
pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

/// The T3 Code connection's tokens: it issues one when the token file is
/// missing, and one replacement for a token T3 Code rejects. A token it
/// issued that is rejected too is reported, not replaced, until the token
/// file changes or `NOT_REPLACED_FOR` has passed since it was issued.
pub struct Tokens {
    /// T3 Code's command line, `t3_command()` outside tests.
    t3: Result<PathBuf, String>,
    /// The token the plugin issued last: from the global settings, then
    /// each one it issues.
    issued: Option<Issued>,
    /// Told each token issued, to keep in the global settings.
    keep: UnboundedSender<Issued>,
}

impl Tokens {
    pub fn new(
        t3: Result<PathBuf, String>,
        issued: Option<Issued>,
        keep: UnboundedSender<Issued>,
    ) -> Self {
        Self { t3, issued, keep }
    }

    /// Whether `token` is the one the plugin issued, recently enough not to
    /// be replaced.
    fn kept(&self, token: &str) -> bool {
        self.issued.as_ref().is_some_and(|issued| {
            issued.digest == digest(token) && now().saturating_sub(issued.at) < NOT_REPLACED_FOR
        })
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
            Err(error) => return Err(anyhow::Error::new(BadToken(error))),
        };
        match request(&token) {
            Err(error) if error.downcast_ref::<Rejected>().is_some() => {
                if self.kept(&token) {
                    return Err(error.context(format!(
                        "T3 Code rejected the token this plugin issued into {}. Delete that \
                         file to issue another now; otherwise one is issued a day after it",
                        token_file.display()
                    )));
                }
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
            return Err(anyhow::Error::new(BadToken(anyhow!(
                "T3 Code rejected the token, and {} is a link, so BareDeck leaves it to what manages it",
                token_file.display()
            ))));
        }
        let t3 = self.t3.as_ref().map_err(|error| anyhow!("{error}"))?;
        issue_token(t3, token_file)?;
        let token =
            read_token_file(token_file).map_err(|error| anyhow::Error::new(BadToken(error)))?;
        let issued = Issued {
            digest: digest(&token),
            at: now(),
        };
        self.issued = Some(issued.clone());
        #[expect(
            clippy::let_underscore_must_use,
            reason = "the send fails only once the plugin is stopping, when nothing is kept"
        )]
        let _ = self.keep.send(issued);
        Ok(token)
    }
}

/// Asks T3 Code for a token and writes it to `token`, mode 0600. The token
/// goes from t3's standard output straight into the file: it is never passed
/// as an argument, shown or logged.
pub fn issue_token(t3: &Path, token: &Path) -> Result<()> {
    if !t3.is_file() {
        return Err(anyhow::Error::new(NoT3));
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
        let directory = std::env::temp_dir().join(format!(
            "baredeck-t3code-token-{name}-{}",
            std::process::id()
        ));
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

    #[cfg(unix)]
    #[test]
    fn token_reader_rejects_a_publicly_readable_file() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let directory = scratch("bearer")?;
        let path = directory.join("token");
        fs::write(&path, "synthetic-token\n")?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644))?;
        let public = read_token_file(&path);
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
        let private = read_token_file(&path);
        fs::remove_file(&path)?;
        let error = public.expect_err("publicly readable token file was accepted");
        assert!(error.to_string().contains("0600"));
        assert_eq!(private?, "synthetic-token");
        Ok(())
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
        // The plugin's own reader accepts it.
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
