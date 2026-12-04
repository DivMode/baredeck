//! baredeck Studio: see what each Stream Deck key does and change it. It edits
//! deck.toml and nothing else, and runs only while its window is open.

// A window, not a console program: Windows opens no console beside it.
#![cfg_attr(windows, windows_subsystem = "windows")]

mod deck;
mod keys;
mod setup;
mod ui;

use std::{env, path::PathBuf, process::ExitCode};

use gpui::{
    App, AppContext, Application, Bounds, TitlebarOptions, WindowBounds, WindowOptions, point, px,
    size,
};

const USAGE: &str = "usage: baredeck-studio [--config <path>]\n\nThe default config is ~/.config/baredeck/deck.toml.";

fn config_path() -> Result<PathBuf, String> {
    let mut args = env::args_os().skip(1);
    match (args.next(), args.next(), args.next()) {
        (None, ..) => {
            let home = env::home_dir().ok_or("the home directory is unknown")?;
            Ok(home.join(".config").join("baredeck").join("deck.toml"))
        }
        (Some(flag), Some(path), None) if flag == "--config" => Ok(PathBuf::from(path)),
        _ => Err(USAGE.to_owned()),
    }
}

fn main() -> ExitCode {
    let path = match config_path() {
        Ok(path) => path,
        Err(message) => {
            eprintln!("{message}");
            return ExitCode::FAILURE;
        }
    };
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
                title: Some("baredeck Studio".into()),
                appears_transparent: true,
                traffic_light_position: Some(point(px(14.), px(14.))),
            }),
            window_min_size: Some(size(px(1000.), px(740.))),
            ..Default::default()
        };
        if let Err(error) = cx.open_window(options, |window, cx| {
            cx.new(|cx| ui::Studio::new(path, window, cx))
        }) {
            eprintln!("Could not open the Studio window: {error:#}");
            cx.quit();
        }
        cx.activate(true);
    });
    ExitCode::SUCCESS
}
