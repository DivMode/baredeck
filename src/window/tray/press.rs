//! macOS: the Accessibility press on the menu bar icon (VoiceOver's VO-Space,
//! Full Keyboard Access) shows the window, as a left click does (issue #32).
//!
//! tray-icon 0.28 makes the icon's button send its action to its own view,
//! which opens the menu only when the menu is on the left button and sends no
//! event otherwise. So BareDeck points the button's action here instead. Mouse
//! clicks never reach that action: they land on tray-icon's view laid over the
//! button, and the menu it opens with `performClick` is the status item's,
//! which AppKit shows in place of sending the action.

use std::sync::OnceLock;

use anyhow::{Context as _, Result};
use objc2::{
    MainThreadMarker, MainThreadOnly, define_class, msg_send,
    rc::Retained,
    runtime::{AnyObject, NSObject},
    sel,
};
use objc2_app_kit::NSStatusItem;
use tokio::sync::mpsc::UnboundedSender;

use super::Request;

/// The app's request channel, set once by `forward_events`. A static because
/// the icon is rebuilt (`Tray::new`) where the channel isn't in reach.
static REQUESTS: OnceLock<UnboundedSender<Request>> = OnceLock::new();

pub fn forward(requests: UnboundedSender<Request>) {
    #[expect(
        clippy::let_underscore_must_use,
        reason = "set once, as the app starts; it fails only on a second call"
    )]
    let _ = REQUESTS.set(requests);
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements, and Press does not
    // implement Drop.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "BareDeckTrayPress"]
    pub struct Press;

    impl Press {
        #[unsafe(method(press:))]
        fn press(&self, _sender: Option<&AnyObject>) {
            if let Some(requests) = REQUESTS.get() {
                #[expect(
                    clippy::let_underscore_must_use,
                    reason = "the app reads requests until it quits; a Show after that has no window"
                )]
                let _ = requests.send(Request::Show);
            }
        }
    }
);

/// Sends the press on `item`'s button to a new `Press`. The button holds its
/// target weakly: keep the returned object for as long as the icon.
#[expect(
    unsafe_code,
    reason = "objc2 marks init and AppKit's setTarget and setAction unsafe"
)]
pub fn take_press(item: &Retained<NSStatusItem>) -> Result<Retained<Press>> {
    let mtm = MainThreadMarker::new().context("reach the BareDeck icon off the main thread")?;
    let button = item
        .button(mtm)
        .context("find the BareDeck icon's button")?;
    let press = Press::alloc(mtm).set_ivars(());
    // SAFETY: `init` is NSObject's initializer, sent once to the freshly
    // allocated `Press`, which has no fields of its own to set up.
    let press: Retained<Press> = unsafe { msg_send![super(press), init] };
    // SAFETY: `press:` is a method of `Press` taking one object argument, as
    // an action must. The button holds its target weakly, and the `Tray`
    // keeps `press` until after the icon, and so the button, is gone.
    unsafe {
        button.setTarget(Some(&press));
        button.setAction(Some(sel!(press:)));
    }
    Ok(press)
}
