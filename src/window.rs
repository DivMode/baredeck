//! The BareDeck window: see what each Stream Deck key does and change it. It edits
//! deck.toml and nothing else, and runs only while its window is open.

mod deck;
mod keys;
mod setup;
mod ui;

use std::{env, path::PathBuf};

use anyhow::{Context as _, Result};
use gpui::{
    App, AppContext, Application, Bounds, TitlebarOptions, WindowBounds, WindowOptions, point, px,
    size,
};

/// `~/.config/baredeck/deck.toml`, the deck the window opens without `--config`.
pub fn default_config() -> Result<PathBuf> {
    let home = env::home_dir().context("the home directory is unknown")?;
    Ok(home.join(".config").join("baredeck").join("deck.toml"))
}

/// Opens the BareDeck window on `path` and returns once it is closed.
pub fn open(path: PathBuf) {
    Application::new().run(move |cx: &mut App| {
        cx.on_window_closed(|cx| {
            if cx.windows().is_empty() {
                cx.quit();
            }
        })
        .detach();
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
        if let Err(error) = cx.open_window(options, |window, cx| {
            cx.new(|cx| ui::AppView::new(path, window, cx))
        }) {
            eprintln!("Could not open the BareDeck window: {error:#}");
            cx.quit();
        }
        cx.activate(true);
    });
}
