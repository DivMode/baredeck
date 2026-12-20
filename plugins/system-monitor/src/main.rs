//! `com.divmode.system-monitor`: CPU, memory and storage on the Mac BareDeck
//! runs on, on Stream Deck keys, as an OpenAction plugin. It reads them from
//! macOS once a second, and only while one of its keys is on the deck. It
//! reaches nothing beyond this Mac.

#[cfg(target_os = "macos")]
mod face;
#[cfg(target_os = "macos")]
mod monitor;
#[cfg(target_os = "macos")]
mod sample;
#[cfg(target_os = "macos")]
mod volume;

use std::process::ExitCode;

#[cfg(not(target_os = "macos"))]
fn main() -> ExitCode {
    eprintln!("The System Monitor plugin runs only on macOS.");
    ExitCode::FAILURE
}

#[cfg(target_os = "macos")]
fn main() -> ExitCode {
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("Could not start: {error}");
            return ExitCode::FAILURE;
        }
    };
    runtime.block_on(actions::serve())
}

/// The plugin's actions, which tell the monitor which keys are on the deck.
#[cfg(target_os = "macos")]
mod actions {
    use std::{marker::PhantomData, process::ExitCode};

    use openaction::{Action, Instance, OpenActionResult, async_trait};
    use serde_json::Value;
    use tokio::sync::mpsc::UnboundedSender;

    use crate::{
        face::{Drives, Kind, OverviewPress, Ram, StorageControls, StoragePress, View},
        monitor::{self, Event},
        sample::System,
    };

    pub async fn serve() -> ExitCode {
        let (events, received) = tokio::sync::mpsc::unbounded_channel();
        tokio::spawn(monitor::run(received, OpenAction, System::new()));
        openaction::register_action(Shows::<Cpu>::new(events.clone())).await;
        openaction::register_action(Shows::<Memory>::new(events.clone())).await;
        openaction::register_action(Shows::<Storage>::new(events.clone())).await;
        openaction::register_action(Shows::<Overview>::new(events)).await;
        match openaction::run(std::env::args().collect()).await {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("The connection to the Stream Deck app failed: {error}");
                ExitCode::FAILURE
            }
        }
    }

    /// The OpenAction host the plugin was started by.
    struct OpenAction;

    impl monitor::Host for OpenAction {
        /// The face as an SVG image, with no title over it.
        async fn show(&mut self, context: &str, svg: &str) {
            if let Some(instance) = openaction::get_instance(context.to_owned()).await
                && let Err(error) = instance.set_image(Some(svg), None).await
            {
                eprintln!("Could not set a key's image: {error}");
            }
        }
    }

    fn tell(events: &UnboundedSender<Event>, event: Event) {
        #[expect(
            clippy::let_underscore_must_use,
            reason = "the send fails only once the monitor has stopped, as the plugin exits"
        )]
        let _ = events.send(event);
    }

    /// The actions, by what they show.
    pub(super) trait Shown: Send + Sync + 'static {
        const UUID: &'static str;
        fn kind(settings: &Value) -> Kind;
    }

    struct Cpu;
    struct Memory;
    pub(super) struct Storage;
    pub(super) struct Overview;

    impl Shown for Cpu {
        const UUID: &'static str = "com.divmode.system-monitor.cpu";
        fn kind(_: &Value) -> Kind {
            Kind::Cpu
        }
    }

    impl Shown for Memory {
        const UUID: &'static str = "com.divmode.system-monitor.memory";
        fn kind(settings: &Value) -> Kind {
            Kind::Memory(ram(settings))
        }
    }

    impl Shown for Storage {
        const UUID: &'static str = "com.divmode.system-monitor.storage";
        fn kind(settings: &Value) -> Kind {
            let press = match settings["press"].as_str() {
                Some("cycle") => StoragePress::CycleViews,
                Some("none") => StoragePress::None,
                _ => StoragePress::NextVolume,
            };
            let rotate = settings["rotate"].as_bool().unwrap_or_default();
            Kind::Storage(drives(settings), StorageControls { press, rotate })
        }
    }

    impl Shown for Overview {
        const UUID: &'static str = "com.divmode.system-monitor.overview";
        fn kind(settings: &Value) -> Kind {
            let view = if settings["view"] == "storage" {
                View::Storage
            } else {
                View::System
            };
            let press = if settings["press"] == "none" {
                OverviewPress::None
            } else {
                OverviewPress::SwitchViews
            };
            Kind::Overview(ram(settings), view, drives(settings), press)
        }
    }

    fn drives(settings: &Value) -> Drives {
        let volume = settings["volume"].as_str().unwrap_or_default();
        match settings["drives"].as_str() {
            Some("local") => Drives::Local,
            Some("network") => Drives::Network,
            Some("startup") => Drives::Startup,
            Some("one") => Drives::One(volume.into()),
            Some("selected") => Drives::Selected(
                volume
                    .split(',')
                    .map(str::trim)
                    .filter(|name| !name.is_empty())
                    .map(str::to_owned)
                    .collect(),
            ),
            _ => Drives::All,
        }
    }

    fn ram(settings: &Value) -> Ram {
        if settings["ram"] == "percent" {
            Ram::Percent
        } else {
            Ram::Gb
        }
    }

    #[test]
    fn keys_without_settings_show_gb_and_each_setting_is_independent() {
        let defaults = serde_json::json!({});
        assert_eq!(
            Overview::kind(&defaults),
            Kind::Overview(
                Ram::Gb,
                View::System,
                Drives::All,
                OverviewPress::SwitchViews
            )
        );
        assert_eq!(Memory::kind(&defaults), Kind::Memory(Ram::Gb));
        assert_eq!(
            Storage::kind(&defaults),
            Kind::Storage(Drives::All, Default::default())
        );
        let percent = serde_json::json!({"ram":"percent"});
        assert_eq!(Memory::kind(&percent), Kind::Memory(Ram::Percent));
        assert_eq!(
            Overview::kind(&percent),
            Kind::Overview(
                Ram::Percent,
                View::System,
                Drives::All,
                OverviewPress::SwitchViews
            )
        );
        let storage = serde_json::json!({"view":"storage","ram":"percent","drives":"network"});
        assert_eq!(
            Overview::kind(&storage),
            Kind::Overview(
                Ram::Percent,
                View::Storage,
                Drives::Network,
                OverviewPress::SwitchViews
            )
        );
        assert_eq!(
            Storage::kind(&storage),
            Kind::Storage(Drives::Network, Default::default())
        );
        let pin = serde_json::json!({"drives":"one","volume":"Archive"});
        assert_eq!(
            Storage::kind(&pin),
            Kind::Storage(Drives::One("Archive".into()), Default::default())
        );
    }

    struct Shows<S>(UnboundedSender<Event>, PhantomData<S>);

    impl<S> Shows<S> {
        fn new(events: UnboundedSender<Event>) -> Self {
            Self(events, PhantomData)
        }
    }

    #[async_trait]
    impl<S: Shown> Action for Shows<S> {
        const UUID: &'static str = S::UUID;
        type Settings = Value;

        async fn will_appear(&self, instance: &Instance, settings: &Value) -> OpenActionResult<()> {
            let context = instance.instance_id.clone();
            tell(
                &self.0,
                Event::Appear {
                    context,
                    kind: S::kind(settings),
                },
            );
            Ok(())
        }

        async fn did_receive_settings(
            &self,
            instance: &Instance,
            settings: &Value,
        ) -> OpenActionResult<()> {
            let context = instance.instance_id.clone();
            tell(
                &self.0,
                Event::Settings {
                    context,
                    kind: S::kind(settings),
                },
            );
            Ok(())
        }

        async fn key_down(&self, instance: &Instance, _: &Value) -> OpenActionResult<()> {
            let context = instance.instance_id.clone();
            tell(&self.0, Event::Press { context });
            Ok(())
        }

        async fn will_disappear(&self, instance: &Instance, _: &Value) -> OpenActionResult<()> {
            let context = instance.instance_id.clone();
            tell(&self.0, Event::Disappear { context });
            Ok(())
        }
    }
}
