use serde_json::json;

use super::*;

/// A folder of its own for one test, removed afterwards.
struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Result<Self> {
        let path = env::temp_dir().join(format!("baredeck-bundled-{name}-{}", std::process::id()));
        #[expect(
            clippy::let_underscore_must_use,
            reason = "a folder left by an earlier run may or may not be there"
        )]
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path)?;
        Ok(Self(path))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        #[expect(
            clippy::let_underscore_must_use,
            reason = "best-effort cleanup of a temporary folder; Drop has no caller to tell"
        )]
        let _ = fs::remove_dir_all(&self.0);
    }
}

const UUID: &str = "com.example.net";

/// Writes the plugin `com.example.net` at `version` into the plugins folder
/// `plugins`, with its program `bin/net` and `files` beside it, each a
/// path and its Unix mode, and returns its folder.
fn plugin(plugins: &Path, version: &str, files: &[(&str, u32)]) -> Result<PathBuf> {
    let folder = plugins.join(format!("{UUID}.sdPlugin"));
    fs::create_dir_all(folder.join("bin"))?;
    let manifest = json!({
        "UUID": UUID,
        "Name": "Network",
        "Version": version,
        "Actions": [{ "UUID": "com.example.net.clients", "Name": "Clients" }],
        "OS": [{ "Platform": "mac" }, { "Platform": "windows" }, { "Platform": "linux" }],
        "CodePath": "bin/net",
    });
    fs::write(folder.join("manifest.json"), manifest.to_string())?;
    for (name, mode) in [("bin/net", 0o644)].iter().chain(files) {
        let path = folder.join(name);
        fs::create_dir_all(path.parent().context("inside the folder")?)?;
        fs::write(&path, format!("{name} {version}"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(*mode))?;
        }
        #[cfg(not(unix))]
        let _ = mode;
    }
    Ok(folder)
}

/// The names in `folder`, sorted.
fn names(folder: &Path) -> Result<Vec<String>> {
    let mut names = fs::read_dir(folder)?
        .map(|entry| Ok(entry?.file_name().to_string_lossy().into_owned()))
        .collect::<Result<Vec<_>>>()?;
    names.sort();
    Ok(names)
}

#[test]
fn the_bundled_folder_is_found_where_each_install_method_puts_it() -> Result<()> {
    let scratch = Scratch::new("layouts")?;
    let make = |path: &str| -> Result<PathBuf> {
        let path = scratch.0.join(path);
        fs::create_dir_all(&path)?;
        Ok(path)
    };
    // BareDeck.app.
    let resources = make("app/BareDeck.app/Contents/Resources/plugins")?;
    let app = scratch.0.join("app/BareDeck.app/Contents/MacOS/baredeck");
    assert_eq!(bundled_folder(&app, "mac"), Some(resources));
    // A release archive: the plugins beside the program.
    let beside = make("tarball/baredeck-0.7.0/plugins")?;
    let tarball = scratch.0.join("tarball/baredeck-0.7.0/baredeck");
    assert_eq!(bundled_folder(&tarball, "linux"), Some(beside));
    // The Homebrew formula: share/baredeck/plugins beside bin.
    let shared = make("brew/share/baredeck/plugins")?;
    let brew = scratch.0.join("brew/bin/baredeck");
    assert_eq!(bundled_folder(&brew, "linux"), Some(shared.clone()));
    // Plugins beside the program come first.
    let first = make("brew/bin/plugins")?;
    assert_eq!(bundled_folder(&brew, "linux"), Some(first));
    // macOS looks only inside the app.
    assert_eq!(bundled_folder(&tarball, "mac"), None);
    // `cargo install`: a program alone.
    make("cargo/bin")?;
    assert_eq!(
        bundled_folder(&scratch.0.join("cargo/bin/baredeck"), "linux"),
        None
    );
    assert_eq!(
        bundled_folder(&scratch.0.join("cargo/bin/baredeck"), "mac"),
        None
    );
    Ok(())
}

#[test]
fn versions_compare_number_by_number() {
    for (installed, bundled) in [
        ("0.1.0", "0.2.0"),
        ("0.9.0", "0.10.0"),
        ("1.2", "1.2.1"),
        ("0.1.0.0", "0.1.1"),
        ("1", "2.0.0.0"),
    ] {
        assert!(older(installed, bundled), "{installed} < {bundled}");
    }
    for (installed, bundled) in [
        // The same version, however many zeros end it.
        ("0.1.0.0", "0.1.0"),
        ("0.1.0", "0.1.0.0"),
        ("1.2.0", "1.2.0"),
        // Newer.
        ("0.10.0", "0.9.0"),
        ("1.2.1", "1.2"),
        // Not dotted numbers: not comparable.
        ("1.2.0-beta", "1.3.0"),
        ("1.2.0", "1.3.0-beta"),
        ("v1.2.0", "1.3.0"),
        ("", "1.0"),
        ("1..2", "1.3"),
        ("+1.0", "2.0"),
    ] {
        assert!(!older(installed, bundled), "{installed} !< {bundled}");
    }
}

#[test]
fn a_missing_plugin_is_installed_from_the_bundle() -> Result<()> {
    let scratch = Scratch::new("missing")?;
    let bundled = plugin(
        &scratch.0.join("bundled"),
        "0.1.0.0",
        &[("bin/helper", 0o755), ("imgs/key.png", 0o644)],
    )?;
    let plugins = scratch.0.join("plugins");
    install_all(&scratch.0.join("bundled"), &plugins);

    let folder = plugins.join(format!("{UUID}.sdPlugin"));
    // Only the plugin, no temporary folder, and no source record: it updates
    // with the app.
    assert_eq!(names(&plugins)?, [format!("{UUID}.sdPlugin")]);
    assert_eq!(names(&folder)?, ["bin", "imgs", "manifest.json"]);
    for name in ["manifest.json", "bin/net", "bin/helper", "imgs/key.png"] {
        assert_eq!(fs::read(folder.join(name))?, fs::read(bundled.join(name))?);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = |name: &str| -> Result<u32> {
            Ok(fs::metadata(folder.join(name))?.permissions().mode() & 0o7777)
        };
        // The program is made executable; an executable helper stays so;
        // nothing else becomes executable.
        assert_eq!(mode("bin/net")?, 0o755);
        assert_eq!(mode("bin/helper")?, 0o755);
        assert_eq!(mode("imgs/key.png")? & 0o111, 0);
    }
    // BareDeck finds it as it finds any plugin.
    let found = read_plugin(UUID, &folder)?;
    assert_eq!(found.version, "0.1.0.0");
    assert_eq!(found.program.ok(), Some(folder.join("bin/net")));
    Ok(())
}

#[test]
fn an_older_installed_plugin_is_replaced() -> Result<()> {
    let scratch = Scratch::new("older")?;
    let plugins = scratch.0.join("plugins");
    let folder = plugin(&plugins, "0.1.0", &[("old.txt", 0o644)])?;
    plugin(&scratch.0.join("bundled"), "0.2.0", &[("new.txt", 0o644)])?;
    install_all(&scratch.0.join("bundled"), &plugins);

    assert_eq!(read_plugin(UUID, &folder)?.version, "0.2.0");
    // The whole folder is the bundled one: the old copy's files are gone.
    assert_eq!(names(&folder)?, ["bin", "manifest.json", "new.txt"]);
    assert_eq!(fs::read_to_string(folder.join("bin/net"))?, "bin/net 0.2.0");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(folder.join("bin/net"))?.permissions().mode() & 0o777,
            0o755
        );
    }
    // Neither a temporary folder nor the old plugin is left beside it.
    assert_eq!(names(&plugins)?, [format!("{UUID}.sdPlugin")]);
    Ok(())
}

#[test]
fn an_equal_newer_or_unreadable_installed_plugin_is_left_alone() -> Result<()> {
    for (case, installed) in [
        ("equal", Some("0.1.0")),
        ("newer", Some("0.3.0")),
        ("not comparable", Some("0.1.0-dev")),
        ("unreadable", None),
    ] {
        let scratch = Scratch::new(&format!("left-{}", case.replace(' ', "-")))?;
        let plugins = scratch.0.join("plugins");
        let folder = plugin(
            &plugins,
            installed.unwrap_or("0.0.1"),
            &[("mine.txt", 0o644)],
        )?;
        if installed.is_none() {
            fs::write(folder.join("manifest.json"), "{ not json")?;
        }
        let before: Vec<(String, Vec<u8>)> = names(&folder)?
            .into_iter()
            .filter(|name| name != "bin")
            .map(|name| Ok((name.clone(), fs::read(folder.join(&name))?)))
            .collect::<Result<_>>()?;
        plugin(&scratch.0.join("bundled"), "0.1.0.0", &[])?;
        install_all(&scratch.0.join("bundled"), &plugins);

        let after: Vec<(String, Vec<u8>)> = names(&folder)?
            .into_iter()
            .filter(|name| name != "bin")
            .map(|name| Ok((name.clone(), fs::read(folder.join(&name))?)))
            .collect::<Result<_>>()?;
        assert_eq!(after, before, "{case}");
        assert_eq!(
            fs::read_to_string(folder.join("bin/net"))?,
            format!("bin/net {}", installed.unwrap_or("0.0.1")),
            "{case}"
        );
        assert_eq!(names(&plugins)?, [format!("{UUID}.sdPlugin")], "{case}");
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn a_linked_plugin_is_left_alone_even_when_older() -> Result<()> {
    let scratch = Scratch::new("linked")?;
    // A developer's own build, linked into the plugins folder.
    let build = plugin(&scratch.0.join("build"), "0.0.1", &[])?;
    let plugins = scratch.0.join("plugins");
    fs::create_dir_all(&plugins)?;
    let link = plugins.join(format!("{UUID}.sdPlugin"));
    std::os::unix::fs::symlink(&build, &link)?;
    plugin(&scratch.0.join("bundled"), "0.1.0.0", &[])?;
    install_all(&scratch.0.join("bundled"), &plugins);

    assert!(fs::symlink_metadata(&link)?.file_type().is_symlink());
    assert_eq!(fs::read_link(&link)?, build);
    assert_eq!(fs::read_to_string(build.join("bin/net"))?, "bin/net 0.0.1");
    assert_eq!(names(&plugins)?, [format!("{UUID}.sdPlugin")]);
    Ok(())
}
