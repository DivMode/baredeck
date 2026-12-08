//! BareDeck.app runs only when it carries the release signature.
//!
//! macOS keys a user's privacy grants, such as access to a deck file on an
//! external drive, to the app's designated requirement. Every release is
//! signed with one identity, so one grant holds for every release. A copy with
//! any other signature, such as an ad-hoc build or an old copy left on disk,
//! is a different app to macOS: it asks the user again, once per build. So a
//! BareDeck.app refuses to run unless it is signed with that identity, before
//! it reads any file. The bare program (`cargo install`, `baredeck run`) is
//! not an app bundle and runs as before.

use anyhow::Result;

/// The designated requirement every release of BareDeck.app is signed to
/// (`.github/workflows/release.yml`).
#[cfg(target_os = "macos")]
const RELEASE: &str = r#"identifier "io.github.divmode.baredeck" and certificate root = H"a61be629062b9e8792895297391d234a3d21e95c""#;

/// Fails when this process is a BareDeck.app that does not satisfy the
/// release requirement.
pub fn check() -> Result<()> {
    #[cfg(target_os = "macos")]
    macos::check()?;
    Ok(())
}

#[cfg(target_os = "macos")]
mod macos {
    use std::path::Path;

    use anyhow::{Context, Result, bail};
    use security_framework::os::macos::code_signing::{Flags, SecCode, SecRequirement};

    pub fn check() -> Result<()> {
        let program = std::env::current_exe().context("find BareDeck's own program")?;
        let code = SecCode::for_self(Flags::NONE);
        // The kernel's record of where this code came from: the bundle for an
        // app, the program otherwise. The path it was launched by also counts,
        // so an app launched by its own path is checked even if Security
        // cannot say where the code came from.
        let signed_path = code
            .as_ref()
            .ok()
            .and_then(|code| code.path(Flags::NONE).ok())
            .and_then(|url| url.to_path());
        let bundled = signed_path.as_deref().is_some_and(is_app) || in_app(&program);
        if !bundled {
            return Ok(());
        }
        let requirement: SecRequirement = super::RELEASE
            .parse()
            .context("read BareDeck's release requirement")?;
        let valid = code
            .context("read BareDeck's own signature")?
            .check_validity(Flags::NONE, &requirement);
        if valid.is_err() {
            bail!(
                "This BareDeck.app ({}) is not signed with BareDeck's release identity, \
                 so macOS would ask again for access to your files. Install a release \
                 (brew install --cask divmode/tap/baredeck, or \
                 https://github.com/DivMode/baredeck/releases), or run the bare program \
                 (cargo install baredeck).",
                signed_path.as_deref().unwrap_or(&program).display()
            );
        }
        Ok(())
    }

    fn is_app(path: &Path) -> bool {
        path.extension().is_some_and(|extension| extension == "app")
    }

    /// `<name>.app/Contents/MacOS/<program>`.
    fn in_app(program: &Path) -> bool {
        let named = |path: Option<&Path>, name: &str| {
            path.and_then(Path::file_name)
                .is_some_and(|file| file == name)
        };
        let macos = program.parent();
        let contents = macos.and_then(Path::parent);
        named(macos, "MacOS")
            && named(contents, "Contents")
            && contents.and_then(Path::parent).is_some_and(is_app)
    }
}
