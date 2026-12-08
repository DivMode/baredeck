use std::env;

use serde_json::json;
use zip::{CompressionMethod, ZipWriter, write::SimpleFileOptions};

use super::*;
use crate::plugin::PLATFORM;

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
            plugin: None,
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
        plugin: None,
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
fn an_address_may_name_one_plugin_of_the_release() -> Result<()> {
    let grafana = || Repository {
        owner: "DivMode".into(),
        name: "baredeck".into(),
        plugin: Some("com.divmode.grafana".into()),
    };
    for (argument, tag) in [
        ("github.com/DivMode/baredeck/com.divmode.grafana", None),
        (
            "https://github.com/DivMode/baredeck/com.divmode.grafana/",
            None,
        ),
        ("github.com/DivMode/baredeck.git/com.divmode.grafana", None),
        (
            "github.com/DivMode/baredeck/com.divmode.grafana@v0.5.0",
            Some("v0.5.0"),
        ),
    ] {
        assert_eq!(
            parse(argument)?,
            (grafana(), tag.map(Into::into)),
            "{argument}"
        );
    }
    assert_eq!(
        parse("github.com/o/r/Com.Example_2.net-plugin")?
            .0
            .plugin
            .as_deref(),
        Some("Com.Example_2.net-plugin")
    );
    // Not a reverse-DNS UUID, or more after it.
    for argument in [
        "github.com/divmode/net-plugin/grafana",
        "github.com/divmode/net-plugin/.git",
        "github.com/divmode/net-plugin/com..grafana",
        "github.com/divmode/net-plugin/com.grafana.",
        "github.com/divmode/net-plugin/com.divmode.grafana/x",
        "github.com/divmode/net-plugin/com.divmode grafana",
        "github.com/divmode/net-plugin//",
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
    // A repository named without a plugin, as every one was before.
    fn choose_asset(release: &Release) -> Result<&Asset> {
        super::choose_asset(
            release,
            &parse("github.com/example/net")?.0,
            Some("aarch64-apple-darwin"),
        )
    }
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

/// The `.streamDeckPlugin` files a BareDeck release carries: each of
/// `plugins` for each of the four released targets, beside the archives.
fn first_party(plugins: &[&str]) -> Vec<String> {
    let mut names = vec![
        "baredeck-0.5.0-aarch64-apple-darwin.tar.gz".to_owned(),
        "sha256sums.txt".to_owned(),
    ];
    for plugin in plugins {
        for target in [
            "aarch64-apple-darwin",
            "x86_64-apple-darwin",
            "x86_64-unknown-linux-gnu",
            "aarch64-unknown-linux-gnu",
        ] {
            names.push(format!("{plugin}-{target}.streamDeckPlugin"));
        }
    }
    names
}

#[test]
fn a_release_of_several_plugins_gives_the_named_one_for_this_system() -> Result<()> {
    let choose = |address: &str, assets: &[String], target: Option<&str>| -> Result<String> {
        let names: Vec<&str> = assets.iter().map(String::as_str).collect();
        let release = release_of(&names)?;
        let repository = parse(address)?.0;
        Ok(choose_asset(&release, &repository, target)?.name.clone())
    };
    let error = |address: &str, assets: &[String], target: Option<&str>| -> Result<String> {
        match choose(address, assets, target) {
            Ok(name) => bail!("{address} chose {name}"),
            Err(error) => Ok(error.to_string()),
        }
    };
    let both = first_party(&["com.divmode.grafana", "com.divmode.unifi"]);
    for target in [
        "aarch64-apple-darwin",
        "x86_64-apple-darwin",
        "x86_64-unknown-linux-gnu",
        "aarch64-unknown-linux-gnu",
    ] {
        assert_eq!(
            choose(
                "github.com/DivMode/baredeck/com.divmode.unifi",
                &both,
                Some(target)
            )?,
            format!("com.divmode.unifi-{target}.streamDeckPlugin")
        );
    }
    // Several plugins, none named: the error says how to name one.
    let said = error(
        "github.com/DivMode/baredeck",
        &both,
        Some("x86_64-apple-darwin"),
    )?;
    assert!(
        said.contains("several plugins")
            && said.contains("as in github.com/DivMode/baredeck/com.divmode.grafana."),
        "{said}"
    );
    // One plugin, every target, none named: the one for this system.
    assert_eq!(
        choose(
            "github.com/DivMode/baredeck",
            &first_party(&["com.divmode.grafana"]),
            Some("aarch64-unknown-linux-gnu")
        )?,
        "com.divmode.grafana-aarch64-unknown-linux-gnu.streamDeckPlugin"
    );
    // A plugin the release doesn't hold.
    let said = error(
        "github.com/DivMode/baredeck/com.divmode.t3code",
        &both,
        Some("aarch64-apple-darwin"),
    )?;
    assert!(
        said.contains("has no file for the plugin com.divmode.t3code"),
        "{said}"
    );
    // Only other systems' files.
    let macs = [
        "com.divmode.grafana-aarch64-apple-darwin.streamDeckPlugin".to_owned(),
        "com.divmode.grafana-x86_64-apple-darwin.streamDeckPlugin".to_owned(),
    ];
    for address in [
        "github.com/DivMode/baredeck",
        "github.com/DivMode/baredeck/com.divmode.grafana",
    ] {
        let said = error(address, &macs, Some("x86_64-unknown-linux-gnu"))?;
        assert!(
            said.contains("none of its 2 ends in -x86_64-unknown-linux-gnu.streamDeckPlugin"),
            "{address}: {said}"
        );
        let said = error(address, &macs, None)?;
        assert!(
            said.contains("BareDeck's releases name none for"),
            "{address}: {said}"
        );
    }
    // A third party's one file named for its plugin, the UUID given.
    assert_eq!(
        choose(
            "github.com/example/net/com.example.net",
            &["com.example.net.streamDeckPlugin".to_owned()],
            Some("aarch64-apple-darwin")
        )?,
        "com.example.net.streamDeckPlugin"
    );
    // No plugin file left for this system: the release's one .zip.
    assert_eq!(
        choose(
            "github.com/example/net",
            &[
                "net-mac.streamDeckPlugin".to_owned(),
                "net-linux.streamDeckPlugin".to_owned(),
                "net.zip".to_owned()
            ],
            Some("aarch64-apple-darwin")
        )?,
        "net.zip"
    );
    // This build's own target is one the releases are named for.
    assert!(target().is_some());
    Ok(())
}

/// A release whose files are archives held in memory, as GitHub would
/// serve them: each a name and its bytes.
struct Files(Vec<(String, Vec<u8>)>);

impl Fetch for Files {
    fn release(&self, _: &Repository, _: Option<&str>) -> Result<Release> {
        let names: Vec<&str> = self.0.iter().map(|(name, _)| name.as_str()).collect();
        release_of(&names)
    }

    fn download(&self, asset: &Asset) -> Result<Vec<u8>> {
        self.0
            .iter()
            .find(|(name, _)| *name == asset.name)
            .map(|(_, bytes)| bytes.clone())
            .with_context(|| format!("the release has no {}", asset.name))
    }
}

/// A plugin archive whose folder is `<folder>.sdPlugin` and whose manifest
/// declares `uuid`.
fn plugin_archive(folder: &str, uuid: &str) -> Result<Vec<u8>> {
    let text = manifest(Some(uuid), json!({ "CodePath": "bin/net" }));
    archive(&[
        (
            &format!("{folder}.sdPlugin/manifest.json"),
            Entry::File(text.as_bytes()),
        ),
        (&format!("{folder}.sdPlugin/bin/net"), Entry::File(b"")),
    ])
}

#[test]
fn the_named_plugin_installs_and_updates_from_a_release_of_several() -> Result<()> {
    let plugins = Scratch::new("several")?;
    let ours = target().context("no release target for this system")?;
    let mut files = Vec::new();
    for uuid in ["com.divmode.grafana", "com.divmode.unifi"] {
        for target in [ours, "riscv64gc-unknown-linux-gnu"] {
            files.push((
                format!("{uuid}-{target}.streamDeckPlugin"),
                plugin_archive(uuid, uuid)?,
            ));
        }
    }
    let fetch = Files(files);
    let (repository, tag) = parse("github.com/DivMode/baredeck/com.divmode.unifi")?;
    let mut offer = look_up(&fetch, &plugins.0, repository, tag.as_deref(), None)?;
    assert_eq!(offer.checked.uuid, "com.divmode.unifi");
    assert_eq!(
        offer.asset.name,
        format!("com.divmode.unifi-{ours}.streamDeckPlugin")
    );
    let folder = offer.write(Kind::Install)?;
    let record: serde_json::Value = serde_json::from_slice(&fs::read(folder.join(SOURCE))?)?;
    assert_eq!(record["repository"], "github.com/DivMode/baredeck");
    assert_eq!(record["plugin"], "com.divmode.unifi");
    // An update takes the same plugin from the latest release.
    let repository = recorded(&plugins.0, "com.divmode.unifi")?;
    let offer = look_up(
        &fetch,
        &plugins.0,
        repository,
        None,
        Some("com.divmode.unifi"),
    )?;
    assert_eq!(
        offer.asset.name,
        format!("com.divmode.unifi-{ours}.streamDeckPlugin")
    );
    assert_eq!(offer.kind(), Kind::Update);
    Ok(())
}

#[test]
fn a_file_named_for_one_plugin_that_holds_another_is_refused() -> Result<()> {
    let plugins = Scratch::new("mislabelled")?;
    let ours = target().context("no release target for this system")?;
    // Named for com.example.net, but its folder and manifest are another
    // plugin's: it passes the archive's own checks.
    let fetch = Files(vec![(
        format!("com.example.net-{ours}.streamDeckPlugin"),
        plugin_archive("com.example.other", "com.example.other")?,
    )]);
    let (repository, tag) = parse("github.com/example/net/com.example.net")?;
    let error = look_up(&fetch, &plugins.0, repository, tag.as_deref(), None)
        .err()
        .context("another plugin was offered")?;
    assert!(
        format!("{error:#}").contains("holds the plugin com.example.other, not com.example.net"),
        "{error:#}"
    );
    // Without a plugin in the address it is offered, as any release's one
    // file is.
    let (repository, tag) = parse("github.com/example/net")?;
    let offer = look_up(&fetch, &plugins.0, repository, tag.as_deref(), None)?;
    assert_eq!(offer.checked.uuid, "com.example.other");
    assert_eq!(plugins.names()?, Vec::<String>::new());
    Ok(())
}

#[test]
fn a_source_record_from_before_the_plugin_field_still_reads() -> Result<()> {
    let plugins = Scratch::new("old-record")?;
    let folder = plugins.0.join("com.example.net.sdPlugin");
    fs::create_dir_all(&folder)?;
    fs::write(
        folder.join(SOURCE),
        r#"{
  "repository": "github.com/example/net",
  "tag": "v1.2.0",
  "asset": "net.streamDeckPlugin",
  "installed": "2026-12-01T10:00:00Z"
}"#,
    )?;
    assert_eq!(
        recorded(&plugins.0, "com.example.net")?,
        parse("github.com/example/net")?.0
    );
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
    // An address without a plugin writes the record as before.
    assert_eq!(record.get("plugin"), None);
    // An RFC 3339 time, parsed independently, of about now.
    let installed = record["installed"]
        .as_str()
        .context("installed is not a string")
        .and_then(rfc3339_seconds)?;
    // The test reads the clock itself, so a broken `now_seconds` can't agree with it.
    let now = i64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_secs(),
    )?;
    assert!(now.abs_diff(installed) < 60);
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

/// Parses an RFC 3339 timestamp with `toml::value::Datetime` into Unix seconds.
fn rfc3339_seconds(raw: &str) -> Result<i64> {
    use toml::value::{Datetime, Offset};

    let parsed: Datetime = raw.parse().context("installed is not an RFC 3339 time")?;
    let (Some(date), Some(time), Some(offset)) = (parsed.date, parsed.time, parsed.offset) else {
        bail!("installed is not an RFC 3339 timestamp: {raw}");
    };
    let second = time
        .second
        .context("installed RFC 3339 timestamp is missing seconds")?;
    let year = i64::from(date.year);
    let leap_days_before = |year: i64| {
        let previous = year - 1;
        previous.div_euclid(4) - previous.div_euclid(100) + previous.div_euclid(400)
    };
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let days_before_month = [0, 31, 59, 90, 120, 151, 181, 212, 243, 273, 304, 334];
    let days = 365 * (year - 1970) + leap_days_before(year) - leap_days_before(1970)
        + days_before_month[usize::from(date.month - 1)]
        + i64::from(date.day - 1)
        + i64::from(leap && date.month > 2);
    let offset_minutes = match offset {
        Offset::Z => 0,
        Offset::Custom { minutes } => i64::from(minutes),
    };
    Ok(days * 86_400
        + i64::from(time.hour) * 3600
        + (i64::from(time.minute) - offset_minutes) * 60
        + i64::from(second))
}

#[test]
fn text_from_an_archive_cannot_drive_the_terminal() {
    // Clearing the screen and returning to the line's start, as a plugin's
    // name could try before the confirmation.
    assert_eq!(shown("Net\x1b[2J\rwork"), "Net\\u{1b}[2J\\rwork");
    assert_eq!(shown("Network 1.2 ✓"), "Network 1.2 ✓");
}
