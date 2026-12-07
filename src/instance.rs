//! One BareDeck per user (ADR 0004 decision 6). The running copy holds an
//! exclusive lock on a file in a private per-user directory until it exits;
//! the system releases it if the process dies. A later launch asks that copy
//! to show its window instead: through a Unix socket beside the lock on macOS
//! and Linux, through a named event in the session's `Local\` namespace on
//! Windows.

use std::{
    fs::{DirBuilder, File, TryLockError},
    path::{Path, PathBuf},
    thread,
};

use anyhow::{Context, Result};

/// What a launch says when the running copy is `baredeck run`, which has no
/// window to show.
const NO_WINDOW: &str =
    "BareDeck is already running without a window (baredeck run). Stop it to open BareDeck.";

/// Held while this process is the one BareDeck.
pub struct Lock {
    _file: File,
    /// Where later launches ask for the window.
    #[cfg(unix)]
    socket: PathBuf,
}

/// Takes the lock for the life of the process. `None` when another copy of
/// BareDeck holds it.
pub fn lock() -> Result<Option<Lock>> {
    let directory = directory()?;
    create_private(&directory)?;
    let path = directory.join("lock");
    let file = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .with_context(|| format!("open {}", path.display()))?;
    match file.try_lock() {
        Ok(()) => Ok(Some(Lock {
            _file: file,
            #[cfg(unix)]
            socket: directory.join(SOCKET),
        })),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(error)) => {
            Err(error).with_context(|| format!("lock {}", path.display()))
        }
    }
}

/// A directory only this user can open: the lock and the socket live there.
fn directory() -> Result<PathBuf> {
    #[cfg(target_os = "macos")]
    let directory = std::env::home_dir()
        .context("the home directory is unknown")?
        .join("Library/Application Support/baredeck");
    #[cfg(windows)]
    let directory =
        PathBuf::from(std::env::var_os("LOCALAPPDATA").context("LOCALAPPDATA is not set")?)
            .join("baredeck");
    #[cfg(not(any(target_os = "macos", windows)))]
    let directory = match std::env::var_os("XDG_STATE_HOME").filter(|value| !value.is_empty()) {
        Some(state) => PathBuf::from(state),
        None => std::env::home_dir()
            .context("the home directory is unknown")?
            .join(".local/state"),
    }
    .join("baredeck");
    Ok(directory)
}

/// Creates `directory` mode 0700 on Unix, and makes an existing one 0700. On
/// Windows the user profile is private to its owner already.
fn create_private(directory: &Path) -> Result<()> {
    let mut builder = DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder
        .create(directory)
        .with_context(|| format!("create {}", directory.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(directory, std::fs::Permissions::from_mode(0o700))
            .with_context(|| format!("make {} private", directory.display()))?;
    }
    Ok(())
}

/// Beside the lock. The path stays short: a Unix socket's must fit in 104
/// bytes on macOS.
#[cfg(unix)]
const SOCKET: &str = "socket";

#[cfg(unix)]
impl Lock {
    /// Calls `show` on its own thread whenever another launch asks for the
    /// window.
    pub fn listen(&self, show: impl Fn() + Send + 'static) -> Result<()> {
        use std::os::unix::net::UnixListener;
        let path = &self.socket;
        // A socket left by a copy that ended without cleaning up: this copy
        // holds the lock, so nothing else listens on it.
        match std::fs::remove_file(path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error).with_context(|| format!("remove {}", path.display())),
        }
        let listener =
            UnixListener::bind(path).with_context(|| format!("listen on {}", path.display()))?;
        thread::Builder::new()
            .name("show requests".into())
            .spawn(move || {
                for request in listener.incoming() {
                    match request {
                        Ok(_) => show(),
                        Err(error) => {
                            eprintln!("Stopped listening for other launches of BareDeck: {error}");
                            return;
                        }
                    }
                }
            })
            .context("start listening for other launches of BareDeck")?;
        Ok(())
    }
}

/// Asks the running copy to show its window.
#[cfg(unix)]
pub fn ask_to_show() -> Result<()> {
    std::os::unix::net::UnixStream::connect(directory()?.join(SOCKET)).context(NO_WINDOW)?;
    Ok(())
}

/// The event a later launch sets to ask for the window, like the login item's
/// stop event.
#[cfg(windows)]
const SHOW: &str = r"Local\io.github.divmode.baredeck.show";

#[cfg(windows)]
impl Lock {
    /// Calls `show` on its own thread whenever another launch asks for the
    /// window.
    #[expect(
        unsafe_code,
        reason = "a named event is reached only through its Win32 API"
    )]
    pub fn listen(&self, show: impl Fn() + Send + 'static) -> Result<()> {
        use windows_sys::Win32::{
            Foundation::WAIT_OBJECT_0,
            System::Threading::{CreateEventW, INFINITE, WaitForSingleObject},
        };

        use crate::service::{Handle, wide};

        let (created, creating) = std::sync::mpsc::channel();
        thread::Builder::new()
            .name("show requests".into())
            .spawn(move || {
                // SAFETY: an auto-reset event with default security and a
                // NUL-terminated name that outlives the call.
                let event =
                    Handle(unsafe { CreateEventW(std::ptr::null(), 0, 0, wide(SHOW).as_ptr()) });
                if event.0.is_null() {
                    #[expect(
                        clippy::let_underscore_must_use,
                        reason = "listen waits on the receiver until this first send"
                    )]
                    let _ = created.send(Err(std::io::Error::last_os_error()));
                    return;
                }
                #[expect(
                    clippy::let_underscore_must_use,
                    reason = "listen waits on the receiver until this first send"
                )]
                let _ = created.send(Ok(()));
                // SAFETY: the handle is open until `event` drops after the loop.
                while unsafe { WaitForSingleObject(event.0, INFINITE) } == WAIT_OBJECT_0 {
                    show();
                }
            })
            .context("start listening for other launches of BareDeck")?;
        creating
            .recv()
            .context("start listening for other launches of BareDeck")?
            .context("create the BareDeck show event")
    }
}

/// Asks the running copy to show its window.
#[cfg(windows)]
#[expect(
    unsafe_code,
    reason = "a named event is reached only through its Win32 API"
)]
pub fn ask_to_show() -> Result<()> {
    use windows_sys::Win32::System::Threading::{EVENT_MODIFY_STATE, OpenEventW, SetEvent};

    use crate::service::{Handle, wide};

    // SAFETY: a NUL-terminated name that outlives the call.
    let event = Handle(unsafe { OpenEventW(EVENT_MODIFY_STATE, 0, wide(SHOW).as_ptr()) });
    if event.0.is_null() {
        anyhow::bail!(NO_WINDOW);
    }
    // This launch is what the user just opened, so Windows lets it hand the
    // right to come to the front on to the running copy; without this the
    // window only flashes in the taskbar. A refusal still shows the window.
    // SAFETY: a plain call with no pointers.
    unsafe {
        windows_sys::Win32::UI::WindowsAndMessaging::AllowSetForegroundWindow(
            windows_sys::Win32::UI::WindowsAndMessaging::ASFW_ANY,
        )
    };
    // SAFETY: `event` is an open handle with EVENT_MODIFY_STATE access.
    if unsafe { SetEvent(event.0) } == 0 {
        return Err(std::io::Error::last_os_error()).context("ask BareDeck to show its window");
    }
    Ok(())
}
