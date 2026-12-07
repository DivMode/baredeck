//! The deck: live T3 Code state on a Stream Deck MK.2, and its keys acting on
//! T3 Code. `baredeck run` runs it on the main thread and the app on its
//! `deck` thread, both on a single-threaded Tokio runtime (ADR 0004
//! decision 1). A missing or unplugged Stream Deck is a state, not an exit:
//! the deck looks for one every few seconds.

use std::{
    future::pending,
    process::{Command as Process, Stdio},
    sync::{Arc, Mutex, mpsc as std_mpsc},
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
    device::{self, ButtonEvent, ButtonEvents, ButtonTargets, Deck, ThreadLink},
    plugin,
    state::{Controller, PluginFace, View},
    t3,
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
    /// Connect to T3 Code again now, with the token file as it is, rather
    /// than when the next retry is due.
    Reconnect,
    /// Stop the plugin with this UUID and start it again now, rather than
    /// after the pause that follows a stop.
    Restart(String),
    /// Clear every key, turn the brightness to 0 and stop.
    Quit,
}

/// What the deck is doing, for the window and the menu bar icon.
#[derive(Clone, Default)]
pub struct State {
    /// What T3 Code shows now; `None` while it is not connected.
    pub view: Option<View>,
    /// Where the deck reaches T3 Code, or why it can't.
    pub link: t3::Link,
    /// Whether the deck connects to T3 Code: only while a key uses it
    /// (`t3::wanted`). Without one, nothing says anything about T3 Code.
    pub t3: bool,
    /// Whether a Stream Deck MK.2 is open.
    pub device: bool,
    /// What each plugin key's plugin shows; `None` for other keys.
    pub plugins: [Option<PluginFace>; KEYS],
    /// The plugins the deck's keys use and what each is doing, by UUID, for
    /// the window's plugin list.
    pub in_use: Vec<plugin::InUse>,
}

impl State {
    /// A deck's state before its loop runs, which the window starts from: it
    /// never speaks of T3 Code for a deck without T3 Code keys, nor leaves it
    /// out for one with them.
    fn first(config: &Config) -> Self {
        Self {
            t3: t3::wanted(config),
            ..Self::default()
        }
    }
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
        let (publish, state) = watch::channel(State::first(&config));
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
    pub(crate) fn for_test(
        config: &Config,
    ) -> (Self, mpsc::UnboundedReceiver<Command>, watch::Sender<State>) {
        let (commands, received) = mpsc::unbounded_channel();
        let (publish, state) = watch::channel(State::first(config));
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
    // One for the whole run: reconnects share what was issued.
    let tokens = Arc::new(Mutex::new(t3::Tokens::new(t3::token::t3_command())));
    // Connects to T3 Code only for a deck with T3 Code keys.
    let mut t3 = connection(&config, &tokens)?;
    let connects = t3.is_some();
    state.send_if_modified(|state| std::mem::replace(&mut state.t3, connects) != connects);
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
            heard = hear(&mut t3) => match heard? {
                Heard::View(shown) => {
                    let shown = *shown;
                    let used = match device.as_mut() {
                        Some((controller, _)) => controller.update(shown.as_ref(), Instant::now()),
                        None => Ok(()),
                    };
                    state.send_modify(|state| state.view = shown);
                    used
                }
                Heard::Link(link) => {
                    state.send_modify(|state| state.link = link);
                    Ok(())
                }
                Heard::Open(target) => {
                    open_thread(&target.environment_id, &target.thread_id);
                    Ok(())
                }
            },
            button = next_button(&mut device) => match button {
                Some(Ok(event)) => {
                    press(event, t3.as_ref(), &plugins);
                    Ok(())
                }
                Some(Err(error)) => Err(error),
                None => Err(anyhow!("MK.2 button reader stopped")),
            },
            () = plugins.changed(&config) => {
                let shown = shown(t3.as_ref());
                show_plugins(&plugins, &config.keys, &mut device, &state, shown.as_ref())
            }
            _ = reload.tick(), if file.is_some() => match file.as_mut().and_then(ConfigFile::poll) {
                Some(Ok(next)) => {
                    let used = reconfigure(next, &mut config, &mut t3, &tokens, &mut plugins, &mut device, &state)?;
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
                Some(Command::Use(next)) => reconfigure(*next, &mut config, &mut t3, &tokens, &mut plugins, &mut device, &state)?,
                Some(Command::Reconnect) => {
                    connect_again(&config, &mut t3, &tokens, &state)?;
                    match device.as_mut() {
                        Some((controller, _)) => controller.update(None, Instant::now()),
                        None => Ok(()),
                    }
                }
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
                match open(&config, &targets, shown(t3.as_ref()).as_ref(), plugins.faces(&config.keys)) {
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
    view: Option<&View>,
    plugins: [Option<PluginFace>; KEYS],
) -> Result<(Controller<impl Deck + use<>>, ButtonEvents)> {
    let (deck, buttons) = device::connect(config.brightness, targets.clone())?;
    let mut controller = Controller::new(deck, config.keys.clone(), targets.clone())?;
    controller.set_plugins(plugins);
    controller.update(view, Instant::now())?;
    Ok((controller, buttons))
}

/// Uses `next` from now on, watching T3 Code again only when what the deck
/// subscribes to changed, starting to when it gains its first T3 Code key and
/// stopping when it loses its last. The inner result is the Stream Deck's.
fn reconfigure<D: Deck>(
    next: Config,
    config: &mut Config,
    t3: &mut Option<t3::Connection>,
    tokens: &Arc<Mutex<t3::Tokens>>,
    plugins: &mut plugin::Plugins,
    device: &mut Option<(Controller<D>, ButtonEvents)>,
    state: &watch::Sender<State>,
) -> Result<Result<()>> {
    // A change of `origin` includes one between automatic (`None`) and set.
    let reconnect = if t3::wanted(&next) {
        t3.is_none()
            || next.origin != config.origin
            || next.token_file != config.token_file
            || t3::subscriptions(&next) != t3::subscriptions(config)
    } else {
        t3.is_some()
    };
    if reconnect {
        connect_again(&next, t3, tokens, state)?;
    }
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
                if reconnect || next.keys != config.keys {
                    let shown = t3
                        .as_mut()
                        .and_then(|t3| t3.views.borrow_and_update().clone());
                    controller.set_keys(next.keys.clone(), shown.as_ref(), Instant::now())
                } else {
                    Ok(())
                }
            })
        }
        None => Ok(()),
    };
    *config = next;
    Ok(used)
}

/// Shows what the plugins give `keys`.
fn show_plugins<D: Deck>(
    plugins: &plugin::Plugins,
    keys: &[Key; KEYS],
    device: &mut Option<(Controller<D>, ButtonEvents)>,
    state: &watch::Sender<State>,
    view: Option<&View>,
) -> Result<()> {
    let faces = plugins.faces(keys);
    publish_plugins(state, &faces, plugins.in_use(keys));
    match device.as_mut() {
        Some((controller, _)) => {
            controller.set_plugins(faces);
            controller.update(view, Instant::now())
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

/// Replaces the T3 Code connection with a new one for `config`, which shows
/// nothing until it connects, or with none when `config` has no T3 Code key.
/// Dropping the old one ends its thread and closes its socket.
fn connect_again(
    config: &Config,
    t3: &mut Option<t3::Connection>,
    tokens: &Arc<Mutex<t3::Tokens>>,
    state: &watch::Sender<State>,
) -> Result<()> {
    *t3 = connection(config, tokens)?;
    let connects = t3.is_some();
    state.send_modify(|state| {
        state.view = None;
        state.link = t3::Link::default();
        state.t3 = connects;
    });
    Ok(())
}

/// The T3 Code connection for `config`: one only when a key uses T3 Code.
/// `tokens` is the whole run's, so a connection started again never issues a
/// second token.
fn connection(config: &Config, tokens: &Arc<Mutex<t3::Tokens>>) -> Result<Option<t3::Connection>> {
    t3::wanted(config)
        .then(|| t3::watch(config.clone(), Arc::clone(tokens)))
        .transpose()
}

/// What the T3 Code connection said.
enum Heard {
    View(Box<Option<View>>),
    Link(t3::Link),
    Open(ThreadLink),
}

/// Waits for the T3 Code connection to say something; forever while there is
/// none. Cancel-safe.
async fn hear(t3: &mut Option<t3::Connection>) -> Result<Heard> {
    let Some(t3) = t3 else {
        return pending().await;
    };
    let heard = tokio::select! {
        result = t3.views.changed() => result
            .ok()
            .map(|()| Heard::View(Box::new(t3.views.borrow_and_update().clone()))),
        result = t3.links.changed() => result
            .ok()
            .map(|()| Heard::Link(t3.links.borrow_and_update().clone())),
        target = t3.opens.recv() => target.map(Heard::Open),
    };
    heard.context("T3 Code socket reader stopped")
}

/// What T3 Code shows now; nothing while there is no connection.
fn shown(t3: Option<&t3::Connection>) -> Option<View> {
    t3.and_then(|t3| t3.views.borrow().clone())
}

fn press(event: ButtonEvent, t3: Option<&t3::Connection>, plugins: &plugin::Plugins) {
    match event {
        ButtonEvent::Plugin { index, press } => plugins.press(index, press),
        ButtonEvent::Open(target) => {
            open_thread(&target.environment_id, &target.thread_id);
            if let Some(t3) = t3 {
                #[expect(
                    clippy::let_underscore_must_use,
                    reason = "the thread opens either way; selecting it for the controls is extra"
                )]
                let _ = t3.commands.send(t3::Input::Select(target));
            }
        }
        // With no connection, a T3 Code key was pressed just before the deck
        // lost its last one: there is nothing to tell.
        ButtonEvent::Refresh => {
            if let Some(t3) = t3
                && let Err(error) = t3.commands.send(t3::Input::Refresh)
            {
                eprintln!("{error}");
            }
        }
        ButtonEvent::Control {
            index,
            control,
            thread,
            held,
        } => {
            if let Some(t3) = t3
                && let Err(error) = t3.commands.send(t3::Input::Press {
                    index,
                    control,
                    thread,
                    held,
                })
            {
                eprintln!("{error}");
            }
        }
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

fn open_thread(environment: &str, thread: &str) {
    // Turnkey (MIT), src/core/commands.ts. The desktop handles this link.
    open_link(format!(
        "t3code://threads/{}/{}",
        t3::url_component(environment),
        t3::url_component(thread)
    ));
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

/// The system's handler for a link: T3 Code registers itself for t3code:.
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

#[cfg(all(test, unix))]
mod tests {
    use std::{
        io::ErrorKind,
        net::{Ipv4Addr, TcpListener, TcpStream},
        sync::atomic::{AtomicBool, Ordering},
    };

    use anyhow::bail;
    use elgato_streamdeck::StreamDeck;
    use tokio_tungstenite::tungstenite::{self as ws, WebSocket};

    use super::*;
    use crate::t3::tests::{ISSUED, answer_ticket, issued, token_scratch};

    const TIMEOUT: Duration = Duration::from_secs(5);

    /// T3 Code on a loopback port: its ticket endpoint, which answers 200
    /// while `accepting` and 403 after, and its WebSocket. It reports each
    /// bearer token it is sent and each socket it accepts.
    struct FakeT3 {
        origin: String,
        accepting: Arc<AtomicBool>,
        tickets: std_mpsc::Receiver<String>,
        sockets: std_mpsc::Receiver<WebSocket<TcpStream>>,
    }

    impl FakeT3 {
        fn start() -> Result<Self> {
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
            let origin = format!("http://{}", listener.local_addr()?);
            let accepting = Arc::new(AtomicBool::new(true));
            let (send_ticket, tickets) = std_mpsc::channel();
            let (send_socket, sockets) = std_mpsc::channel();
            let accepts = Arc::clone(&accepting);
            thread::spawn(move || {
                for stream in listener.incoming() {
                    let Ok(mut stream) = stream else { return };
                    let mut first = [0; 4];
                    if stream.peek(&mut first).is_err() {
                        continue;
                    }
                    if &first != b"POST" {
                        if stream.set_read_timeout(Some(TIMEOUT)).is_ok()
                            && let Ok(socket) = ws::accept(stream)
                        {
                            #[expect(
                                clippy::let_underscore_must_use,
                                reason = "a socket the test no longer waits for needs no report"
                            )]
                            let _ = send_socket.send(socket);
                        }
                        continue;
                    }
                    answer_ticket(
                        &mut stream,
                        |_| {
                            if accepts.load(Ordering::SeqCst) {
                                200
                            } else {
                                403
                            }
                        },
                        |token| {
                            #[expect(
                                clippy::let_underscore_must_use,
                                reason = "a ticket the test no longer waits for needs no report"
                            )]
                            let _ = send_ticket.send(token);
                        },
                    );
                }
            });
            Ok(Self {
                origin,
                accepting,
                tickets,
                sockets,
            })
        }
    }

    /// Reads from `peer` until the deck's side closes it; fails if it is
    /// still open after `TIMEOUT`.
    fn wait_closed(peer: &mut WebSocket<TcpStream>) -> Result<()> {
        loop {
            match peer.read() {
                Ok(_) => {}
                Err(ws::Error::Io(error))
                    if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) =>
                {
                    bail!("the T3 Code socket is still open");
                }
                Err(_) => return Ok(()),
            }
        }
    }

    #[tokio::test]
    async fn a_deck_connects_to_t3_code_only_while_it_has_a_t3_code_key() -> Result<()> {
        let (directory, tokens) = token_scratch("deck-on-demand")?;
        let server = FakeT3::start()?;
        let deck = |key: Key| {
            let mut keys: [Key; KEYS] = std::array::from_fn(|_| Key::Empty);
            keys[0] = key;
            Config {
                origin: Some(server.origin.clone()),
                // Missing: the first connection issues it.
                token_file: directory.join("token"),
                brightness: 60,
                start_at_login: false,
                show_menu_bar_icon: true,
                keys,
                plugins: Default::default(),
                file: directory.join("deck.toml"),
            }
        };
        let with_t3 = deck(Key::Overview);
        let without_t3 = deck(Key::Empty);
        let tokens = Arc::new(Mutex::new(tokens));
        let (state, _watching) = watch::channel(State::default());
        let mut plugins = plugin::Plugins::new();
        let mut device: Option<(Controller<StreamDeck>, ButtonEvents)> = None;

        // As the deck starts: connected, with the token it issued.
        let mut config = with_t3.clone();
        let mut t3 = connection(&config, &tokens)?;
        assert_eq!(server.tickets.recv_timeout(TIMEOUT)?, ISSUED);
        let mut peer = server.sockets.recv_timeout(TIMEOUT)?;
        assert_eq!(issued(&directory), 1);

        // Its last T3 Code key gone: the connection goes and its socket
        // closes; the window is told the deck no longer connects.
        reconfigure(
            without_t3,
            &mut config,
            &mut t3,
            &tokens,
            &mut plugins,
            &mut device,
            &state,
        )??;
        assert!(t3.is_none());
        assert!(!state.borrow().t3);
        wait_closed(&mut peer)?;

        // A T3 Code key again: it connects again. T3 Code now rejects the
        // token this run issued, which is reported, not replaced: the run's
        // tokens outlast the connection that was stopped.
        server.accepting.store(false, Ordering::SeqCst);
        reconfigure(
            with_t3,
            &mut config,
            &mut t3,
            &tokens,
            &mut plugins,
            &mut device,
            &state,
        )??;
        assert!(state.borrow().t3);
        let links = &mut t3.as_mut().context("connected again")?.links;
        assert_eq!(server.tickets.recv_timeout(TIMEOUT)?, ISSUED);
        let link = tokio::time::timeout(TIMEOUT, links.wait_for(|link| link.problem.is_some()))
            .await??
            .clone();
        assert_eq!(
            link.problem.as_deref(),
            Some("websocket-ticket POST returned HTTP 403")
        );
        assert_eq!(issued(&directory), 1);
        Ok(())
    }
}
