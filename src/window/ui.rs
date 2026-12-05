//! BareDeck's state and its window: the deck as the hardware shows it, a
//! panel that explains and edits the selected key, Save, and the switches.
//! The state lives in the app, not the window, so closing the window keeps
//! unsaved edits (ADR 0004 decision 5).

use std::{
    cell::Cell,
    io,
    path::{Path, PathBuf},
    rc::Rc,
    sync::Arc,
    time::Duration,
};

use crate::{
    config::{Config, ConfigFile, FileState, KEYS, Key, Reading},
    deck::{self, Command},
    render::Renderer,
    service::{self, LoginItem},
    state::Face,
    t3,
};
use anyhow::{Context as _, Result};
use gpui::{
    AnyElement, AppContext, Bounds, ClickEvent, Context, FontWeight, Hsla, Image, ImageFormat,
    IntoElement, MouseButton, MouseDownEvent, MouseMoveEvent, ParentElement, Pixels, Render,
    RenderImage, SharedString, Styled, Task, Window, WindowHandle, canvas, div, img, prelude::*,
    px, relative, rgb, rgba,
};

use super::{
    deck::{DeckFile, Edits, SaveError, Switch, same_key, writable},
    keys, setup, tray,
};

/// Each key image pixel becomes a 3×3 block: 216 pixels, shown at 108 points,
/// one image pixel per screen pixel on a Retina display.
const SCALE: u32 = 3;
const KEY: f32 = 108.;
const GAP: f32 = 14.;

const BACKGROUND: u32 = 0x0b0d12;
const PANEL: u32 = 0x12151c;
const FRAME: u32 = 0x1a1d24;
const EDGE: u32 = 0x2a2f3a;
const TEXT: u32 = 0xeef1f6;
const MUTED: u32 = 0x8d97a8;
const ACCENT: u32 = 0x82b2ff;
const AMBER: u32 = 0xffc260;
const RED: u32 = 0xff8189;

/// How long Quit waits for the deck to turn the Stream Deck off.
const QUIT_LIMIT: Duration = Duration::from_secs(3);

/// How long a read of deck.toml may take before the window and the log say
/// BareDeck is waiting for it.
const WAIT_NOTICE: Duration = Duration::from_secs(3);

const CHANGED_ON_DISK: &str = "deck.toml was changed outside BareDeck. Reload it to see those changes; your unsaved changes here are then discarded.";

const CONNECTED: &str = "Connected. This is your deck; click a key to see what it does.";

#[cfg(target_os = "macos")]
const SHOW_ICON: &str = "Show the icon in the menu bar";
#[cfg(not(target_os = "macos"))]
const SHOW_ICON: &str = "Show the icon in the tray";

pub struct AppView {
    path: PathBuf,
    /// This program, as the login item starts it.
    program: PathBuf,
    screen: Screen,
    renderer: Renderer,
    images: [Option<(Face, Arc<RenderImage>)>; KEYS],
    /// The window while it is open.
    pub window: Option<WindowHandle<AppView>>,
    /// The deck, on its own thread, once a deck file has loaded.
    deck: Option<deck::Running>,
    /// What the deck reports, followed by `_following`.
    state: deck::State,
    _following: Option<Task<()>>,
    /// Why there is no deck, when it stopped or could not start.
    deck_error: Option<String>,
    /// Why this deck's token can't reach T3 Code, when it can't.
    token_problem: Option<String>,
    /// How long the `deck.toml` thread's read has been outstanding; `None`
    /// when the thread could not start.
    reading: Option<Reading>,
    /// Whether that read has taken longer than `WAIT_NOTICE`.
    waiting: bool,
    /// deck.toml as last read, when it is not shown yet because that would
    /// discard unsaved changes here, or setup is still writing it.
    pending: Option<FileState<Loaded>>,
    /// The switches of the deck file last loaded.
    settings: Option<Settings>,
    login: Login,
    tray: Option<tray::Tray>,
    /// Why the icon could not be shown. It is tried again when its switch is
    /// flipped.
    tray_error: Option<String>,
    slider: Rc<Cell<Bounds<Pixels>>>,
}

/// What the `deck.toml` thread makes of the file each time it changes.
struct Loaded {
    file: DeckFile,
    /// Why this deck's token can't reach T3 Code, when it can't.
    token_problem: Option<String>,
}

impl Loaded {
    /// Runs on the `deck.toml` thread: reads the deck and its token file.
    fn load(path: &Path) -> Result<Self> {
        let file = DeckFile::load(path)?;
        Ok(Self {
            token_problem: token_problem(&file.config),
            file,
        })
    }
}

#[derive(Clone, Copy)]
struct Settings {
    start_at_login: bool,
    show_menu_bar_icon: bool,
}

impl Settings {
    fn of(config: &Config) -> Self {
        Self {
            start_at_login: config.start_at_login,
            show_menu_bar_icon: config.show_menu_bar_icon,
        }
    }
}

/// The login item, made to match `start_at_login` in the background.
#[derive(Default)]
struct Login {
    item: Option<LoginItem>,
    busy: bool,
    /// Asked for again while busy: the file changed meanwhile.
    again: bool,
    error: Option<String>,
}

enum Screen {
    /// Until the first read of deck.toml finishes.
    Reading,
    Setup(SetupScreen),
    Deck(Box<DeckScreen>),
    Broken(String),
}

struct SetupScreen {
    start_at_login: bool,
    busy: bool,
    /// Setup wrote the deck; it is shown once the watcher reads it.
    connected: bool,
    message: Option<String>,
}

struct DeckScreen {
    file: DeckFile,
    edits: Edits,
    writable: bool,
    selected: Option<usize>,
    notice: Option<(String, u32)>,
    /// deck.toml changed outside this window; Save is refused until it is reloaded.
    conflict: bool,
}

impl AppView {
    pub fn new(path: PathBuf, program: PathBuf, cx: &mut Context<Self>) -> Self {
        // The font is embedded in the binary; it fails to load only if the
        // build itself is broken.
        let renderer = Renderer::new().expect("load the embedded key font");
        let mut app = Self {
            reading: None,
            waiting: false,
            pending: None,
            screen: Screen::Reading,
            renderer,
            images: Default::default(),
            window: None,
            deck: None,
            state: deck::State::default(),
            _following: None,
            deck_error: None,
            token_problem: None,
            settings: None,
            login: Login::default(),
            tray: None,
            tray_error: None,
            slider: Rc::new(Cell::new(Bounds::default())),
            program,
            path,
        };
        // Every read of deck.toml and its token file happens on the
        // `deck.toml` thread: a read can block indefinitely, and the icon,
        // the window and Quit must keep working meanwhile (ADR 0004).
        match ConfigFile::watch(app.path.clone(), writable, Loaded::load) {
            Ok((mut states, reading)) => {
                app.reading = Some(reading);
                cx.spawn(async move |this, cx| {
                    while let Some(state) = states.recv().await {
                        if this
                            .update(cx, |app, cx| app.file_changed(state, cx))
                            .is_err()
                        {
                            return;
                        }
                    }
                })
                .detach();
            }
            Err(error) => {
                app.screen = Screen::Broken(format!("{error:#}"));
                app.show_icon();
            }
        }
        // Otherwise the icon comes with the first read, as the file says, or
        // once that read has been waited on (`tick`): one turned off in the
        // file isn't flashed at every launch.
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(deck::RELOAD_INTERVAL).await;
                if this.update(cx, |app, cx| app.tick(cx)).is_err() {
                    return;
                }
            }
        })
        .detach();
        app
    }

    /// The window opened on this state.
    pub fn attach(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.window = window.window_handle().downcast::<Self>();
        self.refresh_images(Some(window), cx);
    }

    /// The window closed; the deck, the icon and unsaved edits stay.
    pub fn detach(&mut self, cx: &mut Context<Self>) {
        self.window = None;
        self.refresh_images(None, cx);
    }

    /// Quit: turns the Stream Deck off and takes the icon away.
    pub fn quit(&mut self) {
        if let Some(running) = self.deck.take() {
            running.stop(QUIT_LIMIT);
        }
        self.tray = None;
    }

    /// deck.toml changed, as the `deck.toml` thread read it: shown at once,
    /// unless that would discard unsaved changes here or setup is writing it.
    fn file_changed(&mut self, state: FileState<Loaded>, cx: &mut Context<Self>) {
        if !self.keeps_screen() {
            self.pending = None;
            self.use_state(state, cx);
            return;
        }
        // The switches and writability still follow the file.
        if let FileState::Loaded { file, writable } = &state {
            self.settings = Some(Settings::of(&file.file.config));
            self.show_icon();
            self.apply_login(cx);
            if let Screen::Deck(deck) = &mut self.screen
                && deck.writable != *writable
            {
                deck.writable = *writable;
                cx.notify();
            }
        }
        self.pending = Some(state);
    }

    /// Whether a change to deck.toml waits to be shown: it would discard
    /// unsaved changes here, or setup is still writing the file.
    fn keeps_screen(&self) -> bool {
        match &self.screen {
            Screen::Deck(deck) => !deck.edits.same(&deck.file.saved),
            Screen::Setup(setup) => setup.busy && !setup.connected,
            Screen::Reading | Screen::Broken(_) => false,
        }
    }

    /// Shows deck.toml as last read, once nothing here keeps it waiting.
    fn show_pending(&mut self, cx: &mut Context<Self>) {
        if !self.keeps_screen()
            && let Some(state) = self.pending.take()
        {
            self.use_state(state, cx);
        }
    }

    /// Shows deck.toml as read, or first-run setup when there is none.
    fn use_state(&mut self, state: FileState<Loaded>, cx: &mut Context<Self>) {
        let (selected, notice) = match (&self.screen, &state) {
            (Screen::Deck(deck), FileState::Loaded { file, .. }) => (
                deck.selected,
                // BareDeck's own save shows the same deck, and keeps saying so.
                deck.notice
                    .clone()
                    .filter(|_| shows_same(&deck.file, &file.file)),
            ),
            (Screen::Setup(setup), _) if setup.connected => (None, Some((CONNECTED.into(), MUTED))),
            _ => (None, None),
        };
        self.token_problem = None;
        self.screen = match state {
            FileState::Missing => Screen::Setup(SetupScreen {
                start_at_login: true,
                busy: false,
                connected: false,
                message: None,
            }),
            FileState::Unreadable(reason) => Screen::Broken(reason),
            FileState::Loaded {
                file:
                    Loaded {
                        file,
                        token_problem,
                    },
                writable,
            } => {
                self.settings = Some(Settings::of(&file.config));
                self.token_problem = token_problem;
                Screen::Deck(Box::new(DeckScreen {
                    edits: file.saved,
                    writable,
                    file,
                    selected,
                    notice,
                    conflict: false,
                }))
            }
        };
        self.use_edits(cx);
        self.show_icon();
        if matches!(self.screen, Screen::Deck(_)) {
            self.apply_login(cx);
        }
        self.refresh_images(None, cx);
        cx.notify();
    }

    /// Shows the deck file and its unsaved edits on the Stream Deck, starting
    /// the deck the first time. A deck file that can't be read leaves the
    /// deck showing the last one that could.
    fn use_edits(&mut self, cx: &mut Context<Self>) {
        let Screen::Deck(screen) = &self.screen else {
            self.show_status();
            return;
        };
        let config = Config {
            keys: screen.edits.keys,
            brightness: screen.edits.brightness,
            ..screen.file.config.clone()
        };
        if let Some(running) = &self.deck
            && running.commands.send(Command::Use(config.clone())).is_ok()
        {
            return;
        }
        match deck::Running::start(config) {
            Ok(running) => {
                self.follow(&running, cx);
                self.deck = Some(running);
                self.deck_error = None;
            }
            Err(error) => self.deck_error = Some(format!("{error:#}")),
        }
        self.show_status();
    }

    /// Follows the deck's state until its thread ends.
    fn follow(&mut self, running: &deck::Running, cx: &mut Context<Self>) {
        let mut state = running.state.clone();
        self._following = Some(cx.spawn(async move |this, cx| {
            while state.changed().await.is_ok() {
                let now = state.borrow_and_update().clone();
                if this.update(cx, |app, cx| app.show(now, cx)).is_err() {
                    return;
                }
            }
            // Ended without Quit; the log says why.
            let _ = this.update(cx, |app, cx| {
                app.deck = None;
                app.state = deck::State::default();
                app.deck_error = Some("the deck stopped; BareDeck's log says why".into());
                app.refresh_images(None, cx);
                app.show_status();
                cx.notify();
            });
        }));
    }

    fn show(&mut self, state: deck::State, cx: &mut Context<Self>) {
        let before = self.status();
        self.state = state;
        // Redraw only when a face or the status line changed.
        if self.refresh_images(None, cx) || self.status() != before {
            cx.notify();
        }
        self.show_status();
    }

    /// The icon's menu says what the deck is doing.
    fn show_status(&self) {
        if let Some(tray) = &self.tray {
            tray.set_status(self.short_status());
        }
    }

    fn short_status(&self) -> &'static str {
        match &self.screen {
            _ if self.waiting => "Waiting to read deck.toml",
            Screen::Reading => "Reading deck.toml",
            Screen::Setup(_) if self.deck.is_none() => "Not set up yet",
            Screen::Broken(_) if self.deck.is_none() => "deck.toml has a problem",
            _ if self.deck.is_none() => "Deck stopped",
            _ if !self.state.device => "Stream Deck unplugged",
            _ if self.state.view.is_none() => "T3 Code offline",
            _ => "Deck connected",
        }
    }

    /// One line on the deck and T3 Code, in plain words, and whether all is
    /// well.
    fn status(&self) -> (String, bool) {
        if self.waiting {
            return (format!("{}.", self.waiting_message()), false);
        }
        if let Some(error) = &self.deck_error {
            return (format!("The deck is not running: {error}."), false);
        }
        let connected = self.state.view.is_some();
        let t3 = match &self.token_problem {
            Some(problem) => problem.clone(),
            None if connected => {
                "Connected to T3 Code. The keys show what the deck shows now.".into()
            }
            None => "T3 Code is not connected. Open T3 Code; BareDeck connects by itself.".into(),
        };
        if self.state.device {
            (t3, connected)
        } else {
            (
                format!(
                    "{t3} No Stream Deck MK.2 is plugged in; BareDeck looks for one every few seconds."
                ),
                false,
            )
        }
    }

    /// Every 500 ms: says so while a read of deck.toml is taking long, and
    /// shows a change that waited once nothing keeps it waiting.
    fn tick(&mut self, cx: &mut Context<Self>) {
        let waiting = self
            .reading
            .as_ref()
            .and_then(Reading::outstanding)
            .is_some_and(|outstanding| outstanding >= WAIT_NOTICE);
        if waiting != self.waiting {
            self.waiting = waiting;
            if waiting {
                eprintln!("{}", self.waiting_message());
                // Quit stays at hand while the read is stuck.
                self.show_icon();
            }
            self.show_status();
            cx.notify();
        }
        self.show_pending(cx);
    }

    fn waiting_message(&self) -> String {
        format!("Waiting to read deck.toml ({})", self.path.display())
    }

    /// Shows or hides the icon as the deck file says; shown until a deck file
    /// says otherwise, so a new BareDeck can be found.
    fn show_icon(&mut self) {
        if !self
            .settings
            .is_none_or(|settings| settings.show_menu_bar_icon)
        {
            self.tray = None;
        } else if self.tray.is_none() && self.tray_error.is_none() {
            match tray::Tray::new(self.short_status()) {
                Ok(tray) => self.tray = Some(tray),
                Err(error) => {
                    eprintln!("Could not show the BareDeck icon: {error:#}");
                    self.tray_error = Some(format!("{error:#}"));
                }
            }
        }
    }

    /// Makes the login item match the deck file's `start_at_login`, in the
    /// background.
    fn apply_login(&mut self, cx: &mut Context<Self>) {
        let Some(settings) = self.settings else {
            return;
        };
        if self.login.busy {
            self.login.again = true;
            return;
        }
        self.login.busy = true;
        self.login.again = false;
        let wanted = settings.start_at_login;
        let program = self.program.clone();
        let path = self.path.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move { service::apply(&program, &path, wanted) })
                .await;
            let _ = this.update(cx, |app, cx| {
                app.login.busy = false;
                match result {
                    Ok(item) => {
                        app.login.item = Some(item);
                        app.login.error = None;
                    }
                    Err(error) => app.login.error = Some(format!("{error:#}")),
                }
                if app.login.again {
                    app.apply_login(cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn keys(&self) -> Option<[Key; KEYS]> {
        match &self.screen {
            Screen::Deck(deck) => Some(deck.edits.keys),
            _ => None,
        }
    }

    /// Draws each key with the deck's renderer while the window is open, but
    /// only keys whose face changed. True when any did.
    fn refresh_images(&mut self, mut window: Option<&mut Window>, cx: &mut Context<Self>) -> bool {
        let Some(keys) = self.window.and(self.keys()) else {
            let mut changed = false;
            for (_, old) in self.images.iter_mut().filter_map(Option::take) {
                cx.drop_image(old, window.as_deref_mut());
                changed = true;
            }
            return changed;
        };
        let mut changed = false;
        for (index, key) in keys.into_iter().enumerate() {
            let face = Face::for_key(index, key, self.state.view.as_ref());
            if self.images[index]
                .as_ref()
                .is_some_and(|(shown, _)| *shown == face)
            {
                continue;
            }
            changed = true;
            let image = self
                .renderer
                .png_bytes(&face, false, SCALE)
                .and_then(|png| {
                    Image::from_bytes(ImageFormat::Png, png).to_image_data(cx.svg_renderer())
                });
            match image {
                Ok(image) => {
                    if let Some((_, old)) = self.images[index].replace((face, image)) {
                        cx.drop_image(old, window.as_deref_mut());
                    }
                }
                Err(error) => eprintln!("Could not draw key {}: {error:#}", index + 1),
            }
        }
        changed
    }

    fn deck(&mut self) -> Option<&mut DeckScreen> {
        match &mut self.screen {
            Screen::Deck(deck) => Some(deck.as_mut()),
            _ => None,
        }
    }

    /// An edit, shown on the Stream Deck at once and written by Save.
    fn edit(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        change: impl FnOnce(&mut Edits),
    ) {
        let Some(deck) = self.deck().filter(|deck| deck.writable) else {
            return;
        };
        change(&mut deck.edits);
        deck.notice = None;
        self.use_edits(cx);
        self.refresh_images(Some(window), cx);
        cx.notify();
    }

    /// A switch, written to deck.toml and applied as soon as it is flipped.
    fn flip(&mut self, switch: Switch, cx: &mut Context<Self>) {
        let other = matches!(self.login.item, Some(LoginItem::Other(_)));
        let Screen::Deck(deck) = &mut self.screen else {
            return;
        };
        if !deck.writable || (other && matches!(switch, Switch::StartAtLogin)) {
            return;
        }
        let on = !match switch {
            Switch::StartAtLogin => deck.file.config.start_at_login,
            Switch::ShowMenuBarIcon => deck.file.config.show_menu_bar_icon,
        };
        match deck.file.set(switch, on) {
            Ok(()) => {
                self.settings = Some(Settings::of(&deck.file.config));
                // As after Save: the file is what this window wrote.
                self.pending = None;
                match switch {
                    Switch::StartAtLogin => self.apply_login(cx),
                    Switch::ShowMenuBarIcon => {
                        self.tray_error = None;
                        self.show_icon();
                    }
                }
            }
            Err(SaveError::ChangedOnDisk) => {
                deck.conflict = true;
                deck.notice = Some((CHANGED_ON_DISK.into(), AMBER));
            }
            Err(SaveError::Failed(error)) => {
                deck.notice = Some((format!("Could not change deck.toml: {error:#}"), RED));
            }
        }
        cx.notify();
    }

    fn select(&mut self, index: usize, cx: &mut Context<Self>) {
        if let Some(deck) = self.deck() {
            deck.selected = (deck.selected != Some(index)).then_some(index);
            cx.notify();
        }
    }

    fn set_brightness_at(&mut self, x: Pixels, window: &mut Window, cx: &mut Context<Self>) {
        let bounds = self.slider.get();
        if bounds.size.width <= px(0.) {
            return;
        }
        let fraction = ((x - bounds.origin.x) / bounds.size.width).clamp(0., 1.);
        let brightness = (fraction * 100.).round() as u8;
        if self
            .deck()
            .is_some_and(|deck| deck.edits.brightness != brightness)
        {
            self.edit(window, cx, |edits| edits.brightness = brightness);
        }
    }

    fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(deck) = self.deck().filter(|deck| deck.writable) else {
            return;
        };
        if deck.edits.same(&deck.file.saved) {
            return;
        }
        match deck.file.save(&deck.edits) {
            Err(SaveError::ChangedOnDisk) => {
                deck.conflict = true;
                deck.notice = Some((CHANGED_ON_DISK.into(), AMBER));
            }
            Err(SaveError::Failed(error)) => {
                deck.notice = Some((format!("Could not save: {error:#}"), RED));
            }
            Ok(()) => {
                deck.edits = deck.file.saved;
                deck.conflict = false;
                deck.notice = Some(("Saved.".into(), MUTED));
                // The file is now what this window wrote, newer than any
                // read that waited.
                self.pending = None;
            }
        }
        self.refresh_images(Some(window), cx);
        cx.notify();
    }

    /// Reload from file: discards the unsaved changes and shows deck.toml as
    /// the `deck.toml` thread last read it, or as it next reads it.
    fn reload(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(deck) = self.deck() else {
            return;
        };
        deck.edits = deck.file.saved;
        deck.notice = None;
        self.use_edits(cx);
        self.show_pending(cx);
        self.refresh_images(Some(window), cx);
        cx.notify();
    }

    fn connect_t3(&mut self, cx: &mut Context<Self>) {
        let Screen::Setup(setup) = &mut self.screen else {
            return;
        };
        if setup.busy {
            return;
        }
        setup.busy = true;
        setup.message = None;
        let start = setup.start_at_login;
        let path = self.path.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move { first_run(&path, start) })
                .await;
            let _ = this.update(cx, |app, cx| {
                match result {
                    Ok(()) => {
                        // Shown once the `deck.toml` thread has read it.
                        if let Screen::Setup(setup) = &mut app.screen {
                            setup.connected = true;
                        }
                        app.show_pending(cx);
                    }
                    Err(error) => {
                        if let Screen::Setup(setup) = &mut app.screen {
                            setup.busy = false;
                            setup.message = Some(format!("{error:#}"));
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }
}

/// Whether two reads of deck.toml show the same deck and switches.
fn shows_same(a: &DeckFile, b: &DeckFile) -> bool {
    a.saved.same(&b.saved)
        && a.config.start_at_login == b.config.start_at_login
        && a.config.show_menu_bar_icon == b.config.show_menu_bar_icon
}

/// Why T3 Code won't accept this deck's token, in plain words.
fn token_problem(config: &Config) -> Option<String> {
    let error = t3::read_token_file(&config.token_file).err()?;
    let missing = error
        .root_cause()
        .downcast_ref::<io::Error>()
        .is_some_and(|error| error.kind() == io::ErrorKind::NotFound);
    Some(if missing {
        format!(
            "Not signed in to T3 Code: there is no token at {}.",
            config.token_file.display()
        )
    } else {
        format!("The T3 Code token can't be used: {error:#}.")
    })
}

/// Signs in and writes the deck. The app applies its start_at_login once it
/// loads it.
fn first_run(path: &Path, start: bool) -> Result<()> {
    let directory = path.parent().context("the config path has no directory")?;
    setup::issue_token(&setup::t3_command()?, &directory.join(setup::TOKEN_FILE))?;
    setup::write_default_config(path, start)?;
    Ok(())
}

// Drawing.

fn text(size: f32, color: u32) -> gpui::Div {
    div().text_size(px(size)).text_color(rgb(color))
}

fn label(content: impl Into<SharedString>) -> gpui::Div {
    text(11., MUTED)
        .font_weight(FontWeight::SEMIBOLD)
        .child(content.into().to_uppercase())
}

fn pill(
    id: (&'static str, usize),
    name: &str,
    chosen: bool,
    enabled: bool,
) -> gpui::Stateful<gpui::Div> {
    let base = div()
        .id(id)
        .px(px(10.))
        .py(px(5.))
        .rounded(px(7.))
        .border_1()
        .text_size(px(13.))
        .child(name.to_owned());
    let styled = if chosen {
        base.bg(rgba(0x82b2ff33))
            .border_color(rgb(ACCENT))
            .text_color(rgb(TEXT))
    } else {
        base.bg(rgb(FRAME))
            .border_color(rgb(EDGE))
            .text_color(rgb(if enabled { TEXT } else { MUTED }))
    };
    if enabled && !chosen {
        styled
            .cursor_pointer()
            .hover(|style| style.border_color(rgb(MUTED)))
    } else {
        styled
    }
}

fn button(id: &'static str, name: &str, primary: bool) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .px(px(16.))
        .py(px(8.))
        .rounded(px(8.))
        .text_size(px(14.))
        .font_weight(FontWeight::SEMIBOLD)
        .cursor_pointer()
        .when(primary, |this| {
            this.bg(rgb(ACCENT))
                .text_color(rgb(BACKGROUND))
                .hover(|style| style.opacity(0.9))
        })
        .when(!primary, |this| {
            this.bg(rgb(FRAME))
                .border_1()
                .border_color(rgb(EDGE))
                .text_color(rgb(TEXT))
                .hover(|style| style.border_color(rgb(MUTED)))
        })
        .child(name.to_owned())
}

fn switch(id: &'static str, name: &str, on: bool, enabled: bool) -> gpui::Stateful<gpui::Div> {
    let track: Hsla = if on {
        rgb(ACCENT).into()
    } else {
        rgb(EDGE).into()
    };
    div()
        .id(id)
        .flex()
        .items_center()
        .gap(px(10.))
        .when(enabled, |this| this.cursor_pointer())
        .when(!enabled, |this| this.opacity(0.5))
        .child(
            div()
                .w(px(36.))
                .h(px(20.))
                .rounded(px(10.))
                .bg(track)
                .p(px(2.))
                .flex()
                .when(on, |this| this.justify_end())
                .child(div().size(px(16.)).rounded(px(8.)).bg(rgb(TEXT))),
        )
        .child(text(14., TEXT).child(name.to_owned()))
}

impl Render for AppView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let body: AnyElement =
            match &self.screen {
                Screen::Reading => div()
                    .flex_1()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(if self.waiting {
                        text(14., AMBER).child(self.waiting_message())
                    } else {
                        text(14., MUTED).child("Reading deck.toml…")
                    })
                    .into_any_element(),
                Screen::Setup(setup) => self.render_setup(setup, cx).into_any_element(),
                Screen::Deck(deck) => self.render_deck(deck, cx).into_any_element(),
                Screen::Broken(error) => div()
                    .flex()
                    .flex_col()
                    .gap(px(12.))
                    .p(px(40.))
                    .child(
                        text(20., TEXT)
                            .font_weight(FontWeight::BOLD)
                            .child("This deck config can't be read"),
                    )
                    .child(text(14., MUTED).child(format!("{}", self.path.display())))
                    .child(text(14., RED).child(error.clone()))
                    .child(text(14., MUTED).child(
                        "Fix the file; BareDeck reads it again by itself. Until then the deck shows the last version that worked.",
                    ))
                    .when(self.waiting, |this| this.child(text(14., AMBER).child(self.waiting_message())))
                    .into_any_element(),
            };
        div()
            .size_full()
            .bg(rgb(BACKGROUND))
            .text_color(rgb(TEXT))
            .flex()
            .flex_col()
            .child(
                // The title bar, drawn by baredeck behind the window buttons.
                div()
                    .h(px(44.))
                    .flex_none()
                    .relative()
                    .flex()
                    .items_center()
                    .justify_center()
                    .border_b_1()
                    .border_color(rgb(0x171a21))
                    .child(
                        text(13., MUTED)
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("BareDeck"),
                    )
                    .child(
                        // Quit turns the deck off; closing the window doesn't.
                        div()
                            .id("quit")
                            .absolute()
                            .right(px(14.))
                            .top(px(10.))
                            .px(px(10.))
                            .py(px(3.))
                            .rounded(px(6.))
                            .border_1()
                            .border_color(rgb(EDGE))
                            .text_size(px(12.))
                            .text_color(rgb(MUTED))
                            .cursor_pointer()
                            .hover(|style| style.text_color(rgb(TEXT)).border_color(rgb(MUTED)))
                            .child("Quit BareDeck")
                            .on_click(|_: &ClickEvent, _, cx| cx.quit()),
                    ),
            )
            .child(div().flex_1().flex().flex_col().min_h(px(0.)).child(body))
    }
}

impl AppView {
    fn render_setup(&self, setup: &SetupScreen, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .flex_1()
            .flex()
            .items_center()
            .justify_center()
            .child(
                div()
                    .w(px(520.))
                    .p(px(32.))
                    .rounded(px(20.))
                    .bg(rgb(PANEL))
                    .border_1()
                    .border_color(rgb(EDGE))
                    .flex()
                    .flex_col()
                    .gap(px(18.))
                    .child(text(24., TEXT).font_weight(FontWeight::BOLD).child("Set up your Stream Deck"))
                    .child(text(14., MUTED).line_height(relative(1.5)).child(
                        "BareDeck shows your T3 Code threads on the deck. To do that it needs permission from T3 Code, which stays on this Mac.",
                    ))
                    .child(text(12., MUTED).child(format!("The deck will be saved as {}", self.path.display())))
                    .child(
                        switch("setup-login", "Start when I log in", setup.start_at_login, !setup.busy).on_click(cx.listener(
                            |app, _: &ClickEvent, _, cx| {
                                if let Screen::Setup(setup) = &mut app.screen
                                    && !setup.busy
                                {
                                    setup.start_at_login = !setup.start_at_login;
                                    cx.notify();
                                }
                            },
                        )),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(14.))
                            .child(
                                button(
                                    "connect",
                                    if setup.busy { "Connecting…" } else { "Connect to T3 Code" },
                                    true,
                                )
                                .on_click(cx.listener(|app, _: &ClickEvent, _, cx| app.connect_t3(cx))),
                            ),
                    )
                    .children(setup.message.clone().map(|message| text(14., AMBER).child(message)))
                    .when(self.waiting, |this| this.child(text(14., AMBER).child(self.waiting_message()))),
            )
    }

    fn render_deck(&self, deck: &DeckScreen, cx: &mut Context<Self>) -> impl IntoElement {
        let banner = (!deck.writable).then(|| {
            div()
                .mx(px(24.))
                .mt(px(16.))
                .px(px(16.))
                .py(px(10.))
                .rounded(px(10.))
                .bg(rgba(0xffc2601f))
                .border_1()
                .border_color(rgba(0xffc26066))
                .flex()
                .flex_col()
                .gap(px(2.))
                .child(text(14., AMBER).font_weight(FontWeight::SEMIBOLD).child("This deck is managed elsewhere"))
                .child(text(13., TEXT).child(format!(
                    "{} can't be changed from BareDeck, so editing is off. Click any key to see what it does.",
                    self.path.display()
                )))
        });

        let mut rows = div().flex().flex_col().gap(px(GAP));
        for row in 0..3 {
            let mut line = div().flex().gap(px(GAP));
            for column in 0..5 {
                let index = row * 5 + column;
                let selected = deck.selected == Some(index);
                let image = self.images[index].as_ref().map(|(_, image)| image.clone());
                line = line.child(
                    div()
                        .id(("key", index))
                        .p(px(3.))
                        .rounded(px(17.))
                        .border_2()
                        .border_color(if selected {
                            rgb(ACCENT).into()
                        } else {
                            Hsla::transparent_black()
                        })
                        .cursor_pointer()
                        .hover(|style| style.bg(rgb(0x252a34)))
                        .on_click(
                            cx.listener(move |app, _: &ClickEvent, _, cx| app.select(index, cx)),
                        )
                        .child(
                            div()
                                .size(px(KEY))
                                .rounded(px(12.))
                                .overflow_hidden()
                                .bg(rgb(0x000000))
                                .children(
                                    image.map(|image| img(image).size(px(KEY)).rounded(px(12.))),
                                ),
                        ),
                );
            }
            rows = rows.child(line);
        }

        let frame = div()
            .p(px(26.))
            .rounded(px(30.))
            .bg(rgb(FRAME))
            .border_1()
            .border_color(rgb(EDGE))
            .shadow_lg()
            .child(rows);

        let brightness = deck.edits.brightness;
        let slider_bounds = self.slider.clone();
        let fraction = f32::from(brightness) / 100.;
        let slider = div()
            .id("brightness")
            .relative()
            .w(px(260.))
            .h(px(20.))
            .when(deck.writable, |this| {
                this.cursor_pointer()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|app, event: &MouseDownEvent, window, cx| {
                            app.set_brightness_at(event.position.x, window, cx)
                        }),
                    )
                    .on_mouse_move(cx.listener(|app, event: &MouseMoveEvent, window, cx| {
                        if event.dragging() {
                            app.set_brightness_at(event.position.x, window, cx)
                        }
                    }))
            })
            .child(
                canvas(
                    move |bounds, _, _| slider_bounds.set(bounds),
                    |_, _, _, _| {},
                )
                .absolute()
                .size_full(),
            )
            .child(
                div()
                    .absolute()
                    .top(px(8.))
                    .h(px(4.))
                    .w_full()
                    .rounded(px(2.))
                    .bg(rgb(EDGE)),
            )
            .child(
                div()
                    .absolute()
                    .top(px(8.))
                    .h(px(4.))
                    .w(relative(fraction))
                    .rounded(px(2.))
                    .bg(rgb(if deck.writable { ACCENT } else { MUTED })),
            )
            .child(
                div()
                    .absolute()
                    .top(px(2.))
                    .left(relative(fraction))
                    .ml(px(-8.))
                    .size(px(16.))
                    .rounded(px(8.))
                    .bg(rgb(TEXT)),
            );

        let unsaved = !deck.edits.same(&deck.file.saved);
        // Another login item starts BareDeck, so this one stays off.
        let other = match &self.login.item {
            Some(LoginItem::Other(other)) => Some(other.clone()),
            _ => None,
        };
        let login_enabled = deck.writable && other.is_none();
        let switches =
            div()
                .flex()
                .items_center()
                .gap(px(28.))
                .child(
                    switch(
                        "login",
                        "Start when I log in",
                        deck.file.config.start_at_login && other.is_none(),
                        login_enabled,
                    )
                    .when(login_enabled, |this| {
                        this.on_click(cx.listener(|app, _: &ClickEvent, _, cx| {
                            app.flip(Switch::StartAtLogin, cx)
                        }))
                    }),
                )
                .child(
                    switch(
                        "icon",
                        SHOW_ICON,
                        deck.file.config.show_menu_bar_icon,
                        deck.writable,
                    )
                    .when(deck.writable, |this| {
                        this.on_click(cx.listener(|app, _: &ClickEvent, _, cx| {
                            app.flip(Switch::ShowMenuBarIcon, cx)
                        }))
                    }),
                );
        let controls = div()
            .flex()
            .flex_col()
            .items_center()
            .gap(px(12.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(12.))
                    .child(text(14., TEXT).child("Brightness"))
                    .child(slider)
                    .child(text(14., MUTED).w(px(40.)).child(format!("{brightness}%"))),
            )
            .child(switches);

        let message = match (&deck.notice, &self.login.error, &other, &self.tray_error) {
            (Some((message, color)), ..) => text(13., *color).child(message.clone()),
            _ if unsaved => {
                text(13., MUTED).child("Unsaved changes. Save writes them to deck.toml.")
            }
            (_, Some(error), ..) => {
                text(13., RED).child(format!("Could not change the login item: {error}"))
            }
            (_, _, Some(other), _) => text(13., MUTED).child(format!(
                "Another login item starts BareDeck ({other}), so this one stays off."
            )),
            (.., Some(error)) => {
                text(13., AMBER).child(format!("The icon could not be shown: {error}"))
            }
            _ => text(13., MUTED).child(format!("{}", self.path.display())),
        };
        let actions =
            div()
                .w(px(5. * KEY + 4. * GAP + 52.))
                .flex()
                .items_center()
                .gap(px(12.))
                .when(deck.writable, |this| {
                    this.child(button("save", "Save", unsaved).on_click(
                        cx.listener(|app, _: &ClickEvent, window, cx| app.save(window, cx)),
                    ))
                })
                .when(deck.conflict, |this| {
                    this.child(button("reload", "Reload from file", false).on_click(
                        cx.listener(|app, _: &ClickEvent, window, cx| app.reload(window, cx)),
                    ))
                })
                .child(div().flex_1().min_w(px(0.)).child(message));

        let main = div()
            .flex_1()
            .min_w(px(0.))
            .overflow_hidden()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(px(22.))
            .p(px(24.))
            .child(frame)
            .child(controls)
            .child(actions);

        let (status, well) = self.status();
        div()
            .flex_1()
            .flex()
            .flex_col()
            .children(banner)
            .child(
                div()
                    .flex_1()
                    .flex()
                    .min_h(px(0.))
                    .child(main)
                    .child(self.render_panel(deck, cx)),
            )
            .child(
                div()
                    .h(px(34.))
                    .flex_none()
                    .px(px(20.))
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .border_t_1()
                    .border_color(rgb(0x171a21))
                    .child(div().size(px(8.)).rounded(px(4.)).bg(rgb(if well {
                        0x7ee4ca
                    } else {
                        AMBER
                    })))
                    .child(text(12., MUTED).child(status)),
            )
    }

    fn render_panel(&self, deck: &DeckScreen, cx: &mut Context<Self>) -> impl IntoElement {
        let panel = div()
            .id("panel")
            .w(px(340.))
            .flex_none()
            .bg(rgb(PANEL))
            .border_l_1()
            .border_color(rgb(EDGE))
            .p(px(24.))
            .flex()
            .flex_col()
            .gap(px(16.))
            .overflow_y_scroll();
        let Some(index) = deck.selected else {
            return panel
                .child(text(18., TEXT).font_weight(FontWeight::BOLD).child("Your deck"))
                .child(text(14., MUTED).line_height(relative(1.5)).child(
                    "These are the keys as the Stream Deck shows them right now. Click a key to see what it does and change it.",
                ));
        };
        let key = deck.edits.keys[index];
        let about = keys::about(key);
        let enabled = deck.writable;
        let kind = keys::kind_of(key);
        let mut kinds = div().flex().flex_wrap().gap(px(6.));
        for (position, choice) in keys::KINDS.iter().enumerate() {
            let chosen = position == kind;
            let mut pill = pill(("kind", position), choice.name, chosen, enabled);
            if enabled && !chosen {
                let key = choice.key;
                pill = pill.on_click(cx.listener(move |app, _: &ClickEvent, window, cx| {
                    app.edit(window, cx, |edits| edits.keys[index] = key)
                }));
            }
            kinds = kinds.child(pill);
        }
        let parameter = keys::parameter(key).map(|(name, choices)| {
            let mut row = div().flex().flex_wrap().gap(px(6.));
            for (position, (choice, value)) in choices.into_iter().enumerate() {
                let chosen = same_key(&value, &key);
                let mut pill = pill(("parameter", position), choice, chosen, enabled);
                if enabled && !chosen {
                    pill = pill.on_click(cx.listener(move |app, _: &ClickEvent, window, cx| {
                        app.edit(window, cx, |edits| edits.keys[index] = value)
                    }));
                }
                row = row.child(pill);
            }
            div()
                .flex()
                .flex_col()
                .gap(px(8.))
                .child(label(name))
                .child(row)
        });
        panel
            .child(label(format!(
                "Key {} · row {}, column {}",
                index + 1,
                index / 5 + 1,
                index % 5 + 1
            )))
            .child(
                text(22., TEXT)
                    .font_weight(FontWeight::BOLD)
                    .child(about.name),
            )
            .child(
                text(14., TEXT)
                    .line_height(relative(1.5))
                    .child(about.shows),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(6.))
                    .child(label("When you press it"))
                    .child(
                        text(14., TEXT)
                            .line_height(relative(1.5))
                            .child(about.press),
                    ),
            )
            .child(div().h(px(1.)).bg(rgb(EDGE)))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(8.))
                    .child(label("Key type"))
                    .child(kinds),
            )
            .children(parameter)
            .when(!enabled, |this| {
                this.child(
                    text(13., MUTED)
                        .child("Editing is off because this deck is managed elsewhere."),
                )
            })
    }
}
