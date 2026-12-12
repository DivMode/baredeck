//! Keep the native tray event loop alive without creating a graphics surface.

use anyhow::{Result, anyhow};
use tokio::sync::mpsc;

use super::{Request, Tray};
use crate::window::host::Host;

struct Icon {
    requests: mpsc::UnboundedSender<Request>,
    tray: Option<Tray>,
}

impl Icon {
    fn set(&mut self, line: Option<String>) {
        match (line, &self.tray) {
            (None, _) => self.tray = None,
            (Some(status), Some(tray)) => tray.set_status(&status),
            (Some(status), None) => match Tray::new(&status) {
                Ok(tray) => self.tray = Some(tray),
                Err(error) => {
                    eprintln!("Could not show the BareDeck icon: {error:#}");
                    drop(self.requests.send(Request::TrayError(format!("{error:#}"))));
                }
            },
        }
    }
}

pub(in crate::window) fn run(host: Host) -> Result<()> {
    super::forward_events(host.requests.clone());
    let icon = Icon {
        requests: host.requests.clone(),
        tray: None,
    };
    run_loop(host, icon)
}

// ksni handles D-Bus itself. No connection to Wayland, X11 or Vulkan.
#[cfg(target_os = "linux")]
fn run_loop(host: Host, mut icon: Icon) -> Result<()> {
    let (send, updates) = std::sync::mpsc::channel();
    let worker = host.start(move |line| drop(send.send(line)))?;
    for line in updates {
        icon.set(line);
    }
    worker
        .join()
        .map_err(|_| anyhow!("BareDeck host stopped unexpectedly"))
}

// GPUI's AppKit loop installs the reopen delegate. It creates a Metal
// renderer only when opening a window, which this process never does.
#[cfg(target_os = "macos")]
fn run_loop(host: Host, mut icon: Icon) -> Result<()> {
    use gpui::Application;
    use objc2_app_kit::{NSApplication, NSApplicationActivationPolicy};
    let main =
        objc2::MainThreadMarker::new().ok_or_else(|| anyhow!("tray needs the main thread"))?;
    let application = Application::new();
    let reopen = host.requests.clone();
    application.on_reopen(move |_| drop(reopen.send(Request::Show)));
    let quit = host.requests.clone();
    let (send, mut updates) = mpsc::unbounded_channel();
    let worker = host.start(move |line| drop(send.send(line)))?;
    application.run(move |cx| {
        NSApplication::sharedApplication(main)
            .setActivationPolicy(NSApplicationActivationPolicy::Accessory);
        let mut worker = Some(worker);
        cx.on_app_quit(move |_| {
            drop(quit.send(Request::Quit));
            if let Some(worker) = worker.take()
                && worker.join().is_err()
            {
                eprintln!("BareDeck host stopped unexpectedly");
            }
            async {}
        })
        .detach();
        cx.spawn(async move |cx| {
            while let Some(line) = updates.recv().await {
                icon.set(line);
            }
            drop(cx.update(|cx| cx.quit()));
        })
        .detach();
    });
    Ok(())
}

// tray-icon owns a Win32 window on this thread. Dispatch its messages
// directly instead of running GPUI's DirectX devices and vsync thread.
#[cfg(windows)]
#[expect(
    unsafe_code,
    reason = "the Win32 message loop and its wakeup are unsafe APIs"
)]
fn run_loop(host: Host, mut icon: Icon) -> Result<()> {
    use windows_sys::Win32::{
        System::Threading::GetCurrentThreadId,
        UI::WindowsAndMessaging::{
            DispatchMessageW, GetMessageW, MSG, PM_NOREMOVE, PeekMessageW, PostThreadMessageW,
            WM_APP, WM_QUIT,
        },
    };
    let (send, updates) = std::sync::mpsc::channel();
    let mut msg = MSG::default();
    // SAFETY: the MSG is writable. Peek creates this thread's queue before
    // the host can post to it. The thread stays alive until the host ends.
    let id = unsafe {
        PeekMessageW(&raw mut msg, std::ptr::null_mut(), 0, 0, PM_NOREMOVE);
        GetCurrentThreadId()
    };
    struct Wake(u32);
    impl Wake {
        fn post(&self, message: u32) {
            // SAFETY: the identified thread owns the queue; neither message
            // carries pointers or borrowed data.
            if unsafe { PostThreadMessageW(self.0, message, 0, 0) } == 0 {
                eprintln!(
                    "Could not wake the BareDeck tray: {}",
                    std::io::Error::last_os_error()
                );
            }
        }
    }
    impl Drop for Wake {
        fn drop(&mut self) {
            self.post(WM_QUIT);
        }
    }
    let wake = Wake(id);
    let quit = host.requests.clone();
    let worker = host.start(move |line| {
        drop(send.send(line));
        wake.post(WM_APP);
    })?;
    // SAFETY: msg lives throughout the loop, and only messages successfully
    // read from this thread's queue are dispatched.
    while unsafe { GetMessageW(&raw mut msg, std::ptr::null_mut(), 0, 0) } > 0 {
        if msg.hwnd.is_null() && msg.message == WM_APP {
            for line in updates.try_iter() {
                icon.set(line);
            }
        } else {
            // SAFETY: GetMessageW initialized msg immediately above.
            unsafe { DispatchMessageW(&raw const msg) };
        }
    }
    drop(quit.send(Request::Quit));
    worker
        .join()
        .map_err(|_| anyhow!("BareDeck host stopped unexpectedly"))
}
