//! BareDeck, the app (ADR 0004): the deck on its own thread, an icon in the
//! menu bar or tray, and a window that shows what each Stream Deck key does
//! and changes it. Closing the window leaves the deck running; Quit turns
//! the deck off.

mod deck;
mod keys;
mod setup;
mod tray;
mod ui;

use std::{env, path::PathBuf};

use anyhow::{Context as _, Result};
use gpui::{
    App, AppContext, Application, Bounds, Entity, TitlebarOptions, WindowBounds, WindowOptions,
    actions, point, px, size,
};
use tokio::sync::mpsc;

use crate::{instance, service};

actions!(baredeck, [Quit]);

/// What the icon's menu, another launch of BareDeck and the Dock ask for.
pub enum Request {
    Show,
    Quit,
}

/// `~/.config/baredeck/deck.toml`, the deck the app opens without `--config`.
pub fn default_config() -> Result<PathBuf> {
    let home = env::home_dir().context("the home directory is unknown")?;
    Ok(home.join(".config").join("baredeck").join("deck.toml"))
}

/// Runs BareDeck on `path` until it quits: with its window, or with only the
/// deck and the icon when `hidden`. When BareDeck is already running, asks
/// that copy to show its window instead, unless `hidden`, and returns.
pub fn open(path: PathBuf, hidden: bool) -> Result<()> {
    // Found now: once the binary is replaced, a running process may no
    // longer be able to name it.
    let program = env::current_exe().context("find the BareDeck executable")?;
    let record = || {
        let mut file = deck::DeckFile::load(&path)?;
        if file.config.start_at_login {
            return Ok(());
        }
        file.set(deck::Switch::StartAtLogin, true)
            .map_err(|error| match error {
                deck::SaveError::ChangedOnDisk => anyhow::anyhow!("it changed while being read"),
                deck::SaveError::Failed(error) => error,
            })
    };
    if let Err(error) = service::replace_headless(&program, &path, record) {
        eprintln!("Could not replace BareDeck 0.3's login item: {error:#}");
    }
    // Held until the process exits.
    let Some(lock) = instance::lock()? else {
        return if hidden {
            Ok(())
        } else {
            instance::ask_to_show()
        };
    };
    let (requests, mut received) = mpsc::unbounded_channel();
    let shows = requests.clone();
    if let Err(error) = lock.listen(move || {
        let _ = shows.send(Request::Show);
    }) {
        eprintln!("Opening BareDeck again can't show this window: {error:#}");
    }
    let reopen = requests.clone();
    let application = Application::new();
    // macOS: BareDeck opened again from Finder or the Dock.
    application.on_reopen(move |_| {
        let _ = reopen.send(Request::Show);
    });
    application.run(move |cx: &mut App| {
        #[cfg(target_os = "macos")]
        if hidden {
            show_in_dock(false);
        }
        // GPUI on Windows ends its message loop when the last window closes,
        // so one window that is never shown stays open for the app's life.
        #[cfg(windows)]
        if let Err(error) = cx.open_window(
            WindowOptions {
                show: false,
                focus: false,
                ..Default::default()
            },
            |_, cx| cx.new(|_| Unseen),
        ) {
            eprintln!("Could not keep BareDeck running without its window: {error:#}");
        }
        cx.on_action(|_: &Quit, cx| cx.quit());
        #[cfg(target_os = "macos")]
        {
            cx.bind_keys([gpui::KeyBinding::new("cmd-q", Quit, None)]);
            cx.set_menus(vec![gpui::Menu {
                name: "BareDeck".into(),
                items: vec![gpui::MenuItem::action("Quit BareDeck", Quit)],
            }]);
        }
        tray::forward_events(requests);
        let view = cx.new(|cx| ui::AppView::new(path, program, cx));
        let closed = view.clone();
        cx.on_window_closed(move |cx| {
            let gone = closed.read(cx).window.is_some_and(|handle| {
                !cx.windows()
                    .iter()
                    .any(|open| open.window_id() == handle.window_id())
            });
            if gone {
                closed.update(cx, |app, cx| app.detach(cx));
                #[cfg(target_os = "macos")]
                show_in_dock(false);
            }
        })
        .detach();
        let quitting = view.clone();
        cx.on_app_quit(move |cx| {
            quitting.update(cx, |app, _| app.quit());
            async {}
        })
        .detach();
        let shown = view.clone();
        cx.spawn(async move |cx| {
            while let Some(request) = received.recv().await {
                let handled = cx.update(|cx| match request {
                    Request::Show => show(&shown, cx),
                    Request::Quit => cx.quit(),
                });
                if handled.is_err() {
                    return;
                }
            }
        })
        .detach();
        if !hidden {
            show(&view, cx);
        }
    });
    drop(lock);
    Ok(())
}

/// Brings the window to the front, opening it when it is closed.
fn show(view: &Entity<ui::AppView>, cx: &mut App) {
    // On Linux closing the window minimizes it, and Wayland compositors
    // refuse to raise a window for an app that asks without an activation
    // token, so a fresh window replaces a minimized one: opened first, so
    // GPUI never sees its last window close. A window still on screen is
    // only brought forward.
    #[cfg(target_os = "linux")]
    let minimized = view.read(cx).window.filter(|_| view.read(cx).minimized);
    #[cfg(target_os = "linux")]
    let open = view.read(cx).window.filter(|_| minimized.is_none());
    #[cfg(not(target_os = "linux"))]
    let open = view.read(cx).window;
    if let Some(handle) = open
        && handle
            .update(cx, |_, window, _| window.activate_window())
            .is_ok()
    {
        cx.activate(true);
        return;
    }
    #[cfg(target_os = "macos")]
    show_in_dock(true);
    let bounds = Bounds::centered(None, size(px(1080.), px(760.)), cx);
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        titlebar: Some(TitlebarOptions {
            title: Some("BareDeck".into()),
            appears_transparent: true,
            traffic_light_position: Some(point(px(14.), px(14.))),
        }),
        window_min_size: Some(size(px(1000.), px(740.))),
        ..Default::default()
    };
    let root = view.clone();
    if let Err(error) = cx.open_window(options, |window, cx| {
        // GPUI on Linux ends its event loop when the last window closes, so
        // closing the window minimizes it instead.
        #[cfg(target_os = "linux")]
        {
            let closing = root.clone();
            window.on_window_should_close(cx, move |window, cx| {
                window.minimize_window();
                closing.update(cx, |app, _| app.minimized = true);
                false
            });
        }
        root.update(cx, |app, cx| {
            #[cfg(target_os = "linux")]
            {
                app.minimized = false;
            }
            app.attach(window, cx)
        });
        root
    }) {
        eprintln!("Could not open the BareDeck window: {error:#}");
        #[cfg(target_os = "macos")]
        if cx.windows().is_empty() {
            show_in_dock(false);
        }
        return;
    }
    #[cfg(target_os = "linux")]
    if let Some(old) = minimized {
        let _ = old.update(cx, |_, window, _| window.remove_window());
    }
    cx.activate(true);
}

/// macOS: a Dock icon and app menu only while the window is open; the menu bar
/// icon stays.
#[cfg(target_os = "macos")]
fn show_in_dock(shown: bool) {
    use objc2_app_kit::{NSApplication, NSApplicationActivationPolicy};
    let Some(main_thread) = objc2::MainThreadMarker::new() else {
        return;
    };
    NSApplication::sharedApplication(main_thread).setActivationPolicy(if shown {
        NSApplicationActivationPolicy::Regular
    } else {
        NSApplicationActivationPolicy::Accessory
    });
}

/// The root of the window Windows keeps open and never shows.
#[cfg(windows)]
struct Unseen;

#[cfg(windows)]
impl gpui::Render for Unseen {
    fn render(
        &mut self,
        _: &mut gpui::Window,
        _: &mut gpui::Context<Self>,
    ) -> impl gpui::IntoElement {
        gpui::Empty
    }
}
