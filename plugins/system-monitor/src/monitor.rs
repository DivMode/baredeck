//! The plugin's one sampling loop. It holds every key on the deck and reads
//! only what they currently show once a second.
//! A key that appears gets its face at once. With no keys there is no
//! timer: it waits for the next event.

use std::{
    collections::{BTreeMap, BTreeSet},
    future,
    time::Duration,
};

use tokio::{
    sync::mpsc::UnboundedReceiver,
    time::{Instant, Interval, MissedTickBehavior, interval_at},
};

use crate::{
    face::{self, Drives, Kind, OverviewPress, Reading, Readings, StoragePress, View},
    sample::{Memory, Pressure, System, Ticks},
    volume::Volume,
};

const SECOND: Duration = Duration::from_secs(1);
const ROTATION: Duration = Duration::from_secs(5);

/// What the actions tell the monitor.
#[derive(Debug)]
pub enum Event {
    Appear { context: String, kind: Kind },
    Settings { context: String, kind: Kind },
    Press { context: String },
    Disappear { context: String },
}

struct Key {
    configured: Kind,
    showing: Kind,
    page: usize,
    next_rotation: Instant,
}

impl Key {
    fn new(kind: Kind) -> Self {
        Self {
            configured: kind.clone(),
            showing: kind,
            page: 0,
            next_rotation: Instant::now() + ROTATION,
        }
    }

    fn settings(&mut self, kind: Kind) {
        if self.configured == kind {
            return;
        }
        let mut new = Self::new(kind);
        // Editing the RAM format or drives keeps an Overview press in effect.
        if let (
            Kind::Overview(_, old, _, press),
            Kind::Overview(_, shown, ..),
            Kind::Overview(_, view, _, new_press),
        ) = (&self.configured, &self.showing, &mut new.showing)
            && old == view
            && press == new_press
        {
            *view = *shown;
        }
        *self = new;
    }

    fn press(&mut self, readings: &Readings) {
        match &mut self.showing {
            Kind::Overview(_, view, _, OverviewPress::SwitchViews) => {
                *view = match view {
                    View::System => View::Storage,
                    View::Storage => View::System,
                };
                self.page = 0;
            }
            Kind::Storage(drives, controls) if controls.press == StoragePress::NextVolume => {
                self.page = drives.next_page(readings, self.page);
            }
            Kind::Storage(drives, controls) if controls.press == StoragePress::CycleViews => {
                *drives = match drives {
                    Drives::All => Drives::Local,
                    Drives::Local => Drives::Network,
                    Drives::Network => Drives::Startup,
                    Drives::Startup => match &self.configured {
                        Kind::Storage(chosen @ (Drives::One(_) | Drives::Selected(_)), _) => {
                            chosen.clone()
                        }
                        _ => Drives::All,
                    },
                    Drives::One(_) | Drives::Selected(_) => Drives::All,
                };
                self.page = 0;
            }
            _ => return,
        }
        self.next_rotation = Instant::now() + ROTATION;
    }

    fn rotate(&mut self, readings: &Readings, now: Instant) {
        let drives = match &self.showing {
            Kind::Storage(drives, controls) if controls.rotate => drives,
            Kind::Overview(_, View::Storage, drives, _) => drives,
            _ => return,
        };
        if now >= self.next_rotation {
            self.page = drives.next_page(readings, self.page);
            self.next_rotation += ROTATION;
            // After sleep, give the new page a full turn without catching up.
            if self.next_rotation <= now {
                self.next_rotation = now + ROTATION;
            }
        }
    }
}

/// Where faces, as SVG images, go: the OpenAction host.
pub trait Host: Send + 'static {
    fn show(&mut self, context: &str, svg: &str) -> impl Future<Output = ()> + Send;
}

/// Where the figures come from: macOS (`System`).
pub trait Source: Send + 'static {
    fn ticks(&mut self) -> Result<Ticks, String>;
    fn memory(&mut self) -> Result<Memory, String>;
    fn pressure(&mut self) -> Result<Pressure, String>;
    fn swap_used(&mut self) -> Result<u64, String>;
    fn volumes(&mut self) -> Result<Vec<Volume>, String>;
}

impl Source for System {
    fn ticks(&mut self) -> Result<Ticks, String> {
        System::ticks(self)
    }

    fn memory(&mut self) -> Result<Memory, String> {
        System::memory(self)
    }

    fn pressure(&mut self) -> Result<Pressure, String> {
        System::pressure()
    }

    fn swap_used(&mut self) -> Result<u64, String> {
        System::swap_used()
    }

    fn volumes(&mut self) -> Result<Vec<Volume>, String> {
        System::volumes()
    }
}

pub async fn run(mut events: UnboundedReceiver<Event>, host: impl Host, source: impl Source) {
    let mut monitor = Monitor::new(host, source);
    let mut ticker: Option<Interval> = None;
    loop {
        tokio::select! {
            event = events.recv() => match event {
                Some(event) => monitor.handle(event),
                None => break,
            },
            () = tick(&mut ticker) => monitor.refresh(Refresh::Tick),
        }
        if monitor.keys.is_empty() {
            ticker = None;
        } else if ticker.is_none() {
            let mut every = interval_at(Instant::now() + SECOND, SECOND);
            // After the Mac sleeps, one reading, not a burst.
            every.set_missed_tick_behavior(MissedTickBehavior::Delay);
            ticker = Some(every);
        }
        monitor.show().await;
    }
}

async fn tick(ticker: &mut Option<Interval>) {
    match ticker {
        Some(ticker) => {
            ticker.tick().await;
        }
        None => future::pending().await,
    }
}

enum Refresh {
    Tick,
    Visibility,
}

struct Monitor<H, S> {
    host: H,
    source: S,
    keys: BTreeMap<String, Key>,
    /// The ticks last read, which the next reading is compared with; kept
    /// only while a key shows the CPU.
    ticks: Option<Ticks>,
    readings: Readings,
    /// The face each key was last given.
    shown: BTreeMap<String, String>,
    /// The problems in the log, so each is told once.
    told: BTreeSet<String>,
}

impl<H: Host, S: Source> Monitor<H, S> {
    fn new(host: H, source: S) -> Self {
        Self {
            host,
            source,
            keys: BTreeMap::new(),
            ticks: None,
            readings: Readings::default(),
            shown: BTreeMap::new(),
            told: BTreeSet::new(),
        }
    }

    fn handle(&mut self, event: Event) {
        match event {
            Event::Appear { context, kind } => {
                self.shown.remove(&context);
                self.keys.insert(context, Key::new(kind));
            }
            Event::Settings { context, kind } => {
                if let Some(key) = self.keys.get_mut(&context) {
                    key.settings(kind);
                }
            }
            Event::Press { context } => {
                if let Some(key) = self.keys.get_mut(&context) {
                    key.press(&self.readings);
                }
            }
            Event::Disappear { context } => {
                self.keys.remove(&context);
                self.shown.remove(&context);
            }
        }
        self.refresh(Refresh::Visibility);
    }

    /// Read newly visible figures immediately and forget hidden ones,
    /// including the CPU baseline. A settings edit never restarts the clock.
    fn refresh(&mut self, reason: Refresh) {
        let tick = matches!(reason, Refresh::Tick);
        let (mut cpu, mut memory, mut storage, mut swap) = (false, false, false, false);
        for key in self.keys.values() {
            match &key.showing {
                Kind::Cpu => cpu = true,
                Kind::Memory(_) => memory = true,
                Kind::Overview(_, View::System, ..) => (cpu, memory) = (true, true),
                Kind::Storage(drives, _) | Kind::Overview(_, View::Storage, drives, _) => {
                    storage = true;
                    swap |= matches!(drives, Drives::Startup);
                }
            }
        }
        if cpu {
            if tick || (self.ticks.is_none() && self.readings.cpu == Reading::Waiting) {
                self.read_cpu();
            }
        } else {
            self.ticks = None;
            self.readings.cpu = Reading::Waiting;
        }
        if memory {
            if tick || self.readings.memory == Reading::Waiting {
                self.readings.memory = self.read(S::memory);
                self.readings.pressure = self.read(S::pressure);
            }
        } else {
            self.readings.memory = Reading::Waiting;
            self.readings.pressure = Reading::Waiting;
        }
        if storage {
            if tick || self.readings.volumes == Reading::Waiting {
                self.readings.volumes = self.read(S::volumes);
            }
        } else {
            self.readings.volumes = Reading::Waiting;
        }
        if swap {
            if tick || self.readings.swap_used == Reading::Waiting {
                self.readings.swap_used = self.read(S::swap_used);
            }
        } else {
            self.readings.swap_used = Reading::Waiting;
        }
    }

    /// The CPU ticks, and how busy the CPU was since they were last read.
    fn read_cpu(&mut self) {
        match self.source.ticks() {
            Ok(ticks) => match self.ticks.replace(ticks) {
                // No tick passed: the last figure stands.
                Some(earlier) => {
                    if let Some(busy) = ticks.busy_since(earlier) {
                        self.readings.cpu = Reading::Read(busy);
                    }
                }
                // The first reading, which the next is compared with.
                None => self.readings.cpu = Reading::Waiting,
            },
            Err(problem) => {
                self.tell(problem);
                self.ticks = None;
                self.readings.cpu = Reading::Unavailable;
            }
        }
    }

    fn read<T>(&mut self, sample: fn(&mut S) -> Result<T, String>) -> Reading<T> {
        match sample(&mut self.source) {
            Ok(value) => Reading::Read(value),
            Err(problem) => {
                self.tell(problem);
                Reading::Unavailable
            }
        }
    }

    fn tell(&mut self, problem: String) {
        if !self.told.contains(&problem) {
            eprintln!("{problem}");
            self.told.insert(problem);
        }
    }

    /// Each key's face, sent when it differs from the one it shows.
    async fn show(&mut self) {
        let now = Instant::now();
        for (context, key) in &mut self.keys {
            key.rotate(&self.readings, now);
            let svg = face::face(&key.showing, &self.readings, key.page);
            if self.shown.get(context) != Some(&svg) {
                self.host.show(context, &svg).await;
                self.shown.insert(context.clone(), svg);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    //! The loop on tokio's paused clock, with figures the test sets in
    //! place of macOS's: what the keys show, when, and that nothing is read
    //! once the keys have gone.

    use std::sync::{Arc, Mutex};

    use serde_json::json;
    use tokio::sync::mpsc;

    use super::*;
    use crate::{
        actions::{Overview, Shown, Storage},
        face::Ram,
        volume::Location,
    };

    /// What the fake source gives, and how often it was asked.
    #[derive(Default)]
    struct Script {
        ticks: Option<Result<Ticks, String>>,
        memory: Option<Result<Memory, String>>,
        pressure: Option<Result<Pressure, String>>,
        swap: Option<Result<u64, String>>,
        volumes: Option<Result<Vec<Volume>, String>>,
        reads: usize,
    }

    #[derive(Clone, Default)]
    struct Fake(Arc<Mutex<Script>>);

    impl Fake {
        fn set_ticks(&self, busy: u32, idle: u32) {
            self.0.lock().unwrap().ticks = Some(Ok(Ticks {
                user: busy,
                system: 0,
                idle,
                nice: 0,
            }));
        }

        fn set_memory(&self, used: u64, total: u64) {
            self.0.lock().unwrap().memory = Some(Ok(Memory { used, total }));
        }

        fn reads(&self) -> usize {
            self.0.lock().unwrap().reads
        }
    }

    impl Source for Fake {
        fn ticks(&mut self) -> Result<Ticks, String> {
            let mut script = self.0.lock().unwrap();
            script.reads += 1;
            script.ticks.clone().unwrap()
        }

        fn memory(&mut self) -> Result<Memory, String> {
            let mut script = self.0.lock().unwrap();
            script.reads += 1;
            script.memory.clone().unwrap()
        }

        fn pressure(&mut self) -> Result<Pressure, String> {
            let mut script = self.0.lock().unwrap();
            script.reads += 1;
            script.pressure.clone().unwrap_or(Ok(Pressure::Normal))
        }

        fn swap_used(&mut self) -> Result<u64, String> {
            let mut script = self.0.lock().unwrap();
            script.reads += 1;
            script.swap.clone().unwrap()
        }

        fn volumes(&mut self) -> Result<Vec<Volume>, String> {
            let mut script = self.0.lock().unwrap();
            script.reads += 1;
            script.volumes.clone().unwrap()
        }
    }

    /// Each face sent, as its key and its text read from the top
    /// (face::tests::read).
    struct Recorder(mpsc::UnboundedSender<(String, String)>);

    impl Host for Recorder {
        async fn show(&mut self, context: &str, svg: &str) {
            #[expect(
                clippy::let_underscore_must_use,
                reason = "the send fails only once the test has ended"
            )]
            let _ = self.0.send((context.to_owned(), face::tests::read(svg)));
        }
    }

    struct Plugin {
        events: mpsc::UnboundedSender<Event>,
        sent: mpsc::UnboundedReceiver<(String, String)>,
        source: Fake,
    }

    impl Plugin {
        fn start() -> Self {
            let source = Fake::default();
            let (events, received) = mpsc::unbounded_channel();
            let (recorder, sent) = mpsc::unbounded_channel();
            tokio::spawn(run(received, Recorder(recorder), source.clone()));
            Self {
                events,
                sent,
                source,
            }
        }

        fn appear(&self, context: &str, kind: Kind) {
            let context = context.to_owned();
            self.events.send(Event::Appear { context, kind }).unwrap();
        }

        fn disappear(&self, context: &str) {
            let context = context.to_owned();
            self.events.send(Event::Disappear { context }).unwrap();
        }

        fn press(&self, context: &str) {
            self.events
                .send(Event::Press {
                    context: context.into(),
                })
                .unwrap();
        }

        /// Every face sent once the loop has caught up.
        async fn sent(&mut self) -> Vec<(String, String)> {
            // The paused clock advances only after all ready work runs.
            tokio::time::sleep(Duration::from_millis(1)).await;
            let mut sent = Vec::new();
            while let Ok(face) = self.sent.try_recv() {
                sent.push(face);
            }
            sent
        }
    }

    fn face(context: &str, text: &str) -> (String, String) {
        (context.to_owned(), text.to_owned())
    }

    const GB: u64 = 1 << 30;

    #[tokio::test(start_paused = true)]
    async fn keys_show_their_figures_each_second_while_on_the_deck() {
        let mut plugin = Plugin::start();
        plugin.source.set_ticks(100, 900);
        plugin.source.set_memory(8 * GB, 16 * GB);

        // CPU use needs a second reading; memory is shown at once.
        plugin.appear("cpu", Kind::Cpu);
        plugin.appear("all", Overview::kind(&json!({})));
        assert_eq!(
            plugin.sent().await,
            [face("cpu", "CPU --"), face("all", "CPU -- RAM 8/16 GB")]
        );

        // A second on: 30 busy ticks of 100.
        plugin.source.set_ticks(130, 970);
        tokio::time::sleep(SECOND).await;
        assert_eq!(
            plugin.sent().await,
            [face("all", "CPU 30% RAM 8/16 GB"), face("cpu", "CPU 30%")]
        );

        // A new key shows what is known at once.
        plugin.appear("ram", Kind::Memory(Ram::Gb));
        assert_eq!(plugin.sent().await, [face("ram", "MEMORY 8.0 GB of 16 GB")]);

        // Only what changed is sent again.
        plugin.source.set_ticks(160, 1_040);
        plugin.source.set_memory(12 * GB, 16 * GB);
        tokio::time::sleep(SECOND).await;
        assert_eq!(
            plugin.sent().await,
            [
                face("all", "CPU 30% RAM 12/16 GB"),
                face("ram", "MEMORY 12.0 GB of 16 GB"),
            ]
        );

        // Gone from the deck: nothing is read, however long it waits.
        plugin.disappear("cpu");
        plugin.disappear("all");
        plugin.disappear("ram");
        let reads = plugin.source.reads();
        tokio::time::sleep(SECOND * 600).await;
        assert_eq!(plugin.sent().await, []);
        assert_eq!(plugin.source.reads(), reads);

        // Back on the deck, CPU use is measured afresh, not across the
        // time no key showed it.
        plugin.source.set_ticks(10_000, 50_000);
        plugin.appear("cpu", Kind::Cpu);
        assert_eq!(plugin.sent().await, [face("cpu", "CPU --")]);
        plugin.source.set_ticks(10_090, 50_010);
        tokio::time::sleep(SECOND).await;
        assert_eq!(plugin.sent().await, [face("cpu", "CPU 90%")]);
    }

    /// A memory key alone never asks for the CPU ticks, nor a CPU key for
    /// the memory.
    #[tokio::test(start_paused = true)]
    async fn only_the_figures_shown_are_read() {
        let mut plugin = Plugin::start();
        plugin.source.set_memory(4 * GB, 8 * GB);
        // The fake panics if asked for ticks it was not given, and the
        // count stops short.
        plugin.appear("ram", Kind::Memory(Ram::Gb));
        assert_eq!(plugin.sent().await, [face("ram", "MEMORY 4.0 GB of 8 GB")]);
        // RAM and pressure at once, then once a second.
        tokio::time::sleep(SECOND * 3).await;
        plugin.sent().await;
        assert_eq!(plugin.source.reads(), 8);

        let mut plugin = Plugin::start();
        plugin.source.set_ticks(0, 0);
        plugin.appear("cpu", Kind::Cpu);
        tokio::time::sleep(SECOND * 3).await;
        plugin.sent().await;
        assert_eq!(plugin.source.reads(), 4);
    }

    #[tokio::test(start_paused = true)]
    async fn a_press_switches_only_its_key_and_hidden_counters_stop() {
        let mut plugin = Plugin::start();
        let context = || "one".to_owned();
        let system = Overview::kind(&json!({"drives":"startup"}));
        let storage = Overview::kind(&json!({"view":"storage","drives":"startup"}));
        {
            let mut script = plugin.source.0.lock().unwrap();
            script.swap = Some(Ok(GB / 2));
            script.volumes = Some(Err("disk unavailable".to_owned()));
        }
        plugin.appear("fixed", Storage::kind(&json!({"drives":"startup"})));
        plugin.appear("one", storage.clone());
        plugin.appear("two", storage);
        assert_eq!(
            plugin.sent().await,
            [
                face("fixed", "SWAP USED 512 MB DISK FREE --"),
                face("one", "SWAP USED 512 MB DISK FREE --"),
                face("two", "SWAP USED 512 MB DISK FREE --"),
            ]
        );
        assert_eq!(plugin.source.reads(), 2);
        plugin.source.set_ticks(0, 0);
        plugin.source.set_memory(72 * GB, 96 * GB);
        plugin.press("one");
        assert_eq!(plugin.sent().await, [face("one", "CPU -- RAM 72/96 GB")]);
        plugin.source.set_ticks(20, 80);
        {
            let mut script = plugin.source.0.lock().unwrap();
            script.swap = Some(Err("swap unavailable".to_owned()));
            script.volumes = Some(Ok(vec![Volume {
                location: Location::Startup,
                mount: "/System/Volumes/Data".into(),
                free: Some(95_000_000_000),
            }]));
            script.pressure = Some(Ok(Pressure::Warning));
        }
        tokio::time::sleep(SECOND).await;
        assert_eq!(
            plugin.sent().await,
            [
                face("fixed", "SWAP USED -- DISK FREE 95.0 GB"),
                face("one", "CPU 20% RAM ! 72/96 GB"),
                face("two", "SWAP USED -- DISK FREE 95.0 GB"),
            ]
        );
        // Live RAM edits preserve both the temporary view and CPU baseline.
        plugin
            .events
            .send(Event::Settings {
                context: context(),
                kind: Overview::kind(&json!({"view":"storage","drives":"startup","ram":"percent"})),
            })
            .unwrap();
        assert_eq!(plugin.sent().await, [face("one", "CPU 20% RAM ! 75%")]);
        plugin.press("one");
        assert_eq!(
            plugin.sent().await,
            [face("one", "SWAP USED -- DISK FREE 95.0 GB")]
        );
        let before = plugin.source.reads();
        tokio::time::sleep(SECOND).await;
        assert!(plugin.sent().await.is_empty());
        assert_eq!(plugin.source.reads() - before, 2);
        // Switching the configured view reads fresh figures, even on a
        // key that was already visible. A failed pressure read leaves RAM.
        plugin.source.set_ticks(900, 900);
        plugin.source.set_memory(48 * GB, 96 * GB);
        plugin.source.0.lock().unwrap().pressure = Some(Err("no pressure".to_owned()));
        plugin
            .events
            .send(Event::Settings {
                context: context(),
                kind: system,
            })
            .unwrap();
        assert_eq!(plugin.sent().await, [face("one", "CPU -- RAM 48/96 GB")]);
        plugin.source.set_ticks(960, 940);
        tokio::time::sleep(SECOND).await;
        assert_eq!(plugin.sent().await, [face("one", "CPU 60% RAM 48/96 GB")]);
    }

    #[tokio::test(start_paused = true)]
    async fn storage_shares_one_sample_and_cycles_without_changing_other_keys() {
        let mut plugin = Plugin::start();
        let startup = Volume {
            location: Location::Startup,
            mount: "/System/Volumes/Data".into(),
            free: Some(95_000_000_000),
        };
        let shared = Volume {
            location: Location::Network,
            mount: "/Volumes/Team".into(),
            free: Some(1_200_000_000_000),
        };
        {
            let mut script = plugin.source.0.lock().unwrap();
            script.volumes = Some(Ok(vec![startup.clone(), shared]));
            script.swap = Some(Ok(0));
        }
        plugin.appear(
            "drives",
            Storage::kind(&json!({"press":"cycle", "drives":"selected", "volume":"Team"})),
        );
        plugin.appear(
            "pin",
            Overview::kind(&json!({"view":"storage","drives":"one","volume":"Team"})),
        );
        assert_eq!(
            plugin.sent().await,
            [
                face("drives", "FREE Team 1.2 TB"),
                face("pin", "FREE Team 1.2 TB"),
            ]
        );
        for expected in [
            "FREE 1/2 Mac 95 GB",
            "LOCAL Mac 95 GB",
            "NET Team 1.2 TB",
            "SWAP USED 0.0 GB DISK FREE 95.0 GB",
            "FREE Team 1.2 TB",
        ] {
            plugin.press("drives");
            assert_eq!(plugin.sent().await, [face("drives", expected)]);
        }
        assert_eq!(plugin.source.reads(), 2); // one inventory, one swap
        plugin
            .events
            .send(Event::Settings {
                context: "drives".into(),
                kind: Storage::kind(&json!({"drives":"one", "volume":"/Volumes/Team"})),
            })
            .unwrap();
        plugin.press("drives");
        assert!(plugin.sent().await.is_empty());
        plugin.source.0.lock().unwrap().volumes = Some(Ok(vec![startup]));
        tokio::time::sleep(SECOND).await;
        assert_eq!(
            plugin.sent().await,
            [
                face("drives", "FREE unavailable"),
                face("pin", "FREE unavailable"),
            ]
        );
        assert_eq!(plugin.source.reads(), 3);
    }

    #[tokio::test(start_paused = true)]
    async fn storage_waits_for_a_press_and_wraps_within_the_selection() {
        let mut plugin = Plugin::start();
        plugin.source.0.lock().unwrap().volumes = Some(Ok([
            (Location::Startup, "/System/Volumes/Data"),
            (Location::Local, "/Volumes/Other"),
            (Location::Local, "/Volumes/Work"),
            (Location::Network, "/mnt/Team"),
        ]
        .map(|(location, mount)| Volume {
            location,
            mount: mount.into(),
            free: Some(0),
        })
        .into()));
        plugin.appear("all", Storage::kind(&json!({})));
        plugin.appear(
            "pick",
            Storage::kind(&json!({
                "drives": "selected", "volume": "/, Work, /mnt/Team, Work, Missing, "
            })),
        );
        assert_eq!(
            plugin.sent().await,
            [
                face("all", "FREE 1/4 Mac 0 B"),
                face("pick", "FREE 1/3 Mac 0 B"),
            ]
        );
        tokio::time::sleep(SECOND * 10).await;
        assert!(plugin.sent().await.is_empty());
        for expected in ["FREE 2/3 Work 0 B", "FREE 3/3 Team 0 B", "FREE 1/3 Mac 0 B"] {
            plugin.press("pick");
            assert_eq!(plugin.sent().await, [face("pick", expected)]);
        }
        plugin.press("all");
        assert_eq!(plugin.sent().await, [face("all", "FREE 2/4 Other 0 B")]);
        plugin
            .events
            .send(Event::Settings {
                context: "pick".into(),
                kind: Storage::kind(&json!({"drives":"local", "press":"none"})),
            })
            .unwrap();
        assert_eq!(plugin.sent().await, [face("pick", "LOCAL 1/3 Mac 0 B")]);
        plugin.press("pick");
        assert!(plugin.sent().await.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_comma_in_one_name_is_literal_and_missing_selections_stay_unavailable() {
        let mut plugin = Plugin::start();
        plugin.source.0.lock().unwrap().volumes =
            Some(Ok(["/Volumes/Work, East", "/Volumes/Work", "/mnt/Team"]
                .map(|mount| Volume {
                    location: Location::Local,
                    mount: mount.into(),
                    free: Some(0),
                })
                .into()));
        plugin.appear(
            "one",
            Storage::kind(&json!({"drives":"one","volume":"Work, East"})),
        );
        assert_eq!(plugin.sent().await, [face("one", "FREE WorkEast 0 B")]);
        for value in ["", ", ,", "Missing, Team"] {
            plugin.appear(
                "pick",
                Storage::kind(&json!({"drives":"selected","volume":value})),
            );
            assert_eq!(plugin.sent().await, [face("pick", "FREE unavailable")]);
            plugin.press("pick");
            assert!(plugin.sent().await.is_empty());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn next_advances_the_current_page_and_restarts_only_its_own_rotation() {
        let mut plugin = Plugin::start();
        plugin.source.0.lock().unwrap().volumes =
            Some(Ok(["/Volumes/A", "/Volumes/B", "/Volumes/C"]
                .map(|mount| Volume {
                    location: Location::Local,
                    mount: mount.into(),
                    free: Some(0),
                })
                .into()));
        plugin.appear(
            "overview",
            Overview::kind(&json!({
                "view":"storage", "drives":"selected", "volume":"A, C", "press":"none"
            })),
        );
        plugin.appear("storage", Storage::kind(&json!({"rotate":true})));
        assert_eq!(
            plugin.sent().await,
            [
                face("overview", "FREE 1/2 A 0 B"),
                face("storage", "FREE 1/3 A 0 B")
            ]
        );
        tokio::time::sleep(SECOND * 9).await;
        assert_eq!(
            plugin.sent().await,
            [
                face("overview", "FREE 2/2 C 0 B"),
                face("storage", "FREE 2/3 B 0 B")
            ]
        );
        plugin.press("overview");
        plugin.press("storage");
        assert_eq!(plugin.sent().await, [face("storage", "FREE 3/3 C 0 B")]);
        // At ten seconds only Overview is due. Its disabled press did not reset it.
        tokio::time::sleep(SECOND * 4).await;
        assert_eq!(plugin.sent().await, [face("overview", "FREE 1/2 A 0 B")]);
        tokio::time::sleep(SECOND * 2).await;
        assert_eq!(
            plugin.sent().await,
            [
                face("overview", "FREE 2/2 C 0 B"),
                face("storage", "FREE 1/3 A 0 B")
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn every_volume_gets_a_turn_even_when_space_never_changes() {
        let mut plugin = Plugin::start();
        plugin.source.0.lock().unwrap().volumes = Some(Ok((1..=6)
            .map(|i| Volume {
                location: Location::Network,
                mount: format!("/Volumes/Vol{i}").into(),
                free: Some(0),
            })
            .collect()));
        plugin.appear("all", Storage::kind(&json!({"rotate":true})));
        let first = face("all", "FREE 1/6 Vol1 0 B");
        assert_eq!(plugin.sent().await, std::slice::from_ref(&first));
        for i in 2..=6 {
            tokio::time::sleep(SECOND * 5).await;
            assert_eq!(
                plugin.sent().await,
                [face("all", &format!("FREE {i}/6 Vol{i} 0 B"))]
            );
        }
        tokio::time::sleep(SECOND * 5).await;
        assert_eq!(plugin.sent().await, [first]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_figure_macos_refuses_says_so() {
        let mut plugin = Plugin::start();
        plugin.source.0.lock().unwrap().ticks = Some(Err("refused".to_owned()));
        plugin.source.0.lock().unwrap().memory = Some(Err("refused".to_owned()));
        plugin.appear("cpu", Kind::Cpu);
        plugin.appear("ram", Kind::Memory(Ram::Gb));
        assert_eq!(
            plugin.sent().await,
            [
                face("cpu", "CPU -- unavailable"),
                face("ram", "MEMORY -- unavailable"),
            ]
        );
        // Back again the next second: CPU use from the reading after.
        plugin.source.set_ticks(0, 0);
        plugin.source.set_memory(GB, 2 * GB);
        tokio::time::sleep(SECOND).await;
        assert_eq!(
            plugin.sent().await,
            [face("cpu", "CPU --"), face("ram", "MEMORY 1.0 GB of 2 GB")]
        );
        plugin.source.set_ticks(50, 50);
        tokio::time::sleep(SECOND).await;
        assert_eq!(plugin.sent().await, [face("cpu", "CPU 50%")]);
    }
}
