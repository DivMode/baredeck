//! Plugins (ADR 0006): OpenAction `.sdPlugin` folders in
//! `~/.config/baredeck/plugins`, each a native program. This part finds the
//! plugin behind each plugin key and reads its manifest. It reads only the
//! manifests of plugins whose actions the deck names, on a blocking thread,
//! and only while the deck has plugin keys. Apart from installing the
//! plugins that come with BareDeck once when it opens (`bundled`), a deck
//! without them never touches the folder. The window reads every manifest
//! (`installed`) only while it lists the plugins. `host` runs the plugins.

pub mod bundled;
pub mod cost;
pub mod fields;
mod host;
pub mod install;
mod protocol;
mod store;

use host::{Host, Slot};
use store::Store;

use std::{
    cmp::Reverse,
    collections::{BTreeMap, BTreeSet},
    env, fs,
    hash::{DefaultHasher, Hash, Hasher},
    io::{self, Read},
    path::{Component, Path, PathBuf},
    sync::Arc,
    time::SystemTime,
};

use anyhow::{Context, Result};
use serde::Deserialize;
use serde_json::Value;
use tokio::sync::mpsc;

use crate::{
    config::{Config, KEYS, Key},
    device::Press,
    state::{PluginFace, PluginNote},
};

/// Where plugins are installed: beside the default deck.toml, whichever deck
/// file is open.
pub fn directory() -> Result<PathBuf> {
    Ok(crate::window::default_config()?.with_file_name("plugins"))
}

/// The largest image BareDeck takes from a plugin, as a file or in a
/// message (ADR 0006 decision 11).
pub const MAX_IMAGE: usize = 1024 * 1024;

/// An installed plugin, as its manifest describes it.
#[derive(Debug)]
pub struct Plugin {
    pub uuid: String,
    pub folder: PathBuf,
    pub name: String,
    pub version: String,
    /// The program BareDeck runs, inside `folder`, or why it can't run this
    /// plugin on this system.
    pub program: Result<PathBuf, String>,
    /// When the program's file was last written, when the system says. An
    /// update writes a new one, so the host tells the plugin it runs from
    /// one put in its place (`host::replaced`).
    pub written: Option<SystemTime>,
    actions: BTreeMap<String, ManifestAction>,
}

/// One of a plugin's actions, with what its manifest says each state shows.
#[derive(Debug, PartialEq, Eq)]
pub struct Action {
    pub name: String,
    pub states: Vec<State>,
    /// Whether a key with two states switches between them when it is
    /// pressed, as Elgato's app and OpenDeck do.
    pub automatic_states: bool,
}

/// What a state shows until the plugin says otherwise.
#[derive(Debug, PartialEq, Eq)]
pub struct State {
    pub image: Option<Image>,
    pub title: Option<String>,
    pub show_title: bool,
}

/// A PNG, JPEG or SVG for a key, hashed once so faces compare cheaply. A
/// raster image is decoded when it is drawn; an SVG is drawn once, when the
/// image is made, which is always off the deck's loop (`Image::parse`).
#[derive(Clone, Debug)]
pub struct Image {
    hash: u64,
    bytes: Arc<[u8]>,
    kind: ImageKind,
}

/// What an image's bytes turned out to be.
#[derive(Clone, Debug)]
pub enum ImageKind {
    /// A raster image, decoded when it is drawn: PNG or JPEG are drawn.
    Raster,
    /// An SVG, already drawn: premultiplied RGBA pixels at the window
    /// preview's size, which a key's face only copies.
    Svg(Arc<[u8]>),
    /// Neither: why it can't be drawn.
    Unreadable(String),
}

impl Image {
    /// The image, when `bytes` carry a raster image's signature; otherwise
    /// the bytes back, for `parse`. Cheap enough for the deck's loop: a hash
    /// and a signature check.
    pub fn raster(bytes: Vec<u8>) -> Result<Self, Vec<u8>> {
        if image::guess_format(&bytes).is_err() {
            return Err(bytes);
        }
        Ok(Self::with(bytes, ImageKind::Raster))
    }

    /// The image `bytes` hold, an SVG drawn. Drawing can take as long as the
    /// SVG is complex, so this runs only off the deck's loop.
    pub fn parse(bytes: Vec<u8>) -> Self {
        // A raster image's signature decides, so a PNG never reaches the SVG
        // parser.
        Self::raster(bytes).unwrap_or_else(|bytes| {
            let kind = match crate::render::draw_svg(&bytes) {
                Ok(drawn) => ImageKind::Svg(drawn),
                Err(reason) => ImageKind::Unreadable(reason),
            };
            Self::with(bytes, kind)
        })
    }

    fn with(bytes: Vec<u8>, kind: ImageKind) -> Self {
        let mut hasher = DefaultHasher::new();
        bytes.hash(&mut hasher);
        Self {
            hash: hasher.finish(),
            bytes: bytes.into(),
            kind,
        }
    }

    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    pub fn kind(&self) -> &ImageKind {
        &self.kind
    }

    /// Why the image can't be drawn, when it can't be.
    pub fn trouble(&self) -> Option<&str> {
        match &self.kind {
            ImageKind::Unreadable(reason) => Some(reason),
            _ => None,
        }
    }
}

// Only the original image crosses the editor pipe. Rebuild the derived hash
// and SVG pixels on the editor's reader thread, never on the deck's loop.
impl serde::Serialize for Image {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use base64::prelude::*;
        serializer.serialize_str(&BASE64_STANDARD.encode(self.bytes()))
    }
}

impl<'de> Deserialize<'de> for Image {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use base64::prelude::*;
        let bytes = BASE64_STANDARD
            .decode(String::deserialize(deserializer)?)
            .map_err(serde::de::Error::custom)?;
        Ok(Self::parse(bytes))
    }
}

impl PartialEq for Image {
    fn eq(&self, other: &Self) -> bool {
        self.hash == other.hash && self.bytes == other.bytes
    }
}

impl Eq for Image {}

impl Hash for Image {
    fn hash<H: Hasher>(&self, state: &mut H) {
        state.write_u64(self.hash);
    }
}

/// A plugin the deck uses, for the window's plugin list (ADR 0006
/// decision 11).
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, Deserialize)]
pub struct InUse {
    pub uuid: String,
    /// Its name from its manifest, or its UUID when that can't be used.
    pub name: String,
    pub condition: Condition,
}

/// What a plugin the deck uses is doing.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, Deserialize)]
pub enum Condition {
    /// Started, and not connected yet. A program that never connects still
    /// costs while it runs, so its cost is read too.
    Starting { pid: Option<u32> },
    /// Connected. `pid` is the process BareDeck started for it, while that
    /// runs; the window reads its cost by this ID.
    Running { pid: Option<u32> },
    /// Stopped, and started again after a pause.
    NotRunning,
    /// BareDeck can't run it: why.
    CannotRun(String),
}

impl Condition {
    /// A plugin can already be using resources before it connects.
    pub fn pid(&self) -> Option<u32> {
        match self {
            Self::Starting { pid } | Self::Running { pid } => *pid,
            Self::NotRunning | Self::CannotRun(_) => None,
        }
    }
}

/// What a plugin key's action turned out to be.
#[derive(Clone, Debug)]
pub enum Lookup {
    Found {
        plugin: Arc<Plugin>,
        action: Arc<Action>,
    },
    /// No installed plugin declares the action.
    Missing,
    /// The plugin the action belongs to has a manifest that can't be used.
    Broken { plugin: String, reason: String },
}

/// The actions `keys` name, each once.
pub fn actions<'a>(keys: impl IntoIterator<Item = &'a Key>) -> BTreeSet<String> {
    keys.into_iter()
        .filter_map(|key| match key {
            Key::Plugin { action, .. } => Some(action.clone()),
            _ => None,
        })
        .collect()
}

/// Prefer the longest matching folder UUID. For non-matching UUIDs both
/// callers retain the lexical folder order from `folders` as the tie-breaker.
fn action_priority(action: &str, uuid: &str) -> Reverse<Option<usize>> {
    Reverse(
        action
            .strip_prefix(uuid)
            .filter(|rest| rest.starts_with('.'))
            .map(|_| uuid.len()),
    )
}

/// Finds the plugin behind each of `actions` in `directory`. By Elgato's
/// naming rule an action's UUID starts with its plugin's UUID, so only the
/// folders named that way are read; the others are read only for an action
/// none of those declares.
pub fn find(directory: &Path, actions: &BTreeSet<String>) -> BTreeMap<String, Lookup> {
    let folders = match folders(directory) {
        Ok(folders) => folders,
        Err(error) => {
            let reason = format!("{:#}", error.context("read the plugins folder"));
            return actions
                .iter()
                .map(|action| {
                    let lookup = Lookup::Broken {
                        plugin: String::new(),
                        reason: reason.clone(),
                    };
                    (action.clone(), lookup)
                })
                .collect();
        }
    };
    let mut read: BTreeMap<&str, Result<Arc<Plugin>, String>> = BTreeMap::new();
    #[expect(
        clippy::expect_used,
        reason = "manifest is called only with keys of folders, below"
    )]
    let mut manifest = |uuid: &str| {
        read.entry(folders.get_key_value(uuid).expect("a listed folder").0)
            .or_insert_with(|| {
                read_plugin(uuid, &folders[uuid])
                    .map(Arc::new)
                    .map_err(|error| format!("{error:#}"))
            })
            .clone()
    };
    actions
        .iter()
        .map(|action| {
            let mut candidates: Vec<_> = folders
                .keys()
                .map(|uuid| (action_priority(action, uuid), uuid))
                .collect();
            candidates.sort_unstable();
            let mut broken = None;
            for (Reverse(prefix), uuid) in candidates {
                match manifest(uuid) {
                    Ok(plugin) => {
                        if let Some(declared) = plugin.actions.get(action) {
                            let found = Arc::new(load_action(&plugin.folder, declared));
                            let lookup = Lookup::Found {
                                plugin,
                                action: found,
                            };
                            return (action.clone(), lookup);
                        }
                    }
                    Err(reason) if prefix.is_some() && broken.is_none() => {
                        broken = Some(Lookup::Broken {
                            plugin: uuid.clone(),
                            reason,
                        });
                    }
                    Err(_) => {}
                }
            }
            (action.clone(), broken.unwrap_or(Lookup::Missing))
        })
        .collect()
}

/// An installed plugin, as the window lists it to choose an action from.
#[derive(Clone, Debug, PartialEq)]
pub struct Installed {
    pub uuid: String,
    /// Its name from its manifest, or its folder's name when that can't be
    /// used.
    pub name: String,
    /// Its actions, by name.
    pub actions: Vec<Offered>,
    /// Why BareDeck can't run it, when it can't: its manifest can't be used,
    /// or its program can't run on this system.
    pub cannot_run: Option<String>,
    /// Its settings as `baredeck.json` describes them, or why that file
    /// can't be used; `None` when it has none (ADR 0006 decision 6).
    pub fields: Option<Result<fields::Fields, String>>,
    /// Whether its folder records the GitHub release it came from
    /// (`baredeck-source.json`), so the window offers to update it.
    pub source: bool,
}

/// One of an installed plugin's actions, as its manifest describes it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Offered {
    pub uuid: String,
    pub name: String,
    /// What the action shows, in the manifest's words (`Tooltip`).
    pub tooltip: Option<String>,
    /// Whether the plugin offers it for a key, so the window lists it to
    /// choose. A key in deck.toml may still name one it doesn't.
    pub for_keys: bool,
}

/// Every plugin installed in `directory`, by name, with its actions and the
/// fields its `baredeck.json` describes, including the ones BareDeck can't
/// run, with why. It reads every manifest there, so it runs off the window's
/// thread, and only while the window lists the plugins (ADR 0006 decision 1).
/// A missing folder has no plugins.
pub fn installed(directory: &Path) -> Result<Vec<Installed>> {
    let mut installed: Vec<Installed> = folders(directory)?
        .into_iter()
        .map(|(uuid, folder)| {
            let source = folder.join(install::SOURCE).is_file();
            match read_plugin(&uuid, &folder) {
                Ok(plugin) => {
                    let mut actions: Vec<Offered> = plugin
                        .actions
                        .values()
                        .map(|action| Offered {
                            uuid: action.uuid.clone(),
                            name: action.name.clone(),
                            tooltip: action.tooltip.clone().filter(|tooltip| !tooltip.is_empty()),
                            // Not an action the plugin hides, nor one only for a
                            // dial.
                            for_keys: action.visible_in_actions_list
                                && action.controllers.as_ref().is_none_or(|controllers| {
                                    controllers.iter().any(|controller| controller == "Keypad")
                                }),
                        })
                        .collect();
                    actions.sort_by(|a, b| a.name.cmp(&b.name));
                    Installed {
                        cannot_run: plugin.program.err(),
                        name: plugin.name,
                        actions,
                        fields: fields::read(&folder),
                        source,
                        uuid,
                    }
                }
                Err(error) => Installed {
                    name: format!("{uuid}.sdPlugin"),
                    actions: Vec::new(),
                    cannot_run: Some(format!("{error:#}")),
                    fields: None,
                    source,
                    uuid,
                },
            }
        })
        .collect();
    // A manually installed manifest can declare another plugin's action.
    // Only the owner chosen by find may offer it or edit its key settings.
    let mut owners = BTreeMap::new();
    for (index, plugin) in installed.iter().enumerate() {
        for action in &plugin.actions {
            let rank = (action_priority(&action.uuid, &plugin.uuid), index);
            let owner = owners.entry(action.uuid.clone()).or_insert(rank);
            *owner = rank.min(*owner);
        }
    }
    for (index, plugin) in installed.iter_mut().enumerate() {
        plugin
            .actions
            .retain(|action| owners[&action.uuid].1 == index);
    }
    installed.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(installed)
}

/// The plugin folders in `directory`, by plugin UUID. A missing folder has
/// no plugins.
fn folders(directory: &Path) -> Result<BTreeMap<String, PathBuf>> {
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(error) => return Err(error.into()),
    };
    let mut folders = BTreeMap::new();
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        if let Some(uuid) = name
            .to_str()
            .and_then(|name| name.strip_suffix(".sdPlugin"))
        {
            folders.insert(uuid.to_owned(), entry.path());
        }
    }
    Ok(folders)
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Manifest {
    name: String,
    version: String,
    actions: Vec<ManifestAction>,
    #[serde(rename = "OS")]
    os: Vec<Os>,
    code_path: Option<String>,
    code_paths: Option<BTreeMap<String, String>>,
    code_path_mac: Option<String>,
    code_path_win: Option<String>,
    code_path_lin: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct ManifestAction {
    #[serde(rename = "UUID")]
    uuid: String,
    name: String,
    tooltip: Option<String>,
    /// False for an action the plugin keeps out of the list of actions to
    /// choose from.
    #[serde(default = "shown_in_list")]
    visible_in_actions_list: bool,
    /// Where the action can go: `Keypad`, `Encoder`, or both; a key when
    /// missing.
    controllers: Option<Vec<String>>,
    #[serde(default)]
    states: Vec<ManifestState>,
    #[serde(default)]
    disable_automatic_states: bool,
}

fn shown_in_list() -> bool {
    true
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct ManifestState {
    image: Option<String>,
    title: Option<String>,
    show_title: Option<bool>,
}

/// `declared` with each state's image read from `folder`. An image that is
/// missing, too big or outside the folder leaves its state without one.
fn load_action(folder: &Path, declared: &ManifestAction) -> Action {
    let mut states: Vec<State> = declared
        .states
        .iter()
        .map(|state| State {
            image: state
                .image
                .as_deref()
                .and_then(|path| read_image(folder, path)),
            title: state.title.clone().filter(|title| !title.is_empty()),
            show_title: state.show_title.unwrap_or(true),
        })
        .collect();
    // Every action has at least one state.
    if states.is_empty() {
        states.push(State {
            image: None,
            title: None,
            show_title: true,
        });
    }
    Action {
        name: declared.name.clone(),
        automatic_states: !declared.disable_automatic_states,
        states,
    }
}

/// The image a manifest or `setImage` names: a path inside the plugin's
/// folder, usually without its extension, which is then looked for as
/// `.svg`, `@2x.png` and `.png`, as OpenDeck does. It reads files, so it runs
/// off the deck's loop.
fn read_image(folder: &Path, path: &str) -> Option<Image> {
    if !inside(path) {
        return None;
    }
    let lower = path.to_lowercase();
    let candidates = if [".png", ".jpg", ".jpeg", ".svg"]
        .iter()
        .any(|end| lower.ends_with(end))
    {
        vec![folder.join(path)]
    } else {
        vec![
            folder.join(format!("{path}.svg")),
            folder.join(format!("{path}@2x.png")),
            folder.join(format!("{path}.png")),
        ]
    };
    candidates.into_iter().find_map(|candidate| {
        // Read with a cap, not after checking the size: a pipe, or a link to
        // a device, has no size.
        let mut bytes = Vec::new();
        fs::File::open(candidate)
            .ok()?
            .take(MAX_IMAGE as u64 + 1)
            .read_to_end(&mut bytes)
            .ok()?;
        (bytes.len() <= MAX_IMAGE).then(|| Image::parse(bytes))
    })
}

/// Whether `path` stays inside the folder it is relative to.
fn inside(path: &str) -> bool {
    Path::new(path)
        .components()
        .all(|part| matches!(part, Component::Normal(_) | Component::CurDir))
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Os {
    platform: String,
}

/// The name a manifest's `OS` list gives this system.
pub(crate) const PLATFORM: &str = if cfg!(target_os = "macos") {
    "mac"
} else if cfg!(windows) {
    "windows"
} else {
    "linux"
};

/// This build's target, as a manifest's `CodePaths` names it.
const TARGET: Option<&str> = if cfg!(all(target_arch = "aarch64", target_os = "macos")) {
    Some("aarch64-apple-darwin")
} else if cfg!(all(target_arch = "x86_64", target_os = "macos")) {
    Some("x86_64-apple-darwin")
} else if cfg!(all(target_arch = "x86_64", windows)) {
    Some("x86_64-pc-windows-msvc")
} else if cfg!(all(target_arch = "aarch64", windows)) {
    Some("aarch64-pc-windows-msvc")
} else if cfg!(all(
    target_arch = "x86_64",
    target_os = "linux",
    target_env = "gnu"
)) {
    Some("x86_64-unknown-linux-gnu")
} else if cfg!(all(
    target_arch = "aarch64",
    target_os = "linux",
    target_env = "gnu"
)) {
    Some("aarch64-unknown-linux-gnu")
} else {
    None
};

/// The file whose fields override `manifest.json`'s on this system.
fn overlay_name() -> String {
    format!("manifest.{}.json", env::consts::OS)
}

/// `manifest.json`'s `text` with `overlay`, the bytes of
/// `manifest.<os>.json`, laid over it when there is one. A folder on disk and
/// an archive being installed are both read this way.
fn merged_manifest(text: &str, overlay: Option<&[u8]>) -> Result<Value> {
    let mut value: Value =
        serde_json::from_str(text.trim_start_matches('\u{feff}')).context("parse manifest.json")?;
    if let Some(bytes) = overlay {
        merge(
            &mut value,
            serde_json::from_slice(bytes).with_context(|| format!("parse {}", overlay_name()))?,
        );
    }
    Ok(value)
}

/// Reads the plugin in `folder`: its `manifest.json`, with
/// `manifest.<os>.json` laid over it when there is one.
fn read_plugin(uuid: &str, folder: &Path) -> Result<Plugin> {
    let text = fs::read_to_string(folder.join("manifest.json")).context("read manifest.json")?;
    let overlay = overlay_name();
    let overlay = match fs::read(folder.join(&overlay)) {
        Ok(bytes) => Some(bytes),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error).with_context(|| format!("read {overlay}")),
    };
    let manifest: Manifest = serde_json::from_value(merged_manifest(&text, overlay.as_deref())?)
        .context("parse manifest.json")?;
    let program = program(&manifest, folder);
    let written = program
        .as_ref()
        .ok()
        .and_then(|path| fs::metadata(path).ok()?.modified().ok());
    Ok(Plugin {
        uuid: uuid.to_owned(),
        folder: folder.to_owned(),
        program,
        written,
        name: manifest.name,
        version: manifest.version,
        actions: manifest
            .actions
            .into_iter()
            .map(|action| (action.uuid.clone(), action))
            .collect(),
    })
}

/// The program to run in `folder`, as `code_path` chooses it, when it is
/// there.
fn program(manifest: &Manifest, folder: &Path) -> Result<PathBuf, String> {
    let path = code_path(manifest)?;
    let program = folder.join(path);
    if !program.is_file() {
        return Err(format!("its program {path} is missing"));
    }
    Ok(program)
}

/// The path, inside the plugin's folder, of the program to run, chosen as
/// OpenDeck chooses it: `CodePaths` for this target, then the code path for
/// this system, then `CodePath`. A folder on disk and an archive being
/// installed are both checked this way.
fn code_path(manifest: &Manifest) -> Result<&str, String> {
    if !manifest.os.iter().any(|os| os.platform == PLATFORM) {
        return Err(
            if manifest.os.iter().all(|os| os.platform == "windows") && !manifest.os.is_empty() {
                "it only runs on Windows".to_owned()
            } else {
                "it does not run on this system".to_owned()
            },
        );
    }
    let path = TARGET
        .and_then(|target| manifest.code_paths.as_ref()?.get(target))
        .or(match PLATFORM {
            "mac" => manifest.code_path_mac.as_ref(),
            "windows" => manifest.code_path_win.as_ref(),
            _ => manifest.code_path_lin.as_ref(),
        })
        .or(manifest.code_path.as_ref())
        .ok_or("its manifest names no program for this system")?;
    let lower = path.to_lowercase();
    if [".js", ".mjs", ".cjs"]
        .iter()
        .any(|end| lower.ends_with(end))
    {
        return Err("it is a JavaScript plugin, which needs Node.js".to_owned());
    }
    if [".html", ".htm", ".xhtml"]
        .iter()
        .any(|end| lower.ends_with(end))
    {
        return Err("it is a web page plugin, which needs a web view".to_owned());
    }
    if !inside(path) {
        return Err(format!("its program {path} is outside the plugin's folder"));
    }
    Ok(path.as_str())
}

/// Lays `patch` over `target` as a JSON merge patch (RFC 7396), as OpenDeck
/// lays `manifest.<os>.json` over `manifest.json`.
fn merge(target: &mut Value, patch: Value) {
    let Value::Object(patch) = patch else {
        *target = patch;
        return;
    };
    if !target.is_object() {
        *target = Value::Object(serde_json::Map::new());
    }
    #[expect(clippy::unreachable, reason = "target was made an object above")]
    let Value::Object(target) = target else {
        unreachable!("made an object above")
    };
    for (name, value) in patch {
        if value.is_null() {
            target.remove(&name);
        } else {
            merge(target.entry(name).or_insert(Value::Null), value);
        }
    }
}

/// What a plugin key shows while its plugin gives it nothing to show.
pub fn face(action: &str, lookup: Option<&Lookup>) -> PluginFace {
    let short = || action.rsplit('.').next().unwrap_or(action).to_owned();
    let (name, note) = match lookup {
        None => (short(), PluginNote::Finding),
        Some(Lookup::Missing) => (short(), PluginNote::NotInstalled),
        Some(Lookup::Broken { .. }) => (short(), PluginNote::CannotRun),
        Some(Lookup::Found { plugin, action }) => (
            action.name.clone(),
            if plugin.program.is_ok() {
                PluginNote::NotRunning
            } else {
                PluginNote::CannotRun
            },
        ),
    };
    PluginFace {
        action: action.to_owned(),
        name,
        note,
        shown: None,
    }
}

/// Why `lookup` leaves its key unable to run, for the log.
pub fn trouble(action: &str, lookup: &Lookup) -> Option<String> {
    match lookup {
        Lookup::Found { plugin, .. } => plugin.program.as_ref().err().map(|reason| {
            format!(
                "The plugin {} ({}) for {action} can't run: {reason}.",
                plugin.name, plugin.uuid
            )
        }),
        Lookup::Missing => Some(format!("No installed plugin has the action {action}.")),
        Lookup::Broken { plugin, reason } if plugin.is_empty() => Some(format!(
            "Could not look for the plugin of {action}: {reason}."
        )),
        Lookup::Broken { plugin, reason } => Some(format!(
            "The plugin {plugin} for {action} can't be used: {reason}."
        )),
    }
}

/// The deck's plugins: finding the plugin behind each plugin key and, while
/// a key's plugin can run, the host that runs it. A deck with no plugin keys
/// has neither a lookup nor a host.
pub struct Plugins {
    finder: Finder,
    host: Option<Host>,
    /// What plugins saved; it outlasts the host, which writes to it.
    store: Store,
}

impl Plugins {
    pub fn new() -> Self {
        Self {
            finder: Finder::new(directory()),
            host: None,
            store: Store::new(host::state_directory()),
        }
    }

    /// Uses `config` from now on: looks for its keys' plugins again, and
    /// runs the ones found so far.
    pub fn want(&mut self, config: &Config) {
        self.finder.want(&config.keys);
        self.run(config);
    }

    /// Starts the host for the keys whose plugins can run, gives it those
    /// keys, or stops it when there are none.
    fn run(&mut self, config: &Config) {
        let slots = self.finder.slots(&config.keys);
        if slots.iter().any(Option::is_some) {
            self.host
                .get_or_insert_with(|| Host::start(self.store.clone()))
                .show(slots, config.plugins.clone(), &config.file);
        } else {
            self.host = None;
        }
    }

    /// Waits until what a plugin key shows may have changed: a lookup came
    /// in, or a plugin changed a face. Cancel-safe.
    pub async fn changed(&mut self, config: &Config) {
        tokio::select! {
            () = self.finder.found() => self.run(config),
            () = hosted(&mut self.host) => {}
        }
    }

    /// What each of `keys` shows from its plugin; `None` for other keys.
    pub fn faces(&self, keys: &[Key; KEYS]) -> [Option<PluginFace>; KEYS] {
        let found = self.finder.faces(keys);
        let hosted = self.host.as_ref().map(|host| host.faces.borrow().clone());
        std::array::from_fn(|index| {
            let own = found[index].as_ref()?;
            hosted
                .as_ref()
                .and_then(|faces| faces[index].clone())
                .filter(|face| face.action == own.action)
                .or_else(|| found[index].clone())
        })
    }

    /// The plugins `keys` use, by UUID: the ones BareDeck can't run, and
    /// what the host's are doing. Empty for a deck with no plugin keys.
    pub fn in_use(&self, keys: &[Key; KEYS]) -> Vec<InUse> {
        let mut listed: BTreeMap<String, InUse> = self
            .finder
            .cannot_run(keys)
            .into_iter()
            .map(|plugin| (plugin.uuid.clone(), plugin))
            .collect();
        if let Some(host) = &self.host {
            for plugin in host.in_use.borrow().iter() {
                listed.insert(plugin.uuid.clone(), plugin.clone());
            }
        }
        listed.into_values().collect()
    }

    pub fn press(&self, index: usize, press: Press) {
        if let Some(host) = &self.host {
            host.press(index, press);
        }
    }

    /// The window's Restart: plugin `uuid` is stopped and started again at
    /// once. A plugin no host runs, as one BareDeck can't run, is left alone.
    pub fn restart(&self, uuid: &str) {
        if let Some(host) = &self.host {
            host.restart(uuid);
        }
    }
}

/// Waits until the host changes a face or its list of plugins.
async fn hosted(host: &mut Option<Host>) {
    if let Some(host) = host {
        let changed = tokio::select! {
            changed = host.faces.changed() => changed,
            changed = host.in_use.changed() => changed,
        };
        if changed.is_ok() {
            return;
        }
    }
    std::future::pending().await
}

/// A lookup's result, numbered so a later lookup's result wins.
type Found = (u64, BTreeMap<String, Lookup>);

/// The deck's plugin lookups. It reads the plugins folder on a blocking
/// thread each time the deck's config changes while it has plugin keys, and
/// never otherwise.
pub struct Finder {
    directory: Result<PathBuf, String>,
    /// The number of the latest lookup.
    latest: u64,
    lookups: BTreeMap<String, Lookup>,
    send: mpsc::UnboundedSender<Found>,
    found: mpsc::UnboundedReceiver<Found>,
}

impl Finder {
    pub fn new(directory: Result<PathBuf>) -> Self {
        let (send, found) = mpsc::unbounded_channel();
        Self {
            directory: directory.map_err(|error| format!("{error:#}")),
            latest: 0,
            lookups: BTreeMap::new(),
            send,
            found,
        }
    }

    /// Looks for the plugins behind `keys` again, unless they have none: the
    /// deck calls it when its config changes, so a plugin installed by hand
    /// shows once deck.toml changes. `found` reports the result; until then
    /// keys keep what the last lookup found.
    pub fn want(&mut self, keys: &[Key; KEYS]) {
        let wanted = actions(keys);
        self.lookups.retain(|action, _| wanted.contains(action));
        // A lookup still under way is stale from now on.
        self.latest += 1;
        if wanted.is_empty() {
            return;
        }
        let number = self.latest;
        let directory = self.directory.clone();
        let send = self.send.clone();
        tokio::task::spawn_blocking(move || {
            // So the host never starts a plugin's copy about to be replaced.
            bundled::ready();
            let found = match &directory {
                Ok(directory) => find(directory, &wanted),
                Err(reason) => wanted
                    .iter()
                    .map(|action| {
                        let lookup = Lookup::Broken {
                            plugin: String::new(),
                            reason: reason.clone(),
                        };
                        (action.clone(), lookup)
                    })
                    .collect(),
            };
            #[expect(
                clippy::let_underscore_must_use,
                reason = "the receiver lives in this Finder; it is gone only once the Finder is dropped, when no lookup is wanted"
            )]
            let _ = send.send((number, found));
        });
    }

    /// Waits for the lookup of the actions wanted now, skipping any that a
    /// later `want` made stale. Cancel-safe.
    pub async fn found(&mut self) {
        loop {
            let Some((number, found)) = self.found.recv().await else {
                return std::future::pending().await;
            };
            if number == self.latest {
                // Each reason is logged when it first appears, not at every
                // lookup.
                for (action, lookup) in &found {
                    let before = self
                        .lookups
                        .get(action)
                        .and_then(|old| trouble(action, old));
                    if let Some(trouble) = trouble(action, lookup)
                        && Some(&trouble) != before.as_ref()
                    {
                        eprintln!("{trouble}");
                    }
                }
                self.lookups = found;
                return;
            }
        }
    }

    /// What each of `keys` shows from its plugin; `None` for other keys.
    pub fn faces(&self, keys: &[Key; KEYS]) -> [Option<PluginFace>; KEYS] {
        std::array::from_fn(|index| match &keys[index] {
            Key::Plugin { action, .. } => Some(face(action, self.lookups.get(action))),
            _ => None,
        })
    }

    /// The plugins of `keys` that were found and can't run, with why.
    fn cannot_run(&self, keys: &[Key; KEYS]) -> Vec<InUse> {
        actions(keys)
            .iter()
            .filter_map(|action| match self.lookups.get(action)? {
                Lookup::Found { plugin, .. } => plugin.program.as_ref().err().map(|reason| InUse {
                    uuid: plugin.uuid.clone(),
                    name: plugin.name.clone(),
                    condition: Condition::CannotRun(reason.clone()),
                }),
                Lookup::Broken { plugin, reason } if !plugin.is_empty() => Some(InUse {
                    uuid: plugin.clone(),
                    name: plugin.clone(),
                    condition: Condition::CannotRun(reason.clone()),
                }),
                _ => None,
            })
            .collect()
    }

    /// The keys whose plugin was found and can run, for the host.
    pub fn slots(&self, keys: &[Key; KEYS]) -> [Option<Slot>; KEYS] {
        std::array::from_fn(|index| {
            let Key::Plugin { action, settings } = &keys[index] else {
                return None;
            };
            match self.lookups.get(action)? {
                Lookup::Found {
                    plugin,
                    action: info,
                } if plugin.program.is_ok() => Some(Slot {
                    action: action.clone(),
                    settings: settings.clone(),
                    plugin: Arc::clone(plugin),
                    info: Arc::clone(info),
                }),
                _ => None,
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use anyhow::bail;

    struct Folder(PathBuf);

    impl Folder {
        fn new(name: &str) -> Result<Self> {
            let path =
                env::temp_dir().join(format!("baredeck-plugins-{name}-{}", std::process::id()));
            #[expect(
                clippy::let_underscore_must_use,
                reason = "a folder left by an earlier run may or may not be there"
            )]
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path)?;
            Ok(Self(path))
        }

        /// Installs a plugin folder with `manifest` and the given files.
        fn plugin(&self, uuid: &str, manifest: &str, files: &[&str]) -> Result<PathBuf> {
            let folder = self.0.join(format!("{uuid}.sdPlugin"));
            fs::create_dir_all(&folder)?;
            fs::write(folder.join("manifest.json"), manifest)?;
            for file in files {
                let path = folder.join(file);
                fs::create_dir_all(path.parent().expect("inside the folder"))?;
                fs::write(path, "")?;
            }
            Ok(folder)
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            #[expect(
                clippy::let_underscore_must_use,
                reason = "best-effort cleanup of a temporary folder; Drop has no caller to tell"
            )]
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn manifest(actions: &[(&str, &str)], os: &[&str], code: &str) -> String {
        serde_json::json!({
            "Name": "Example",
            "Version": "1.2.0",
            "Author": "Someone",
            "Icon": "icon",
            "Actions": actions
                .iter()
                .map(|(uuid, name)| serde_json::json!({ "UUID": uuid, "Name": name, "States": [{ "Image": "state" }] }))
                .collect::<Vec<_>>(),
            "OS": os
                .iter()
                .map(|platform| serde_json::json!({ "Platform": platform, "MinimumVersion": "10" }))
                .collect::<Vec<_>>(),
            "CodePath": code,
            "SDKVersion": 2,
        })
        .to_string()
    }

    fn wanted(actions: &[&str]) -> BTreeSet<String> {
        actions.iter().map(|action| (*action).to_owned()).collect()
    }

    const ALL: [&str; 3] = ["mac", "windows", "linux"];

    #[test]
    fn an_action_is_found_in_the_plugin_named_for_it() -> Result<()> {
        let plugins = Folder::new("found")?;
        let folder = plugins.plugin(
            "com.example.net",
            &manifest(&[("com.example.net.clients", "Clients")], &ALL, "bin/net"),
            &["bin/net"],
        )?;
        let found = find(&plugins.0, &wanted(&["com.example.net.clients"]));
        let Some(Lookup::Found { plugin, action }) = found.get("com.example.net.clients") else {
            bail!("not found: {found:?}");
        };
        assert_eq!(action.name, "Clients");
        assert_eq!(plugin.uuid, "com.example.net");
        assert_eq!(
            plugin.program.as_deref().ok(),
            Some(&*folder.join("bin/net"))
        );
        Ok(())
    }

    #[test]
    fn editor_offers_a_conflicting_action_only_under_its_deck_owner() -> Result<()> {
        let plugins = Folder::new("conflicting-actions")?;
        let named = "com.example.net.clients";
        let unrelated = "legacy.clients";
        for uuid in ["com.example", "com.example.net", "another.vendor"] {
            plugins.plugin(
                uuid,
                &manifest(
                    &[(named, "Clients"), (unrelated, "Legacy")],
                    &ALL,
                    "bin/net",
                ),
                &["bin/net"],
            )?;
        }
        let found = find(&plugins.0, &wanted(&[named, unrelated]));
        let listed = installed(&plugins.0)?;
        for (action, owner) in [(named, "com.example.net"), (unrelated, "another.vendor")] {
            let Some(Lookup::Found { plugin, .. }) = found.get(action) else {
                bail!("missing {action}");
            };
            assert_eq!(plugin.uuid, owner);
            let offers: Vec<_> = listed
                .iter()
                .filter(|p| p.actions.iter().any(|a| a.uuid == action))
                .map(|p| p.uuid.as_str())
                .collect();
            assert_eq!(offers, [owner]);
        }
        Ok(())
    }

    #[test]
    fn a_system_manifest_overrides_the_common_one() -> Result<()> {
        let plugins = Folder::new("overlay")?;
        let folder = plugins.plugin(
            "com.example.net",
            &manifest(&[("com.example.net.clients", "Clients")], &ALL, "net.js"),
            &[],
        )?;
        fs::write(
            folder.join(format!("manifest.{}.json", env::consts::OS)),
            r#"{ "CodePath": "native/net" }"#,
        )?;
        fs::create_dir_all(folder.join("native"))?;
        fs::write(folder.join("native/net"), "")?;
        let found = find(&plugins.0, &wanted(&["com.example.net.clients"]));
        let Some(Lookup::Found { plugin, .. }) = found.get("com.example.net.clients") else {
            bail!("not found: {found:?}");
        };
        assert_eq!(
            plugin.program.as_deref().ok(),
            Some(&*folder.join("native/net"))
        );
        Ok(())
    }

    #[test]
    fn a_plugin_baredeck_cannot_run_says_why() -> Result<()> {
        let plugins = Folder::new("cannot")?;
        let cases = [
            ("com.example.node", &ALL[..], "plugin.js", "Node.js"),
            ("com.example.web", &ALL[..], "index.html", "web view"),
            (
                "com.example.win",
                &["windows"][..],
                "plugin.exe",
                "only runs on Windows",
            ),
            (
                "com.example.away",
                &ALL[..],
                "../escape",
                "outside the plugin's folder",
            ),
            ("com.example.gone", &ALL[..], "bin/missing", "missing"),
        ];
        for (uuid, os, code, reason) in cases {
            let action = format!("{uuid}.go");
            plugins.plugin(
                uuid,
                &manifest(&[(&action, "Go")], os, code),
                &["plugin.exe"],
            )?;
            let found = find(&plugins.0, &wanted(&[&action]));
            let Some(Lookup::Found { plugin, .. }) = found.get(&action) else {
                bail!("{uuid} not found: {found:?}");
            };
            // A Windows-only plugin runs on Windows.
            if cfg!(windows) && uuid == "com.example.win" {
                continue;
            }
            let error = plugin.program.as_ref().expect_err(uuid);
            assert!(error.contains(reason), "{uuid}: {error}");
            assert_eq!(
                face(&action, found.get(&action)).note,
                PluginNote::CannotRun
            );
        }
        Ok(())
    }

    #[test]
    fn the_window_lists_every_installed_plugin_and_why_one_cannot_run() -> Result<()> {
        let plugins = Folder::new("installed")?;
        let mut runs: Value = serde_json::from_str(&manifest(
            &[
                ("com.example.net.speed", "Speed"),
                ("com.example.net.clients", "Clients"),
                ("com.example.net.hidden", "Hidden"),
                ("com.example.net.dial", "Dial"),
            ],
            &ALL,
            "bin/net",
        ))?;
        runs["Name"] = "Network".into();
        runs["Actions"][1]["Tooltip"] = "Connected clients".into();
        // Neither is offered for a key: one the plugin hides, one for dials.
        runs["Actions"][2]["VisibleInActionsList"] = false.into();
        runs["Actions"][3]["Controllers"] = serde_json::json!(["Encoder"]);
        let net = plugins.plugin("com.example.net", &runs.to_string(), &["bin/net"])?;
        fs::write(
            net.join(fields::FILE),
            r#"{ "plugin": [{ "name": "site", "label": "Site", "type": "text" }] }"#,
        )?;
        plugins.plugin(
            "com.example.gone",
            &manifest(&[("com.example.gone.go", "Go")], &ALL, "bin/missing"),
            &[],
        )?;
        plugins.plugin("com.example.bad", "{ not json", &[])?;

        let listed = installed(&plugins.0)?;
        let names: Vec<&str> = listed.iter().map(|plugin| plugin.name.as_str()).collect();
        assert_eq!(names, ["Example", "Network", "com.example.bad.sdPlugin"]);
        let [gone, net, bad] = &listed[..] else {
            bail!("three plugins: {listed:?}");
        };
        let offered = |uuid: &str, name: &str, tooltip: Option<&str>, for_keys| Offered {
            uuid: uuid.into(),
            name: name.into(),
            tooltip: tooltip.map(Into::into),
            for_keys,
        };
        assert_eq!(
            (net.uuid.as_str(), &net.cannot_run, &net.actions),
            (
                "com.example.net",
                &None,
                &vec![
                    offered(
                        "com.example.net.clients",
                        "Clients",
                        Some("Connected clients"),
                        true
                    ),
                    offered("com.example.net.dial", "Dial", None, false),
                    offered("com.example.net.hidden", "Hidden", None, false),
                    offered("com.example.net.speed", "Speed", None, true),
                ]
            )
        );
        // Its baredeck.json comes with the listing; a plugin without one has
        // no fields.
        assert!(
            matches!(&net.fields, Some(Ok(fields)) if fields.plugin.len() == 1 && fields.plugin[0].name == "site"),
            "{:?}",
            net.fields
        );
        assert_eq!(gone.fields, None);
        // A plugin whose program is missing is listed, with its actions, and
        // can't run.
        assert_eq!(gone.uuid, "com.example.gone");
        assert_eq!(gone.actions.len(), 1);
        assert!(
            gone.cannot_run
                .as_deref()
                .is_some_and(|reason| reason.contains("bin/missing is missing")),
            "{gone:?}"
        );
        assert!(
            bad.actions.is_empty()
                && bad
                    .cannot_run
                    .as_deref()
                    .is_some_and(|reason| reason.contains("parse manifest.json")),
            "{bad:?}"
        );
        // No plugins folder at all: nothing is installed.
        assert_eq!(installed(&plugins.0.join("absent"))?, []);
        Ok(())
    }

    #[test]
    fn missing_and_broken_plugins_are_told_apart() -> Result<()> {
        let plugins = Folder::new("missing")?;
        plugins.plugin("com.example.bad", "{ not json", &[])?;
        // Another plugin declares an action outside its own name.
        plugins.plugin(
            "org.other",
            &manifest(&[("com.example.odd.thing", "Odd")], &ALL, "bin/other"),
            &["bin/other"],
        )?;
        let found = find(
            &plugins.0,
            &wanted(&[
                "com.example.bad.go",
                "com.example.none.go",
                "com.example.odd.thing",
            ]),
        );
        assert!(matches!(
            found.get("com.example.bad.go"),
            Some(Lookup::Broken { plugin, reason }) if plugin == "com.example.bad" && reason.contains("parse manifest.json")
        ));
        assert!(matches!(
            found.get("com.example.none.go"),
            Some(Lookup::Missing)
        ));
        assert!(matches!(
            found.get("com.example.odd.thing"),
            Some(Lookup::Found { plugin, .. }) if plugin.uuid == "org.other"
        ));
        // No plugins folder at all: nothing is installed.
        let none = find(
            &plugins.0.join("absent"),
            &wanted(&["com.example.net.clients"]),
        );
        assert!(matches!(
            none.get("com.example.net.clients"),
            Some(Lookup::Missing)
        ));
        Ok(())
    }

    #[test]
    fn an_image_path_without_an_extension_is_an_svg_first() -> Result<()> {
        let plugins = Folder::new("svg")?;
        let folder = &plugins.0;
        fs::create_dir_all(folder.join("imgs"))?;
        let svg = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 1 1"/>"#;
        let png = b"\x89PNG\r\n\x1a\n";
        fs::write(folder.join("imgs/both.svg"), svg)?;
        fs::write(folder.join("imgs/both.png"), png)?;
        fs::write(folder.join("imgs/only@2x.png"), png)?;
        let read = |path: &str| read_image(folder, path).map(|image| image.bytes().to_vec());
        assert_eq!(read("imgs/both"), Some(svg.to_vec()));
        assert!(
            read_image(folder, "imgs/both")
                .is_some_and(|image| matches!(image.kind(), ImageKind::Svg(_)))
        );
        assert_eq!(read("imgs/only"), Some(png.to_vec()));
        assert_eq!(read("imgs/both.svg"), Some(svg.to_vec()));
        assert_eq!(read("imgs/both.png"), Some(png.to_vec()));
        Ok(())
    }

    fn plugin_key(action: &str) -> Key {
        Key::Plugin {
            action: action.to_owned(),
            settings: Default::default(),
        }
    }

    #[tokio::test]
    async fn the_deck_gets_the_lookup_for_the_keys_it_shows_now() -> Result<()> {
        let plugins = Folder::new("finder")?;
        plugins.plugin(
            "com.example.net",
            &manifest(
                &[
                    ("com.example.net.clients", "Clients"),
                    ("com.example.net.speed", "Speed"),
                ],
                &ALL,
                "bin/net",
            ),
            &["bin/net"],
        )?;
        let mut finder = Finder::new(Ok(plugins.0.clone()));
        let mut keys: [Key; KEYS] = std::array::from_fn(|_| Key::Empty);
        keys[3] = plugin_key("com.example.net.clients");
        finder.want(&keys);
        assert_eq!(
            finder.faces(&keys)[3].as_ref().map(|face| face.note),
            Some(PluginNote::Finding)
        );
        // The key changes before the first lookup is in: only the second
        // one counts.
        keys[3] = plugin_key("com.example.net.speed");
        finder.want(&keys);
        tokio::time::timeout(Duration::from_secs(10), finder.found()).await?;
        let face = finder.faces(&keys)[3].clone().context("a plugin face")?;
        assert_eq!(
            (face.name.as_str(), face.note),
            ("Speed", PluginNote::NotRunning)
        );
        assert!(finder.faces(&keys)[0].is_none());
        Ok(())
    }

    #[tokio::test]
    async fn a_deck_without_plugin_keys_never_looks_for_plugins() -> Result<()> {
        // A folder that would fail to read, so any lookup would report.
        let plugins = Folder::new("none")?;
        let unreadable = plugins.0.join("deck.toml");
        fs::write(&unreadable, "")?;
        let mut finder = Finder::new(Ok(unreadable));
        let keys: [Key; KEYS] = std::array::from_fn(|_| Key::Empty);
        finder.want(&keys);
        finder.want(&keys);
        let looked = tokio::time::timeout(Duration::from_millis(200), finder.found()).await;
        assert!(
            looked.is_err(),
            "a lookup ran for a deck with no plugin keys"
        );
        // A deck whose last plugin key goes stops looking too.
        let mut with_plugin = keys.clone();
        with_plugin[1] = plugin_key("com.example.net.clients");
        finder.want(&with_plugin);
        tokio::time::timeout(Duration::from_secs(10), finder.found()).await?;
        finder.want(&keys);
        let looked = tokio::time::timeout(Duration::from_millis(200), finder.found()).await;
        assert!(
            looked.is_err(),
            "a lookup ran after the last plugin key went"
        );
        assert!(finder.faces(&keys).iter().all(Option::is_none));
        Ok(())
    }

    #[tokio::test]
    async fn a_plugin_installed_by_hand_shows_once_the_deck_changes() -> Result<()> {
        let plugins = Folder::new("by-hand")?;
        let mut finder = Finder::new(Ok(plugins.0.clone()));
        let mut keys: [Key; KEYS] = std::array::from_fn(|_| Key::Empty);
        keys[2] = plugin_key("com.example.net.clients");
        finder.want(&keys);
        tokio::time::timeout(Duration::from_secs(10), finder.found()).await?;
        let note = |finder: &Finder| finder.faces(&keys)[2].as_ref().map(|face| face.note);
        assert_eq!(note(&finder), Some(PluginNote::NotInstalled));
        plugins.plugin(
            "com.example.net",
            &manifest(&[("com.example.net.clients", "Clients")], &ALL, "bin/net"),
            &["bin/net"],
        )?;
        // deck.toml changed elsewhere; the plugin keys are the same.
        finder.want(&keys);
        tokio::time::timeout(Duration::from_secs(10), finder.found()).await?;
        assert_eq!(note(&finder), Some(PluginNote::NotRunning));
        Ok(())
    }
}
