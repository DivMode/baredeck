//! A BareDeck.app without the release signature refuses to run (src/signature.rs);
//! the bare program runs. The release workflow runs the signed app, which
//! covers the other side. The test app has its own bundle ID and is deleted
//! after it runs, so Launch Services never offers it for BareDeck's.
#![cfg(target_os = "macos")]

use std::path::Path;
use std::process::{Command, Output};

use anyhow::{Context, Result, ensure};

const PROGRAM: &str = env!("CARGO_BIN_EXE_baredeck");

fn run(program: &Path) -> Result<Output> {
    Command::new(program)
        .arg("--version")
        .output()
        .context("run baredeck --version")
}

#[test]
fn an_ad_hoc_signed_app_refuses_to_run_and_the_bare_program_runs() -> Result<()> {
    // Per process: worktrees may share one target directory.
    let folder =
        Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("ad-hoc-{}", std::process::id()));
    let app = folder.join("BareDeck.app");
    if folder.exists() {
        std::fs::remove_dir_all(&folder).context("clear the last run's app")?;
    }
    let macos = app.join("Contents/MacOS");
    std::fs::create_dir_all(&macos).context("make the app's folders")?;
    std::fs::write(
        app.join("Contents/Info.plist"),
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>CFBundleIdentifier</key><string>io.github.divmode.baredeck.test</string>
<key>CFBundleExecutable</key><string>baredeck</string>
<key>CFBundlePackageType</key><string>APPL</string>
</dict></plist>
"#,
    )
    .context("write Info.plist")?;
    let program = macos.join("baredeck");
    std::fs::copy(PROGRAM, &program).context("copy the program into the app")?;
    let signed = Command::new("codesign")
        .args(["--force", "--sign", "-"])
        .arg(&app)
        .status()
        .context("run codesign")?;
    ensure!(signed.success(), "codesign --sign - failed");

    let refused = run(&program);
    // An app left on disk can be registered with Launch Services and opened
    // later, so it goes before any assertion can fail.
    std::fs::remove_dir_all(&folder).context("remove the ad-hoc app")?;
    let refused = refused?;
    let stderr = String::from_utf8_lossy(&refused.stderr);
    ensure!(!refused.status.success(), "the ad-hoc app ran: {refused:?}");
    ensure!(
        stderr.contains("is not signed with BareDeck's release identity"),
        "{stderr}"
    );
    ensure!(
        refused.stdout.is_empty(),
        "it printed before refusing: {refused:?}"
    );

    let bare = run(Path::new(PROGRAM))?;
    ensure!(bare.status.success(), "the bare program refused: {bare:?}");
    ensure!(
        String::from_utf8_lossy(&bare.stdout).starts_with("BareDeck "),
        "{bare:?}"
    );
    Ok(())
}
