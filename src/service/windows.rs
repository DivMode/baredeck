//! Windows: a value under the user's `Run` registry key starts
//! `baredeck run --config <deck> --keep-alive` at login. That process is a
//! small supervisor: it runs the deck as a child, starts it again 30 seconds
//! after it exits, and appends the child's output to a log. Stopping it is a
//! named event the supervisor waits on, so nothing searches for processes.

use std::{
    env,
    ffi::OsStr,
    fs::{self, OpenOptions},
    io,
    os::windows::{ffi::OsStrExt, io::AsRawHandle, process::CommandExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    ptr,
};

use anyhow::{Context, Result, bail};
use windows_sys::Win32::{
    Foundation::{
        CloseHandle, ERROR_ALREADY_EXISTS, ERROR_FILE_NOT_FOUND, GetLastError, HANDLE,
        WAIT_ABANDONED, WAIT_OBJECT_0,
    },
    Storage::FileSystem::SYNCHRONIZE,
    System::{
        Console::{FreeConsole, GetConsoleProcessList},
        Registry::{
            HKEY_CURRENT_USER, REG_SZ, RRF_RT_REG_SZ, RegDeleteKeyValueW, RegGetValueW,
            RegSetKeyValueW,
        },
        Threading::{
            CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW, CreateEventW, CreateMutexW,
            DETACHED_PROCESS, EVENT_MODIFY_STATE, INFINITE, OpenEventW, OpenMutexW, ReleaseMutex,
            ResetEvent, SetEvent, WaitForMultipleObjects, WaitForSingleObject,
        },
    },
};

use super::Agent;

const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const VALUE: &str = "baredeck";
/// Held by the running supervisor; it is gone once the supervisor has exited.
const RUNNING: &str = r"Local\io.github.divmode.baredeck.running";
/// Set to ask the supervisor to stop its deck and exit.
const STOP: &str = r"Local\io.github.divmode.baredeck.stop";
const RESTART_DELAY_MS: u32 = 30_000;
const STOP_TIMEOUT_MS: u32 = 10_000;

/// Writes the `Run` value for an absolute, loadable `config` and starts it now.
pub fn install(program: &Path, config: &Path) -> Result<Agent> {
    let command = command_line(program, config)?;
    let status = unsafe {
        RegSetKeyValueW(
            HKEY_CURRENT_USER,
            wide(RUN_KEY).as_ptr(),
            wide(VALUE).as_ptr(),
            REG_SZ,
            wide(&command).as_ptr().cast(),
            u32::try_from((command.encode_utf16().count() + 1) * 2)?,
        )
    };
    if status != 0 {
        return Err(io::Error::from_raw_os_error(status as i32))
            .context("write the baredeck login item to the registry");
    }
    // Replace a running copy so it picks up the new config or binary.
    stop()?;
    start(program, config)?;
    Ok(Agent {
        definition: format!(r"HKEY_CURRENT_USER\{RUN_KEY}\{VALUE}"),
        log: log_path()?.display().to_string(),
    })
}

pub fn uninstall() -> Result<bool> {
    let installed = installed_definition()?.is_some();
    if installed {
        let status = unsafe {
            RegDeleteKeyValueW(
                HKEY_CURRENT_USER,
                wide(RUN_KEY).as_ptr(),
                wide(VALUE).as_ptr(),
            )
        };
        if status != 0 && status != ERROR_FILE_NOT_FOUND {
            return Err(io::Error::from_raw_os_error(status as i32))
                .context("remove the baredeck login item from the registry");
        }
    }
    Ok(stop()? || installed)
}

/// The command line in our `Run` value.
pub fn installed_definition() -> Result<Option<String>> {
    let mut size = 0u32;
    let key = wide(RUN_KEY);
    let value = wide(VALUE);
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
            .context("read the baredeck login item from the registry");
    }
    let mut buffer = vec![0u16; (size as usize).div_ceil(2)];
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
            .context("read the baredeck login item from the registry");
    }
    let length = buffer
        .iter()
        .position(|&unit| unit == 0)
        .unwrap_or(buffer.len());
    Ok(Some(String::from_utf16_lossy(&buffer[..length])))
}

/// Whether a `Run` value written by `install` runs this absolute config.
/// Windows paths ignore case, so `c:\deck.toml` is `C:\deck.toml`.
pub fn runs_config(command: &str, config: &Path) -> bool {
    parse_command_line(command).is_some_and(|(_, installed)| {
        config
            .to_str()
            .is_some_and(|config| installed.to_lowercase() == config.to_lowercase())
    })
}

pub fn restart() -> Result<bool> {
    let Some(command) = installed_definition()? else {
        return Ok(false);
    };
    let (program, config) = parse_command_line(&command)
        .with_context(|| format!("the baredeck login item is not one install wrote: {command}"))?;
    stop()?;
    start(Path::new(program), Path::new(config))?;
    Ok(true)
}

/// Windows has no other login item that starts baredeck.
pub fn other_agent() -> Result<Option<String>> {
    Ok(None)
}

/// `"<program>" run --config "<config>" --keep-alive`. Windows paths cannot
/// contain `"`, so quoting each path is enough.
fn command_line(program: &Path, config: &Path) -> Result<String> {
    for path in [program, config] {
        if path.to_str().is_none() {
            bail!("{} is not valid Unicode", path.display());
        }
    }
    Ok(format!(
        "\"{}\" run --config \"{}\" --keep-alive",
        program.display(),
        config.display()
    ))
}

fn parse_command_line(command: &str) -> Option<(&str, &str)> {
    let rest = command.strip_prefix('"')?;
    let (program, rest) = rest.split_once("\" run --config \"")?;
    let config = rest.strip_suffix("\" --keep-alive")?;
    Some((program, config))
}

fn log_path() -> Result<PathBuf> {
    let local = env::var_os("LOCALAPPDATA").context("LOCALAPPDATA is not set")?;
    Ok(PathBuf::from(local).join("baredeck").join("baredeck.log"))
}

/// Starts the supervisor with no console window, apart from this process.
fn start(program: &Path, config: &Path) -> Result<()> {
    Command::new(program)
        .args([
            OsStr::new("run"),
            OsStr::new("--config"),
            config.as_os_str(),
        ])
        .arg("--keep-alive")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP)
        .spawn()
        .with_context(|| format!("start {}", program.display()))?;
    Ok(())
}

/// Asks a running supervisor to stop and waits until it has. False when none
/// was running.
fn stop() -> Result<bool> {
    let running = Handle(unsafe { OpenMutexW(SYNCHRONIZE, 0, wide(RUNNING).as_ptr()) });
    if running.0.is_null() {
        return Ok(false);
    }
    // The supervisor creates the event before the mutex, so it exists.
    let event = Handle(unsafe { OpenEventW(EVENT_MODIFY_STATE, 0, wide(STOP).as_ptr()) });
    if event.0.is_null() || unsafe { SetEvent(event.0) } == 0 {
        return Err(io::Error::last_os_error()).context("ask baredeck to stop");
    }
    match unsafe { WaitForSingleObject(running.0, STOP_TIMEOUT_MS) } {
        WAIT_OBJECT_0 | WAIT_ABANDONED => {
            unsafe { ReleaseMutex(running.0) };
            Ok(true)
        }
        _ => bail!("baredeck is still running after it was asked to stop; try again"),
    }
}

/// `run --keep-alive`: runs `run --config <config>` as a child until asked to
/// stop, starting it again 30 seconds after it exits.
pub fn supervise(config: &Path) -> Result<()> {
    leave_own_console();
    // Create the stop event before the mutex: `stop` finds the mutex first.
    let stop_event = Handle(unsafe { CreateEventW(ptr::null(), 1, 0, wide(STOP).as_ptr()) });
    if stop_event.0.is_null() {
        return Err(io::Error::last_os_error()).context("create the baredeck stop event");
    }
    if !Handle(unsafe { OpenMutexW(SYNCHRONIZE, 0, wide(RUNNING).as_ptr()) })
        .0
        .is_null()
    {
        bail!("baredeck is already running at login");
    }
    // A stop left over from before is not meant for this supervisor. Clear it
    // before the mutex exists: `stop` cannot ask before it finds the mutex.
    unsafe { ResetEvent(stop_event.0) };
    let running = Handle(unsafe { CreateMutexW(ptr::null(), 1, wide(RUNNING).as_ptr()) });
    if running.0.is_null() {
        return Err(io::Error::last_os_error()).context("create the baredeck running mutex");
    }
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        bail!("baredeck is already running at login");
    }
    let program = env::current_exe().context("find the baredeck executable")?;
    let log = log_path()?;
    loop {
        // Like launchd and systemd, keep trying: a failed start (the binary
        // being replaced, the log locked) is retried after the delay.
        match run_once(&program, config, &log, &stop_event) {
            Ok(true) => break,
            Ok(false) => {}
            Err(error) => append_to_log(&log, &format!("baredeck: {error:#}\n")),
        }
        if unsafe { WaitForSingleObject(stop_event.0, RESTART_DELAY_MS) } == WAIT_OBJECT_0 {
            break;
        }
    }
    unsafe { ReleaseMutex(running.0) };
    Ok(())
}

/// Runs the deck until it exits (false) or a stop is asked for (true).
fn run_once(program: &Path, config: &Path, log: &Path, stop_event: &Handle) -> Result<bool> {
    fs::create_dir_all(log.parent().context("log path")?)
        .with_context(|| format!("create {}", log.display()))?;
    let output = OpenOptions::new()
        .create(true)
        .append(true)
        .open(log)
        .with_context(|| format!("open {}", log.display()))?;
    let mut child = Command::new(program)
        .args([
            OsStr::new("run"),
            OsStr::new("--config"),
            config.as_os_str(),
        ])
        .stdin(Stdio::null())
        .stdout(output.try_clone()?)
        .stderr(output)
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .with_context(|| format!("start {}", program.display()))?;
    let handles: [HANDLE; 2] = [stop_event.0, child.as_raw_handle()];
    let woke = unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, INFINITE) };
    if woke == WAIT_OBJECT_0 {
        // Asked to stop: the child is ours, started above.
        let _ = child.kill();
        let _ = child.wait();
        return Ok(true);
    }
    child.wait().context("wait for the deck")?;
    Ok(false)
}

fn append_to_log(log: &Path, line: &str) {
    use std::io::Write;
    let _ = fs::create_dir_all(log.parent().unwrap_or(log));
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(log) {
        let _ = file.write_all(line.as_bytes());
    }
}

/// A console program started at login or from Explorer gets a console window
/// of its own. Leave it, so no window stays open; a terminal's console has
/// other processes.
pub fn leave_own_console() {
    let mut processes = [0u32; 2];
    let count = unsafe { GetConsoleProcessList(processes.as_mut_ptr(), 2) };
    if count == 1 {
        unsafe { FreeConsole() };
    }
}

fn wide(text: &str) -> Vec<u16> {
    OsStr::new(text).encode_wide().chain(Some(0)).collect()
}

struct Handle(HANDLE);

impl Drop for Handle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { CloseHandle(self.0) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_login_item_runs_only_the_deck_it_was_installed_with() -> Result<()> {
        let program = Path::new(r"C:\Users\me\.cargo\bin\baredeck.exe");
        let deck = Path::new(r"C:\Users\me\R&D decks\deck.toml");
        let command = command_line(program, deck)?;
        assert_eq!(
            command,
            r#""C:\Users\me\.cargo\bin\baredeck.exe" run --config "C:\Users\me\R&D decks\deck.toml" --keep-alive"#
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
            Some((
                r"C:\Users\me\.cargo\bin\baredeck.exe",
                r"C:\Users\me\R&D decks\deck.toml"
            ))
        );
        Ok(())
    }
}
