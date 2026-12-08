//! The deck: driving a Stream Deck MK.2 and its plugins. `baredeck run` runs
//! it on the main thread and the app on its `deck` thread, both on a
//! single-threaded Tokio runtime (ADR 0004 decision 1). A missing or unplugged
//! Stream Deck is a state, not an exit: the deck looks for one every few
//! seconds.

use std::{
    future::pending,
    process::{Command as Process, Stdio},
    sync::mpsc as std_mpsc,
    thread,
    time::Duration,
};

use anyhow::{Context, Result, anyhow};
use tokio::{
    sync::{mpsc, watch},
    time::{self, Instant},
};

use crate::{
    config::{Config, ConfigFile, KEYS, Key},
    device::{self, ButtonEvent, ButtonEvents, ButtonTargets, Deck},
    plugin,
    state::{Controller, PluginFace},
};

/// How often deck.toml is read again for edits made elsewhere.
pub const RELOAD_INTERVAL: Duration = Duration::from_millis(500);
/// How often the deck looks for a Stream Deck while none is open.
const DEVICE_RETRY: Duration = Duration::from_secs(3);

/// What the app asks of its running deck.
pub enum Command {
    /// Show this config from now on: the window's edits as they are made, or
    /// deck.toml after it changed.
    Use(Box<Config>),
    /// Stop the plugin with this UUID and start it again now, rather than
    /// after the pause that follows a stop.
    Restart(String),
    /// Clear every key, turn the brightness to 0 and stop.
    Quit,
}

/// What the deck is doing, for the window and the menu bar icon.
#[derive(Clone, Default)]
pub struct State {
    /// Whether a Stream Deck MK.2 is open.
    pub device: bool,
    /// What each plugin key's plugin shows; `None` for other keys.
    pub plugins: [Option<PluginFace>; KEYS],
    /// The plugins the deck's keys use and what each is doing, by UUID, for
    /// the window's plugin list.
    pub in_use: Vec<plugin::InUse>,
}

/// The app's deck, on its own thread.
pub struct Running {
    pub commands: mpsc::UnboundedSender<Command>,
    pub state: watch::Receiver<State>,
    /// Disconnects once the thread has finished.
    finished: std_mpsc::Receiver<()>,
}

impl Running {
    /// Starts the deck on its `deck` thread, showing `config`.
    pub fn start(config: Config) -> Result<Self> {
        let (commands, received) = mpsc::unbounded_channel();
        let (publish, state) = watch::channel(State::default());
        let (finishing, finished) = std_mpsc::channel::<()>();
        thread::Builder::new()
            .name("deck".into())
            .spawn(move || {
                // Dropped last, however the deck ends.
                let _finishing = finishing;
                let result = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .context("start the deck's runtime")
                    .and_then(|runtime| runtime.block_on(run(config, None, received, publish)));
                if let Err(error) = result {
                    eprintln!("The deck stopped: {error:#}");
                }
            })
            .context("start the deck thread")?;
        Ok(Self {
            commands,
            state,
            finished,
        })
    }

    /// A deck with no thread, for the window's tests: they read the commands
    /// sent to it. They keep the state sender, so the window's `follow` keeps
    /// running rather than finding the deck stopped. With no thread to wait
    /// for, `stop` returns at once.
    #[cfg(test)]
    pub(crate) fn for_test() -> (Self, mpsc::UnboundedReceiver<Command>, watch::Sender<State>) {
        let (commands, received) = mpsc::unbounded_channel();
        let (publish, state) = watch::channel(State::default());
        let (_, finished) = std_mpsc::channel::<()>();
        (
            Self {
                commands,
                state,
                finished,
            },
            received,
            publish,
        )
    }

    /// Turns the Stream Deck off and waits, at most `limit`, for the deck's
    /// thread to finish.
    pub fn stop(self, limit: Duration) {
        if self.commands.send(Command::Quit).is_ok() {
            #[expect(
                clippy::let_underscore_must_use,
                reason = "only the wait matters: the thread finishing or the limit ends it"
            )]
            let _ = self.finished.recv_timeout(limit);
        }
    }
}

/// The deck's loop. `file` is deck.toml when the deck reads it itself, as
/// `baredeck run` does; the app sends each config with `Command::Use`.
pub async fn run(
    mut config: Config,
    mut file: Option<ConfigFile>,
    mut commands: mpsc::UnboundedReceiver<Command>,
    state: watch::Sender<State>,
) -> Result<()> {
    let targets = ButtonTargets::default();
    let mut device: Option<(Controller<_>, ButtonEvents)> = None;
    // Each reason the Stream Deck can't be used is logged once.
    let mut device_trouble = String::new();
    // Reads the plugins folder, and runs plugins, only for a deck with
    // plugin keys.
    let mut plugins = plugin::Plugins::new();
    plugins.want(&config);
    let mut reload = time::interval(RELOAD_INTERVAL);
    reload.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
    let mut retry = time::interval(DEVICE_RETRY);
    retry.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
    loop {
        let blink = device
            .as_ref()
            .and_then(|(controller, _)| controller.blink_deadline());
        // An error from the Stream Deck means it is gone: look for one again.
        let used = tokio::select! {
            button = next_button(&mut device) => match button {
                Some(Ok(event)) => {
                    press(event, &plugins);
                    Ok(())
                }
                Some(Err(error)) => Err(error),
                None => Err(anyhow!("MK.2 button reader stopped")),
            },
            () = plugins.changed(&config) => {
                show_plugins(&plugins, &config.keys, &mut device, &state)
            }
            _ = reload.tick(), if file.is_some() => match file.as_mut().and_then(ConfigFile::poll) {
                Some(Ok(next)) => {
                    let used = reconfigure(next, &mut config, &mut plugins, &mut device, &state);
                    eprintln!("Loaded the changed deck.toml.");
                    used
                }
                Some(Err(error)) => {
                    let reason = format!("{error:#}").replace(['\r', '\n'], " ");
                    eprintln!("deck.toml changed but could not be used, so the deck keeps the last version that worked: {reason}");
                    Ok(())
                }
                None => Ok(()),
            },
            command = commands.recv() => match command {
                Some(Command::Use(next)) => reconfigure(*next, &mut config, &mut plugins, &mut device, &state),
                Some(Command::Restart(uuid)) => {
                    plugins.restart(&uuid);
                    Ok(())
                }
                Some(Command::Quit) | None => {
                    if let Some((controller, _)) = device.as_mut()
                        && let Err(error) = controller.turn_off(Instant::now())
                    {
                        eprintln!("Could not turn the Stream Deck off: {error:#}");
                    }
                    return Ok(());
                }
            },
            () = blink_wait(blink) => match device.as_mut() {
                Some((controller, _)) => controller.tick(Instant::now()),
                None => Ok(()),
            },
            _ = retry.tick(), if device.is_none() => {
                match open(&config, &targets, plugins.faces(&config.keys)) {
                    Ok(opened) => {
                        device = Some(opened);
                        if !device_trouble.is_empty() {
                            eprintln!("Found the Stream Deck MK.2.");
                            device_trouble.clear();
                        }
                        state.send_modify(|state| state.device = true);
                    }
                    Err(error) => {
                        let reason = format!("{error:#}");
                        if reason != device_trouble {
                            eprintln!("No Stream Deck MK.2 to use ({reason}); looking again every few seconds.");
                            device_trouble = reason;
                        }
                    }
                }
                Ok(())
            }
        };
        if let Err(error) = used {
            device_trouble = format!("{error:#}");
            eprintln!(
                "The Stream Deck MK.2 stopped working ({device_trouble}); looking for it again."
            );
            device = None;
            state.send_modify(|state| state.device = false);
        }
    }
}

/// Opens the Stream Deck and shows `config` on it.
fn open(
    config: &Config,
    targets: &ButtonTargets,
    plugins: [Option<PluginFace>; KEYS],
) -> Result<(Controller<impl Deck + use<>>, ButtonEvents)> {
    let (deck, buttons) = device::connect(config.brightness, targets.clone())?;
    let mut controller = Controller::new(deck, config.keys.clone(), targets.clone())?;
    controller.set_plugins(plugins);
    controller.update(Instant::now())?;
    Ok((controller, buttons))
}

/// Uses `next` from now on.
fn reconfigure<D: Deck>(
    next: Config,
    config: &mut Config,
    plugins: &mut plugin::Plugins,
    device: &mut Option<(Controller<D>, ButtonEvents)>,
    state: &watch::Sender<State>,
) -> Result<()> {
    plugins.want(&next);
    let faces = plugins.faces(&next.keys);
    publish_plugins(state, &faces, plugins.in_use(&next.keys));
    let used = match device.as_mut() {
        Some((controller, _)) => {
            controller.set_plugins(faces);
            let brightness = if next.brightness == config.brightness {
                Ok(())
            } else {
                controller.set_brightness(next.brightness)
            };
            brightness.and_then(|()| {
                if next.keys != config.keys {
                    controller.set_keys(next.keys.clone(), Instant::now())
                } else {
                    controller.update(Instant::now())
                }
            })
        }
        None => Ok(()),
    };
    *config = next;
    used
}

/// Shows what the plugins give `keys`.
fn show_plugins<D: Deck>(
    plugins: &plugin::Plugins,
    keys: &[Key; KEYS],
    device: &mut Option<(Controller<D>, ButtonEvents)>,
    state: &watch::Sender<State>,
) -> Result<()> {
    let faces = plugins.faces(keys);
    publish_plugins(state, &faces, plugins.in_use(keys));
    match device.as_mut() {
        Some((controller, _)) => {
            controller.set_plugins(faces);
            controller.update(Instant::now())
        }
        None => Ok(()),
    }
}

/// Tells the window what plugin keys show and which plugins they use, only
/// when that changed, so a deck without plugin keys never wakes it for this.
fn publish_plugins(
    state: &watch::Sender<State>,
    faces: &[Option<PluginFace>; KEYS],
    in_use: Vec<plugin::InUse>,
) {
    state.send_if_modified(|state| {
        let changed = state.plugins != *faces || state.in_use != in_use;
        if changed {
            state.plugins = faces.clone();
            state.in_use = in_use;
        }
        changed
    });
}

fn press(event: ButtonEvent, plugins: &plugin::Plugins) {
    match event {
        ButtonEvent::Plugin { index, press } => plugins.press(index, press),
    }
}

async fn next_button<D>(
    device: &mut Option<(Controller<D>, ButtonEvents)>,
) -> Option<Result<ButtonEvent>> {
    match device {
        Some((_, buttons)) => buttons.recv().await,
        None => pending().await,
    }
}

async fn blink_wait(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => time::sleep_until(deadline).await,
        None => pending().await,
    }
}

/// Opens `url` with the system's handler for it, off the deck's loop.
pub(crate) fn open_link(url: String) {
    tokio::task::spawn_blocking(move || {
        let result = open_command(&url)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        if !result.is_ok_and(|status| status.success()) {
            eprintln!("Could not open {url}.");
        }
    });
}

/// The system's handler for a link.
fn open_command(url: &str) -> Process {
    #[cfg(target_os = "macos")]
    let mut command = Process::new("/usr/bin/open");
    #[cfg(windows)]
    let mut command = {
        use std::os::windows::process::CommandExt;
        let mut command = Process::new("rundll32.exe");
        command
            .arg("url.dll,FileProtocolHandler")
            .creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        command
    };
    #[cfg(not(any(target_os = "macos", windows)))]
    let mut command = Process::new("xdg-open");
    command.arg(url);
    command
}
