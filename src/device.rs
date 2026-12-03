use std::{
    sync::{Arc, Mutex},
    thread,
    time::Duration,
};

use anyhow::{Context, Result};
use elgato_streamdeck::{StreamDeck, StreamDeckInput, info::Kind, list_devices, new_hidapi};
use tokio::sync::mpsc;

use crate::config::KEYS;

pub trait Deck {
    fn set_key_image(&mut self, index: u8, jpeg: &[u8]) -> Result<()>;
}

#[derive(Clone)]
pub struct ThreadLink {
    pub environment_id: String,
    pub thread_id: String,
}

#[derive(Clone, Default)]
pub struct ButtonTargets(Arc<Mutex<[Option<ThreadLink>; KEYS]>>);

impl ButtonTargets {
    pub fn show(&self, index: usize, target: Option<ThreadLink>) {
        self.0.lock().expect("button target lock")[index] = target;
    }

    pub fn capture(&self, index: usize) -> Option<ThreadLink> {
        self.0.lock().expect("button target lock")[index].clone()
    }
}

pub type ButtonEvents = mpsc::Receiver<Result<ThreadLink>>;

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
    let writer = StreamDeck::connect(&hid, kind, &serial).context("open Stream Deck MK.2")?;
    let reader = StreamDeck::connect(&hid, kind, &serial).context("open MK.2 button input")?;
    writer
        .set_brightness(brightness)
        .context("set MK.2 brightness")?;

    let (send, receive) = mpsc::channel(KEYS);
    thread::Builder::new()
        .name("deck buttons".into())
        .spawn(move || {
            let mut previous = [false; KEYS];
            // elgato-streamdeck converts this duration to i32 milliseconds for
            // hid_read_timeout. HIDAPI uses -1 for a blocking read.
            const BLOCKING: Duration = Duration::from_millis(u32::MAX as u64);
            loop {
                match reader.read_input(Some(BLOCKING)) {
                    Ok(StreamDeckInput::ButtonStateChange(buttons)) => {
                        for (index, (down, was_down)) in
                            buttons.into_iter().zip(&mut previous).enumerate()
                        {
                            if down
                                && !*was_down
                                && let Some(target) = targets.capture(index)
                                && send.blocking_send(Ok(target)).is_err()
                            {
                                return;
                            }
                            *was_down = down;
                        }
                    }
                    Ok(_) => {}
                    Err(error) => {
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
    fn set_key_image(&mut self, index: u8, jpeg: &[u8]) -> Result<()> {
        self.write_image(index, jpeg)
            .and_then(|()| self.flush())
            .with_context(|| format!("write MK.2 key {}", index + 1))
    }
}
