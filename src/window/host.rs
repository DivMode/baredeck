//! The sole owner of the deck, login item and editor child (ADR 0004).
//! The tray runs its platform event loop on the main thread. Nothing here
//! needs a display, a window, or any graphics context.

use std::{future::pending, path::PathBuf, thread, time::Duration};

use anyhow::Result;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};

use crate::{
    config::{Config, ConfigFile, FileState},
    deck::{self, Command, Running},
    plugin,
    service::{self, StartAtLogin},
};

use super::{
    Request, Start,
    deck::{DeckFile, writable, write_default_config},
    ipc::{Editor, Event, View},
    status::{self, File},
};

pub(super) struct Host {
    pub program: PathBuf,
    pub path: PathBuf,
    pub start: Start,
    pub requests: UnboundedSender<Request>,
    pub received: UnboundedReceiver<Request>,
}

enum Finished {
    Bundled,
    Created(Result<()>),
    Login(Result<service::LoginItem>),
}

impl Host {
    pub fn start(
        self,
        icon: impl Fn(Option<String>) + Send + 'static,
    ) -> Result<thread::JoinHandle<()>> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        Ok(thread::Builder::new()
            .name("BareDeck".into())
            .spawn(move || {
                runtime.block_on(self.run(
                    icon,
                    Running::start,
                    service::apply,
                    plugin::bundled::ready,
                ));
                // An outstanding file read must never hold up Quit.
                runtime.shutdown_background();
            })?)
    }

    async fn run(
        mut self,
        icon: impl Fn(Option<String>),
        mut start_deck: impl FnMut(Config) -> Result<Running>,
        apply_login: impl Fn(
            &std::path::Path,
            &std::path::Path,
            StartAtLogin,
        ) -> Result<service::LoginItem>
        + Clone
        + Send
        + 'static,
        install_bundled: fn(),
    ) {
        let mut view = View {
            host: std::process::id(),
            ..View::default()
        };
        let mut file = File::Reading;
        let (mut files, reading) =
            match ConfigFile::watch(self.path.clone(), writable, DeckFile::load) {
                Ok((files, reading)) => (files, Some(reading)),
                Err(error) => {
                    eprintln!("Could not watch deck.toml: {error:#}");
                    file = File::Broken;
                    view.deck_error = Some(format!("{error:#}"));
                    (tokio::sync::mpsc::unbounded_channel().1, None)
                }
            };
        let (done, mut finished) = tokio::sync::mpsc::unbounded_channel();
        let bundled = done.clone();
        tokio::task::spawn_blocking(move || {
            install_bundled();
            drop(bundled.send(Finished::Bundled));
        });
        let mut creating = false;
        // Serialize login changes, keeping just the latest while one runs.
        // Closing the channel still delivers its last unobserved value.
        let (login, mut changes) = tokio::sync::watch::channel(false);
        let path = self.path.clone();
        let program = self.program.clone();
        let applied = done.clone();
        let login_worker = tokio::spawn(async move {
            while changes.changed().await.is_ok() {
                let wanted = if *changes.borrow_and_update() {
                    StartAtLogin::On
                } else {
                    StartAtLogin::Off
                };
                let apply = apply_login.clone();
                let path = path.clone();
                let program = program.clone();
                let result = tokio::task::spawn_blocking(move || apply(&program, &path, wanted))
                    .await
                    .unwrap_or_else(|error| Err(error.into()));
                drop(applied.send(Finished::Login(result)));
            }
        });
        let mut last_switch = None;
        let mut deck: Option<Running> = None;
        let mut saved: Option<Config> = None;
        let mut editor: Option<Editor> = None;
        let mut preview = None;
        let mut failed = false;
        let mut last_icon = None;
        let mut waiting = false;
        let mut tick = tokio::time::interval(deck::RELOAD_INTERVAL);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        if self.start == Start::WithWindow {
            drop(self.requests.send(Request::Show));
        }
        loop {
            let mut configure = false;
            tokio::select! {
                request = self.received.recv(), if !view.quit => match request {
                    Some(Request::Show) => {
                        if editor.is_some() {
                            view.show += 1;
                        } else {
                            view.show = 0;
                            match Editor::start(&self.program, &self.path, view.clone()) {
                                Ok(opened) => editor = Some(opened),
                                Err(error) => {
                                    eprintln!("Could not open BareDeck: {error:#}");
                                    failed = true;
                                }
                            }
                        }
                    }
                    Some(Request::TrayError(reason)) => view.tray_error = Some(reason),
                    Some(Request::Quit) | None => {
                        let Some(editor) = &mut editor else { break };
                        // Keep reading through the editor's Quit so an
                        // already-saved login change cannot be lost.
                        view.quit = true;
                        editor.request_quit();
                    }
                },
                event = async {
                    match &mut editor {
                        Some(editor) => editor.next().await,
                        None => pending().await,
                    }
                } => match event {
                    Ok(Some(Event::Shown(serial))) => {
                        if let Some(editor) = &mut editor {
                            editor.shown(serial);
                        }
                        failed = false;
                    }
                    Ok(Some(Event::Quit)) => break,
                    Ok(Some(Event::Login(on))) => {
                        last_switch = Some(std::time::Instant::now());
                        login.send_replace(on);
                        if let Some(reading) = &reading {
                            reading.refresh();
                        }
                    }
                    Ok(Some(Event::Reload)) => {
                        // Don't flash the old brightness between the slider
                        // release and reading back its saved value.
                        preview = None;
                        if let Some(reading) = &reading {
                            reading.refresh();
                        }
                    }
                    Ok(Some(Event::Brightness(value))) => {
                        preview = Some(value.min(100));
                        configure = true;
                    }
                    Ok(Some(Event::Rescan)) => configure = true,
                    Ok(Some(Event::Restart(uuid))) => {
                        if let Some(running) = &deck {
                            drop(running.commands.send(Command::Restart(uuid)));
                        }
                    }
                    closed => {
                        if let Err(error) = closed {
                            eprintln!("Editor communication stopped: {error:#}");
                        }
                        if let Some(child) = editor.take() {
                            let reopen = child.reopen();
                            if let Err(error) = child.stop().await {
                                eprintln!("Could not run BareDeck's editor: {error:#}");
                                failed = true;
                            }
                            if view.quit {
                                break;
                            }
                            if reopen {
                                drop(self.requests.send(Request::Show));
                            }
                        }
                        // Recover even if the editor died during a drag, or
                        // just after committing a plugin update or file edit.
                        configure = preview.take().is_some();
                        if let Some(reading) = &reading {
                            reading.refresh();
                        }
                    }
                },
                Some(state) = files.recv() => match state {
                    FileState::Missing => {
                        file = File::Reading;
                        configure = true;
                        if !creating {
                            creating = true;
                            let path = self.path.clone();
                            let done = done.clone();
                            tokio::task::spawn_blocking(move || {
                                drop(done.send(Finished::Created(write_default_config(&path, StartAtLogin::On))));
                            });
                        }
                    }
                    FileState::Unreadable(error) => {
                        eprintln!("Cannot read deck.toml: {error}");
                        file = File::Broken;
                        configure = true;
                    }
                    FileState::Loaded { file: loaded, .. } => {
                        if last_switch.is_some_and(|switch| loaded.observed < switch) {
                            continue;
                        }
                        file = File::Loaded;
                        view.create_error = None;
                        if saved.as_ref().is_none_or(|old| old.show_menu_bar_icon != loaded.config.show_menu_bar_icon) {
                            view.tray_error = None;
                        }
                        // A login item managed outside BareDeck can change
                        // even when the saved preference stays the same.
                        login.send_replace(loaded.config.start_at_login);
                        saved = Some(loaded.config);
                        configure = true;
                    }
                },
                Some(result) = finished.recv() => match result {
                    Finished::Bundled => view.bundled = true,
                    Finished::Created(result) => {
                        creating = false;
                        if let Err(error) = result && matches!(file, File::Reading) {
                            let reason = format!("Could not write a new deck.toml: {error:#}");
                            eprintln!("{reason}");
                            file = File::Broken;
                            view.create_error = Some(reason);
                        } else if let Some(reading) = &reading {
                            reading.refresh();
                        }
                    }
                    Finished::Login(result) => {
                        view.login = Some(result.map_err(|error| format!("{error:#}")));
                    }
                },
                state = async {
                    match &mut deck {
                        Some(running) => running.state.changed().await.map(|()| running.state.borrow_and_update().clone()),
                        None => pending().await,
                    }
                } => match state {
                    Ok(state) => view.deck = state,
                    Err(_) => {
                        deck = None;
                        view.deck = deck::State::default();
                        view.deck_error = Some("the deck stopped; BareDeck's log says why".into());
                    }
                },
                _ = tick.tick() => {
                    let now = reading.as_ref().and_then(|reading| reading.outstanding())
                        .is_some_and(|age| age >= super::WAIT_NOTICE);
                    if waiting == now {
                        continue;
                    }
                    waiting = now;
                }
            }
            if configure && let Some(mut config) = saved.clone() {
                if let Some(value) = preview {
                    config.brightness = value;
                }
                if let Some(running) = &deck {
                    drop(running.commands.send(Command::Use(Box::new(config))));
                } else {
                    match start_deck(config) {
                        Ok(running) => {
                            deck = Some(running);
                            view.deck_error = None;
                        }
                        Err(error) => view.deck_error = Some(format!("{error:#}")),
                    }
                }
            }
            let status = status::describe(&status::Facts {
                path: &self.path,
                file,
                waiting,
                deck_running: deck.is_some(),
                deck_error: view.deck_error.as_deref(),
                device: view.deck.device,
            });
            let line = if failed {
                // Keep Quit accessible even after an upgrade replaced the
                // binary and the previous editor can no longer be launched.
                Some("Can't open editor. Quit and reopen BareDeck.".to_owned())
            } else if saved.as_ref().map_or(
                creating || waiting || matches!(file, File::Broken),
                |config| config.show_menu_bar_icon,
            ) {
                Some(status.short)
            } else {
                None
            };
            if line != last_icon {
                if waiting {
                    eprintln!("{}", status.waiting);
                }
                icon(line.clone());
                last_icon = line;
            }
            if let Some(editor) = &editor {
                editor.update(&view);
            }
        }
        drop(login);
        if let Some(editor) = editor
            && let Err(error) = editor.stop().await
        {
            eprintln!("Closing the editor: {error:#}");
        }
        match tokio::time::timeout(Duration::from_secs(3), login_worker).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => eprintln!("Login worker stopped: {error}"),
            Err(_) => eprintln!("Timed out applying the login item"),
        }
        if let Some(deck) = deck {
            deck.stop(Duration::from_secs(3));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, path::Path};
    use tokio::sync::mpsc;

    #[tokio::test]
    async fn hidden_first_run_reloads_the_same_deck_and_quits_without_an_editor() -> Result<()> {
        let path = std::env::temp_dir().join(format!("baredeck-host-{}.toml", std::process::id()));
        assert!(!path.exists());
        let (requests, received) = mpsc::unbounded_channel();
        let host = Host {
            program: PathBuf::from("baredeck"),
            path: path.clone(),
            start: Start::Hidden,
            requests: requests.clone(),
            received,
        };
        let (login, mut logins) = mpsc::unbounded_channel();
        let (started, mut starts) = mpsc::unbounded_channel();
        let (icons, mut tray) = mpsc::unbounded_channel();
        let expected = path.clone();
        let run = Box::pin(host.run(
            move |status| icons.send(status).unwrap(),
            move |config| {
                let (running, commands, state) = Running::for_test();
                started.send((config, commands, state)).unwrap();
                Ok(running)
            },
            move |program, file, wanted| {
                assert_eq!(program, Path::new("baredeck"));
                assert_eq!(file, expected);
                login.send(wanted).unwrap();
                Ok(service::LoginItem::On)
            },
            || {},
        ));
        let exercise = async {
            let (config, mut commands, _state) = starts.recv().await.unwrap();
            assert!(config.start_at_login);
            assert_eq!(logins.recv().await, Some(StartAtLogin::On));
            while tray.recv().await.unwrap().as_deref() != Some("Stream Deck unplugged") {}
            let text = fs::read_to_string(&path)?;
            let changed = text
                .replace("show_menu_bar_icon = true", "show_menu_bar_icon = false")
                .replace("start_at_login = true", "start_at_login = false");
            super::super::deck::write_atomically(&path, &changed)?;
            assert_eq!(logins.recv().await, Some(StartAtLogin::Off));
            assert_eq!(tray.recv().await, Some(None));
            loop {
                let Some(Command::Use(config)) = commands.recv().await else {
                    panic!("expected the updated configuration");
                };
                if !config.start_at_login {
                    assert!(!config.show_menu_bar_icon);
                    break;
                }
            }
            // An externally managed login item can disappear between loads
            // even when this edit changes only the icon. Quit must drain
            // that reconciliation too.
            let icon_only =
                changed.replace("show_menu_bar_icon = false", "show_menu_bar_icon = true");
            super::super::deck::write_atomically(&path, &icon_only)?;
            assert_eq!(
                tray.recv().await,
                Some(Some("Stream Deck unplugged".into()))
            );
            assert!(
                matches!(commands.recv().await, Some(Command::Use(config)) if config.show_menu_bar_icon && !config.start_at_login)
            );
            requests.send(Request::Quit)?;
            assert!(matches!(commands.recv().await, Some(Command::Quit)));
            assert_eq!(logins.recv().await, Some(StartAtLogin::Off));
            assert!(starts.recv().await.is_none());
            Ok::<_, anyhow::Error>(())
        };
        tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(run, exercise).1
        })
        .await??;
        fs::remove_file(path)?;
        Ok(())
    }
}
