//! An upgraded or orphaned editor must stop before opening a window,
//! touching configuration or trying to become a second host.
use std::process::{Command, Stdio};

#[test]
fn editor_requires_a_matching_release_and_a_live_host() -> std::io::Result<()> {
    let path = std::path::Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("no-host-{}.toml", std::process::id()));
    for (version, reason) in [
        ("different-release", "BareDeck was updated"),
        (env!("CARGO_PKG_VERSION"), "missing BareDeck host"),
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_baredeck"))
            .args(["--editor", version, "--config"])
            .arg(&path)
            .stdin(Stdio::null())
            .output()?;
        assert!(!output.status.success());
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(error.contains(reason), "{error}");
        assert!(!path.exists());
    }
    Ok(())
}
