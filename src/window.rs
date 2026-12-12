//! BareDeck, the app (ADR 0004): the deck on its own thread, an icon in the
//! menu bar or tray, and a window that shows what each Stream Deck key does
//! and changes it. Closing the window leaves the deck running; Quit turns
//! the deck off.

mod deck;
mod host;
mod input;
mod ipc;
mod keys;
mod session;
mod status;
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

const WAIT_NOTICE: std::time::Duration = std::time::Duration::from_secs(3);

actions!(baredeck, [Quit, Settings]);

/// What the icon's menu, another launch of BareDeck and the Dock ask for.
pub enum Request {
    Show,
    Quit,
    TrayError(String),
}

/// `~/.config/baredeck/deck.toml`, the deck the app opens without `--config`.
pub fn default_config() -> Result<PathBuf> {
    let home = env::home_dir().context("the home directory is unknown")?;
    Ok(home.join(".config").join("baredeck").join("deck.toml"))
}

/// How BareDeck opens: with its window, or with only the deck and the icon,
/// as the login item starts it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Start {
    WithWindow,
    Hidden,
}

/// Runs BareDeck on `path` until it quits: with its window, or with only the
/// deck and the icon when `Start::Hidden`. When BareDeck is already running,
/// asks that copy to show its window instead, unless hidden, and returns.
pub fn open(path: PathBuf, start: Start) -> Result<()> {
    // Both processes use the same path even if a native dialog changes the
    // working directory. Preserve symlinks and their relative paths.
    let path = std::path::absolute(path).context("find the BareDeck configuration")?;
    // Found now: once the binary is replaced, a running process may no
    // longer be able to name it.
    let program = env::current_exe().context("find the BareDeck executable")?;
    let record = || {
        let mut file = deck::DeckFile::load(&path)?;
        if file.config.start_at_login {
            return Ok(());
        }
        file.set(deck::Switch::StartAtLogin, deck::Turn::On)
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
        return if start == Start::Hidden {
            Ok(())
        } else {
            instance::ask_to_show()
        };
    };
    let (requests, received) = mpsc::unbounded_channel();
    let shows = requests.clone();
    if let Err(error) = lock.listen(move || {
        #[expect(
            clippy::let_underscore_must_use,
            reason = "the app reads requests until it quits; a Show after that has no window"
        )]
        let _ = shows.send(Request::Show);
    }) {
        eprintln!("Opening BareDeck again can't show this window: {error:#}");
    }
    let result = tray::desktop::run(host::Host {
        program,
        path,
        start,
        requests,
        received,
    });
    drop(lock);
    result
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Exit {
    Quit,
    Closed,
    Disconnected,
}

/// The internal child never takes the lock, starts a deck, installs bundled
/// plugins, or registers a login item. Closing the last window ends GPUI.
pub fn editor(path: PathBuf) -> Result<()> {
    let mut views = ipc::receive()?;
    let application = Application::new();
    application.run(move |cx| {
        cx.bind_keys(input::bindings());
        cx.bind_keys([gpui::KeyBinding::new("secondary-,", Settings, None)]);
        #[cfg(target_os = "macos")]
        {
            cx.bind_keys([gpui::KeyBinding::new("cmd-q", Quit, None)]);
            cx.set_menus(vec![gpui::Menu {
                name: "BareDeck".into(),
                items: vec![
                    gpui::MenuItem::action("Settings…", Settings),
                    gpui::MenuItem::separator(),
                    gpui::MenuItem::action("Quit BareDeck", Quit),
                ],
            }]);
        }
        let view = cx.new(|cx| ui::AppView::new(path, ui::Effects::real(), cx));
        let settings = view.clone();
        cx.on_action(move |_: &Settings, cx| {
            settings.update(cx, |app, cx| app.open_settings(cx));
        });
        cx.on_action(|_: &Quit, cx| cx.quit());

        // A native Quit from the Dock also reaches on_app_quit. Closing the
        // window, losing the host and failing to open are editor-only exits.
        let closing = std::rc::Rc::new(std::cell::Cell::new(Exit::Quit));
        let closed = closing.clone();
        cx.on_window_closed(move |cx| {
            if cx.windows().is_empty() {
                closed.set(Exit::Closed);
                // GPUI already stops on last close on Linux and Windows.
                // On X11, calling quit here would reborrow the client
                // while it is dispatching WM_DELETE_WINDOW.
                #[cfg(target_os = "macos")]
                cx.quit();
            }
        })
        .detach();
        let quitting = view.clone();
        let local = closing.clone();
        cx.on_app_quit(move |cx| {
            quitting.update(cx, |app, cx| app.quit(local.get(), cx));
            async {}
        })
        .detach();
        cx.spawn(async move |cx| {
            let mut shown = None;
            while views.changed().await.is_ok() {
                let next = views.borrow_and_update().clone();
                if closing.get() != Exit::Quit {
                    return;
                }
                if next.quit {
                    drop(cx.update(|cx| cx.quit()));
                    return;
                }
                if cx
                    .update(|cx| {
                        let serial = next.show;
                        view.update(cx, |app, cx| app.update_host(next, cx));
                        if shown != Some(serial) {
                            if show(&view, cx) {
                                ipc::Event::Shown(serial).send();
                                shown = Some(serial);
                            } else {
                                closing.set(Exit::Closed);
                                cx.quit();
                            }
                        }
                    })
                    .is_err()
                {
                    return;
                }
            }
            closing.set(Exit::Disconnected);
            drop(cx.update(|cx| cx.quit()));
        })
        .detach();
    });
    Ok(())
}

/// Brings the window to the front, opening it when it is closed.
fn show(view: &Entity<ui::AppView>, cx: &mut App) -> bool {
    // Wayland compositors
    // refuse to raise a window for an app that asks without an activation
    // token, so unless the window is already in front a fresh one replaces
    // it: opened first, so GPUI never sees its last window close.
    #[cfg(target_os = "linux")]
    let current = view.read(cx).window;
    #[cfg(target_os = "linux")]
    let replaced = match current {
        Some(handle)
            if handle
                .update(cx, |_, window, _| window.is_window_active())
                .is_ok_and(|active| active) =>
        {
            return true;
        }
        other => other,
    };
    #[cfg(not(target_os = "linux"))]
    if let Some(handle) = view.read(cx).window
        && handle
            .update(cx, |_, window, _| window.activate_window())
            .is_ok()
    {
        cx.activate(true);
        return true;
    }
    let bounds = Bounds::centered(None, size(px(1120.), px(840.)), cx);
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        titlebar: Some(TitlebarOptions {
            title: Some("BareDeck".into()),
            appears_transparent: true,
            traffic_light_position: Some(point(px(14.), px(14.))),
        }),
        window_min_size: Some(size(px(1060.), px(760.))),
        ..Default::default()
    };
    let root = view.clone();
    if let Err(error) = cx.open_window(options, |window, cx| {
        root.update(cx, |app, cx| app.attach(window, cx));
        root
    }) {
        eprintln!("Could not open the BareDeck window: {error:#}");
        return view.read(cx).window.is_some();
    }
    #[cfg(target_os = "linux")]
    if let Some(old) = replaced {
        #[expect(
            clippy::let_underscore_must_use,
            reason = "an error means the old window is gone already, as this wants"
        )]
        let _ = old.update(cx, |_, window, _| window.remove_window());
    }
    cx.activate(true);
    true
}
