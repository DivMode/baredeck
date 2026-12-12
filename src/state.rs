use std::{collections::HashMap, sync::Arc, time::Duration};

use anyhow::Result;
use tokio::time::Instant;

use crate::{
    config::{KEYS, Key},
    device::{ButtonTarget, ButtonTargets, Deck},
    render::{Phase, Renderer},
};

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Face {
    Empty,
    Plugin(PluginFace),
}

/// What a plugin key shows (ADR 0006).
#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct PluginFace {
    /// The action the key names, so a face is never shown on another
    /// action's key.
    pub action: String,
    /// The action's name from its plugin's manifest, or the last part of its
    /// UUID while there is none.
    pub name: String,
    pub note: PluginNote,
    /// What the plugin shows on the key, while it runs.
    pub shown: Option<Shown>,
}

/// What a running plugin's key shows: the image and title of its state, as
/// the manifest gives them or the plugin set them, an alert while one is
/// shown, and whether the plugin asked the key to blink (`setAttention`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct Shown {
    pub image: Option<crate::plugin::Image>,
    pub title: Option<String>,
    pub alert: Option<Alert>,
    pub attention: bool,
    /// The image the blink alternates with, when the plugin gave one with
    /// `setAttention`; only while `attention`. Part of the face, so both of
    /// a blinking key's frames are drawn once and kept.
    pub flash: Option<crate::plugin::Image>,
}

/// `showOk` and `showAlert`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum Alert {
    Ok,
    Warning,
}

/// Why a plugin key shows only its name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum PluginNote {
    /// Its plugin is being looked for.
    Finding,
    /// No installed plugin has the action.
    NotInstalled,
    /// Its plugin can't run on this system, or its manifest can't be used.
    CannotRun,
    /// Its plugin is installed but not running: it has not been started, or
    /// it stopped and is started again after a pause.
    NotRunning,
    /// Its plugin has been started and has not connected yet.
    Starting,
    /// Its plugin runs; the face is what it shows.
    Running,
}

impl Face {
    pub fn for_key(key: &Key) -> Self {
        match key {
            Key::Empty => Self::Empty,
            Key::Plugin { action, .. } => Self::Plugin(crate::plugin::face(action, None)),
        }
    }

    /// This face, or what `plugin` shows when this is a face for that
    /// plugin face's action.
    pub fn with_plugin(self, plugin: Option<&PluginFace>) -> Self {
        match (self, plugin) {
            (Self::Plugin(own), Some(plugin)) if own.action == plugin.action => {
                Self::Plugin(plugin.clone())
            }
            (face, _) => face,
        }
    }

    pub fn blinks(&self) -> bool {
        matches!(
            self,
            Self::Plugin(PluginFace {
                shown: Some(shown),
                ..
            }) if shown.attention
        )
    }
}

/// Which keys a write redraws: all of them, after a change, or only the
/// blinking ones, on each blink.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Redraw {
    All,
    Blinking,
}

const BLINK: Duration = Duration::from_millis(500);
type Jpeg = Arc<[u8]>;

pub struct Controller<D> {
    deck: D,
    keys: [Key; KEYS],
    button_targets: ButtonTargets,
    renderer: Renderer,
    /// What each plugin key's plugin shows.
    plugins: [Option<PluginFace>; KEYS],
    faces: [Face; KEYS],
    frames: HashMap<Face, (Jpeg, Option<Jpeg>)>,
    shown: [Option<Jpeg>; KEYS],
    alternate: bool,
    deadline: Option<Instant>,
}

impl<D: Deck> Controller<D> {
    pub fn new(deck: D, keys: [Key; KEYS], button_targets: ButtonTargets) -> Result<Self> {
        Ok(Self {
            deck,
            keys,
            button_targets,
            renderer: Renderer::new()?,
            plugins: Default::default(),
            faces: std::array::from_fn(|_| Face::Empty),
            frames: HashMap::new(),
            shown: Default::default(),
            alternate: false,
            deadline: None,
        })
    }

    pub fn update(&mut self, now: Instant) -> Result<()> {
        let faces = std::array::from_fn(|index| {
            Face::for_key(&self.keys[index]).with_plugin(self.plugins[index].as_ref())
        });
        self.frames.retain(|face, _| faces.contains(face));
        for face in &faces {
            if !self.frames.contains_key(face) {
                let primary = self.renderer.jpeg(face, Phase::Normal)?.into();
                let alternate = face
                    .blinks()
                    .then(|| self.renderer.jpeg(face, Phase::Alternate))
                    .transpose()?
                    .map(Arc::from);
                self.frames.insert(face.clone(), (primary, alternate));
            }
        }
        self.faces = faces;
        if self.faces.iter().any(Face::blinks) {
            self.deadline.get_or_insert(now + BLINK);
        } else {
            self.deadline = None;
            self.alternate = false;
        }
        self.write(Redraw::All)
    }

    pub fn set_keys(&mut self, keys: [Key; KEYS], now: Instant) -> Result<()> {
        self.keys = keys;
        self.update(now)
    }

    /// Shows what plugins give their keys from the next `update` on.
    pub fn set_plugins(&mut self, plugins: [Option<PluginFace>; KEYS]) {
        self.plugins = plugins;
    }

    pub fn set_brightness(&mut self, brightness: u8) -> Result<()> {
        self.deck.set_brightness(brightness)
    }

    /// Quit: the backlight off, then every key cleared, so the deck is dark
    /// until BareDeck runs again.
    pub fn turn_off(&mut self, now: Instant) -> Result<()> {
        self.deck.set_brightness(0)?;
        self.set_keys(std::array::from_fn(|_| Key::Empty), now)
    }

    pub fn blink_deadline(&self) -> Option<Instant> {
        self.deadline
    }

    pub fn tick(&mut self, now: Instant) -> Result<()> {
        if self.deadline.is_some_and(|deadline| now >= deadline) {
            self.alternate = !self.alternate;
            self.deadline = Some(now + BLINK);
            self.write(Redraw::Blinking)?;
        }
        Ok(())
    }

    fn write(&mut self, redraw: Redraw) -> Result<()> {
        let blink_only = redraw == Redraw::Blinking;
        for (index, face) in self.faces.iter().enumerate() {
            let (primary, alternate) = &self.frames[face];
            if blink_only && alternate.is_none() {
                continue;
            }
            let next = if self.alternate {
                alternate.as_ref().unwrap_or(primary)
            } else {
                primary
            };
            if self.shown[index].as_deref() != Some(next.as_ref()) {
                self.deck.set_key_image(u8::try_from(index)?, next)?;
                self.shown[index] = Some(next.clone());
            }
            // Publish the new destination after the corresponding image has
            // been written. The input thread captures it before queuing a press.
            if blink_only {
                continue;
            }
            let target =
                matches!(self.keys[index], Key::Plugin { .. }).then_some(ButtonTarget::Plugin);
            self.button_targets.show(index, target);
        }
        Ok(())
    }
}
