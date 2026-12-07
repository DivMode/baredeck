//! The first-party plugins that come with BareDeck (ADR 0006 decision 7):
//! `BareDeck.app/Contents/Resources/plugins` on macOS, and `plugins` beside
//! the program in a release archive, or `share/baredeck/plugins` beside its
//! `bin` as the Homebrew formula installs it. When the app starts, each one
//! is installed into the plugins folder unless a copy of the same or a newer
//! version is there already, so a plugin updates with the app. `cargo
//! install` brings none, and then nothing happens.
//!
//! It runs once per process, on a thread of its own that ends when it is
//! done, and every plugin lookup waits for it first, so the app never starts
//! the old copy of a plugin about to be replaced.

use std::{
    cmp::Ordering,
    env, fs, io,
    path::{Path, PathBuf},
    sync::Once,
    thread,
};

use anyhow::{Context, Result, bail};

use super::{
    PLATFORM, folders,
    install::{Kind, put_with},
    read_plugin,
};

static INSTALLED: Once = Once::new();

/// Installs the bundled plugins on a thread of its own, which ends once they
/// are. The app calls it once it holds the instance lock, so a second
/// launch never replaces a plugin the running app uses.
pub fn start() {
    if let Err(error) = thread::Builder::new()
        .name("bundled plugins".into())
        .spawn(ready)
    {
        // The first lookup installs them instead.
        eprintln!("Couldn't start installing the bundled plugins: {error}");
    }
}

/// Returns once the bundled plugins are installed: at once after the first
/// call has finished, and otherwise after doing it, or waiting for the call
/// doing it. Every plugin lookup calls it first, off the deck's loop and the
/// window's thread, since it reads and writes files.
pub fn ready() {
    INSTALLED.call_once(|| {
        let Some(bundled) = env::current_exe()
            .and_then(fs::canonicalize)
            .ok()
            .and_then(|exe| bundled_folder(&exe, PLATFORM))
        else {
            return;
        };
        match super::directory() {
            Ok(plugins) => install_all(&bundled, &plugins),
            Err(error) => eprintln!("Couldn't install the bundled plugins: {error:#}"),
        }
    });
}

/// The folder of bundled plugins for the program `exe`, a canonical path,
/// on `platform` (as a manifest's `OS` list names it), when there is one.
fn bundled_folder(exe: &Path, platform: &str) -> Option<PathBuf> {
    let bin = exe.parent()?;
    let candidates = if platform == "mac" {
        // BareDeck.app/Contents/MacOS/baredeck.
        vec![bin.parent()?.join("Resources").join("plugins")]
    } else {
        let mut candidates = vec![bin.join("plugins")];
        if let Some(prefix) = bin.parent() {
            candidates.push(prefix.join("share").join("baredeck").join("plugins"));
        }
        candidates
    };
    candidates.into_iter().find(|folder| folder.is_dir())
}

/// Installs each plugin in `bundled` into `plugins` that needs it, saying
/// on standard error why one couldn't be.
fn install_all(bundled: &Path, plugins: &Path) {
    let found = match folders(bundled) {
        Ok(found) => found,
        Err(error) => {
            eprintln!(
                "Couldn't read the bundled plugins in {}: {error:#}",
                bundled.display()
            );
            return;
        }
    };
    for (uuid, folder) in found {
        if let Err(error) = install(&uuid, &folder, plugins) {
            eprintln!("Couldn't install the bundled plugin {uuid}: {error:#}");
        }
    }
}

/// Installs the bundled plugin `uuid` from `folder` into `plugins` when no
/// copy is installed, or the installed copy's version is older. An
/// installed copy that is a symbolic link, or whose manifest can't be read,
/// is left as it is; the second is said.
fn install(uuid: &str, folder: &Path, plugins: &Path) -> Result<()> {
    let bundled = read_plugin(uuid, folder).context("read its manifest")?;
    let program = match &bundled.program {
        Ok(program) => program
            .strip_prefix(folder)
            .context("its program is outside its folder")?
            .components()
            .map(|part| part.as_os_str().to_string_lossy())
            .collect::<Vec<_>>()
            .join("/"),
        Err(reason) => bail!("{reason}"),
    };
    let target = plugins.join(format!("{uuid}.sdPlugin"));
    let kind = match fs::symlink_metadata(&target) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Kind::Install,
        Err(error) => {
            return Err(error).with_context(|| format!("look for {}", target.display()));
        }
        // A link is a copy someone keeps by hand, such as a plugin's
        // developer pointing at their own build: it is theirs to update.
        Ok(metadata) if metadata.file_type().is_symlink() => return Ok(()),
        Ok(_) => match read_plugin(uuid, &target) {
            Err(error) => {
                eprintln!(
                    "Left the installed plugin {uuid} as it is, rather than install BareDeck's \
                     version {}: its manifest can't be read ({error:#}).",
                    bundled.version
                );
                return Ok(());
            }
            Ok(installed) if older(&installed.version, &bundled.version) => Kind::Update,
            Ok(_) => return Ok(()),
        },
    };
    put_with(plugins, uuid, &program, kind, |temporary| {
        copy(folder, &temporary.join(format!("{uuid}.sdPlugin")))
    })?;
    Ok(())
}

/// Whether `installed` is an older version than `bundled`: dotted numbers,
/// compared number by number, a missing one counting as 0, so `0.1.0.0` and
/// `0.1.0` are the same. A version that isn't dotted numbers can't be
/// compared, and is never older.
fn older(installed: &str, bundled: &str) -> bool {
    let numbers = |version: &str| -> Option<Vec<u64>> {
        version
            .split('.')
            .map(|part| {
                if part.is_empty() || !part.bytes().all(|byte| byte.is_ascii_digit()) {
                    return None;
                }
                part.parse().ok()
            })
            .collect()
    };
    let (Some(installed), Some(bundled)) = (numbers(installed), numbers(bundled)) else {
        return false;
    };
    let at = |numbers: &[u64], index: usize| numbers.get(index).copied().unwrap_or(0);
    (0..installed.len().max(bundled.len()))
        .map(|index| at(&installed, index).cmp(&at(&bundled, index)))
        .find(|order| *order != Ordering::Equal)
        == Some(Ordering::Less)
}

/// Copies the folder `from` to `to`, which must not exist yet. A file that
/// is executable stays so, as mode 0755; nothing else of its mode is kept.
/// Anything that is neither a file nor a folder, such as a symbolic link,
/// stops it.
fn copy(from: &Path, to: &Path) -> Result<()> {
    fs::create_dir(to).with_context(|| format!("create {}", to.display()))?;
    for entry in fs::read_dir(from).with_context(|| format!("read {}", from.display()))? {
        let entry = entry.with_context(|| format!("read {}", from.display()))?;
        let (source, path) = (entry.path(), to.join(entry.file_name()));
        let kind = entry
            .file_type()
            .with_context(|| format!("read {}", source.display()))?;
        if kind.is_dir() {
            copy(&source, &path)?;
        } else if kind.is_file() {
            let mut reader =
                fs::File::open(&source).with_context(|| format!("read {}", source.display()))?;
            let mut file = fs::File::create_new(&path)
                .with_context(|| format!("create {}", path.display()))?;
            io::copy(&mut reader, &mut file)
                .with_context(|| format!("copy {} to {}", source.display(), path.display()))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = reader
                    .metadata()
                    .with_context(|| format!("read {}", source.display()))?
                    .permissions()
                    .mode();
                if mode & 0o111 != 0 {
                    file.set_permissions(fs::Permissions::from_mode(0o755))
                        .with_context(|| format!("make {} executable", path.display()))?;
                }
            }
        } else {
            bail!("{} is neither a file nor a folder", source.display());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
