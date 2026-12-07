//! `com.divmode.grafana`: Grafana alerts on Stream Deck keys, as an
//! OpenAction plugin for BareDeck, set up in BareDeck's `deck.toml`. It
//! reads Grafana-managed alerting's HTTP API, and only while one of its keys
//! is on the deck. It never writes to Grafana.

mod api;
mod config;
mod face;
mod failure;
mod poller;
mod schedule;

use std::process::ExitCode;

use openaction::{
    Action, Instance, OpenActionResult, async_trait,
    global_events::{DidReceiveGlobalSettingsEvent, GlobalEventHandler, set_global_event_handler},
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tokio::sync::mpsc::UnboundedSender;

use face::Blink;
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
    // Without waiting on a token file read stuck in `open()`, which would
    // keep the plugin from exiting.
    runtime.shutdown_background();
    code
}

async fn serve() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    let host = OpenAction {
        baredeck: is_baredeck(&args),
    };
    let (events, received) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(poller::run(received, host));
    openaction::register_action(Firing(events.clone())).await;
    openaction::register_action(Rule(events.clone())).await;
    set_global_event_handler(Box::leak(Box::new(Globals(events))));
    match openaction::run(args).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("The connection to the Stream Deck app failed: {error}");
            ExitCode::FAILURE
        }
    }
}

/// Whether `-info` names BareDeck as the host (ADR 0006 decision 2), the
/// one host that takes `setAttention`.
fn is_baredeck(args: &[String]) -> bool {
    args.iter()
        .position(|arg| arg.eq_ignore_ascii_case("-info"))
        .and_then(|index| args.get(index + 1))
        .and_then(|info| serde_json::from_str::<Value>(info).ok())
        .and_then(|info| {
            info.pointer("/application/version")
                .and_then(Value::as_str)
                .map(|version| version.starts_with("BareDeck "))
        })
        .unwrap_or(false)
}

/// BareDeck's `setAttention` (ADR 0006 decision 6).
fn attention(context: &str, blink: Blink) -> Value {
    let on = blink == Blink::On;
    json!({ "event": "setAttention", "context": context, "payload": { "on": on } })
}

/// The OpenAction host the plugin was started by.
struct OpenAction {
    baredeck: bool,
}

impl poller::Host for OpenAction {
    async fn show(&mut self, context: &str, text: &str) {
        if let Some(instance) = openaction::get_instance(context.to_owned()).await
            && let Err(error) = instance.set_title(Some(text), None).await
        {
            eprintln!("Could not set a key's title: {error}");
        }
    }

    async fn attention(&mut self, context: &str, blink: Blink) {
        if self.baredeck
            && let Err(error) = openaction::send_arbitrary_json(attention(context, blink)).await
        {
            eprintln!("Could not make a key blink: {error}");
        }
    }

    /// `openUrl`: `{"event":"openUrl","payload":{"url":…}}`.
    async fn open(&mut self, url: &str) {
        if let Err(error) = openaction::open_url(url.to_owned()).await {
            eprintln!("Could not open {url}: {error}");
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

/// What the two actions share: the key's events, by its context.
trait Keyed {
    fn events(&self) -> &UnboundedSender<Event>;

    fn appear(&self, instance: &Instance, key: Key) {
        let context = instance.instance_id.clone();
        tell(self.events(), Event::Appear { context, key });
    }

    fn disappear(&self, instance: &Instance) {
        let context = instance.instance_id.clone();
        tell(self.events(), Event::Disappear { context });
    }

    fn down(&self, instance: &Instance) {
        let context = instance.instance_id.clone();
        tell(self.events(), Event::Down { context });
    }

    fn up(&self, instance: &Instance) {
        let context = instance.instance_id.clone();
        tell(self.events(), Event::Up { context });
    }
}

/// A firing key's settings.
#[derive(Default, Deserialize, Serialize)]
struct FiringSettings {
    #[serde(default)]
    matchers: String,
}

impl FiringSettings {
    fn key(&self) -> Key {
        Key::Firing {
            matchers: config::matchers(&self.matchers),
            written: self.matchers.trim().to_owned(),
        }
    }
}

struct Firing(UnboundedSender<Event>);

impl Keyed for Firing {
    fn events(&self) -> &UnboundedSender<Event> {
        &self.0
    }
}

#[async_trait]
impl Action for Firing {
    const UUID: &'static str = "com.divmode.grafana.firing";
    type Settings = FiringSettings;

    async fn will_appear(
        &self,
        instance: &Instance,
        settings: &FiringSettings,
    ) -> OpenActionResult<()> {
        self.appear(instance, settings.key());
        Ok(())
    }

    async fn did_receive_settings(
        &self,
        instance: &Instance,
        settings: &FiringSettings,
    ) -> OpenActionResult<()> {
        self.appear(instance, settings.key());
        Ok(())
    }

    async fn will_disappear(
        &self,
        instance: &Instance,
        _: &FiringSettings,
    ) -> OpenActionResult<()> {
        self.disappear(instance);
        Ok(())
    }

    async fn key_down(&self, instance: &Instance, _: &FiringSettings) -> OpenActionResult<()> {
        self.down(instance);
        Ok(())
    }

    async fn key_up(&self, instance: &Instance, _: &FiringSettings) -> OpenActionResult<()> {
        self.up(instance);
        Ok(())
    }
}

/// A rule key's settings.
#[derive(Default, Deserialize, Serialize)]
struct RuleSettings {
    #[serde(default)]
    uid: String,
}

impl RuleSettings {
    fn key(&self) -> Key {
        Key::Rule(self.uid.trim().to_owned())
    }
}

struct Rule(UnboundedSender<Event>);

impl Keyed for Rule {
    fn events(&self) -> &UnboundedSender<Event> {
        &self.0
    }
}

#[async_trait]
impl Action for Rule {
    const UUID: &'static str = "com.divmode.grafana.rule";
    type Settings = RuleSettings;

    async fn will_appear(
        &self,
        instance: &Instance,
        settings: &RuleSettings,
    ) -> OpenActionResult<()> {
        self.appear(instance, settings.key());
        Ok(())
    }

    async fn did_receive_settings(
        &self,
        instance: &Instance,
        settings: &RuleSettings,
    ) -> OpenActionResult<()> {
        self.appear(instance, settings.key());
        Ok(())
    }

    async fn will_disappear(&self, instance: &Instance, _: &RuleSettings) -> OpenActionResult<()> {
        self.disappear(instance);
        Ok(())
    }

    async fn key_down(&self, instance: &Instance, _: &RuleSettings) -> OpenActionResult<()> {
        self.down(instance);
        Ok(())
    }

    async fn key_up(&self, instance: &Instance, _: &RuleSettings) -> OpenActionResult<()> {
        self.up(instance);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(info: &str) -> Vec<String> {
        [
            "baredeck-grafana",
            "-port",
            "1234",
            "-pluginUUID",
            "com.divmode.grafana",
            "-registerEvent",
            "registerPlugin",
            "-info",
            info,
        ]
        .map(str::to_owned)
        .to_vec()
    }

    /// `setAttention` goes only to BareDeck, which says so in `-info`;
    /// OpenDeck and Elgato's app would refuse an event they don't know.
    #[test]
    fn only_baredeck_is_sent_attention() {
        assert!(is_baredeck(&args(
            r#"{"application":{"platform":"mac","version":"BareDeck 0.7.0"},"devices":[]}"#
        )));
        assert!(!is_baredeck(&args(
            r#"{"application":{"platform":"mac","version":"2.5.0"},"devices":[]}"#
        )));
        assert!(!is_baredeck(&args("not json")));
        assert!(!is_baredeck(&args(r#"{"devices":[]}"#)));
        assert_eq!(
            attention("0.com.divmode.grafana.firing", Blink::On),
            json!({
                "event": "setAttention",
                "context": "0.com.divmode.grafana.firing",
                "payload": { "on": true }
            })
        );
    }
}
