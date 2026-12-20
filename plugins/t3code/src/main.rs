//! `com.divmode.t3code`: T3 Code's keys as an OpenAction plugin for
//! BareDeck, drawn as BareDeck's core draws them today: the monitoring keys
//! (counts, unseen, most urgent, overview and usage limits) and the control
//! keys (new thread, model, effort, send and build or plan). It connects to
//! T3 Code only while one of its keys is on the deck.

mod config;
mod controls;
mod keys;
mod protocol;
mod render;
mod state;
mod t3;
#[cfg(test)]
mod testing;
mod token;

use std::{
    marker::PhantomData,
    process::{Command, ExitCode, Stdio},
};

use base64::{Engine, engine::general_purpose::STANDARD};
use openaction::{
    Action, Instance, OpenActionResult, async_trait,
    global_events::{DidReceiveGlobalSettingsEvent, GlobalEventHandler, set_global_event_handler},
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Map, Value, json};
use tokio::sync::mpsc::UnboundedSender;

use keys::{Event, Places};
use state::{Count, Key, Provider, ResetDisplay, SendTemplate};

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
    // Without waiting on a link being opened, which would keep the plugin
    // from exiting.
    runtime.shutdown_background();
    code
}

async fn serve() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    let host = OpenAction {
        baredeck: is_baredeck(&args),
    };
    let places = Places {
        t3: token::t3_command(),
        runtime_file: token::server_runtime_file(),
    };
    let (events, received) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(keys::run(received, host, places, protocol::Stamp::now));
    openaction::register_action(Keyed::<CountSettings>::new(&events)).await;
    openaction::register_action(Keyed::<UnseenSettings>::new(&events)).await;
    openaction::register_action(Keyed::<UrgentSettings>::new(&events)).await;
    openaction::register_action(Keyed::<OverviewSettings>::new(&events)).await;
    openaction::register_action(Keyed::<WeeklySettings>::new(&events)).await;
    openaction::register_action(Keyed::<NewSettings>::new(&events)).await;
    openaction::register_action(Keyed::<ModelSettings>::new(&events)).await;
    openaction::register_action(Keyed::<EffortSettings>::new(&events)).await;
    openaction::register_action(Keyed::<SendSettings>::new(&events)).await;
    openaction::register_action(Keyed::<PlanSettings>::new(&events)).await;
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

/// A PNG as `setImage` and `setAttention` take it.
fn data_url(png: &[u8]) -> String {
    format!("data:image/png;base64,{}", STANDARD.encode(png))
}

/// BareDeck's `setAttention` (ADR 0006 decision 6), with the blink's second
/// image while on.
fn attention(context: &str, flash: Option<&[u8]>) -> Value {
    let payload = match flash {
        Some(png) => json!({ "on": true, "image": data_url(png) }),
        None => json!({ "on": false }),
    };
    json!({ "event": "setAttention", "context": context, "payload": payload })
}

/// The OpenAction host the plugin was started by.
struct OpenAction {
    baredeck: bool,
}

impl keys::Host for OpenAction {
    async fn image(&mut self, context: &str, png: &[u8]) {
        if let Some(instance) = openaction::get_instance(context.to_owned()).await
            && let Err(error) = instance.set_image(Some(data_url(png)), None).await
        {
            eprintln!("Could not set a key's image: {error}");
        }
    }

    async fn attention(&mut self, context: &str, flash: Option<&[u8]>) {
        if self.baredeck
            && let Err(error) = openaction::send_arbitrary_json(attention(context, flash)).await
        {
            eprintln!("Could not make a key blink: {error}");
        }
    }

    async fn keep(&mut self, settings: Value) {
        if let Err(error) = openaction::set_global_settings(settings).await {
            eprintln!("Could not keep the issued token's hash: {error}");
        }
    }

    /// Opens `url` with the system's handler for it, off the plugin's loop.
    /// The host's `openUrl` opens only http and https.
    async fn open(&mut self, url: &str) {
        let url = url.to_owned();
        tokio::task::spawn_blocking(move || {
            let result = open_command(&url)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
            if !result.is_ok_and(|status| status.success()) {
                eprintln!("Could not open {url}.");
            }
        });
    }
}

/// The system's handler for a link: T3 Code registers itself for t3code:.
fn open_command(url: &str) -> Command {
    #[cfg(target_os = "macos")]
    let mut command = Command::new("/usr/bin/open");
    #[cfg(windows)]
    let mut command = {
        use std::os::windows::process::CommandExt;
        let mut command = Command::new("rundll32.exe");
        command
            .arg("url.dll,FileProtocolHandler")
            .creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        command
    };
    #[cfg(not(any(target_os = "macos", windows)))]
    let mut command = Command::new("xdg-open");
    command.arg(url);
    command
}

fn tell(events: &UnboundedSender<Event>, event: Event) {
    #[expect(
        clippy::let_underscore_must_use,
        reason = "the send fails only once the plugin's loop has stopped, as the plugin exits"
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

/// An action's settings, which say which key it is.
trait Settings: Default + Serialize + DeserializeOwned + Send + Sync + 'static {
    const UUID: &'static str;
    fn key(&self) -> Key;
}

/// `com.divmode.t3code.count`: `state` is what it counts.
#[derive(Default, Deserialize, Serialize)]
struct CountSettings {
    #[serde(default)]
    state: Count,
}

impl Settings for CountSettings {
    const UUID: &'static str = "com.divmode.t3code.count";
    fn key(&self) -> Key {
        Key::Count(self.state)
    }
}

#[derive(Default, Deserialize, Serialize)]
struct UnseenSettings {}

impl Settings for UnseenSettings {
    const UUID: &'static str = "com.divmode.t3code.unseen";
    fn key(&self) -> Key {
        Key::Unseen
    }
}

#[derive(Default, Deserialize, Serialize)]
struct UrgentSettings {}

impl Settings for UrgentSettings {
    const UUID: &'static str = "com.divmode.t3code.urgent";
    fn key(&self) -> Key {
        Key::MostUrgent
    }
}

#[derive(Default, Deserialize, Serialize)]
struct OverviewSettings {}

impl Settings for OverviewSettings {
    const UUID: &'static str = "com.divmode.t3code.overview";
    fn key(&self) -> Key {
        Key::Overview
    }
}

/// `com.divmode.t3code.weekly`: whose limits and which resets this key shows.
#[derive(Default, Deserialize, Serialize)]
struct WeeklySettings(Value);

impl Settings for WeeklySettings {
    const UUID: &'static str = "com.divmode.t3code.weekly";
    fn key(&self) -> Key {
        // OpenAction defaults the entire key on a decode error. Read each
        // choice separately so a bad display value cannot change providers.
        let provider = Provider::deserialize(&self.0["provider"]).unwrap_or_default();
        Key::WeeklyLimit(provider, ResetDisplay::from_settings(&self.0))
    }
}

#[derive(Default, Deserialize, Serialize)]
struct NewSettings {}

impl Settings for NewSettings {
    const UUID: &'static str = "com.divmode.t3code.new";
    fn key(&self) -> Key {
        Key::New
    }
}

#[derive(Default, Deserialize, Serialize)]
struct ModelSettings {}

impl Settings for ModelSettings {
    const UUID: &'static str = "com.divmode.t3code.model";
    fn key(&self) -> Key {
        Key::Model
    }
}

#[derive(Default, Deserialize, Serialize)]
struct EffortSettings {}

impl Settings for EffortSettings {
    const UUID: &'static str = "com.divmode.t3code.effort";
    fn key(&self) -> Key {
        Key::Effort
    }
}

/// `com.divmode.t3code.send`: `template` is what it sends.
#[derive(Default, Deserialize, Serialize)]
struct SendSettings {
    #[serde(default)]
    template: SendTemplate,
}

impl Settings for SendSettings {
    const UUID: &'static str = "com.divmode.t3code.send";
    fn key(&self) -> Key {
        Key::Send(self.template)
    }
}

#[derive(Default, Deserialize, Serialize)]
struct PlanSettings {}

impl Settings for PlanSettings {
    const UUID: &'static str = "com.divmode.t3code.plan";
    fn key(&self) -> Key {
        Key::Plan
    }
}

/// One of the plugin's actions: its keys' events, by context.
struct Keyed<S> {
    events: UnboundedSender<Event>,
    settings: PhantomData<fn() -> S>,
}

impl<S> Keyed<S> {
    fn new(events: &UnboundedSender<Event>) -> Self {
        Self {
            events: events.clone(),
            settings: PhantomData,
        }
    }

    fn context(instance: &Instance) -> String {
        instance.instance_id.clone()
    }
}

#[async_trait]
impl<S: Settings> Action for Keyed<S> {
    const UUID: &'static str = S::UUID;
    type Settings = S;

    async fn will_appear(&self, instance: &Instance, settings: &S) -> OpenActionResult<()> {
        let context = Self::context(instance);
        tell(
            &self.events,
            Event::Appear {
                context,
                key: settings.key(),
            },
        );
        Ok(())
    }

    async fn did_receive_settings(
        &self,
        instance: &Instance,
        settings: &S,
    ) -> OpenActionResult<()> {
        self.will_appear(instance, settings).await
    }

    async fn will_disappear(&self, instance: &Instance, _: &S) -> OpenActionResult<()> {
        let context = Self::context(instance);
        tell(&self.events, Event::Disappear { context });
        Ok(())
    }

    async fn key_down(&self, instance: &Instance, _: &S) -> OpenActionResult<()> {
        let context = Self::context(instance);
        tell(&self.events, Event::Down { context });
        Ok(())
    }

    async fn key_up(&self, instance: &Instance, _: &S) -> OpenActionResult<()> {
        let context = Self::context(instance);
        tell(&self.events, Event::Up { context });
        Ok(())
    }
}
