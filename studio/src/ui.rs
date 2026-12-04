//! The Studio window: the deck as the hardware shows it, a panel that explains
//! and edits the selected key, and Save.

use std::{cell::Cell, env, io, path::PathBuf, rc::Rc, sync::Arc};

use anyhow::{Context as _, Result, bail};
use baredeck::{
    config::{Config, KEYS, Key},
    render::Renderer,
    service::{self, Applied},
    state::{Face, View},
    t3,
};
use gpui::{
    AnyElement, AppContext, Bounds, ClickEvent, Context, FontWeight, Hsla, Image, ImageFormat,
    IntoElement, MouseButton, MouseDownEvent, MouseMoveEvent, ParentElement, Pixels, Render,
    RenderImage, SharedString, Styled, Subscription, Task, Window, canvas, div, img, prelude::*,
    px, relative, rgb, rgba,
};

use crate::{
    deck::{DeckFile, Edits, SaveError, same_key, writable},
    keys, setup,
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

pub struct Studio {
    path: PathBuf,
    screen: Screen,
    renderer: Renderer,
    images: [Option<(Face, Arc<RenderImage>)>; KEYS],
    view: Option<View>,
    /// The live T3 Code connection; dropping it ends the subscription.
    live: Option<(t3::Connection, Task<()>)>,
    /// One line on the T3 Code connection, in plain words.
    status: String,
    slider: Rc<Cell<Bounds<Pixels>>>,
    _activation: Subscription,
}

enum Screen {
    Setup(SetupScreen),
    Deck(Box<DeckScreen>),
    Broken(String),
}

struct SetupScreen {
    start_at_login: bool,
    busy: bool,
    message: Option<String>,
}

struct DeckScreen {
    file: DeckFile,
    edits: Edits,
    writable: bool,
    selected: Option<usize>,
    notice: Option<(String, u32)>,
    /// deck.toml changed outside Studio; Save is refused until it is reloaded.
    conflict: bool,
    saving: bool,
}

impl Studio {
    pub fn new(path: PathBuf, window: &mut Window, cx: &mut Context<Self>) -> Self {
        // The font is embedded in the binary; it fails to load only if the
        // build itself is broken.
        let renderer = Renderer::new().expect("load the embedded key font");
        let activation = cx.observe_window_activation(window, |studio, window, cx| {
            if window.is_window_active() {
                studio.reload_if_changed(window, cx);
            }
        });
        let mut studio = Self {
            path,
            screen: Screen::Broken(String::new()),
            renderer,
            images: Default::default(),
            view: None,
            live: None,
            status: String::new(),
            slider: Rc::new(Cell::new(Bounds::default())),
            _activation: activation,
        };
        studio.open(Some(window), cx);
        studio
    }

    /// Reads deck.toml and shows it, or first-run setup when there is none.
    fn open(&mut self, window: Option<&mut Window>, cx: &mut Context<Self>) {
        self.screen = if !self.path.exists() {
            Screen::Setup(SetupScreen {
                start_at_login: true,
                busy: false,
                message: None,
            })
        } else {
            match DeckFile::load(&self.path) {
                Ok(file) => Screen::Deck(Box::new(DeckScreen {
                    edits: file.saved,
                    writable: writable(&self.path),
                    file,
                    selected: None,
                    notice: None,
                    conflict: false,
                    saving: false,
                })),
                Err(error) => Screen::Broken(format!("{error:#}")),
            }
        };
        self.connect(cx);
        self.refresh_images(window, cx);
        cx.notify();
    }

    /// Subscribes to T3 Code with the daemon's own code, on its own thread.
    fn connect(&mut self, cx: &mut Context<Self>) {
        self.live = None;
        self.view = None;
        if !matches!(self.screen, Screen::Deck(_)) {
            self.status.clear();
            return;
        }
        let config = match Config::load(&self.path) {
            Ok(config) => config,
            Err(error) => {
                self.status = format!("The deck config has a problem: {error:#}");
                return;
            }
        };
        if let Err(error) = t3::read_token_file(&config.token_file) {
            let missing = error
                .root_cause()
                .downcast_ref::<io::Error>()
                .is_some_and(|error| error.kind() == io::ErrorKind::NotFound);
            self.status = if missing {
                format!(
                    "Not signed in to T3 Code: there is no token at {}.",
                    config.token_file.display()
                )
            } else {
                format!("The T3 Code token can't be used: {error:#}.")
            };
            return;
        }
        self.status = offline_status();
        // A viewer sees every key type live, so an unsaved edit previews
        // correctly, and leaves refreshing weekly limits to the deck.
        let connection = match t3::watch(config, t3::Role::Viewer) {
            Ok(connection) => connection,
            Err(error) => {
                self.status = format!("Could not start the T3 Code connection: {error:#}");
                return;
            }
        };
        let mut views = connection.views.clone();
        let task = cx.spawn(async move |this, cx| {
            while views.changed().await.is_ok() {
                let view = views.borrow_and_update().clone();
                let shown = this.update(cx, |studio, cx| {
                    let status = if view.is_some() {
                        "Connected to T3 Code. The keys show what the deck shows now.".into()
                    } else {
                        offline_status()
                    };
                    let new_status = status != studio.status;
                    studio.status = status;
                    studio.view = view;
                    // Redraw only when a face or the status line changed.
                    if studio.refresh_images(None, cx) || new_status {
                        cx.notify();
                    }
                });
                if shown.is_err() {
                    break;
                }
            }
        });
        self.live = Some((connection, task));
    }

    fn keys(&self) -> Option<[Key; KEYS]> {
        match &self.screen {
            Screen::Deck(deck) => Some(deck.edits.keys),
            _ => None,
        }
    }

    /// Draws each key with the daemon's renderer, but only keys whose face
    /// changed. True when any did.
    fn refresh_images(&mut self, mut window: Option<&mut Window>, cx: &mut Context<Self>) -> bool {
        let Some(keys) = self.keys() else {
            let mut changed = false;
            for (_, old) in self.images.iter_mut().filter_map(Option::take) {
                cx.drop_image(old, window.as_deref_mut());
                changed = true;
            }
            return changed;
        };
        let mut changed = false;
        for (index, key) in keys.into_iter().enumerate() {
            let face = Face::for_key(index, key, self.view.as_ref());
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
        self.refresh_images(Some(window), cx);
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
        let Some(deck) = self.deck().filter(|deck| deck.writable && !deck.saving) else {
            return;
        };
        // With nothing edited there is nothing to write and no reason to
        // restart the deck, but Save still retries a login item that failed.
        let changed = !deck.edits.same(&deck.file.saved);
        if changed {
            match deck.file.save(&deck.edits) {
                Err(SaveError::ChangedOnDisk) => {
                    deck.conflict = true;
                    deck.notice = Some((
                        "deck.toml was changed outside Studio. Reload it to see those changes; your unsaved changes here are then discarded.".into(),
                        AMBER,
                    ));
                    cx.notify();
                    return;
                }
                Err(SaveError::Failed(error)) => {
                    deck.notice = Some((format!("Could not save: {error:#}"), RED));
                    cx.notify();
                    return;
                }
                Ok(()) => {
                    deck.edits = deck.file.saved;
                    deck.conflict = false;
                }
            }
        }
        deck.saving = true;
        deck.notice = Some(("Saved.".into(), MUTED));
        let path = self.path.clone();
        cx.spawn(async move |this, cx| {
            let applied = cx
                .background_spawn(async move { apply_login_item(&path, changed) })
                .await;
            let _ = this.update(cx, |studio, cx| {
                if let Some(deck) = studio.deck() {
                    deck.saving = false;
                    deck.notice = Some(match applied {
                        Ok(message) => (message.into(), MUTED),
                        Err(error) => (format!("Saved, but {error:#}"), RED),
                    });
                }
                cx.notify();
            });
        })
        .detach();
        self.refresh_images(Some(window), cx);
        cx.notify();
    }

    fn reload(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let selected = self.deck().and_then(|deck| deck.selected);
        self.open(Some(window), cx);
        if let Some(deck) = self.deck() {
            deck.selected = selected;
        }
    }

    /// Back in the window: show edits made to the file elsewhere, unless that
    /// would discard unsaved changes here.
    fn reload_if_changed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match &self.screen {
            Screen::Deck(deck) => {
                let edited = !deck.edits.same(&deck.file.saved);
                if !edited && !deck.file.unchanged_on_disk().unwrap_or(false) {
                    self.reload(window, cx);
                }
            }
            Screen::Broken(_) => self.reload(window, cx),
            Screen::Setup(setup) => {
                if !setup.busy && self.path.exists() {
                    self.reload(window, cx);
                }
            }
        }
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
            let _ = this.update(cx, |studio, cx| {
                match result {
                    Ok(notice) => {
                        studio.open(None, cx);
                        if let Some(deck) = studio.deck() {
                            deck.notice = Some(notice);
                        }
                    }
                    Err(error) => {
                        if let Screen::Setup(setup) = &mut studio.screen {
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

fn offline_status() -> String {
    "T3 Code is not connected. Open T3 Code; Studio connects by itself.".into()
}

/// The daemon Studio installs at login: the `baredeck` program beside Studio.
fn daemon_program() -> Result<PathBuf> {
    let studio = env::current_exe().context("find the Studio program")?;
    let program = studio.with_file_name(format!("baredeck{}", env::consts::EXE_SUFFIX));
    if !program.is_file() {
        bail!(
            "baredeck is not installed next to Studio ({}), so it cannot start at login",
            program.display()
        );
    }
    Ok(program)
}

/// After a save: make the login item match `start_at_login`, then, when the
/// file changed, restart a running deck so it reads the new file.
fn apply_login_item(path: &std::path::Path, changed: bool) -> Result<&'static str> {
    Ok(match service::apply(daemon_program, path)? {
        Applied::Installed(_) => "Saved. baredeck now starts at login and is running this deck.",
        Applied::OtherDeck => {
            "Saved. Something else starts baredeck at login (another deck file or login item), so it was left as it is; the deck shows this change once that one restarts."
        }
        Applied::Uninstalled => "Saved. baredeck is stopped and no longer starts at login.",
        Applied::Unchanged { running: true } if changed => {
            service::restart()?;
            "Saved. The deck restarted to show the change."
        }
        Applied::Unchanged { running: true } => "Saved. baredeck starts at login.",
        Applied::Unchanged { running: false } => "Saved.",
    })
}

/// Signs in and writes the deck. Once deck.toml exists the deck opens, even
/// when starting at login failed; the notice says why.
fn first_run(path: &std::path::Path, start: bool) -> Result<(String, u32)> {
    let directory = path.parent().context("the config path has no directory")?;
    setup::issue_token(&setup::t3_command()?, &directory.join(setup::TOKEN_FILE))?;
    setup::write_default_config(path, start)?;
    if !start {
        return Ok((
            "Connected. This is your deck; click a key to see what it does.".into(),
            MUTED,
        ));
    }
    Ok(match apply_login_item(path, true) {
        Ok(message) => (message.replace("Saved. ", "Connected. "), MUTED),
        Err(error) => (
            format!("Connected, but baredeck could not be set to start at login: {error:#}"),
            RED,
        ),
    })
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

fn switch(id: &'static str, on: bool, enabled: bool) -> gpui::Stateful<gpui::Div> {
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
        .child(text(14., TEXT).child("Start when I log in"))
}

impl Render for Studio {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let body: AnyElement = match &self.screen {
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
                .child(
                    text(14., MUTED)
                        .child("Fix the file and come back to this window; Studio reads it again."),
                )
                .into_any_element(),
        };
        div()
            .size_full()
            .bg(rgb(BACKGROUND))
            .text_color(rgb(TEXT))
            .flex()
            .flex_col()
            .child(
                // The title bar, drawn by Studio behind the window buttons.
                div()
                    .h(px(44.))
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .border_b_1()
                    .border_color(rgb(0x171a21))
                    .child(
                        text(13., MUTED)
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("baredeck Studio"),
                    ),
            )
            .child(div().flex_1().flex().flex_col().min_h(px(0.)).child(body))
    }
}

impl Studio {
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
                        "baredeck shows your T3 Code threads on the deck. To do that it needs permission from T3 Code, which stays on this Mac.",
                    ))
                    .child(text(12., MUTED).child(format!("The deck will be saved as {}", self.path.display())))
                    .child(
                        switch("setup-login", setup.start_at_login, !setup.busy).on_click(cx.listener(
                            |studio, _: &ClickEvent, _, cx| {
                                if let Screen::Setup(setup) = &mut studio.screen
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
                                .on_click(cx.listener(|studio, _: &ClickEvent, _, cx| studio.connect_t3(cx))),
                            ),
                    )
                    .children(setup.message.clone().map(|message| text(14., AMBER).child(message))),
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
                    "{} can't be changed from Studio, so editing is off. Click any key to see what it does.",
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
                        .on_click(cx.listener(move |studio, _: &ClickEvent, _, cx| {
                            studio.select(index, cx)
                        }))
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
                        cx.listener(|studio, event: &MouseDownEvent, window, cx| {
                            studio.set_brightness_at(event.position.x, window, cx)
                        }),
                    )
                    .on_mouse_move(cx.listener(|studio, event: &MouseMoveEvent, window, cx| {
                        if event.dragging() {
                            studio.set_brightness_at(event.position.x, window, cx)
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
        let controls = div()
            .flex()
            .items_center()
            .gap(px(28.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(12.))
                    .child(text(14., TEXT).child("Brightness"))
                    .child(slider)
                    .child(text(14., MUTED).w(px(40.)).child(format!("{brightness}%"))),
            )
            .child(
                switch("login", deck.edits.start_at_login, deck.writable).when(
                    deck.writable,
                    |this| {
                        this.on_click(cx.listener(|studio, _: &ClickEvent, window, cx| {
                            studio.edit(window, cx, |edits| {
                                edits.start_at_login = !edits.start_at_login
                            })
                        }))
                    },
                ),
            );

        let actions = div()
            .w(px(5. * KEY + 4. * GAP + 52.))
            .flex()
            .items_center()
            .gap(px(12.))
            .when(deck.writable, |this| {
                this.child(
                    button(
                        "save",
                        if deck.saving { "Saving…" } else { "Save" },
                        unsaved,
                    )
                    .on_click(
                        cx.listener(|studio, _: &ClickEvent, window, cx| studio.save(window, cx)),
                    ),
                )
            })
            .when(deck.conflict, |this| {
                this.child(button("reload", "Reload from file", false).on_click(
                    cx.listener(|studio, _: &ClickEvent, window, cx| studio.reload(window, cx)),
                ))
            })
            .child(div().flex_1().min_w(px(0.)).child(match &deck.notice {
                Some((message, color)) => text(13., *color).child(message.clone()),
                None if unsaved => {
                    text(13., MUTED).child("Unsaved changes. Save writes them to deck.toml.")
                }
                None => text(13., MUTED).child(format!("{}", self.path.display())),
            }));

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
                    .child(
                        div()
                            .size(px(8.))
                            .rounded(px(4.))
                            .bg(rgb(if self.view.is_some() { 0x7ee4ca } else { AMBER })),
                    )
                    .child(text(12., MUTED).child(self.status.clone())),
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
                pill = pill.on_click(cx.listener(move |studio, _: &ClickEvent, window, cx| {
                    studio.edit(window, cx, |edits| edits.keys[index] = key)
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
                    pill = pill.on_click(cx.listener(move |studio, _: &ClickEvent, window, cx| {
                        studio.edit(window, cx, |edits| edits.keys[index] = value)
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
