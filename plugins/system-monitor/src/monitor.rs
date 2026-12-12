//! The plugin's one sampling loop. It holds every key on the deck and reads
//! what they show once a second: the CPU ticks only while a CPU or overview
//! key is on the deck, the memory only while a memory or overview key is.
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
    face::{self, Kind, Reading, Readings},
    sample::{Memory, System, Ticks},
};

const SECOND: Duration = Duration::from_secs(1);

/// What the actions tell the monitor.
#[derive(Debug)]
pub enum Event {
    Appear { context: String, kind: Kind },
    Disappear { context: String },
}

/// Where faces, as SVG images, go: the OpenAction host.
pub trait Host: Send + 'static {
    fn show(&mut self, context: &str, svg: &str) -> impl Future<Output = ()> + Send;
}

/// Where the figures come from: macOS (`System`).
pub trait Source: Send + 'static {
    fn ticks(&mut self) -> Result<Ticks, String>;
    fn memory(&mut self) -> Result<Memory, String>;
}

impl Source for System {
    fn ticks(&mut self) -> Result<Ticks, String> {
        System::ticks(self)
    }

    fn memory(&mut self) -> Result<Memory, String> {
        System::memory(self)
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
            () = tick(&mut ticker) => monitor.sample(),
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

struct Monitor<H, S> {
    host: H,
    source: S,
    keys: BTreeMap<String, Kind>,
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

    fn needs_cpu(&self) -> bool {
        self.keys.values().any(|kind| kind.needs_cpu())
    }

    fn needs_memory(&self) -> bool {
        self.keys.values().any(|kind| kind.needs_memory())
    }

    fn handle(&mut self, event: Event) {
        match event {
            Event::Appear { context, kind } => {
                self.keys.insert(context, kind);
                // A figure no key showed is read now, so the new key's face
                // is its figure at once, or CPU use's first reading to
                // compare the next with.
                if self.needs_cpu() && self.ticks.is_none() {
                    self.read_cpu();
                }
                if self.needs_memory() && self.readings.memory == Reading::Waiting {
                    self.read_memory();
                }
            }
            Event::Disappear { context } => {
                self.keys.remove(&context);
                self.shown.remove(&context);
                // A figure no key shows is forgotten, so it is never shown
                // stale, and CPU use is next measured from when a key
                // shows it again, not across the time none did.
                if !self.needs_cpu() {
                    self.ticks = None;
                    self.readings.cpu = Reading::Waiting;
                }
                if !self.needs_memory() {
                    self.readings.memory = Reading::Waiting;
                }
            }
        }
    }

    /// The figures the keys show, read again.
    fn sample(&mut self) {
        if self.needs_cpu() {
            self.read_cpu();
        }
        if self.needs_memory() {
            self.read_memory();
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

    fn read_memory(&mut self) {
        self.readings.memory = match self.source.memory() {
            Ok(memory) => Reading::Read(memory),
            Err(problem) => {
                self.tell(problem);
                Reading::Unavailable
            }
        };
    }

    fn tell(&mut self, problem: String) {
        if !self.told.contains(&problem) {
            eprintln!("{problem}");
            self.told.insert(problem);
        }
    }

    /// Each key's face, sent when it differs from the one it shows.
    async fn show(&mut self) {
        for (context, kind) in &self.keys {
            let svg = face::face(*kind, &self.readings);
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

    /// What the fake source gives, and how often it was asked.
    #[derive(Default)]
    struct Script {
        ticks: Option<Result<Ticks, String>>,
        memory: Option<Result<Memory, String>>,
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
        plugin.appear("all", Kind::Overview);
        assert_eq!(
            plugin.sent().await,
            [face("cpu", "CPU --"), face("all", "SYSTEM CPU -- RAM 50%")]
        );

        // A second on: 30 busy ticks of 100.
        plugin.source.set_ticks(130, 970);
        tokio::time::sleep(SECOND).await;
        assert_eq!(
            plugin.sent().await,
            [
                face("all", "SYSTEM CPU 30% RAM 50%"),
                face("cpu", "CPU 30%")
            ]
        );

        // A new key shows what is known at once.
        plugin.appear("ram", Kind::Memory);
        assert_eq!(plugin.sent().await, [face("ram", "MEMORY 8.0 GB of 16 GB")]);

        // Only what changed is sent again.
        plugin.source.set_ticks(160, 1_040);
        plugin.source.set_memory(12 * GB, 16 * GB);
        tokio::time::sleep(SECOND).await;
        assert_eq!(
            plugin.sent().await,
            [
                face("all", "SYSTEM CPU 30% RAM 75%"),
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
        plugin.appear("ram", Kind::Memory);
        assert_eq!(plugin.sent().await, [face("ram", "MEMORY 4.0 GB of 8 GB")]);
        // At once, then once a second.
        tokio::time::sleep(SECOND * 3).await;
        plugin.sent().await;
        assert_eq!(plugin.source.reads(), 4);

        let mut plugin = Plugin::start();
        plugin.source.set_ticks(0, 0);
        plugin.appear("cpu", Kind::Cpu);
        tokio::time::sleep(SECOND * 3).await;
        plugin.sent().await;
        assert_eq!(plugin.source.reads(), 4);
    }

    #[tokio::test(start_paused = true)]
    async fn a_figure_macos_refuses_says_so() {
        let mut plugin = Plugin::start();
        plugin.source.0.lock().unwrap().ticks = Some(Err("refused".to_owned()));
        plugin.source.0.lock().unwrap().memory = Some(Err("refused".to_owned()));
        plugin.appear("cpu", Kind::Cpu);
        plugin.appear("ram", Kind::Memory);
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
