use std::env;

use serde_json::json;
use zip::{CompressionMethod, ZipWriter, write::SimpleFileOptions};

use super::*;
use crate::{plugin::PLATFORM, t3::protocol::Stamp};

/// A plugins folder of its own for one test, removed afterwards.
struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Result<Self> {
        let path = env::temp_dir().join(format!("baredeck-install-{name}-{}", std::process::id()));
        #[expect(
            clippy::let_underscore_must_use,
            reason = "a folder left by an earlier run may or may not be there"
        )]
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path)?;
        Ok(Self(path))
    }

    /// The names in the folder.
    fn names(&self) -> Result<Vec<String>> {
        let mut names = fs::read_dir(&self.0)?
            .map(|entry| Ok(entry?.file_name().to_string_lossy().into_owned()))
            .collect::<Result<Vec<_>>>()?;
        names.sort();
        Ok(names)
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

/// What an archive built for a test holds.
#[derive(Clone, Copy)]
pub(crate) enum Entry<'a> {
    File(&'a [u8]),
    /// A file with the Unix mode 4777: executable, setuid and writable by
    /// anyone.
    Setuid(&'a [u8]),
    Folder,
    Link(&'a str),
}

/// A zip archive of `entries`, written with the `zip` crate. Files are
/// stored uncompressed, so a test can find and change their headers.
pub(crate) fn archive(entries: &[(&str, Entry)]) -> Result<Vec<u8>> {
    let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
    let options = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
    for (name, entry) in entries {
        match entry {
            Entry::File(bytes) => {
                writer.start_file(*name, options)?;
                writer.write_all(bytes)?;
            }
            Entry::Setuid(bytes) => {
                writer.start_file(*name, options.unix_permissions(0o4777))?;
                writer.write_all(bytes)?;
            }
            Entry::Folder => writer.add_directory(*name, options)?,
            Entry::Link(target) => writer.add_symlink(*name, *target, options)?,
        }
    }
    Ok(writer.finish()?.into_inner())
}

fn manifest(uuid: Option<&str>, code: serde_json::Value) -> String {
    let mut manifest = json!({
        "Name": "Network",
        "Version": "1.2.0",
        "Actions": [{ "UUID": "com.example.net.clients", "Name": "Clients" }],
        "OS": [{ "Platform": "mac" }, { "Platform": "windows" }, { "Platform": "linux" }],
    });
    if let Some(uuid) = uuid {
        manifest["UUID"] = uuid.into();
    }
    for (field, value) in code.as_object().into_iter().flatten() {
        manifest[field] = value.clone();
    }
    manifest.to_string()
}

/// A plugin that BareDeck can install and run, as an archive with
/// `version` in its manifest and `extra` beside it.
pub(crate) fn good(version: &str, extra: &[(&str, Entry)]) -> Result<Vec<u8>> {
    let mut text: serde_json::Value = serde_json::from_str(&manifest(
        Some("com.example.net"),
        json!({ "CodePath": "bin/net" }),
    ))?;
    text["Version"] = version.into();
    let text = text.to_string();
    let mut entries = vec![
        ("com.example.net.sdPlugin/", Entry::Folder),
        (
            "com.example.net.sdPlugin/manifest.json",
            Entry::File(text.as_bytes()),
        ),
        ("com.example.net.sdPlugin/bin/", Entry::Folder),
        (
            "com.example.net.sdPlugin/bin/net",
            Entry::File(b"#!/bin/sh\n"),
        ),
    ];
    entries.extend_from_slice(extra);
    archive(&entries)
}

/// Sets the uncompressed size that `name`'s local and central headers give.
fn declare_size(archive: &mut [u8], name: &str, size: u32) -> Result<()> {
    set_header(archive, name, (22, 24), &size.to_le_bytes())
}

/// Sets the compression method that `name`'s local and central headers
/// give.
fn declare_method(archive: &mut [u8], name: &str, method: u16) -> Result<()> {
    set_header(archive, name, (8, 10), &method.to_le_bytes())
}

/// Writes `value` into `name`'s local and central headers, at `field`: its
/// offset in each.
fn set_header(archive: &mut [u8], name: &str, field: (usize, usize), value: &[u8]) -> Result<()> {
    let mut found = 0;
    for at in 0..archive.len().saturating_sub(46) {
        // A local header, then a central one: where each keeps the field,
        // the name's length and the name.
        let (size_at, name_length_at, name_at) = match &archive[at..at + 4] {
            [0x50, 0x4b, 0x03, 0x04] => (field.0, 26, 30),
            [0x50, 0x4b, 0x01, 0x02] => (field.1, 28, 46),
            _ => continue,
        };
        let length = usize::from(u16::from_le_bytes([
            archive[at + name_length_at],
            archive[at + name_length_at + 1],
        ]));
        if archive.get(at + name_at..at + name_at + length) == Some(name.as_bytes()) {
            archive[at + size_at..at + size_at + value.len()].copy_from_slice(value);
            found += 1;
        }
    }
    ensure!(found == 2, "{name} has {found} headers, not 2");
    Ok(())
}

fn refused(bytes: Vec<u8>) -> String {
    match check(bytes) {
        Ok(checked) => panic!("{} passed the checks", checked.uuid),
        Err(error) => format!("{error:#}"),
    }
}

fn source() -> Source {
    Source::new(
        &Repository {
            owner: "example".into(),
            name: "net".into(),
        },
        &Release {
            tag_name: "v1.2.0".into(),
            assets: Vec::new(),
        },
        &Asset {
            name: "net.streamDeckPlugin".into(),
            browser_download_url:
                "https://github.com/example/net/releases/download/v1.2.0/net.streamDeckPlugin"
                    .into(),
            size: 0,
        },
    )
}

#[test]
fn a_repository_is_read_in_the_forms_github_gives_it() -> Result<()> {
    let repository = |owner: &str, name: &str| Repository {
        owner: owner.into(),
        name: name.into(),
    };
    for (argument, tag) in [
        ("github.com/divmode/net-plugin", None),
        ("https://github.com/divmode/net-plugin", None),
        ("github.com/divmode/net-plugin.git", None),
        ("github.com/divmode/net-plugin/", None),
        ("https://github.com/divmode/net-plugin.git/", None),
        ("github.com/divmode/net-plugin@v1.2.0", Some("v1.2.0")),
        (
            "https://github.com/divmode/net-plugin.git@plugin@1.0",
            Some("plugin@1.0"),
        ),
    ] {
        assert_eq!(
            parse(argument)?,
            (repository("divmode", "net-plugin"), tag.map(Into::into)),
            "{argument}"
        );
    }
    assert_eq!(
        parse("github.com/Some_One.2/x.y_z-1")?.0,
        repository("Some_One.2", "x.y_z-1")
    );
    for argument in [
        "divmode/net-plugin",
        "http://github.com/divmode/net-plugin",
        "gitlab.com/divmode/net-plugin",
        "github.com/divmode",
        "github.com/divmode/",
        "github.com//net-plugin",
        "github.com/divmode/net-plugin/releases",
        "github.com/divmode/net plugin",
        "github.com/divmode/net%2Fplugin",
        "github.com/../net-plugin",
        "github.com/divmode/..",
        "github.com/divmode/net-plugin@",
        "https://user@github.com/divmode/net-plugin",
    ] {
        assert!(parse(argument).is_err(), "{argument} was accepted");
    }
    Ok(())
}

#[test]
fn the_tag_is_escaped_in_the_address() {
    assert_eq!(url_component("v1.2.0"), "v1.2.0");
    assert_eq!(url_component("plugin/1.0 rc#1"), "plugin%2F1.0%20rc%231");
}

pub(crate) fn release_of(assets: &[&str]) -> Result<Release> {
    // The shape GitHub documents for a release, with fields BareDeck
    // doesn't read.
    Ok(serde_json::from_value(json!({
        "id": 1,
        "tag_name": "v1.2.0",
        "name": "1.2.0",
        "draft": false,
        "prerelease": false,
        "assets": assets.iter().enumerate().map(|(id, name)| json!({
            "id": id,
            "name": name,
            "content_type": "application/zip",
            "size": 1234,
            "browser_download_url": format!("https://github.com/example/net/releases/download/v1.2.0/{name}"),
        })).collect::<Vec<_>>(),
    }))?)
}

#[test]
fn the_asset_is_the_one_plugin_file_or_else_the_one_zip() -> Result<()> {
    let chosen = |assets: &[&str]| -> Result<String> {
        let release = release_of(assets)?;
        Ok(choose_asset(&release)?.name.clone())
    };
    assert_eq!(
        chosen(&["net.streamDeckPlugin", "net.zip", "checksums.txt"])?,
        "net.streamDeckPlugin"
    );
    assert_eq!(chosen(&["net.zip", "source.tar.gz"])?, "net.zip");
    let release = release_of(&["net.zip"])?;
    let asset = choose_asset(&release)?;
    assert_eq!(
        (asset.size, asset.browser_download_url.as_str()),
        (
            1234,
            "https://github.com/example/net/releases/download/v1.2.0/net.zip"
        )
    );
    for assets in [
        &["mac.streamDeckPlugin", "linux.streamDeckPlugin"][..],
        &["mac.zip", "linux.zip"][..],
        &["net.tar.gz"][..],
        &[][..],
    ] {
        let release = release_of(assets)?;
        let error = choose_asset(&release)
            .err()
            .with_context(|| format!("{assets:?} chose an asset"))?
            .to_string();
        assert!(
            assets.iter().all(|name| error.contains(name)),
            "{assets:?}: {error}"
        );
        if assets.is_empty() {
            assert!(error.contains("none"), "{error}");
        }
    }
    Ok(())
}

#[test]
fn a_good_plugin_passes_the_checks() -> Result<()> {
    let checked = check(good("1.2.0", &[])?)?;
    assert_eq!(
        (
            checked.uuid.as_str(),
            checked.name.as_str(),
            checked.version.as_str(),
            checked.program.as_str()
        ),
        ("com.example.net", "Network", "1.2.0", "bin/net")
    );
    // A manifest without a UUID, and a program chosen by this system's
    // code path, from a system manifest laid over the common one.
    let overlay = format!("com.example.net.sdPlugin/{}", overlay_name());
    let checked = check(archive(&[
        (
            "com.example.net.sdPlugin/manifest.json",
            Entry::File(manifest(None, json!({ "CodePath": "plugin.js" })).as_bytes()),
        ),
        (&overlay, Entry::File(br#"{ "CodePath": "./native/net" }"#)),
        ("com.example.net.sdPlugin/native/net", Entry::File(b"")),
    ])?)?;
    assert_eq!(checked.program, "native/net");
    Ok(())
}

#[test]
fn an_archive_that_could_escape_or_is_not_one_plugin_is_refused() -> Result<()> {
    let text = manifest(Some("com.example.net"), json!({ "CodePath": "bin/net" }));
    let manifest_entry = || {
        (
            "com.example.net.sdPlugin/manifest.json",
            Entry::File(text.as_bytes()),
        )
    };
    let program = || ("com.example.net.sdPlugin/bin/net", Entry::File(b""));
    let cases: Vec<(&str, Vec<u8>, &str)> = vec![
        (
            "..",
            archive(&[
                manifest_entry(),
                program(),
                ("com.example.net.sdPlugin/../evil", Entry::File(b"")),
            ])?,
            "leaves its folder",
        ),
        (
            "absolute path",
            {
                // The zip writer drops a leading /, so the name is set in
                // the headers afterwards.
                let mut bytes = archive(&[
                    manifest_entry(),
                    program(),
                    ("Xcom.example.net.sdPlugin/x", Entry::File(b"")),
                ])?;
                replace(
                    &mut bytes,
                    b"Xcom.example.net.sdPlugin/x",
                    b"/com.example.net.sdPlugin/x",
                );
                bytes
            },
            "is an absolute path",
        ),
        (
            "symbolic link",
            archive(&[
                manifest_entry(),
                program(),
                ("com.example.net.sdPlugin/key", Entry::Link("/etc/passwd")),
            ])?,
            "is a symbolic link",
        ),
        (
            "two top-level folders",
            archive(&[
                manifest_entry(),
                program(),
                (
                    "com.example.other.sdPlugin/manifest.json",
                    Entry::File(b"{}"),
                ),
            ])?,
            "two top-level folders",
        ),
        (
            "an entry outside the folder",
            archive(&[manifest_entry(), program(), ("README.md", Entry::File(b""))])?,
            "README.md is outside the plugin's folder",
        ),
        (
            "a folder not named for a plugin",
            archive(&[("net/manifest.json", Entry::File(text.as_bytes()))])?,
            "not a plugin folder",
        ),
        (
            "missing manifest",
            archive(&[program()])?,
            "has no manifest.json",
        ),
        (
            "missing program",
            archive(&[manifest_entry()])?,
            "its program bin/net is not in it",
        ),
        (
            "no program for this system",
            {
                let others: serde_json::Map<String, serde_json::Value> = [
                    ("mac", "CodePathMac"),
                    ("windows", "CodePathWin"),
                    ("linux", "CodePathLin"),
                ]
                .into_iter()
                .filter(|(platform, _)| *platform != PLATFORM)
                .map(|(_, field)| (field.to_owned(), "bin/net".into()))
                .collect();
                let text = manifest(Some("com.example.net"), others.into());
                archive(&[
                    (
                        "com.example.net.sdPlugin/manifest.json",
                        Entry::File(text.as_bytes()),
                    ),
                    program(),
                ])?
            },
            "names no program for this system",
        ),
        (
            "UUID mismatch",
            {
                let text = manifest(Some("com.example.other"), json!({ "CodePath": "bin/net" }));
                archive(&[
                    (
                        "com.example.net.sdPlugin/manifest.json",
                        Entry::File(text.as_bytes()),
                    ),
                    program(),
                ])?
            },
            "manifest's UUID is \"com.example.other\"",
        ),
        (
            "a name that isn't UTF-8",
            {
                let mut bytes = archive(&[
                    manifest_entry(),
                    program(),
                    ("com.example.net.sdPlugin/QQ", Entry::File(b"")),
                ])?;
                replace(&mut bytes, b"/QQ", b"/\xff\xfe");
                bytes
            },
            "is not UTF-8",
        ),
        (
            "a compression method BareDeck doesn't unpack",
            {
                let mut bytes = archive(&[manifest_entry(), program()])?;
                // BZip2, as 7-Zip can write it.
                declare_method(&mut bytes, "com.example.net.sdPlugin/bin/net", 12)?;
                bytes
            },
            "bin/net is compressed with",
        ),
        (
            "a control character in the UUID",
            {
                let text = manifest(None, json!({ "CodePath": "bin/net" }));
                archive(&[
                    (
                        "com.example\x1b[2Jnet.sdPlugin/manifest.json",
                        Entry::File(text.as_bytes()),
                    ),
                    ("com.example\x1b[2Jnet.sdPlugin/bin/net", Entry::File(b"")),
                ])?
            },
            "com.example\\u{1b}[2Jnet.sdPlugin/manifest.json\" holds control characters",
        ),
    ];
    for (case, bytes, reason) in cases {
        let error = refused(bytes);
        assert!(error.contains(reason), "{case}: {error}");
    }
    // Only Windows reads a \ in the program's path as a separator, and
    // BareDeck runs the path as written.
    if cfg!(not(windows)) {
        let text = manifest(Some("com.example.net"), json!({ "CodePath": "bin\\net" }));
        let error = refused(archive(&[
            (
                "com.example.net.sdPlugin/manifest.json",
                Entry::File(text.as_bytes()),
            ),
            program(),
        ])?);
        assert!(error.contains("written with \\"), "{error}");
    }
    Ok(())
}

/// Replaces every `from` in `bytes` with `to`, of the same length.
fn replace(bytes: &mut [u8], from: &[u8], to: &[u8]) {
    assert_eq!(from.len(), to.len());
    let mut at = 0;
    while let Some(found) = bytes[at..]
        .windows(from.len())
        .position(|window| window == from)
    {
        bytes[at + found..at + found + to.len()].copy_from_slice(to);
        at += found + to.len();
    }
}

#[test]
fn an_archive_over_the_caps_is_refused() -> Result<()> {
    // Too many entries, however small.
    let names: Vec<String> = (0..MAX_ENTRIES)
        .map(|index| format!("com.example.net.sdPlugin/imgs/{index}.png"))
        .collect();
    let extra: Vec<(&str, Entry)> = names
        .iter()
        .map(|name| (name.as_str(), Entry::File(b"")))
        .collect();
    let error = refused(good("1.2.0", &extra)?);
    assert!(error.contains("more than the 4096"), "{error}");

    // Headers that add up to more than 256 MB.
    let mut bytes = good(
        "1.2.0",
        &[("com.example.net.sdPlugin/big.bin", Entry::File(b"small"))],
    )?;
    declare_size(
        &mut bytes,
        "com.example.net.sdPlugin/big.bin",
        300 * 1024 * 1024,
    )?;
    let error = refused(bytes);
    assert!(error.contains("more than 256 MB"), "{error}");
    Ok(())
}

#[test]
fn a_header_that_understates_its_entry_stops_the_unpacking() -> Result<()> {
    let plugins = Scratch::new("understated")?;
    let mut bytes = good(
        "1.2.0",
        &[(
            "com.example.net.sdPlugin/imgs/key.png",
            Entry::File(&[7; 4096]),
        )],
    )?;
    declare_size(&mut bytes, "com.example.net.sdPlugin/imgs/key.png", 16)?;
    // The headers pass: only unpacking finds the entry is larger.
    let mut checked = check(bytes)?;
    let error = put(&plugins.0, &mut checked, &source(), Kind::Install)
        .err()
        .context("an understated entry was installed")?;
    assert!(format!("{error:#}").contains("imgs/key.png"), "{error:#}");
    // Neither the plugin nor the temporary folder is left.
    assert_eq!(plugins.names()?, Vec::<String>::new());
    Ok(())
}

#[test]
fn a_plugin_installs_with_its_program_runnable_and_where_it_came_from() -> Result<()> {
    let plugins = Scratch::new("installs")?;
    let mut checked = check(good(
        "1.2.0",
        &[
            ("com.example.net.sdPlugin/bin/helper", Entry::Setuid(b"")),
            ("com.example.net.sdPlugin/data", Entry::File(b"")),
        ],
    )?)?;
    let folder = put(&plugins.0, &mut checked, &source(), Kind::Install)?;
    assert_eq!(folder, plugins.0.join("com.example.net.sdPlugin"));
    assert_eq!(plugins.names()?, ["com.example.net.sdPlugin"]);
    assert_eq!(fs::read(folder.join("bin/net"))?, b"#!/bin/sh\n");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(folder.join("bin/net"))?.permissions().mode() & 0o777,
            0o755
        );
        // A helper the archive marks executable stays so, without setuid
        // or write access for others; a plain file isn't made executable.
        let mode = |name: &str| -> Result<u32> {
            Ok(fs::metadata(folder.join(name))?.permissions().mode() & 0o7777)
        };
        assert_eq!(mode("bin/helper")?, 0o755);
        assert_eq!(mode("data")? & 0o7111, 0);
    }
    let record: serde_json::Value = serde_json::from_slice(&fs::read(folder.join(SOURCE))?)?;
    assert_eq!(record["repository"], "github.com/example/net");
    assert_eq!(record["tag"], "v1.2.0");
    assert_eq!(record["asset"], "net.streamDeckPlugin");
    // An RFC 3339 time, read back by T3 Code's own parser, of about now.
    let installed = record["installed"]
        .as_str()
        .and_then(Stamp::from_iso)
        .context("installed is not an RFC 3339 time")?;
    assert!(installed.until(Stamp::now()) < Duration::from_secs(60));
    assert!(Stamp::now().until(installed) < Duration::from_secs(60));
    // BareDeck finds it as it finds any plugin.
    let plugin = read_plugin("com.example.net", &folder)?;
    assert_eq!(
        plugin.program.as_deref().ok(),
        Some(&*folder.join("bin/net"))
    );

    // Installing it again is refused, and points to update.
    let mut again = check(good("1.3.0", &[])?)?;
    let error = put(&plugins.0, &mut again, &source(), Kind::Install)
        .err()
        .context("installed over an installed plugin")?;
    assert!(
        format!("{error:#}").contains("baredeck plugin update com.example.net"),
        "{error:#}"
    );
    assert_eq!(read_plugin("com.example.net", &folder)?.version, "1.2.0");
    assert_eq!(plugins.names()?, ["com.example.net.sdPlugin"]);
    Ok(())
}

#[test]
fn an_update_replaces_the_whole_folder() -> Result<()> {
    let plugins = Scratch::new("update")?;
    let mut old = check(good(
        "1.2.0",
        &[("com.example.net.sdPlugin/old.txt", Entry::File(b"old"))],
    )?)?;
    put(&plugins.0, &mut old, &source(), Kind::Install)?;
    let folder = plugins.0.join("com.example.net.sdPlugin");
    // Something the old plugin wrote into its own folder.
    fs::write(folder.join("cache"), "old")?;

    let mut new = check(good(
        "1.3.0",
        &[("com.example.net.sdPlugin/new.txt", Entry::File(b"new"))],
    )?)?;
    assert_eq!(put(&plugins.0, &mut new, &source(), Kind::Update)?, folder);
    assert_eq!(read_plugin("com.example.net", &folder)?.version, "1.3.0");
    let mut names: Vec<String> = fs::read_dir(&folder)?
        .map(|entry| Ok(entry?.file_name().to_string_lossy().into_owned()))
        .collect::<Result<_>>()?;
    names.sort();
    assert_eq!(
        names,
        ["baredeck-source.json", "bin", "manifest.json", "new.txt"]
    );
    // No temporary folder, and no old plugin, is left beside it.
    assert_eq!(plugins.names()?, ["com.example.net.sdPlugin"]);
    Ok(())
}

#[test]
fn utc_times_are_rfc_3339() {
    assert_eq!(utc(0), "1970-01-01T00:00:00Z");
    assert_eq!(utc(951_825_600), "2000-02-29T12:00:00Z");
    assert_eq!(utc(1_796_563_845), "2026-12-06T13:30:45Z");
}

#[test]
fn text_from_an_archive_cannot_drive_the_terminal() {
    // Clearing the screen and returning to the line's start, as a plugin's
    // name could try before the confirmation.
    assert_eq!(shown("Net\x1b[2J\rwork"), "Net\\u{1b}[2J\\rwork");
    assert_eq!(shown("Network 1.2 ✓"), "Network 1.2 ✓");
}
