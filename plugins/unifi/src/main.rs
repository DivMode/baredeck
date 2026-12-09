//! `com.divmode.unifi`: UniFi Network status on Stream Deck keys, as an
//! OpenAction plugin for BareDeck, set up in BareDeck's `deck.toml`. It
//! reads the console's local Network Integration API, and only while one of
//! its keys is on the deck.

mod api;
mod config;
mod face;
mod failure;
mod poller;
mod schedule;
#[cfg(test)]
mod testing;
mod tls;

use std::process::ExitCode;

use openaction::{
    Action, Instance, OpenActionResult, async_trait,
    global_events::{DidReceiveGlobalSettingsEvent, GlobalEventHandler, set_global_event_handler},
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use tokio::sync::mpsc::UnboundedSender;

use api::Kind;
use poller::Event;
use schedule::Key;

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
    let code = runtime.block_on(serve());
    // Without waiting on a key file read stuck in `open()`, which would
    // keep the plugin from exiting.
    runtime.shutdown_background();
    code
}

async fn serve() -> ExitCode {
    let (events, received) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(poller::run(received, OpenAction));
    openaction::register_action(Clients(events.clone())).await;
    openaction::register_action(Shows::<Throughput>::new(events.clone())).await;
    openaction::register_action(Shows::<Gateway>::new(events.clone())).await;
    openaction::register_action(Shows::<Devices>::new(events.clone())).await;
    set_global_event_handler(Box::leak(Box::new(Globals(events))));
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

impl poller::Host for OpenAction {
    /// The face as an SVG image, with no title over it.
    async fn show(&mut self, context: &str, svg: &str) {
        if let Some(instance) = openaction::get_instance(context.to_owned()).await
            && let Err(error) = instance.set_image(Some(svg), None).await
        {
            eprintln!("Could not set a key's image: {error}");
        }
    }

    async fn save_globals(&mut self, globals: &Map<String, Value>) {
        if let Err(error) = openaction::set_global_settings(globals).await {
            eprintln!("Could not save the global settings: {error}");
        }
    }
}

fn tell(events: &UnboundedSender<Event>, event: Event) {
    #[expect(
        clippy::let_underscore_must_use,
        reason = "the send fails only once the poller has stopped, as the plugin exits"
    )]
    let _ = events.send(event);
}

struct Globals(UnboundedSender<Event>);

#[async_trait]
impl GlobalEventHandler for Globals {
    async fn plugin_ready(&self) -> OpenActionResult<()> {
        openaction::get_global_settings().await
    }

    async fn did_receive_global_settings(
        &self,
        event: DidReceiveGlobalSettingsEvent,
    ) -> OpenActionResult<()> {
        let settings = match event.payload.settings {
            Value::Object(settings) => settings,
            _ => Map::new(),
        };
        tell(&self.0, Event::Globals(settings));
        Ok(())
    }
}

/// A clients key's settings.
#[derive(Default, Deserialize, Serialize)]
struct ClientSettings {
    #[serde(default)]
    kind: Kind,
}

struct Clients(UnboundedSender<Event>);

impl Clients {
    fn appear(&self, instance: &Instance, settings: &ClientSettings) {
        let key = Key::Clients(settings.kind);
        let context = instance.instance_id.clone();
        tell(&self.0, Event::Appear { context, key });
    }
}

#[async_trait]
impl Action for Clients {
    const UUID: &'static str = "com.divmode.unifi.clients";
    type Settings = ClientSettings;

    async fn will_appear(
        &self,
        instance: &Instance,
        settings: &ClientSettings,
    ) -> OpenActionResult<()> {
        self.appear(instance, settings);
        Ok(())
    }

    async fn did_receive_settings(
        &self,
        instance: &Instance,
        settings: &ClientSettings,
    ) -> OpenActionResult<()> {
        self.appear(instance, settings);
        Ok(())
    }

    async fn will_disappear(
        &self,
        instance: &Instance,
        _: &ClientSettings,
    ) -> OpenActionResult<()> {
        let context = instance.instance_id.clone();
        tell(&self.0, Event::Disappear { context });
        Ok(())
    }

    async fn key_down(&self, instance: &Instance, _: &ClientSettings) -> OpenActionResult<()> {
        let context = instance.instance_id.clone();
        tell(&self.0, Event::Press { context });
        Ok(())
    }
}

/// The actions with no settings, by what they show.
trait Shown: Send + Sync + 'static {
    const UUID: &'static str;
    const KEY: Key;
}

struct Throughput;
struct Gateway;
struct Devices;

impl Shown for Throughput {
    const UUID: &'static str = "com.divmode.unifi.throughput";
    const KEY: Key = Key::Throughput;
}

impl Shown for Gateway {
    const UUID: &'static str = "com.divmode.unifi.gateway";
    const KEY: Key = Key::Gateway;
}

impl Shown for Devices {
    const UUID: &'static str = "com.divmode.unifi.devices";
    const KEY: Key = Key::Devices;
}

struct Shows<S>(UnboundedSender<Event>, std::marker::PhantomData<S>);

impl<S> Shows<S> {
    fn new(events: UnboundedSender<Event>) -> Self {
        Self(events, std::marker::PhantomData)
    }
}

#[async_trait]
impl<S: Shown> Action for Shows<S> {
    const UUID: &'static str = S::UUID;
    type Settings = Value;

    async fn will_appear(&self, instance: &Instance, _: &Value) -> OpenActionResult<()> {
        let context = instance.instance_id.clone();
        tell(
            &self.0,
            Event::Appear {
                context,
                key: S::KEY,
            },
        );
        Ok(())
    }

    async fn will_disappear(&self, instance: &Instance, _: &Value) -> OpenActionResult<()> {
        let context = instance.instance_id.clone();
        tell(&self.0, Event::Disappear { context });
        Ok(())
    }

    async fn key_down(&self, instance: &Instance, _: &Value) -> OpenActionResult<()> {
        let context = instance.instance_id.clone();
        tell(&self.0, Event::Press { context });
        Ok(())
    }
}
