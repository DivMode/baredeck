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
    face::{self, Kind, Reading, Readings, View},
    sample::{Memory, Pressure, System, Ticks},
};

const SECOND: Duration = Duration::from_secs(1);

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
    flipped: bool,
}

impl Key {
    fn showing(&self) -> Kind {
        match (self.configured, self.flipped) {
            (Kind::Overview(ram, View::System), true) => Kind::Overview(ram, View::Storage),
            (Kind::Overview(ram, View::Storage), true) => Kind::Overview(ram, View::System),
            (kind, _) => kind,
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
    fn disk_free(&mut self) -> Result<u64, String>;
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

    fn disk_free(&mut self) -> Result<u64, String> {
        System::disk_free()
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
                self.keys.insert(
                    context,
                    Key {
                        configured: kind,
                        flipped: false,
                    },
                );
            }
            Event::Settings { context, kind } => {
                if let Some(key) = self.keys.get_mut(&context) {
                    // A change of RAM format leaves the current view alone.
                    if let (Kind::Overview(_, old), Kind::Overview(_, new)) = (key.configured, kind)
                        && old != new
                    {
                        key.flipped = false;
                    }
                    key.configured = kind;
                }
            }
            Event::Press { context } => {
                if let Some(key) = self.keys.get_mut(&context)
                    && matches!(key.configured, Kind::Overview(..))
                {
                    key.flipped = !key.flipped;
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
        let (mut cpu, mut memory, mut storage) = (false, false, false);
        for key in self.keys.values() {
            match key.showing() {
                Kind::Cpu => cpu = true,
                Kind::Memory(_) => memory = true,
                Kind::Overview(_, View::System) => (cpu, memory) = (true, true),
                Kind::Storage | Kind::Overview(_, View::Storage) => storage = true,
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
            if tick || self.readings.swap_used == Reading::Waiting {
                self.readings.swap_used = self.read(S::swap_used);
                self.readings.disk_free = self.read(S::disk_free);
            }
        } else {
            self.readings.swap_used = Reading::Waiting;
            self.readings.disk_free = Reading::Waiting;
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
        for (context, key) in &self.keys {
            let svg = face::face(key.showing(), &self.readings);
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

    use tokio::sync::mpsc;

    use super::*;
    use crate::face::Ram;

    /// What the fake source gives, and how often it was asked.
    #[derive(Default)]
    struct Script {
        ticks: Option<Result<Ticks, String>>,
        memory: Option<Result<Memory, String>>,
        pressure: Option<Result<Pressure, String>>,
        swap: Option<Result<u64, String>>,
        disk: Option<Result<u64, String>>,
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

        fn disk_free(&mut self) -> Result<u64, String> {
            let mut script = self.0.lock().unwrap();
            script.reads += 1;
            script.disk.clone().unwrap()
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
        plugin.appear("all", Kind::Overview(Ram::Gb, View::System));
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
        let press = || Event::Press { context: context() };
        let system = Kind::Overview(Ram::Gb, View::System);
        let storage = Kind::Overview(Ram::Gb, View::Storage);
        {
            let mut script = plugin.source.0.lock().unwrap();
            script.swap = Some(Ok(GB / 2));
            script.disk = Some(Err("disk unavailable".to_owned()));
        }
        plugin.appear("fixed", Kind::Storage);
        plugin.appear("one", storage);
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
        plugin
            .events
            .send(Event::Press {
                context: "fixed".to_owned(),
            })
            .unwrap();
        plugin.events.send(press()).unwrap();
        assert_eq!(plugin.sent().await, [face("one", "CPU -- RAM 72/96 GB")]);
        plugin.source.set_ticks(20, 80);
        {
            let mut script = plugin.source.0.lock().unwrap();
            script.swap = Some(Err("swap unavailable".to_owned()));
            script.disk = Some(Ok(95_000_000_000));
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
                kind: Kind::Overview(Ram::Percent, View::Storage),
            })
            .unwrap();
        assert_eq!(plugin.sent().await, [face("one", "CPU 20% RAM ! 75%")]);
        plugin.events.send(press()).unwrap();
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
