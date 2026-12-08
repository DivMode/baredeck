use std::{
    sync::{Arc, Mutex, PoisonError},
    thread,
    time::Duration,
};

use anyhow::{Context, Result};
use elgato_streamdeck::{StreamDeck, StreamDeckInput, info::Kind, list_devices, new_hidapi};
use tokio::sync::mpsc;

use crate::config::KEYS;

pub trait Deck {
    fn set_brightness(&mut self, brightness: u8) -> Result<()>;
    fn set_key_image(&mut self, index: u8, jpeg: &[u8]) -> Result<()>;
}

#[derive(Clone, Default)]
pub struct ButtonTargets(Arc<Mutex<[Option<ButtonTarget>; KEYS]>>);

impl ButtonTargets {
    pub fn show(&self, index: usize, target: Option<ButtonTarget>) {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)[index] = target;
    }

    pub fn capture(&self, index: usize) -> Option<ButtonTarget> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)[index]
    }
}

#[derive(Clone, Copy)]
pub enum ButtonTarget {
    /// A plugin key: its plugin hears both the press and the release.
    Plugin,
}

pub enum ButtonEvent {
    Plugin { index: usize, press: Press },
}

#[derive(Default)]
struct ButtonState([bool; KEYS]);

/// Whether a key went down or came up.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Press {
    Down,
    Up,
}

impl ButtonState {
    fn transition(
        &mut self,
        index: usize,
        press: Press,
        targets: &ButtonTargets,
    ) -> Option<ButtonEvent> {
        match (press, self.0[index]) {
            (Press::Down, false) => {
                self.0[index] = true;
                targets
                    .capture(index)
                    .map(|ButtonTarget::Plugin| ButtonEvent::Plugin {
                        index,
                        press: Press::Down,
                    })
            }
            (Press::Up, true) => {
                self.0[index] = false;
                targets
                    .capture(index)
                    .map(|ButtonTarget::Plugin| ButtonEvent::Plugin {
                        index,
                        press: Press::Up,
                    })
            }
            _ => None,
        }
    }
}

pub type ButtonEvents = mpsc::Receiver<Result<ButtonEvent>>;

pub fn connect(brightness: u8, targets: ButtonTargets) -> Result<(impl Deck, ButtonEvents)> {
    let hid = new_hidapi().context("initialize USB HID")?;
    let (kind, serial) = list_devices(&hid)
        .into_iter()
        .find(|(kind, _)| matches!(kind, Kind::Mk2 | Kind::Mk2Scissor))
        .context("no Stream Deck MK.2 found")?;

    // HidDevice is Send but not Sync. Separate shared macOS handles let the reader
    // block for input while the writer sends reports, without polling.
    #[cfg(target_os = "macos")]
    hid.set_open_exclusive(false);
    let mut writer = StreamDeck::connect(&hid, kind, &serial).context("open Stream Deck MK.2")?;
    let reader = StreamDeck::connect(&hid, kind, &serial).context("open MK.2 button input")?;
    Deck::set_brightness(&mut writer, brightness)?;

    let (send, receive) = mpsc::channel(KEYS);
    thread::Builder::new()
        .name("deck buttons".into())
        .spawn(move || {
            let mut previous = ButtonState::default();
            // elgato-streamdeck converts this duration to i32 milliseconds for
            // hid_read_timeout. HIDAPI uses -1 for a blocking read.
            const BLOCKING: Duration = Duration::from_millis(u32::MAX as u64);
            loop {
                match reader.read_input(Some(BLOCKING)) {
                    Ok(StreamDeckInput::ButtonStateChange(buttons)) => {
                        for (index, down) in buttons.into_iter().take(KEYS).enumerate() {
                            let press = if down { Press::Down } else { Press::Up };
                            if let Some(event) = previous.transition(index, press, &targets)
                                && send.blocking_send(Ok(event)).is_err()
                            {
                                return;
                            }
                        }
                    }
                    Ok(_) => {}
                    Err(error) => {
                        #[expect(
                            clippy::let_underscore_must_use,
                            reason = "the reader stops either way; a deck already gone needs no error"
                        )]
                        let _ = send.blocking_send(Err(error).context("read MK.2 buttons"));
                        return;
                    }
                }
            }
        })
        .context("start MK.2 button reader")?;
    Ok((writer, receive))
}

impl Deck for StreamDeck {
    fn set_brightness(&mut self, brightness: u8) -> Result<()> {
        StreamDeck::set_brightness(self, brightness).context("set MK.2 brightness")
    }

    fn set_key_image(&mut self, index: u8, jpeg: &[u8]) -> Result<()> {
        self.write_image(index, jpeg)
            .and_then(|()| self.flush())
            .with_context(|| format!("write MK.2 key {}", index + 1))
    }
}
