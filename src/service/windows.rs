//! Windows: a value under the user's `Run` registry key starts
//! `baredeck --hidden --config <deck> --keep-alive` at login. That process is
//! a small supervisor: it runs the app hidden as a child, starts it again 30
//! seconds after it fails, and appends the child's output to a log. The app's
//! Quit exits 0, which ends the supervisor too.

use std::{
    env,
    ffi::OsStr,
    fs::{self, OpenOptions},
    io,
    os::windows::{ffi::OsStrExt, process::CommandExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    ptr, thread,
    time::Duration,
};

use anyhow::{Context, Result, bail};
use windows_sys::Win32::{
    Foundation::{CloseHandle, ERROR_FILE_NOT_FOUND, HANDLE, WAIT_ABANDONED, WAIT_OBJECT_0},
    Storage::FileSystem::SYNCHRONIZE,
    System::{
        Console::{FreeConsole, GetConsoleProcessList},
        Registry::{
            HKEY_CURRENT_USER, REG_SZ, RRF_RT_REG_SZ, RegDeleteKeyValueW, RegGetValueW,
            RegSetKeyValueW,
        },
        Threading::{
            CREATE_NO_WINDOW, EVENT_MODIFY_STATE, OpenEventW, OpenMutexW, ReleaseMutex, SetEvent,
            WaitForSingleObject,
        },
    },
};

use super::Previous;

const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const VALUE: &str = "baredeck";
/// Held by 0.3's running supervisor; it is gone once that has exited.
const RUNNING: &str = r"Local\io.github.divmode.baredeck.running";
/// Set to ask 0.3's supervisor to stop its deck and exit.
const STOP: &str = r"Local\io.github.divmode.baredeck.stop";
const RESTART_DELAY: Duration = Duration::from_secs(30);
const STOP_TIMEOUT_MS: u32 = 10_000;

/// The `Run` value for an absolute `config`.
pub fn definition(program: &Path, config: &Path) -> Result<String> {
    command_line(program, config)
}

/// Writes the `Run` value; Windows runs it at the next login.
/// `Previous::Headless` says the value there now starts 0.3's `baredeck run`,
/// whose supervisor is stopped first.
#[expect(
    unsafe_code,
    reason = "the registry is reached only through its Win32 API"
)]
pub fn install(command: &str, previous: Previous) -> Result<()> {
    if previous == Previous::Headless {
        stop()?;
    }
    // SAFETY: the key and value names are NUL-terminated UTF-16 buffers, and
    // the data is the command's NUL-terminated UTF-16 buffer whose byte length
    // is passed with it; all live until the call returns.
    let status = unsafe {
        RegSetKeyValueW(
            HKEY_CURRENT_USER,
            wide(RUN_KEY).as_ptr(),
            wide(VALUE).as_ptr(),
            REG_SZ,
            wide(command).as_ptr().cast(),
            u32::try_from((command.encode_utf16().count() + 1) * 2)?,
        )
    };
    if status != 0 {
        return Err(io::Error::from_raw_os_error(status as i32))
            .context("write the BareDeck login item to the registry");
    }
    Ok(())
}

/// Removes the `Run` value. A running supervisor is stopped only when it is
/// 0.3's: the app's own supervisor is this process's parent.
#[expect(
    unsafe_code,
    reason = "the registry is reached only through its Win32 API"
)]
pub fn uninstall(previous: Previous) -> Result<()> {
    if previous == Previous::Headless {
        stop()?;
    }
    // SAFETY: both names are NUL-terminated UTF-16 buffers that live until
    // the call returns.
    let status = unsafe {
        RegDeleteKeyValueW(
            HKEY_CURRENT_USER,
            wide(RUN_KEY).as_ptr(),
            wide(VALUE).as_ptr(),
        )
    };
    if status != 0 && status != ERROR_FILE_NOT_FOUND {
        return Err(io::Error::from_raw_os_error(status as i32))
            .context("remove the BareDeck login item from the registry");
    }
    Ok(())
}

/// The command line in our `Run` value.
#[expect(
    unsafe_code,
    reason = "the registry is reached only through its Win32 API"
)]
pub fn installed_definition() -> Result<Option<String>> {
    let mut size = 0u32;
    let key = wide(RUN_KEY);
    let value = wide(VALUE);
    // SAFETY: `key` and `value` are NUL-terminated UTF-16 buffers that outlive
    // the call; with a null data pointer it writes only the size to `size`.
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            key.as_ptr(),
            value.as_ptr(),
            RRF_RT_REG_SZ,
            ptr::null_mut(),
            ptr::null_mut(),
            &mut size,
        )
    };
    if status == ERROR_FILE_NOT_FOUND {
        return Ok(None);
    }
    if status != 0 {
        return Err(io::Error::from_raw_os_error(status as i32))
            .context("read the BareDeck login item from the registry");
    }
    let mut buffer = vec![0u16; (size as usize).div_ceil(2)];
    // SAFETY: `buffer` holds at least `size` bytes, the size passed in, and
    // the call writes no more than that; the names outlive the call.
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            key.as_ptr(),
            value.as_ptr(),
            RRF_RT_REG_SZ,
            ptr::null_mut(),
            buffer.as_mut_ptr().cast(),
            &mut size,
        )
    };
    if status != 0 {
        return Err(io::Error::from_raw_os_error(status as i32))
            .context("read the BareDeck login item from the registry");
    }
    let length = buffer
        .iter()
        .position(|&unit| unit == 0)
        .unwrap_or(buffer.len());
    Ok(Some(String::from_utf16_lossy(&buffer[..length])))
}

/// Whether a `Run` value BareDeck wrote, in this form or 0.3's, runs this
/// absolute config. Windows paths ignore case, so `c:\deck.toml` is
/// `C:\deck.toml`.
pub fn runs_config(command: &str, config: &Path) -> bool {
    parse_command_line(command).is_some_and(|parsed| {
        config
            .to_str()
            .is_some_and(|config| parsed.config.to_lowercase() == config.to_lowercase())
    })
}

/// Whether a `Run` value starts 0.3's `baredeck run` rather than the app.
pub fn runs_headless(command: &str) -> bool {
    parse_command_line(command).is_some_and(|parsed| parsed.headless)
}

/// Windows has no other login item that starts BareDeck.
pub fn other_agent() -> Result<Option<String>> {
    Ok(None)
}

/// `"<program>" --hidden --config "<config>" --keep-alive`. Windows paths
/// cannot contain `"`, so quoting each path is enough.
fn command_line(program: &Path, config: &Path) -> Result<String> {
    for path in [program, config] {
        if path.to_str().is_none() {
            bail!("{} is not valid Unicode", path.display());
        }
    }
    Ok(format!(
        "\"{}\" --hidden --config \"{}\" --keep-alive",
        program.display(),
        config.display()
    ))
}

#[derive(Debug, PartialEq, Eq)]
struct Parsed<'a> {
    program: &'a str,
    config: &'a str,
    /// 0.3's `"<program>" run --config "<config>" --keep-alive`.
    headless: bool,
}

fn parse_command_line(command: &str) -> Option<Parsed<'_>> {
    let rest = command.strip_prefix('"')?;
    let (program, rest) = rest.split_once('"')?;
    let (headless, rest) = match rest.strip_prefix(" run --config \"") {
        Some(rest) => (true, rest),
        None => (false, rest.strip_prefix(" --hidden --config \"")?),
    };
    let config = rest.strip_suffix("\" --keep-alive")?;
    Some(Parsed {
        program,
        config,
        headless,
    })
}

fn log_path() -> Result<PathBuf> {
    let local = env::var_os("LOCALAPPDATA").context("LOCALAPPDATA is not set")?;
    Ok(PathBuf::from(local).join("baredeck").join("baredeck.log"))
}

/// Asks 0.3's running supervisor to stop and waits until it has.
#[expect(
    unsafe_code,
    reason = "0.3's supervisor is reached only through Win32 named objects"
)]
fn stop() -> Result<()> {
    // SAFETY: the name is a NUL-terminated UTF-16 buffer that outlives the call.
    let running = Handle(unsafe { OpenMutexW(SYNCHRONIZE, 0, wide(RUNNING).as_ptr()) });
    if running.0.is_null() {
        return Ok(());
    }
    // The supervisor creates the event before the mutex, so it exists.
    // SAFETY: the name is a NUL-terminated UTF-16 buffer that outlives the call.
    let event = Handle(unsafe { OpenEventW(EVENT_MODIFY_STATE, 0, wide(STOP).as_ptr()) });
    // SAFETY: `event` is an open handle with EVENT_MODIFY_STATE access.
    if event.0.is_null() || unsafe { SetEvent(event.0) } == 0 {
        return Err(io::Error::last_os_error()).context("ask BareDeck 0.3 to stop");
    }
    // SAFETY: `running` is an open handle with SYNCHRONIZE access.
    match unsafe { WaitForSingleObject(running.0, STOP_TIMEOUT_MS) } {
        WAIT_OBJECT_0 | WAIT_ABANDONED => {
            // SAFETY: the wait above gave this thread ownership of the mutex.
            unsafe { ReleaseMutex(running.0) };
            Ok(())
        }
        _ => bail!("BareDeck 0.3 is still running after it was asked to stop; try again"),
    }
}

/// `--hidden --keep-alive`: runs `--hidden --config <config>` as a child,
/// starting it again 30 seconds after it fails. A child that exits 0 was quit,
/// or found BareDeck already running, so the supervisor ends too.
pub fn supervise(config: &Path) -> Result<()> {
    leave_own_console();
    let program = env::current_exe().context("find the BareDeck executable")?;
    let log = log_path()?;
    loop {
        // Like launchd and systemd, keep trying: a failed start (the binary
        // being replaced, the log locked) is retried after the delay.
        match run_once(&program, config, &log) {
            Ok(true) => return Ok(()),
            Ok(false) => {}
            Err(error) => append_to_log(&log, &format!("BareDeck: {error:#}\n")),
        }
        thread::sleep(RESTART_DELAY);
    }
}

/// Runs the app hidden until it exits. True when it exited 0.
fn run_once(program: &Path, config: &Path, log: &Path) -> Result<bool> {
    fs::create_dir_all(log.parent().context("log path")?)
        .with_context(|| format!("create {}", log.display()))?;
    let output = OpenOptions::new()
        .create(true)
        .append(true)
        .open(log)
        .with_context(|| format!("open {}", log.display()))?;
    let status = Command::new(program)
        .args([
            OsStr::new("--hidden"),
            OsStr::new("--config"),
            config.as_os_str(),
        ])
        .stdin(Stdio::null())
        .stdout(output.try_clone()?)
        .stderr(output)
        .creation_flags(CREATE_NO_WINDOW)
        .status()
        .with_context(|| format!("run {}", program.display()))?;
    Ok(status.success())
}

fn append_to_log(log: &Path, line: &str) {
    use std::io::Write;
    #[expect(
        clippy::let_underscore_must_use,
        reason = "the open below fails too then, and this log is where failures would go"
    )]
    let _ = fs::create_dir_all(log.parent().unwrap_or(log));
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(log) {
        #[expect(
            clippy::let_underscore_must_use,
            reason = "a line this log cannot take has nowhere else to go"
        )]
        let _ = file.write_all(line.as_bytes());
    }
}

/// A console program started at login or from Explorer gets a console window
/// of its own. Leave it, so no window stays open; a terminal's console has
/// other processes.
#[expect(
    unsafe_code,
    reason = "the console is reached only through its Win32 API"
)]
pub fn leave_own_console() {
    let mut processes = [0u32; 2];
    // SAFETY: `processes` has room for the 2 process ids the call is told of.
    let count = unsafe { GetConsoleProcessList(processes.as_mut_ptr(), 2) };
    if count == 1 {
        // SAFETY: a plain call with no pointers.
        unsafe { FreeConsole() };
    }
}

pub fn wide(text: &str) -> Vec<u16> {
    OsStr::new(text).encode_wide().chain(Some(0)).collect()
}

/// A kernel handle, closed when dropped.
pub struct Handle(pub HANDLE);

impl Drop for Handle {
    #[expect(
        unsafe_code,
        reason = "a kernel handle is closed only through its Win32 API"
    )]
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: the handle is open and owned by this value, which drops once.
            unsafe { CloseHandle(self.0) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::{Plan, StartAtLogin, plan};

    #[test]
    fn the_login_item_runs_only_the_deck_it_was_installed_with() -> Result<()> {
        let program = Path::new(r"C:\Users\me\.cargo\bin\baredeck.exe");
        let deck = Path::new(r"C:\Users\me\R&D decks\deck.toml");
        let command = command_line(program, deck)?;
        assert_eq!(
            command,
            r#""C:\Users\me\.cargo\bin\baredeck.exe" --hidden --config "C:\Users\me\R&D decks\deck.toml" --keep-alive"#
        );
        assert!(runs_config(&command, deck));
        assert!(runs_config(
            &command,
            Path::new(r"c:\users\ME\r&d decks\deck.toml")
        ));
        let unicode = command_line(program, Path::new(r"C:\Users\Ünal\deck.toml"))?;
        assert!(runs_config(&unicode, Path::new(r"c:\users\ünal\deck.toml")));
        assert!(!runs_config(
            &command,
            Path::new(r"C:\Users\me\R&D decks\other.toml")
        ));
        assert!(!runs_config(&command, Path::new(r"C:\Users\me\R&D decks")));
        assert_eq!(
            parse_command_line(&command),
            Some(Parsed {
                program: r"C:\Users\me\.cargo\bin\baredeck.exe",
                config: r"C:\Users\me\R&D decks\deck.toml",
                headless: false,
            })
        );
        Ok(())
    }

    #[test]
    fn the_0_3_login_item_is_rewritten_to_start_the_app_and_stopped_first() -> Result<()> {
        let deck = Path::new(r"C:\Users\me\deck.toml");
        let old = r#""C:\Users\me\.cargo\bin\baredeck.exe" run --config "C:\Users\me\deck.toml" --keep-alive"#;
        let command = command_line(Path::new(r"C:\Users\me\.cargo\bin\baredeck.exe"), deck)?;
        assert!(runs_headless(old));
        assert!(!runs_headless(&command));
        assert_eq!(
            plan(Some(old), &command, deck, StartAtLogin::On),
            Plan::Write
        );
        assert_eq!(
            plan(Some(old), &command, deck, StartAtLogin::Off),
            Plan::Remove
        );
        assert_eq!(
            plan(Some(&command), &command, deck, StartAtLogin::On),
            Plan::Keep
        );
        Ok(())
    }
}
