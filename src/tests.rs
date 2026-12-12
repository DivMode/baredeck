use std::{cell::RefCell, fs, path::Path, rc::Rc, time::Duration};

use image::GenericImageView;
use tokio::time::Instant;

use super::*;
use crate::{
    config::{Config, KEYS, Key},
    device::{ButtonTarget, ButtonTargets, Deck},
    plugin::Image,
    state::{Controller, Face, PluginFace, PluginNote, Shown},
};

fn scratch_file(name: &str) -> Result<PathBuf> {
    let directory = Path::new(env!("CARGO_MANIFEST_DIR")).join("target");
    fs::create_dir_all(&directory)?;
    Ok(directory.join(format!("test-{}-{name}", std::process::id())))
}

#[test]
fn config_poll_reports_changes_and_recovers_after_invalid_or_missing_edits() -> Result<()> {
    let path = scratch_file("live-reload.toml")?;
    let replacement = scratch_file("live-reload-replacement.toml")?;
    let example = include_str!("../examples/t3-deck.toml");
    fs::write(&path, example)?;
    let (mut file, initial) = ConfigFile::open(path.clone())?;
    assert_eq!(initial.brightness, 60);
    assert!(file.poll().is_none());

    let edited = example.replace("brightness = 60", "brightness = 45");
    fs::write(&path, &edited)?;
    assert_eq!(file.poll().expect("edited config")?.brightness, 45);
    assert!(file.poll().is_none());

    fs::write(&path, "keys = [")?;
    let invalid = file.poll().expect("invalid TOML edit").err().unwrap();
    assert_eq!(invalid.to_string(), "parse deck config");
    assert!(file.poll().is_none());

    fs::write(
        &path,
        example.replace("brightness = 60", "brightness = 101"),
    )?;
    let invalid = file.poll().expect("invalid brightness edit").err().unwrap();
    assert_eq!(invalid.to_string(), "brightness must be in 0..=100");
    assert!(file.poll().is_none());

    fs::write(&replacement, &edited)?;
    fs::rename(&replacement, &path)?;
    assert_eq!(file.poll().expect("replaced config")?.brightness, 45);

    fs::remove_file(&path)?;
    let missing = file.poll().expect("missing file").err().unwrap();
    assert_eq!(
        missing.downcast_ref::<std::io::Error>().unwrap().kind(),
        std::io::ErrorKind::NotFound
    );
    assert!(file.poll().is_none());

    fs::write(&path, edited)?;
    assert_eq!(file.poll().expect("restored config")?.brightness, 45);
    assert!(file.poll().is_none());
    fs::remove_file(path)?;
    Ok(())
}

#[cfg(unix)]
#[test]
fn config_poll_follows_a_retargeted_link_in_the_chain() -> Result<()> {
    use std::os::unix::fs::symlink;

    let path = scratch_file("live-link.toml")?;
    let intermediate = scratch_file("live-link-intermediate.toml")?;
    let first = scratch_file("live-link-first.toml")?;
    let second = scratch_file("live-link-second.toml")?;
    let example = include_str!("../examples/t3-deck.toml");
    fs::write(&first, example)?;
    fs::write(
        &second,
        example.replace("brightness = 60", "brightness = 25"),
    )?;
    symlink(&first, &intermediate)?;
    symlink(&intermediate, &path)?;

    let (mut file, initial) = ConfigFile::open(path.clone())?;
    assert_eq!(initial.brightness, 60);
    assert!(file.poll().is_none());

    fs::remove_file(&intermediate)?;
    symlink(&second, &intermediate)?;
    assert_eq!(file.poll().expect("retargeted config")?.brightness, 25);
    assert!(file.poll().is_none());
    for path in [path, intermediate, first, second] {
        fs::remove_file(path)?;
    }
    Ok(())
}

#[tokio::test]
async fn the_deck_toml_thread_sends_each_state_of_the_file_once() -> Result<()> {
    use crate::config::FileState;
    use std::sync::atomic::{AtomicBool, Ordering};

    static WRITABLE: AtomicBool = AtomicBool::new(true);
    let path = scratch_file("watched.toml")?;
    #[expect(
        clippy::let_underscore_must_use,
        reason = "a file left by an earlier run may or may not be there"
    )]
    let _ = fs::remove_file(&path);
    let (mut states, reading) = ConfigFile::watch(
        path.clone(),
        |_| WRITABLE.load(Ordering::SeqCst),
        Config::load,
    )?;
    // Replaced whole, so the thread never reads a half-written file.
    let put = |text: &str| -> Result<()> {
        let new = path.with_extension("new");
        fs::write(&new, text)?;
        fs::rename(new, &path)?;
        Ok(())
    };

    assert!(matches!(
        next_state(&mut states).await,
        Some(FileState::Missing)
    ));
    put("keys = [")?;
    assert!(matches!(
        next_state(&mut states).await,
        Some(FileState::Unreadable(reason)) if reason.starts_with("parse deck config")
    ));
    let example = include_str!("../examples/t3-deck.toml");
    put(example)?;
    assert!(matches!(
        next_state(&mut states).await,
        Some(FileState::Loaded { file, writable: true }) if file.brightness == 60
    ));
    // Same contents, no longer writable: a link retargeted into a read-only store.
    WRITABLE.store(false, Ordering::SeqCst);
    assert!(matches!(
        next_state(&mut states).await,
        Some(FileState::Loaded {
            writable: false,
            ..
        })
    ));
    // Nothing changed: nothing is sent.
    put(example)?;
    assert!(
        tokio::time::timeout(Duration::from_millis(1200), states.recv())
            .await
            .is_err()
    );
    // If the window discarded a pre-save read, it needs the current state
    // even when the bytes and writability match that discarded read.
    reading.refresh();
    assert!(matches!(
        next_state(&mut states).await,
        Some(FileState::Loaded { file, writable: false }) if file.brightness == 60
    ));
    fs::remove_file(&path)?;
    assert!(matches!(
        next_state(&mut states).await,
        Some(FileState::Missing)
    ));
    Ok(())
}

/// The next state the `deck.toml` thread sends, within five seconds.
async fn next_state<T>(
    states: &mut tokio::sync::mpsc::UnboundedReceiver<crate::config::FileState<T>>,
) -> Option<crate::config::FileState<T>> {
    tokio::time::timeout(Duration::from_secs(5), states.recv())
        .await
        .ok()
        .flatten()
}

/// A read that never returns, as when macOS holds back its file-access check,
/// is reported as outstanding and sends nothing until it completes.
#[cfg(unix)]
#[tokio::test]
async fn a_blocked_read_is_outstanding_until_the_file_can_be_read() -> Result<()> {
    use crate::config::FileState;

    let path = scratch_file("blocked.toml")?;
    #[expect(
        clippy::let_underscore_must_use,
        reason = "a file left by an earlier run may or may not be there"
    )]
    let _ = fs::remove_file(&path);
    let made = std::process::Command::new("mkfifo").arg(&path).status()?;
    assert!(made.success());
    // Opening the FIFO blocks until something opens it for writing.
    let (mut states, reading) = ConfigFile::watch(path.clone(), |_| true, |_| Ok(()))?;
    let started = std::time::Instant::now();
    while reading
        .outstanding()
        .is_none_or(|outstanding| outstanding < Duration::from_millis(300))
    {
        assert!(started.elapsed() < Duration::from_secs(5), "no read began");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(states.try_recv().is_err());

    let writer = std::thread::spawn({
        let path = path.clone();
        move || fs::write(path, "anything")
    });
    let state = tokio::time::timeout(Duration::from_secs(5), states.recv()).await?;
    assert!(matches!(state, Some(FileState::Loaded { .. })));
    writer.join().expect("FIFO writer")?;
    // The thread's next read blocks again; removing the FIFO leaves it there.
    fs::remove_file(&path)?;
    Ok(())
}

type Write = (u8, Vec<u8>);

#[derive(Clone, Default)]
struct RecordingDeck {
    writes: Rc<RefCell<Vec<Write>>>,
    brightness: Rc<RefCell<Vec<u8>>>,
}

impl RecordingDeck {
    fn take(&self) -> Vec<Write> {
        self.writes.take()
    }
}

impl Deck for RecordingDeck {
    fn set_brightness(&mut self, brightness: u8) -> Result<()> {
        self.brightness.borrow_mut().push(brightness);
        Ok(())
    }

    fn set_key_image(&mut self, index: u8, jpeg: &[u8]) -> Result<()> {
        self.writes.borrow_mut().push((index, jpeg.to_vec()));
        Ok(())
    }
}

fn plugin_key(action: &str) -> Key {
    Key::Plugin {
        action: action.to_owned(),
        settings: Default::default(),
    }
}

fn shown_face(action: &str, name: &str, title: &str) -> PluginFace {
    PluginFace {
        action: action.to_owned(),
        name: name.to_owned(),
        note: PluginNote::Running,
        shown: Some(Shown {
            image: None,
            title: Some(title.to_owned()),
            alert: None,
            attention: false,
            flash: None,
        }),
    }
}

#[test]
fn only_changed_keys_write_to_the_device() -> Result<()> {
    let mut keys: [Key; KEYS] = std::array::from_fn(|_| Key::Empty);
    keys[0] = plugin_key("com.example.net.clients");
    keys[1] = plugin_key("com.example.net.alerts");
    keys[5] = plugin_key("com.example.net.speed");
    keys[6] = plugin_key("com.example.net.urgent");

    let flash_svg = br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 10 10">
        <rect width="10" height="10" fill="#f00"/></svg>"##;
    let mut plugins: [Option<PluginFace>; KEYS] = Default::default();
    plugins[0] = Some(shown_face("com.example.net.clients", "Clients", "4"));
    let mut alerts = shown_face("com.example.net.alerts", "Alerts", "2");
    alerts.shown.as_mut().unwrap().attention = true;
    plugins[1] = Some(alerts);
    plugins[5] = Some(shown_face("com.example.net.speed", "Speed", "100M"));
    let mut urgent = shown_face("com.example.net.urgent", "Urgent", "Check");
    let urgent_shown = urgent.shown.as_mut().unwrap();
    urgent_shown.attention = true;
    urgent_shown.flash = Some(Image::parse(flash_svg.to_vec()));
    plugins[6] = Some(urgent);

    let deck = RecordingDeck::default();
    let targets = ButtonTargets::default();
    let mut controller = Controller::new(deck.clone(), keys.clone(), targets.clone())?;
    let now = Instant::now();
    controller.set_plugins(plugins.clone());

    controller.update(now)?;
    let first = deck.take();
    assert_eq!(first.len(), KEYS);
    for (key, jpeg) in &first {
        let image = image::load_from_memory_with_format(jpeg, image::ImageFormat::Jpeg)?;
        assert_eq!(image.dimensions(), (72, 72), "key {key}");
    }
    assert!(matches!(targets.capture(6), Some(ButtonTarget::Plugin)));

    controller.update(now)?;
    assert!(deck.take().is_empty());

    let indices = |writes: &[Write]| writes.iter().map(|(key, _)| *key).collect::<Vec<_>>();

    plugins[0].as_mut().unwrap().shown.as_mut().unwrap().title = Some("5".to_owned());
    controller.set_plugins(plugins.clone());
    controller.update(now)?;
    assert_eq!(indices(&deck.take()), [0]);

    // A face change whose rendered pixels are identical writes nothing.
    plugins[5].as_mut().unwrap().name = "Link speed".to_owned();
    controller.set_plugins(plugins);
    controller.update(now)?;
    assert!(deck.take().is_empty());

    controller.tick(now + Duration::from_millis(500))?;
    let alternate = deck.take();
    assert_eq!(indices(&alternate), [1, 6]);
    assert_ne!(alternate[0].1, first[1].1);
    assert_ne!(alternate[1].1, first[6].1);

    controller.tick(now + Duration::from_secs(1))?;
    assert_eq!(deck.take(), vec![first[1].clone(), first[6].clone()]);

    // Live edits can remove a plugin key, rewriting only that slot.
    let mut edited = keys;
    edited[6] = Key::Empty;
    controller.set_keys(edited, now + Duration::from_secs(1))?;
    assert_eq!(indices(&deck.take()), [6]);
    assert!(targets.capture(6).is_none());

    controller.set_brightness(35)?;
    assert_eq!(deck.brightness.take(), [35]);
    assert!(deck.take().is_empty());
    Ok(())
}

#[test]
fn waiting_arms_the_blink_and_clearing_waiting_disarms_it() -> Result<()> {
    let mut keys: [Key; KEYS] = std::array::from_fn(|_| Key::Empty);
    keys[0] = plugin_key("com.example.net.alerts");
    keys[1] = plugin_key("com.example.net.clients");

    let mut plugins: [Option<PluginFace>; KEYS] = Default::default();
    plugins[0] = Some(shown_face("com.example.net.alerts", "Alerts", "0"));
    plugins[1] = Some(shown_face("com.example.net.clients", "Clients", "1"));

    let deck = RecordingDeck::default();
    let mut controller = Controller::new(deck.clone(), keys, ButtonTargets::default())?;
    let now = Instant::now();
    controller.set_plugins(plugins.clone());
    controller.update(now)?;
    deck.take();
    assert_eq!(controller.blink_deadline(), None);

    let indices = |writes: &[Write]| writes.iter().map(|(key, _)| *key).collect::<Vec<_>>();

    let alert = plugins[0].as_mut().unwrap().shown.as_mut().unwrap();
    alert.title = Some("1".to_owned());
    alert.attention = true;
    controller.set_plugins(plugins.clone());
    controller.update(now)?;
    assert_eq!(indices(&deck.take()), [0]);
    let first_tick = now + Duration::from_millis(500);
    assert_eq!(controller.blink_deadline(), Some(first_tick));
    controller.tick(first_tick - Duration::from_millis(1))?;
    assert!(deck.take().is_empty());
    controller.tick(first_tick)?;
    assert_eq!(indices(&deck.take()), [0]);

    let alert = plugins[0].as_mut().unwrap().shown.as_mut().unwrap();
    alert.title = Some("0".to_owned());
    alert.attention = false;
    controller.set_plugins(plugins.clone());
    controller.update(first_tick)?;
    assert_eq!(indices(&deck.take()), [0]);
    assert_eq!(controller.blink_deadline(), None);
    controller.tick(first_tick + Duration::from_secs(1))?;
    assert!(deck.take().is_empty());

    plugins[0]
        .as_mut()
        .unwrap()
        .shown
        .as_mut()
        .unwrap()
        .attention = true;
    controller.set_plugins(plugins.clone());
    controller.update(first_tick)?;
    deck.take();
    assert!(controller.blink_deadline().is_some());

    // A plugin stopping clears its shown face and disarms the blink.
    let stopped = plugins[0].as_mut().unwrap();
    stopped.note = PluginNote::NotRunning;
    stopped.shown = None;
    controller.set_plugins(plugins);
    controller.update(first_tick)?;
    assert_eq!(indices(&deck.take()), [0]);
    assert_eq!(controller.blink_deadline(), None);
    controller.tick(first_tick + Duration::from_secs(1))?;
    assert!(deck.take().is_empty());
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn service_agent_keeps_paths_with_xml_characters_intact() -> Result<()> {
    let program = Path::new("/Users/a&b/bin/baredeck");
    let config = Path::new("/Users/a&b/decks/<main>.toml");
    let log = Path::new("/Users/a&b/Library/Logs/baredeck.log");
    let path = scratch_file("agent.plist")?;
    fs::write(&path, service::agent_plist(program, config, log))?;
    // macOS's own parser is the contract launchd reads the file with.
    let output = std::process::Command::new("/usr/bin/plutil")
        .args(["-convert", "json", "-o", "-"])
        .arg(&path)
        .output()?;
    fs::remove_file(&path)?;
    assert!(output.status.success(), "plutil rejected the agent plist");
    let agent: serde_json::Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(agent["Label"], service::LABEL);
    assert_eq!(
        agent["ProgramArguments"],
        serde_json::json!([
            "/Users/a&b/bin/baredeck",
            "--hidden",
            "--config",
            "/Users/a&b/decks/<main>.toml"
        ])
    );
    assert_eq!(
        agent["StandardErrorPath"],
        "/Users/a&b/Library/Logs/baredeck.log"
    );
    // Started again after a crash, never after Quit's exit status 0.
    assert_eq!(
        agent["KeepAlive"],
        serde_json::json!({ "SuccessfulExit": false })
    );
    assert_eq!(agent["ThrottleInterval"], 30);
    Ok(())
}

/// The app opens with no arguments, and the window takes `--config` on its
/// own; a deck command's `--config` is that command's.
#[test]
fn no_command_opens_the_window_and_config_belongs_to_it() {
    let parse = |args: &[&str]| Cli::try_parse_from(args.iter().copied());

    let bare = parse(&["baredeck"]).unwrap();
    assert!(bare.config.is_none() && bare.command.is_none() && !bare.hidden);

    let window = parse(&["baredeck", "--config", "deck.toml"]).unwrap();
    assert_eq!(window.config, Some(PathBuf::from("deck.toml")));
    assert!(window.command.is_none());

    // The login item's command line: the app without its window.
    let hidden = parse(&["baredeck", "--hidden", "--config", "deck.toml"]).unwrap();
    assert!(hidden.hidden && hidden.command.is_none());
    assert_eq!(hidden.config, Some(PathBuf::from("deck.toml")));

    let run = parse(&["baredeck", "run", "--config", "deck.toml"]).unwrap();
    assert!(run.config.is_none() && matches!(run.command, Some(Mode::Run { .. })));

    assert!(
        parse(&[
            "baredeck", "--config", "a.toml", "run", "--config", "b.toml"
        ])
        .is_err()
    );
}

#[test]
fn a_plugin_key_shows_its_plugin_face_only_for_its_own_action() {
    let key = Key::Plugin {
        action: "com.example.net.clients".to_owned(),
        settings: Default::default(),
    };
    let finding = Face::for_key(&key);
    assert!(
        matches!(&finding, Face::Plugin(face) if face.note == PluginNote::Finding && face.name == "clients"),
        "{finding:?}"
    );
    let found = PluginFace {
        action: "com.example.net.clients".to_owned(),
        name: "Clients".to_owned(),
        note: PluginNote::NotRunning,
        shown: None,
    };
    assert_eq!(
        Face::for_key(&key).with_plugin(Some(&found)),
        Face::Plugin(found.clone())
    );
    // A face left from the action that used to be in this slot is not this key's.
    let other = PluginFace {
        action: "com.example.other.go".to_owned(),
        ..found.clone()
    };
    assert_eq!(Face::for_key(&key).with_plugin(Some(&other)), finding);
    assert_eq!(
        Face::for_key(&Key::Empty).with_plugin(Some(&found)),
        Face::Empty
    );
}

/// `count` real plugin faces, as the T3 Code plugin sends them: its golden
/// 216x216 PNGs, in name order and repeated, so no two in a row are the same.
/// For the ignored latency measurements.
pub fn plugin_faces(count: usize) -> Result<Vec<Vec<u8>>> {
    let folder = Path::new(env!("CARGO_MANIFEST_DIR")).join("plugins/t3code/tests/golden");
    let mut paths = fs::read_dir(&folder)
        .with_context(|| format!("read {}", folder.display()))?
        .map(|entry| Ok(entry?.path()))
        .filter(|path| {
            path.as_ref().map_or(true, |path: &std::path::PathBuf| {
                path.extension().is_some_and(|ext| ext == "png")
            })
        })
        .collect::<Result<Vec<_>>>()?;
    paths.sort();
    let goldens = paths
        .iter()
        .map(fs::read)
        .collect::<std::io::Result<Vec<_>>>()?;
    anyhow::ensure!(
        goldens.len() > 1,
        "no plugin goldens in {}",
        folder.display()
    );
    for golden in &goldens {
        let decoded = image::load_from_memory_with_format(golden, image::ImageFormat::Png)?;
        anyhow::ensure!(decoded.dimensions() == (216, 216), "a golden isn't 216x216");
    }
    // A face the same as the one before would change nothing, and its sample
    // would time nothing.
    anyhow::ensure!(
        goldens
            .iter()
            .zip(goldens.iter().cycle().skip(1))
            .all(|(face, next)| face != next),
        "two goldens in a row are the same"
    );
    Ok(goldens.iter().cycle().take(count).cloned().collect())
}

/// Prints `samples`' nearest-rank p50 and p99 and their maximum, in
/// microseconds.
pub fn report_latency(label: &str, samples: &mut [Duration]) {
    let percentile = |sorted: &[Duration], percent: usize| {
        sorted[(sorted.len() * percent).div_ceil(100).saturating_sub(1)].as_micros()
    };
    samples.sort_unstable();
    let (p50, p99) = (percentile(samples, 50), percentile(samples, 99));
    let max = samples.last().map_or(0, Duration::as_micros);
    println!(
        "{label} ({} samples): p50={p50} us p99={p99} us max={max} us",
        samples.len()
    );
}

/// Measures the time from `Controller::set_plugins` plus `update` until a
/// changed 216x216 plugin PNG is downscaled, JPEG-encoded and handed to the
/// deck (ADR 0006 decision 11). The USB transfer to a real deck isn't in it.
///
/// Run with:
/// `cargo test --release --locked -- --ignored --nocapture plugin_face_write_latency`
#[test]
#[ignore]
fn plugin_face_write_latency() -> Result<()> {
    const SAMPLES: usize = 500;
    const ACTION: &str = "com.example.net.clients";

    let pngs = plugin_faces(SAMPLES + 1)?;

    let mut images = pngs.into_iter().map(|png| {
        Image::raster(png)
            .ok()
            .context("216x216 PNG was not recognized as a raster image")
    });
    let initial = images.next().context("initial image")??;
    let images: Vec<Image> = images.collect::<Result<_>>()?;
    assert_eq!(images.len(), SAMPLES);

    let face_with = |image: Image| PluginFace {
        action: ACTION.to_owned(),
        name: "Clients".to_owned(),
        note: PluginNote::Running,
        shown: Some(Shown {
            image: Some(image),
            title: None,
            alert: None,
            attention: false,
            flash: None,
        }),
    };

    let mut keys: [Key; KEYS] = std::array::from_fn(|_| Key::Empty);
    keys[0] = plugin_key(ACTION);
    let deck = RecordingDeck::default();
    let mut controller = Controller::new(deck.clone(), keys, ButtonTargets::default())?;
    let now = Instant::now();

    let mut plugins: [Option<PluginFace>; KEYS] = Default::default();
    plugins[0] = Some(face_with(initial));
    controller.set_plugins(plugins);
    controller.update(now)?;
    let initial_writes = deck.take();
    assert_eq!(initial_writes.len(), KEYS);
    let mut previous_jpeg = initial_writes[0].1.clone();

    let mut samples = Vec::with_capacity(SAMPLES);
    for image in images {
        let mut plugins: [Option<PluginFace>; KEYS] = Default::default();
        plugins[0] = Some(face_with(image));
        let started = std::time::Instant::now();
        controller.set_plugins(plugins);
        controller.update(now)?;
        let elapsed = started.elapsed();

        let writes = deck.take();
        assert_eq!(writes.len(), 1);
        assert_eq!(writes[0].0, 0);
        assert_ne!(writes[0].1, previous_jpeg);
        if samples.is_empty() {
            let jpeg = image::load_from_memory_with_format(&writes[0].1, image::ImageFormat::Jpeg)?;
            assert_eq!(jpeg.dimensions(), (72, 72));
        }
        previous_jpeg = writes[0].1.clone();
        samples.push(elapsed);
    }

    report_latency("plugin face -> device write", &mut samples);
    Ok(())
}
