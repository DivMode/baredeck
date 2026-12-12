//! The icon in the macOS menu bar or the Linux and Windows tray. A left click
//! shows the window; a right click opens its menu: what the deck is doing,
//! Show BareDeck, and Quit BareDeck. On macOS the Accessibility press
//! (VoiceOver, Full Keyboard Access) shows the window too. It is created on
//! the main thread; clicks and menu choices arrive on tray-icon's handlers and
//! go to the app through its request channel (ADR 0004 decision 4).

pub(super) mod desktop;
#[cfg(target_os = "macos")]
mod press;

use anyhow::{Context as _, Result};
use tiny_skia::{BlendMode, Color, FillRule, Paint, Path, PathBuilder, Pixmap, Transform};
use tokio::sync::mpsc::UnboundedSender;
use tray_icon::{
    Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent,
    menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem},
};

use super::Request;

const SHOW: &str = "show";
const QUIT: &str = "quit";

/// The icon is shown while this lives.
pub struct Tray {
    _icon: TrayIcon,
    /// Dropped after the icon: its button holds this weakly.
    #[cfg(target_os = "macos")]
    _press: objc2::rc::Retained<press::Press>,
    status: MenuItem,
}

impl Tray {
    pub fn new(status: &str) -> Result<Self> {
        let line = MenuItem::with_id("status", status, false, None);
        let menu = Menu::with_items(&[
            &line,
            &PredefinedMenuItem::separator(),
            &MenuItem::with_id(SHOW, "Show BareDeck", true, None),
            &MenuItem::with_id(QUIT, "Quit BareDeck", true, None),
        ])
        .context("build the icon's menu")?;
        let builder = TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            // Left clicks show the window (forward_events); the menu is on
            // the right button, as Linux tray hosts already do.
            .with_menu_on_left_click(false)
            .with_tooltip("BareDeck");
        // A template image: macOS colours it to suit the menu bar.
        #[cfg(target_os = "macos")]
        let builder = builder.with_icon_templated(icon()?);
        #[cfg(not(target_os = "macos"))]
        let builder = builder.with_icon(icon()?);
        let tray_icon = builder.build().context("show the BareDeck icon")?;
        #[cfg(target_os = "macos")]
        let _press = press::take_press(
            &tray_icon
                .ns_status_item()
                .context("find the BareDeck icon's status item")?,
        )?;
        Ok(Self {
            _icon: tray_icon,
            #[cfg(target_os = "macos")]
            _press,
            status: line,
        })
    }

    pub fn set_status(&self, status: &str) {
        if self.status.text() != status {
            self.status.set_text(status);
        }
    }
}

/// Sends a left click on the icon, and Show and Quit from its menu, to the
/// app. A click shows the window when the left button comes up: macOS and
/// Windows report the press and the release, a Linux StatusNotifierItem host
/// only the release. On macOS the Accessibility press shows it too.
pub fn forward_events(requests: UnboundedSender<Request>) {
    #[cfg(target_os = "macos")]
    press::forward(requests.clone());
    let clicks = requests.clone();
    TrayIconEvent::set_event_handler(Some(move |event| {
        if let TrayIconEvent::Click {
            button: MouseButton::Left,
            button_state: MouseButtonState::Up,
            ..
        } = event
        {
            #[expect(
                clippy::let_underscore_must_use,
                reason = "the app reads requests until it quits; a Show after that has no window"
            )]
            let _ = clicks.send(Request::Show);
        }
    }));
    MenuEvent::set_event_handler(Some(std::sync::Arc::new(move |event: MenuEvent| {
        let request = if event.id == SHOW {
            Request::Show
        } else if event.id == QUIT {
            Request::Quit
        } else {
            return;
        };
        #[expect(
            clippy::let_underscore_must_use,
            reason = "the app reads requests until it quits; a request after that has no app"
        )]
        let _ = requests.send(request);
    })));
}

/// A Stream Deck: a rounded body with 5×3 keys, drawn in an 18-unit square.
/// As a template the keys are holes; in colour three are lit, as in the app
/// icon.
fn icon() -> Result<Icon> {
    // macOS colours a template to suit the menu bar; the Linux and Windows
    // tray show the colour icon.
    let template = cfg!(target_os = "macos");
    // macOS draws it at 18 points, sharp on Retina; Windows and Linux scale a
    // 32-pixel icon to their tray.
    let (size, scale): (u8, f64) = if template { (36, 2.0) } else { (32, 1.0) };
    let pixels = u32::from(size);
    let mut pixmap = Pixmap::new(pixels, pixels).context("draw the BareDeck icon")?;
    let units = f32::from(size) / 18.;
    let transform = Transform::from_scale(units, units);
    let fill = |pixmap: &mut Pixmap, path: &Path, color: Color, blend: BlendMode| {
        let mut paint = Paint::default();
        paint.set_color(color);
        paint.anti_alias = true;
        paint.blend_mode = blend;
        pixmap.fill_path(path, &paint, FillRule::Winding, transform, None);
    };
    let body = rounded(0.5, 3.5, 17., 11., 2.5).context("draw the BareDeck icon")?;
    if template {
        fill(&mut pixmap, &body, Color::BLACK, BlendMode::SourceOver);
    } else {
        let edge = rgb(0x8d97a8);
        let inner = rounded(1.25, 4.25, 15.5, 9.5, 1.75).context("draw the BareDeck icon")?;
        fill(&mut pixmap, &body, edge, BlendMode::SourceOver);
        fill(&mut pixmap, &inner, rgb(0x1a1d24), BlendMode::SourceOver);
    }
    for row in 0..3u8 {
        for column in 0..5u8 {
            let key = rounded(
                2. + f32::from(column) * 3.,
                5. + f32::from(row) * 3.,
                2.,
                2.,
                0.5,
            )
            .context("draw the BareDeck icon")?;
            if template {
                fill(&mut pixmap, &key, Color::BLACK, BlendMode::Clear);
                continue;
            }
            let color = match (row, column) {
                (0, 0) => rgb(0x82b2ff),
                (1, 2) => rgb(0xffc260),
                (2, 4) => rgb(0xff8189),
                _ => rgb(0x8d97a8),
            };
            fill(&mut pixmap, &key, color, BlendMode::SourceOver);
        }
    }
    Icon::from_rgba_with_scale(pixmap.take_demultiplied(), pixels, pixels, scale)
        .context("draw the BareDeck icon")
}

fn rgb(color: u32) -> Color {
    let [_, red, green, blue] = color.to_be_bytes();
    Color::from_rgba8(red, green, blue, 255)
}

/// A rectangle with rounded corners.
fn rounded(x: f32, y: f32, width: f32, height: f32, radius: f32) -> Option<Path> {
    let (right, bottom) = (x + width, y + height);
    let mut path = PathBuilder::new();
    path.move_to(x + radius, y);
    path.line_to(right - radius, y);
    path.quad_to(right, y, right, y + radius);
    path.line_to(right, bottom - radius);
    path.quad_to(right, bottom, right - radius, bottom);
    path.line_to(x + radius, bottom);
    path.quad_to(x, bottom, x, bottom - radius);
    path.line_to(x, y + radius);
    path.quad_to(x, y, x + radius, y);
    path.close();
    path.finish()
}
