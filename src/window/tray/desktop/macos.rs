//! GPUI 0.2.2 promotes its process to Regular before its launch callback.
//! Only the editor runs GPUI. The host stays an accessory from launch.

use std::{
    cell::{Cell, RefCell},
    sync::Arc,
    thread::JoinHandle,
};

use anyhow::{Context as _, Result, bail};
use dispatch2::{DispatchQueue, MainThreadBound, run_on_main};
use objc2::{
    DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send,
    rc::Retained,
    runtime::{NSObject, NSObjectProtocol, ProtocolObject},
};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy, NSApplicationDelegate,
    NSApplicationTerminateReply,
};
use tokio::sync::mpsc::UnboundedSender;

use super::{Host, Icon, Request};

struct State {
    requests: UnboundedSender<Request>,
    worker: Cell<Option<JoinHandle<()>>>,
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements. Delegate is confined
    // to the main thread and does not implement Drop.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "BareDeckHostDelegate"]
    #[ivars = State]
    struct Delegate;

    // SAFETY: NSObject implements the protocol.
    unsafe impl NSObjectProtocol for Delegate {}

    // SAFETY: Both methods match the AppKit delegate signatures.
    unsafe impl NSApplicationDelegate for Delegate {
        #[unsafe(method(applicationShouldHandleReopen:hasVisibleWindows:))]
        fn reopen(&self, _app: &NSApplication, _visible: bool) -> bool {
            drop(self.ivars().requests.send(Request::Show));
            // Our editor handles Show. Suppress AppKit's default window handling.
            false
        }

        #[unsafe(method(applicationShouldTerminate:))]
        fn terminate(&self, _app: &NSApplication) -> NSApplicationTerminateReply {
            if let Err(error) = self.shutdown() {
                eprintln!("{error:#}");
            }
            NSApplicationTerminateReply::TerminateNow
        }
    }
);

impl Delegate {
    fn shutdown(&self) -> Result<()> {
        if let Some(worker) = self.ivars().worker.take() {
            drop(self.ivars().requests.send(Request::Quit));
            worker
                .join()
                .map_err(|_| anyhow::anyhow!("BareDeck host stopped unexpectedly"))?;
        }
        Ok(())
    }
}

// Never wait on the main thread from the host. AppKit may be joining it
// during logout. The last reference to the icon stays on the main thread.
struct Updates(Arc<MainThreadBound<RefCell<Icon>>>);

impl Updates {
    fn post(&self, line: Option<String>) {
        let icon = self.0.clone();
        DispatchQueue::main().exec_async(move || {
            icon.get_on_main(|icon| icon.borrow_mut().set(line));
        });
    }
}

impl Drop for Updates {
    fn drop(&mut self) {
        // The host finished (including Quit from the tray or editor).
        DispatchQueue::main().exec_async(|| {
            run_on_main(|main| NSApplication::sharedApplication(main).terminate(None));
        });
    }
}

#[expect(unsafe_code, reason = "objc2 marks NSObject's initializer unsafe")]
pub(super) fn run_loop(host: Host, icon: Icon) -> Result<()> {
    let main = MainThreadMarker::new().context("tray needs the main thread")?;
    let app = NSApplication::sharedApplication(main);
    // LSUIElement covers the bundle before main. Also support the bare binary.
    if app.activationPolicy() != NSApplicationActivationPolicy::Accessory
        && !app.setActivationPolicy(NSApplicationActivationPolicy::Accessory)
    {
        bail!("could not set BareDeck's accessory activation policy");
    }
    let icon = Arc::new(MainThreadBound::new(RefCell::new(icon), main));
    let updates = Updates(icon.clone());
    let requests = host.requests.clone();
    let worker = host.start(move |line| updates.post(line))?;
    let delegate = Delegate::alloc(main).set_ivars(State {
        requests,
        worker: Cell::new(Some(worker)),
    });
    // SAFETY: Initialize the freshly allocated delegate once with NSObject's init.
    let delegate: Retained<Delegate> = unsafe { msg_send![super(delegate), init] };
    app.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
    app.run();
    delegate.shutdown()
}
