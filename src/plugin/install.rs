//! Installing and updating a plugin from a GitHub release (ADR 0006
//! decision 9): `baredeck plugin install
//! github.com/<owner>/<repo>[/<plugin uuid>][@<tag>]` and `baredeck plugin
//! update <plugin uuid>`, which run in the command's
//! own process, and the same from the window's Settings screen, which runs
//! each step on a thread of its own, only while the user installs. Both
//! take every step from here: `parse` or `recorded`, then `look_up`, then
//! `Offer::write` once the user confirms. The app touches the network for
//! plugins only when the user asks it to.
//!
//! The release's archive is checked from its list of entries, and its
//! manifest read in memory, before anything is written. Once the user
//! confirms, it is unpacked into a temporary folder inside the plugins
//! folder, so the final rename stays on one file system and the app never
//! sees a half-unpacked plugin under its own name.

use std::{
    collections::BTreeMap,
    fs,
    io::{self, BufRead, Cursor, IsTerminal, Read, Write},
    path::{Component, Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use serde::{Deserialize, Serialize};
use zip::{CompressionMethod, ZipArchive};

use super::{Manifest, code_path, merged_manifest, overlay_name, read_plugin};

/// The largest archive BareDeck downloads. The download stops as soon as it
/// passes this.
const MAX_DOWNLOAD: u64 = 64 * 1024 * 1024;
/// The most entries an archive may hold.
const MAX_ENTRIES: usize = 4096;
/// The most an archive may unpack to, all entries together: counted from
/// the entries' headers before installing, and again while unpacking.
const MAX_UNPACKED: u64 = 256 * 1024 * 1024;
/// The largest `manifest.json`, or `manifest.<os>.json`, read from an
/// archive.
const MAX_MANIFEST: u64 = 1024 * 1024;

/// The record, in an installed plugin's folder, of the release it came from.
pub(super) const SOURCE: &str = "baredeck-source.json";

/// Said before every install, by the command and the window (ADR 0006
/// decision 10).
pub const TRUST: &str = "A plugin is a program. It runs as you, with your access to your files, \
your network and your other programs, as it would under OpenDeck or Elgato's app. \
Install it only if you trust where it comes from.";

/// `baredeck plugin install`: installs the plugin in a GitHub repository's
/// latest release, or the release tagged `@<tag>`, or the plugin the address
/// names from a release that holds several, once the user confirms.
pub fn install(argument: &str) -> Result<()> {
    let (repository, tag) = parse(argument)?;
    let directory = super::directory()?;
    must_ask()?;
    let mut offer = look_up(
        &GitHub::for_terminal(),
        &directory,
        repository,
        tag.as_deref(),
        None,
    )?;
    offer.must_be_new()?;
    show(&offer);
    if !confirmed()? {
        println!("Not installed.");
        return Ok(());
    }
    let installed = offer.write(Kind::Install)?;
    done(&offer, &installed, Kind::Install);
    Ok(())
}

/// `baredeck plugin update`: installs the latest release of the repository
/// the plugin `uuid` was installed from, once the user confirms.
pub fn update(uuid: &str) -> Result<()> {
    let directory = super::directory()?;
    let repository = recorded(&directory, uuid)?;
    must_ask()?;
    let mut offer = look_up(
        &GitHub::for_terminal(),
        &directory,
        repository,
        None,
        Some(uuid),
    )?;
    show(&offer);
    if !confirmed()? {
        println!("Not updated.");
        return Ok(());
    }
    let installed = offer.write(Kind::Update)?;
    done(&offer, &installed, Kind::Update);
    Ok(())
}

/// The repository that the plugin `uuid`, in the plugins folder `directory`,
/// was installed from, as its `baredeck-source.json` records it. Refuses a
/// plugin that isn't installed, or wasn't installed from GitHub.
pub fn recorded(directory: &Path, uuid: &str) -> Result<Repository> {
    let folder = directory.join(format!("{uuid}.sdPlugin"));
    ensure!(
        exists(&folder)?,
        "No plugin {uuid} is installed: there is no {}.",
        folder.display()
    );
    let recorded = match fs::read(folder.join(SOURCE)) {
        Ok(bytes) => serde_json::from_slice::<Source>(&bytes)
            .with_context(|| format!("read {}", folder.join(SOURCE).display()))?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => bail!(
            "{uuid} wasn't installed from a GitHub repository ({} has no {SOURCE}), so BareDeck doesn't know where to update it from. To update it from GitHub, remove {} and install it with `baredeck plugin install github.com/<owner>/<repo>`.",
            folder.display(),
            folder.display()
        ),
        Err(error) => {
            return Err(error).with_context(|| format!("read {}", folder.join(SOURCE).display()));
        }
    };
    // The plugin the install's address named, if any, so the same one is
    // taken from a release that holds several.
    let address = match &recorded.plugin {
        Some(plugin) => format!("{}/{plugin}", recorded.repository),
        None => recorded.repository,
    };
    let (repository, _) =
        parse(&address).with_context(|| format!("the repository recorded in {SOURCE}"))?;
    Ok(repository)
}

/// Looks up the latest release of `repository`, or the one tagged `tag`,
/// downloads its asset and checks the archive, writing nothing. When the
/// address named a plugin, the archive must hold that plugin; with
/// `replacing`, the release must hold that plugin, as an update's must. The
/// offer knows whether the plugin is in the plugins folder `directory`
/// already, and its version there.
pub fn look_up(
    fetch: &dyn Fetch,
    directory: &Path,
    repository: Repository,
    tag: Option<&str>,
    replacing: Option<&str>,
) -> Result<Offer> {
    let release = fetch.release(&repository, tag)?;
    let asset = choose_asset(&release, &repository, target())?.clone();
    let checked = check(fetch.download(&asset)?)?;
    if let Some(plugin) = &repository.plugin {
        ensure!(
            checked.uuid == *plugin,
            "{} in the release {} of {} holds the plugin {}, not {plugin}, which the address names, so BareDeck doesn't install it.",
            asset.name,
            release.tag_name,
            repository.id(),
            checked.uuid
        );
    }
    if let Some(uuid) = replacing {
        ensure!(
            checked.uuid == uuid,
            "The latest release of {} holds the plugin {}, not {uuid}, so it can't update {uuid}.",
            repository.id(),
            checked.uuid
        );
    }
    let target = directory.join(checked.folder());
    let installed = if exists(&target)? {
        // A link is a plugin someone put there on purpose, such as a build
        // they work on; BareDeck replaces only folders, as it leaves a
        // linked bundled plugin alone.
        ensure!(
            !fs::symlink_metadata(&target)
                .with_context(|| format!("look at {}", target.display()))?
                .file_type()
                .is_symlink(),
            "{} is a link, which BareDeck doesn't replace. To install this release, remove the link first.",
            target.display()
        );
        Some(Present {
            version: match read_plugin(&checked.uuid, &target) {
                Ok(plugin) => plugin.version,
                Err(error) => format!("unknown ({error:#})"),
            },
            // An unreadable record counts as none, which the window warns of.
            from: fs::read(target.join(SOURCE))
                .ok()
                .and_then(|bytes| serde_json::from_slice::<Source>(&bytes).ok())
                .map(|source| source.repository),
        })
    } else {
        None
    };
    Ok(Offer {
        repository,
        release,
        asset,
        checked,
        directory: directory.to_owned(),
        installed,
    })
}

/// A release that passed the checks, to install once the user confirms.
pub struct Offer {
    repository: Repository,
    release: Release,
    asset: Asset,
    checked: Checked,
    /// The plugins folder it goes into.
    directory: PathBuf,
    /// The copy installed now, when the plugin is installed already.
    installed: Option<Present>,
}

/// The copy of a plugin installed already.
struct Present {
    version: String,
    /// The repository its `baredeck-source.json` names; `None` for a copy
    /// not installed from GitHub, such as a bundled one or one copied in.
    from: Option<String>,
}

impl Offer {
    /// An update when the plugin is installed already, or else an install.
    pub fn kind(&self) -> Kind {
        if self.installed.is_some() {
            Kind::Update
        } else {
            Kind::Install
        }
    }

    /// Refuses, as `install` does, a plugin that is installed already.
    fn must_be_new(&self) -> Result<()> {
        ensure!(
            self.installed.is_none(),
            "{} is already installed, in {}. To install this release over it, run `baredeck plugin update {}`.",
            self.checked.uuid,
            self.target().display(),
            self.checked.uuid
        );
        Ok(())
    }

    /// The plugin's folder once installed.
    fn target(&self) -> PathBuf {
        self.directory.join(self.checked.folder())
    }

    /// What will be installed, as the confirmation shows it: the repository,
    /// the release and its file, the plugin's name, UUID and version, the
    /// version installed now when there is one, and the program it will
    /// run. Text from the archive is escaped (`shown`).
    pub fn facts(&self) -> Vec<(&'static str, String)> {
        let mut facts = vec![
            ("Repository", self.repository.id()),
            (
                "Release",
                format!("{} ({})", self.release.tag_name, self.asset.name),
            ),
            ("Plugin", shown(&self.checked.name)),
            ("UUID", shown(&self.checked.uuid)),
            ("Version", shown(&self.checked.version)),
        ];
        if let Some(present) = &self.installed {
            facts.push(("Installed", shown(&present.version)));
            facts.push((
                "Installed from",
                present
                    .from
                    .as_deref()
                    .map_or_else(|| "not from GitHub".to_owned(), shown),
            ));
        }
        let program = self
            .checked
            .program
            .split('/')
            .fold(self.target(), |path, part| path.join(part));
        facts.push(("Program", shown(&program.display().to_string())));
        facts
    }

    /// Where the installed copy came from, when that isn't the repository
    /// looked up. Updating then hands another source's program the
    /// plugin's settings, keys among them, so the window warns of it.
    /// `baredeck plugin update` never meets this: it looks up the recorded
    /// repository, and `install` refuses an installed plugin.
    pub fn other_source(&self) -> Option<String> {
        let present = self.installed.as_ref()?;
        match present.from.as_deref() {
            // GitHub's owner and repository names ignore case.
            Some(from) if from.eq_ignore_ascii_case(&self.repository.id()) => None,
            Some(from) => Some(shown(from)),
            None => Some("somewhere other than GitHub".to_owned()),
        }
    }

    /// Installs it, as a new plugin or over the installed one (`put`), and
    /// returns its folder.
    pub fn write(&mut self, kind: Kind) -> Result<PathBuf> {
        let source = Source::new(&self.repository, &self.release, &self.asset);
        put(&self.directory, &mut self.checked, &source, kind)
    }

    /// Says what was installed, once `write` put it in `installed`.
    pub fn outcome(&self, installed: &Path, kind: Kind) -> String {
        format!(
            "{} {} {} in {}.",
            match kind {
                Kind::Install => "Installed",
                Kind::Update => "Updated",
            },
            shown(&self.checked.name),
            shown(&self.checked.version),
            installed.display()
        )
    }
}

/// A GitHub repository, and the plugin to take from a release of it that
/// holds several, when the address names one.
#[derive(Debug, PartialEq, Eq)]
pub struct Repository {
    owner: String,
    name: String,
    /// The plugin's UUID, from `github.com/<owner>/<repo>/<plugin uuid>`.
    plugin: Option<String>,
}

impl Repository {
    /// How the source record names it: `github.com/<owner>/<repo>`.
    fn id(&self) -> String {
        format!("github.com/{}/{}", self.owner, self.name)
    }
}

/// The repository, with the plugin when one is named, and the release tag
/// when one is named, in `argument`: `github.com/<owner>/<repo>`, which may
/// start with `https://` and whose `<repo>` may end with `.git`, then
/// `/<plugin uuid>` and `/`, then `@<tag>`.
pub fn parse(argument: &str) -> Result<(Repository, Option<String>)> {
    let refuse = || {
        anyhow!(
            "{argument:?} is not a GitHub repository. Give it as github.com/<owner>/<repo>, \
             optionally followed by /<plugin UUID> and @<tag>."
        )
    };
    // Neither an owner nor a repository has an @ in its name, so the first
    // one starts the tag.
    let (path, tag) = match argument.split_once('@') {
        Some((path, tag)) => {
            ensure!(!tag.is_empty(), "{argument:?} names no tag after the @.");
            (path, Some(tag.to_owned()))
        }
        None => (argument, None),
    };
    let path = path.strip_prefix("https://").unwrap_or(path);
    let path = path.strip_prefix("github.com/").ok_or_else(refuse)?;
    let path = path.strip_suffix('/').unwrap_or(path);
    let mut parts = path.split('/');
    let (Some(owner), Some(name), plugin, None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(refuse());
    };
    let name = name.strip_suffix(".git").unwrap_or(name);
    // GitHub's rules: letters, digits, `-`, `_` and `.`, and never `.` or
    // `..` alone, which would change the address's path.
    let allowed = |part: &str| {
        !part.is_empty()
            && !part.bytes().all(|byte| byte == b'.')
            && part
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte))
    };
    // A plugin's UUID is reverse-DNS, such as `com.divmode.grafana`: the
    // same characters, in at least two parts between dots, none empty. So
    // a path such as `/releases` is still not an address.
    let reverse_dns = |part: &str| {
        allowed(part) && part.contains('.') && part.split('.').all(|label| !label.is_empty())
    };
    if !allowed(owner) || !allowed(name) || plugin.is_some_and(|plugin| !reverse_dns(plugin)) {
        return Err(refuse());
    }
    Ok((
        Repository {
            owner: owner.to_owned(),
            name: name.to_owned(),
            plugin: plugin.map(str::to_owned),
        },
        tag,
    ))
}

/// A release, as GitHub's API describes it.
#[derive(Debug, Deserialize)]
pub struct Release {
    tag_name: String,
    assets: Vec<Asset>,
}

/// A file attached to a release.
#[derive(Clone, Debug, Deserialize)]
pub struct Asset {
    name: String,
    browser_download_url: String,
    size: u64,
}

/// The asset to install from `release` of `repository`, on the system
/// whose target triple is `target`. Among the release's `.streamDeckPlugin`
/// files: when the address names a plugin, only `<uuid>.streamDeckPlugin`
/// and `<uuid>-*.streamDeckPlugin`; then, when more than one is left, only
/// those ending `-<target>.streamDeckPlugin`, as BareDeck's own releases name
/// each first-party plugin's file for each system. Exactly one left is the
/// asset, or else the release's one `.zip`. Names compare ignoring case.
fn choose_asset<'a>(
    release: &'a Release,
    repository: &Repository,
    target: Option<&str>,
) -> Result<&'a Asset> {
    const PLUGIN: &str = ".streamDeckPlugin";
    let ending = |end: &str| -> Vec<&Asset> {
        release
            .assets
            .iter()
            .filter(|asset| ends_with_ignoring_case(&asset.name, end))
            .collect()
    };
    let mut plugins = ending(PLUGIN);
    if let Some(uuid) = &repository.plugin {
        plugins.retain(|asset| {
            match (asset.name.get(..uuid.len()), asset.name.get(uuid.len()..)) {
                (Some(start), Some(rest)) => {
                    start.eq_ignore_ascii_case(uuid)
                        && (rest.eq_ignore_ascii_case(PLUGIN) || rest.starts_with('-'))
                }
                _ => false,
            }
        });
    }
    let named = plugins.len();
    let ours = target.map(|target| format!("-{target}{PLUGIN}"));
    if named > 1 {
        plugins.retain(|asset| {
            ours.as_deref()
                .is_some_and(|ours| ends_with_ignoring_case(&asset.name, ours))
        });
    }
    if let [asset] = plugins[..] {
        return Ok(asset);
    }
    if let [asset] = ending(".zip")[..] {
        return Ok(asset);
    }
    let names: Vec<&str> = release
        .assets
        .iter()
        .map(|asset| asset.name.as_str())
        .collect();
    let why = match (&repository.plugin, &ours) {
        (Some(uuid), _) if named == 0 => format!(
            "has no file for the plugin {uuid}, named {uuid}{PLUGIN} or {uuid}-<target>{PLUGIN}"
        ),
        (_, Some(ours)) if named > 1 && plugins.is_empty() => {
            format!("has no {PLUGIN} file for this system: none of its {named} ends in {ours}")
        }
        (_, None) if named > 1 => format!(
            "has no {PLUGIN} file for this system: BareDeck's releases name none for {} on {}",
            std::env::consts::OS,
            std::env::consts::ARCH
        ),
        (None, Some(ours)) if plugins.len() > 1 => {
            // An example from the first file: its name without the target.
            let name = &plugins[0].name;
            let example = name
                .len()
                .checked_sub(ours.len())
                .and_then(|end| name.get(..end))
                .unwrap_or("<plugin UUID>");
            format!(
                "holds several plugins for this system. Name the one to install after the \
                 repository, as in {}/{example}",
                repository.id()
            )
        }
        _ => "has no single .streamDeckPlugin or .zip file to install".to_owned(),
    };
    bail!(
        "The release {} {why}. Its files: {}.",
        release.tag_name,
        if names.is_empty() {
            "none".to_owned()
        } else {
            names.join(", ")
        }
    )
}

/// Whether `name` ends with `end`, ignoring the case of ASCII letters.
fn ends_with_ignoring_case(name: &str, end: &str) -> bool {
    name.len() >= end.len()
        && name.as_bytes()[name.len() - end.len()..].eq_ignore_ascii_case(end.as_bytes())
}

/// The target triple BareDeck's releases name this system's files with,
/// `<uuid>-<target>.streamDeckPlugin`, as built: `None` where BareDeck has
/// no name for it, so no such file is ever taken as this system's.
fn target() -> Option<&'static str> {
    match (std::env::consts::ARCH, std::env::consts::OS) {
        ("aarch64", "macos") => Some("aarch64-apple-darwin"),
        ("x86_64", "macos") => Some("x86_64-apple-darwin"),
        ("x86_64", "linux") => Some("x86_64-unknown-linux-gnu"),
        ("aarch64", "linux") => Some("aarch64-unknown-linux-gnu"),
        ("x86_64", "windows") => Some("x86_64-pc-windows-msvc"),
        ("aarch64", "windows") => Some("aarch64-pc-windows-msvc"),
        _ => None,
    }
}

/// Where releases and their files come from: GitHub, or a test's own.
pub trait Fetch: Send + Sync {
    /// The repository's latest release, or the one tagged `tag`.
    fn release(&self, repository: &Repository, tag: Option<&str>) -> Result<Release>;
    /// The asset's bytes.
    fn download(&self, asset: &Asset) -> Result<Vec<u8>>;
}

/// GitHub's API and downloads, over HTTPS. It holds nothing between
/// requests: each makes its own client.
pub struct GitHub {
    /// Says on standard output when it downloads, as the command does.
    terminal: bool,
}

impl GitHub {
    /// For the window, which says nothing on standard output.
    pub fn for_app() -> Self {
        Self { terminal: false }
    }

    /// For `baredeck plugin`.
    fn for_terminal() -> Self {
        Self { terminal: true }
    }
}

impl Fetch for GitHub {
    fn release(&self, repository: &Repository, tag: Option<&str>) -> Result<Release> {
        release(&agent(), repository, tag)
    }

    /// The asset's bytes, up to `MAX_DOWNLOAD`.
    fn download(&self, asset: &Asset) -> Result<Vec<u8>> {
        let too_big = || {
            anyhow!(
                "{} is larger than {} MB, the most BareDeck downloads for a plugin.",
                asset.name,
                MAX_DOWNLOAD / 1024 / 1024
            )
        };
        if asset.size > MAX_DOWNLOAD {
            return Err(too_big());
        }
        if self.terminal {
            println!("Downloading {}…", asset.name);
        }
        let mut response = agent()
            .get(&asset.browser_download_url)
            .call()
            .map_err(no_answer)?;
        match response.status().as_u16() {
            200 => {}
            status @ (403 | 429) => bail!(refused(status, &response)),
            status => bail!(
                "GitHub answered HTTP {status} when asked for {}.",
                asset.name
            ),
        }
        let mut bytes = Vec::new();
        // Stop one byte past the cap, whatever the asset's listed size said.
        response
            .body_mut()
            .as_reader()
            .take(MAX_DOWNLOAD + 1)
            .read_to_end(&mut bytes)
            .with_context(|| format!("download {}", asset.name))?;
        if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > MAX_DOWNLOAD {
            return Err(too_big());
        }
        Ok(bytes)
    }
}

/// The HTTPS client for GitHub. It sends BareDeck's name and version, and
/// nothing about the user: no token, no cookie.
fn agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .https_only(true)
        .http_status_as_error(false)
        .user_agent(format!("BareDeck/{}", env!("CARGO_PKG_VERSION")))
        .timeout_connect(Some(Duration::from_secs(30)))
        .timeout_recv_response(Some(Duration::from_secs(30)))
        // A download may take long on a slow line, but not stall: each read
        // must bring something within this.
        .timeout_per_read(Some(Duration::from_secs(30)))
        .build()
        .into()
}

/// The repository's latest release, or the one tagged `tag`.
fn release(agent: &ureq::Agent, repository: &Repository, tag: Option<&str>) -> Result<Release> {
    let base = format!(
        "https://api.github.com/repos/{}/{}/releases",
        repository.owner, repository.name
    );
    let url = match tag {
        Some(tag) => format!("{base}/tags/{}", url_component(tag)),
        None => format!("{base}/latest"),
    };
    let mut response = agent
        .get(&url)
        .header("Accept", "application/vnd.github+json")
        .call()
        .map_err(no_answer)?;
    match response.status().as_u16() {
        200 => {}
        404 => bail!(match tag {
            Some(tag) => format!(
                "GitHub has no release tagged {tag} in {}, or no such repository, or it is private.",
                repository.id()
            ),
            None => format!(
                "GitHub has no release of {}: it has none, or only pre-releases, which BareDeck \
                 installs only when named with @<tag>, or there is no such repository, or it is \
                 private.",
                repository.id()
            ),
        }),
        status @ (403 | 429) => bail!(refused(status, &response)),
        status => bail!("GitHub answered HTTP {status} when asked for {url}."),
    }
    let body = response
        .body_mut()
        .read_to_vec()
        .map_err(|error| anyhow!("Could not read GitHub's answer: {error}"))?;
    serde_json::from_slice(&body).context("GitHub's answer doesn't describe a release")
}

/// Why a request didn't reach GitHub or get an answer.
fn no_answer(error: ureq::Error) -> anyhow::Error {
    anyhow!("Could not reach GitHub: {error}")
}

/// What to say when GitHub refuses a request with 403 or 429: almost always
/// its limit on requests without an account, with when it resets if the
/// answer says.
fn refused(status: u16, response: &ureq::http::Response<ureq::Body>) -> String {
    let header = |name: &str| {
        response
            .headers()
            .get(name)?
            .to_str()
            .ok()?
            .trim()
            .parse::<u64>()
            .ok()
    };
    let reset = header("x-ratelimit-reset")
        .or_else(|| header("retry-after").map(|seconds| now_seconds().saturating_add(seconds)));
    let mut message = format!(
        "GitHub refused the request (HTTP {status}). It limits how often a program may ask it \
         without an account, and that limit is probably used up."
    );
    match reset {
        Some(reset) => message.push_str(&format!(" It resets at {}.", utc(reset))),
        None => message.push_str(" Try again later."),
    }
    message
}

/// `text` for a path segment of an address, every byte other than letters,
/// digits and `-._~` percent-encoded.
fn url_component(text: &str) -> String {
    text.bytes()
        .map(|byte| {
            if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
                char::from(byte).to_string()
            } else {
                format!("%{byte:02X}")
            }
        })
        .collect()
}

/// An archive that passed the checks, with what it installs.
struct Checked {
    archive: ZipArchive<Cursor<Vec<u8>>>,
    /// The plugin's UUID: its folder's name without `.sdPlugin`.
    uuid: String,
    name: String,
    version: String,
    /// The program BareDeck will run, inside the plugin's folder, with `/`
    /// between its parts.
    program: String,
}

impl Checked {
    /// The plugin's folder: `<uuid>.sdPlugin`.
    fn folder(&self) -> String {
        format!("{}.sdPlugin", self.uuid)
    }
}

/// The parts of an entry's path, once it is known to stay inside the folder
/// it is unpacked to: a UTF-8 name without control characters, not
/// absolute, without `..`, and not a symbolic link by the Unix mode in its
/// external attributes. The installer
/// checks every entry with it before installing, and again while unpacking.
fn entry_parts(name: &[u8], attributes: u32) -> Result<Vec<&str>, String> {
    let name = std::str::from_utf8(name).map_err(|_| {
        format!(
            "an entry's name, {}, is not UTF-8",
            String::from_utf8_lossy(name)
        )
    })?;
    // Every message and path that names it is then safe to print.
    if name.chars().any(char::is_control) {
        return Err(format!("{name:?} holds control characters"));
    }
    const TYPE: u32 = 0o170_000;
    const LINK: u32 = 0o120_000;
    if (attributes >> 16) & TYPE == LINK {
        return Err(format!("{name} is a symbolic link"));
    }
    if name.starts_with(['/', '\\']) {
        return Err(format!("{name} is an absolute path"));
    }
    let parts: Vec<&str> = name
        .split(['/', '\\'])
        .filter(|part| !part.is_empty() && *part != ".")
        .collect();
    for part in &parts {
        if *part == ".." {
            return Err(format!("{name} leaves its folder (..)"));
        }
        // A part this system reads as a drive or a root, such as `C:` on
        // Windows, would make the path absolute.
        if !matches!(
            Path::new(part).components().collect::<Vec<_>>()[..],
            [Component::Normal(_)]
        ) {
            return Err(format!("{name} is an absolute path"));
        }
    }
    if parts.is_empty() {
        return Err(format!("an entry has no name ({name:?})"));
    }
    Ok(parts)
}

/// Checks an archive from its list of entries and its manifest, read in
/// memory, without unpacking anything. It must hold one `<uuid>.sdPlugin`
/// folder and nothing else, within the caps, with a manifest that names a
/// program BareDeck can run on this system, and that program.
fn check(bytes: Vec<u8>) -> Result<Checked> {
    // The reason may quote the archive's names, which anyone can publish.
    let cannot = |reason: String| anyhow!("The archive can't be installed: {}.", shown(&reason));
    let mut archive = ZipArchive::new(Cursor::new(bytes)).context("read the archive")?;
    if archive.len() > MAX_ENTRIES {
        return Err(cannot(format!(
            "it holds {} entries, more than the {MAX_ENTRIES} BareDeck installs",
            archive.len()
        )));
    }
    let mut top: Option<String> = None;
    let mut total: u64 = 0;
    // The files in the plugin's folder, by their path inside it, to the
    // index of their entry.
    let mut files: BTreeMap<String, usize> = BTreeMap::new();
    for index in 0..archive.len() {
        let entry = archive.by_index_data(index).context("read the archive")?;
        let parts = entry_parts(entry.name_raw(), entry.external_attributes()).map_err(cannot)?;
        // Plugins are zipped with deflate, or stored; anything else, or an
        // encrypted entry, would only fail once the user had said yes.
        if entry.encrypted() {
            return Err(cannot(format!("{} is encrypted", parts.join("/"))));
        }
        if !entry.is_dir()
            && !matches!(
                entry.compression(),
                CompressionMethod::Stored | CompressionMethod::Deflated
            )
        {
            return Err(cannot(format!(
                "{} is compressed with {}, which BareDeck doesn't unpack: only stored or deflate entries are",
                parts.join("/"),
                entry.compression()
            )));
        }
        if parts.len() == 1 && !entry.is_dir() {
            return Err(cannot(format!(
                "{} is outside the plugin's folder",
                parts[0]
            )));
        }
        match &top {
            None => top = Some(parts[0].to_owned()),
            Some(top) if top == parts[0] => {}
            Some(top) => {
                return Err(cannot(format!(
                    "it holds two top-level folders, {top} and {}, where a plugin has one",
                    parts[0]
                )));
            }
        }
        total = total.saturating_add(entry.size());
        if total > MAX_UNPACKED {
            return Err(cannot(format!(
                "it unpacks to more than {} MB, the most BareDeck installs",
                MAX_UNPACKED / 1024 / 1024
            )));
        }
        if !entry.is_dir() {
            files.insert(parts[1..].join("/"), index);
        }
    }
    let top = top.ok_or_else(|| cannot("it is empty".to_owned()))?;
    let uuid = top
        .strip_suffix(".sdPlugin")
        .filter(|uuid| !uuid.is_empty())
        .ok_or_else(|| {
            cannot(format!(
                "its folder {top} is not a plugin folder, named <uuid>.sdPlugin"
            ))
        })?
        .to_owned();
    let manifest = *files
        .get("manifest.json")
        .ok_or_else(|| cannot(format!("{top} has no manifest.json")))?;
    let text = String::from_utf8(read_entry(&mut archive, manifest)?)
        .map_err(|_| cannot("its manifest.json is not UTF-8".to_owned()))?;
    let overlay = match files.get(&overlay_name()) {
        Some(&index) => Some(read_entry(&mut archive, index)?),
        None => None,
    };
    let value = merged_manifest(&text, overlay.as_deref())?;
    if let Some(declared) = value.get("UUID")
        && declared.as_str() != Some(uuid.as_str())
    {
        return Err(cannot(format!(
            "its folder names the plugin {uuid}, but its manifest's UUID is {declared}"
        )));
    }
    let manifest: Manifest = serde_json::from_value(value).context("parse manifest.json")?;
    let program = code_path(&manifest)
        .map_err(|reason| cannot(format!("BareDeck can't run it on this system: {reason}")))?;
    // BareDeck runs the program at the path joined as written, and only
    // Windows reads a `\` there as a separator.
    if cfg!(not(windows)) && program.contains('\\') {
        return Err(cannot(format!(
            "its program {program} is written with \\, which this system doesn't read as a \
             folder separator"
        )));
    }
    let program = program
        .split(['/', '\\'])
        .filter(|part| !part.is_empty() && *part != ".")
        .collect::<Vec<_>>()
        .join("/");
    if !files.contains_key(&program) {
        return Err(cannot(format!("its program {program} is not in it")));
    }
    Ok(Checked {
        archive,
        uuid,
        name: manifest.name,
        version: manifest.version,
        program,
    })
}

/// The entry at `index`, read into memory, up to `MAX_MANIFEST`.
fn read_entry(archive: &mut ZipArchive<Cursor<Vec<u8>>>, index: usize) -> Result<Vec<u8>> {
    let entry = archive.by_index(index).context("read the archive")?;
    let name = shown(&String::from_utf8_lossy(entry.name_raw()));
    let mut bytes = Vec::new();
    entry
        .take(MAX_MANIFEST + 1)
        .read_to_end(&mut bytes)
        .with_context(|| format!("read {name} from the archive"))?;
    ensure!(
        u64::try_from(bytes.len()).unwrap_or(u64::MAX) <= MAX_MANIFEST,
        "The archive can't be installed: {name} is larger than {} MB.",
        MAX_MANIFEST / 1024 / 1024
    );
    Ok(bytes)
}

/// Shows what will be installed and says that a plugin runs as the user.
fn show(offer: &Offer) {
    println!();
    for (name, value) in offer.facts() {
        println!("{:<16}{value}", format!("{name}:"));
    }
    println!();
    println!("{TRUST}");
    println!();
}

/// Refuses unless the user can be asked: standard input must be a terminal.
fn must_ask() -> Result<()> {
    ensure!(
        io::stdin().is_terminal(),
        "BareDeck asks before it installs a plugin, because a plugin is a program that runs as \
         you, and standard input is not a terminal, so it can't ask. Run the command in a terminal."
    );
    Ok(())
}

/// Asks `Install it? [y/N]`; only `y` or `yes` is a yes.
fn confirmed() -> Result<bool> {
    print!("Install it? [y/N] ");
    io::stdout().flush().context("write to the terminal")?;
    let mut answer = String::new();
    io::stdin()
        .lock()
        .read_line(&mut answer)
        .context("read the answer")?;
    Ok(matches!(answer.trim().to_lowercase().as_str(), "y" | "yes"))
}

/// `text`, from an archive anyone can publish, with its control characters
/// escaped, so it can't move the cursor or rewrite what the terminal shows.
fn shown(text: &str) -> String {
    text.chars()
        .map(|character| {
            if character.is_control() {
                character.escape_default().to_string()
            } else {
                character.to_string()
            }
        })
        .collect()
}

/// Says where the plugin went and when BareDeck uses it.
fn done(offer: &Offer, installed: &Path, kind: Kind) {
    println!("{}", offer.outcome(installed, kind));
    match kind {
        Kind::Install => println!(
            "A running BareDeck uses it for keys that name its actions the next time it looks \
             plugins up: when deck.toml changes, when you edit the deck in the window, or when \
             the window shows its list of plugins."
        ),
        Kind::Update => println!(
            "If BareDeck is running, quit it and open it again: the copy of the plugin it runs \
             now is the old version, and its files are gone."
        ),
    }
}

/// Where an installed plugin came from, kept in its folder as
/// `baredeck-source.json` for `update`. It lives there, not in the plugin's
/// state file, because the running app owns that file.
#[derive(Debug, Serialize, Deserialize)]
struct Source {
    repository: String,
    /// The plugin the address named, so `update` takes the same one from a
    /// release that holds several. Absent from records written before it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    plugin: Option<String>,
    tag: String,
    asset: String,
    /// When it was installed, in RFC 3339.
    installed: String,
}

impl Source {
    fn new(repository: &Repository, release: &Release, asset: &Asset) -> Self {
        Self {
            repository: repository.id(),
            plugin: repository.plugin.clone(),
            tag: release.tag_name.clone(),
            asset: asset.name.clone(),
            installed: utc(now_seconds()),
        }
    }
}

/// Whether this installs a new plugin or replaces an installed one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Install,
    Update,
}

/// Installs `checked` into the plugins folder `directory` and returns its
/// folder: `put_with`, unpacking the archive and writing the source record.
fn put(directory: &Path, checked: &mut Checked, source: &Source, kind: Kind) -> Result<PathBuf> {
    let (uuid, program) = (checked.uuid.clone(), checked.program.clone());
    put_with(directory, &uuid, &program, kind, |temporary| {
        unpack(checked, temporary)?;
        let folder = temporary.join(checked.folder());
        let record = serde_json::to_vec_pretty(source).context("write the source record")?;
        fs::write(folder.join(SOURCE), record)
            .with_context(|| format!("write {}", folder.join(SOURCE).display()))
    })
}

/// Installs the plugin `uuid` into the plugins folder `directory` and
/// returns its folder. `write` makes `<uuid>.sdPlugin` inside a new
/// temporary folder there, which it is given; then `program`, the path
/// inside the plugin's folder with `/` between its parts, is made
/// executable, and the plugin's folder is renamed into place: for an update,
/// the installed folder is first renamed aside, and put back if the new one
/// can't be renamed in. Whatever happens, the temporary folder, with the
/// old plugin in it after an update, is removed, and nothing else is. An
/// archive (`baredeck plugin install` and `update`) and a plugin bundled
/// with BareDeck are both put in place this way.
pub(super) fn put_with(
    directory: &Path,
    uuid: &str,
    program: &str,
    kind: Kind,
    write: impl FnOnce(&Path) -> Result<()>,
) -> Result<PathBuf> {
    fs::create_dir_all(directory)
        .with_context(|| format!("create the plugins folder {}", directory.display()))?;
    let target = directory.join(format!("{uuid}.sdPlugin"));
    match kind {
        Kind::Install => ensure!(
            !exists(&target)?,
            "{uuid} is already installed, in {}. Update it with `baredeck plugin update {uuid}`.",
            target.display(),
        ),
        Kind::Update => ensure!(
            exists(&target)?,
            "{uuid} is not installed: there is no {}.",
            target.display()
        ),
    }
    let temporary = directory.join(format!(".baredeck-install-{}", random()?));
    fs::create_dir(&temporary)
        .with_context(|| format!("create the temporary folder {}", temporary.display()))?;
    let mut keep = false;
    let result =
        write(&temporary).and_then(|()| place(&temporary, &target, uuid, program, kind, &mut keep));
    if keep {
        // The old plugin is still in it and could not be put back.
        return result.with_context(|| {
            format!(
                "the plugin that was installed is in {}",
                temporary.join(PREVIOUS).display()
            )
        });
    }
    if let Err(error) = fs::remove_dir_all(&temporary) {
        // Whether or not the plugin is in place, only the leftovers stay.
        eprintln!(
            "Couldn't remove the temporary folder {} ({error}); you can delete it.",
            temporary.display()
        );
    }
    result
}

/// The name, inside the temporary folder, of the plugin folder an update
/// replaces.
const PREVIOUS: &str = "previous";

/// `put_with`'s steps once the plugin's folder is written in `temporary`.
/// Sets `keep` when the old plugin is left in `temporary`, so the caller
/// must not remove it.
fn place(
    temporary: &Path,
    target: &Path,
    uuid: &str,
    program: &str,
    kind: Kind,
    keep: &mut bool,
) -> Result<PathBuf> {
    let folder = temporary.join(format!("{uuid}.sdPlugin"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let program = program
            .split('/')
            .fold(folder.clone(), |path, part| path.join(part));
        fs::set_permissions(&program, fs::Permissions::from_mode(0o755))
            .with_context(|| format!("make {} executable", program.display()))?;
    }
    #[cfg(not(unix))]
    let _ = program;
    match kind {
        Kind::Install => {
            ensure!(
                !exists(target)?,
                "{uuid} was installed meanwhile, in {}.",
                target.display()
            );
            fs::rename(&folder, target)
                .with_context(|| format!("move the plugin to {}", target.display()))?;
        }
        Kind::Update => {
            let previous = temporary.join(PREVIOUS);
            fs::rename(target, &previous).with_context(|| {
                format!(
                    "move {} aside (on Windows, quit BareDeck first, so the plugin isn't running)",
                    target.display()
                )
            })?;
            if let Err(error) = fs::rename(&folder, target) {
                if let Err(back) = fs::rename(&previous, target) {
                    *keep = true;
                    return Err(anyhow!(back).context(format!(
                        "move the new plugin to {} ({error}), then put the old one back",
                        target.display()
                    )));
                }
                return Err(
                    anyhow!(error).context(format!("move the new plugin to {}", target.display()))
                );
            }
        }
    }
    Ok(target.to_owned())
}

/// Unpacks the checked archive into `into`, checking every entry again as it
/// goes, and every entry's size against its header and the total cap. Any
/// problem stops it.
fn unpack(checked: &mut Checked, into: &Path) -> Result<()> {
    let top = checked.folder();
    let mut total: u64 = 0;
    for index in 0..checked.archive.len() {
        let mut entry = checked
            .archive
            .by_index(index)
            .context("read the archive")?;
        let parts = entry_parts(entry.name_raw(), entry.external_attributes())
            .map_err(|reason| anyhow!("The archive can't be installed: {}.", shown(&reason)))?;
        let name = shown(&parts.join("/"));
        ensure!(
            parts[0] == top && (parts.len() > 1 || entry.is_dir()),
            "The archive can't be installed: {name} is outside the plugin's folder."
        );
        let path = parts
            .iter()
            .fold(into.to_path_buf(), |path, part| path.join(part));
        if entry.is_dir() {
            fs::create_dir_all(&path).with_context(|| format!("create {}", path.display()))?;
            continue;
        }
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
        }
        let declared = entry.size();
        let mut file =
            fs::File::create_new(&path).with_context(|| format!("create {}", path.display()))?;
        // A file the archive marks executable, such as a helper the program
        // starts, stays executable. Nothing else of the archive's mode is
        // kept: no setuid, and no write access for others.
        #[cfg(unix)]
        if entry.unix_mode().is_some_and(|mode| mode & 0o111 != 0) {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(fs::Permissions::from_mode(0o755))
                .with_context(|| format!("make {} executable", path.display()))?;
        }
        // One byte more than the header allows, or than is left of the
        // total, shows the header understated the entry.
        let allowed = declared.min(MAX_UNPACKED - total);
        let written = io::copy(&mut (&mut entry).take(allowed + 1), &mut file)
            .with_context(|| format!("unpack {name}"))?;
        ensure!(
            written <= allowed,
            "The archive can't be installed: {name} holds more than its header says, or the archive unpacks to more than {} MB.",
            MAX_UNPACKED / 1024 / 1024
        );
        total += written;
    }
    Ok(())
}

/// Whether anything, even a broken link, is at `path`.
fn exists(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error).with_context(|| format!("look for {}", path.display())),
    }
}

/// A random name part, so two installs never share a temporary folder.
fn random() -> Result<String> {
    let mut bytes = [0u8; 8];
    getrandom::fill(&mut bytes)
        .map_err(|error| anyhow!("generate a temporary folder name: {error}"))?;
    Ok(format!("{:016x}", u64::from_be_bytes(bytes)))
}

/// Seconds since 1970, in UTC.
fn now_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// `seconds` since 1970 as an RFC 3339 time in UTC, such as
/// `2026-12-06T21:30:00Z`. The date is Howard Hinnant's `civil_from_days`.
fn utc(seconds: u64) -> String {
    let days = i64::try_from(seconds / 86_400).unwrap_or(i64::MAX / 2) + 719_468;
    let time = seconds % 86_400;
    let era = days.div_euclid(146_097);
    let day_of_era = days - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_index + 2) / 5 + 1;
    let month = if month_index < 10 {
        month_index + 3
    } else {
        month_index - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        time / 3600,
        time % 3600 / 60,
        time % 60
    )
}

// The window's tests build archives and releases with its helpers.
#[cfg(test)]
pub(crate) mod tests;
