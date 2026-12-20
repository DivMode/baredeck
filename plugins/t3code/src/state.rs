//! What the keys show, from T3 Code's shell and server config, as BareDeck's
//! core works it out (`src/state.rs`, `View`, `Face` and
//! `control_candidates`).

use std::{
    cmp::Reverse,
    collections::{BTreeMap, HashMap, HashSet},
    time::Duration,
};

use serde::{Deserialize, Serialize};

use crate::{
    controls::{Control, ControlFace, ControlView, ReviewFace},
    protocol::{
        AccountIdentity, Capabilities, Limits, ProviderStatus, ServerConfig, Stamp, Status, Thread,
        TimeOfDay, Window,
    },
};

/// What a count key counts (the core's `config::Count`).
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "lowercase")]
pub enum Count {
    #[default]
    Working,
    Needs,
    Plan,
    Failed,
}

/// Whose limits a key shows (the core's `config::Provider`). Antigravity's
/// key shows its Gemini models' windows.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "camelCase")]
pub enum Provider {
    #[default]
    Codex,
    ClaudeAgent,
    Antigravity,
}

/// What a send key sends (the core's `config::SendTemplate`).
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "lowercase")]
pub enum SendTemplate {
    #[default]
    Continue,
}

/// One of the plugin's keys: an action, with its settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Key {
    Count(Count),
    Unseen,
    MostUrgent,
    Overview,
    WeeklyLimit(Provider, ResetDisplay),
    New,
    Model,
    Effort,
    Send(SendTemplate),
    Plan,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Attention {
    Approval,
    Question,
    Failed,
    Done,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub id: String,
    pub title: String,
    pub state: Attention,
    pub waiting: bool,
}

/// A pooled window keeps the reset instant shared by all the keys.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reading {
    pub left: u8,
    pub reset: Option<Stamp>,
    pub stale: bool,
}

/// A face compares only what the key actually displays.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct WindowFace {
    pub left: u8,
    pub reset_date: Option<String>,
    pub reset_time: Option<String>,
    pub stale: bool,
}

/// The windows the provider actually reports.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Windows<T = Reading> {
    pub five_hour: Option<T>,
    pub weekly: Option<T>,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Visibility {
    AtZero,
    ResetDay,
    Always,
    Never,
}

impl Visibility {
    fn qualifies(self, window: &Reading) -> bool {
        match self {
            Self::AtZero | Self::ResetDay => !window.stale && window.left == 0,
            Self::Always => true,
            Self::Never => false,
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
enum Clock {
    #[serde(rename = "countdown")]
    Countdown,
    #[serde(rename = "24h")]
    Hour24,
    #[serde(rename = "12h")]
    Hour12,
}

impl Clock {
    fn format(self, reset: Stamp, now: Stamp, wake: &mut Option<Stamp>) -> Option<String> {
        match self {
            Self::Countdown => {
                let remaining = now.until(reset);
                // Round up to the next whole second so zero is never early.
                let seconds = remaining.as_secs() + u64::from(remaining.subsec_millis() != 0);
                let (text, step) = match seconds {
                    86400.. => (
                        format!("{}d {}h", seconds / 86400, seconds / 3600 % 24),
                        3600,
                    ),
                    3600.. => (format!("{}h {:02}m", seconds / 3600, seconds / 60 % 60), 60),
                    _ => (format!("{}m {:02}s", seconds / 60, seconds % 60), 1),
                };
                if seconds > 0 {
                    // The text changes one second below this unit boundary,
                    // including the switches to minutes and then seconds.
                    let next = Duration::from_secs(seconds / step * step - 1);
                    let at = now.after(remaining - next);
                    *wake = (*wake).into_iter().chain([at]).min();
                }
                Some(text)
            }
            Self::Hour24 => {
                let TimeOfDay {
                    hour,
                    minute,
                    second,
                } = reset.time_of_day()?;
                Some(format!("{hour:02}:{minute:02}:{second:02}"))
            }
            Self::Hour12 => {
                let TimeOfDay {
                    hour,
                    minute,
                    second,
                } = reset.time_of_day()?;
                let period = if hour < 12 { "AM" } else { "PM" };
                let hour = (hour + 11) % 12 + 1;
                Some(format!("{hour}:{minute:02}:{second:02} {period}"))
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ResetDisplay {
    five_hour_time: Visibility,
    weekly_time: Visibility,
    weekly_date: Visibility,
    clock: Clock,
}

impl Default for ResetDisplay {
    fn default() -> Self {
        Self {
            five_hour_time: Visibility::AtZero,
            weekly_time: Visibility::ResetDay,
            weekly_date: Visibility::Always,
            clock: Clock::Countdown,
        }
    }
}

impl ResetDisplay {
    pub fn from_settings(settings: &serde_json::Value) -> Self {
        let defaults = Self::default();
        Self {
            five_hour_time: Visibility::deserialize(&settings["five_hour_time"])
                .unwrap_or(defaults.five_hour_time),
            weekly_time: Visibility::deserialize(&settings["weekly_time"])
                .unwrap_or(defaults.weekly_time),
            weekly_date: Visibility::deserialize(&settings["weekly_date"])
                .ok()
                .filter(|choice| *choice != Visibility::ResetDay)
                .unwrap_or(defaults.weekly_date),
            clock: Clock::deserialize(&settings["clock"]).unwrap_or(defaults.clock),
        }
    }

    fn for_key(
        self,
        windows: &Windows,
        now: Stamp,
        wake: &mut Option<Stamp>,
    ) -> Windows<WindowFace> {
        let mut show = |window: &Reading, time: Visibility, date: Visibility| WindowFace {
            left: window.left,
            stale: window.stale,
            reset_date: window
                .reset
                .filter(|_| date.qualifies(window))
                .and_then(Stamp::month_day),
            reset_time: window
                .reset
                .filter(|_| time.qualifies(window))
                .and_then(|reset| {
                    if time == Visibility::ResetDay {
                        let start = reset.reset_day_from(now)?;
                        if start > now {
                            *wake = (*wake).into_iter().chain([start]).min();
                            return None;
                        }
                    }
                    self.clock.format(reset, now, wake)
                }),
        };
        Windows {
            five_hour: windows
                .five_hour
                .as_ref()
                .map(|w| show(w, self.five_hour_time, Visibility::Never)),
            weekly: windows
                .weekly
                .as_ref()
                .map(|w| show(w, self.weekly_time, self.weekly_date)),
        }
    }
}

/// Why a limits key cannot show a usable figure, apart from the figure
/// merely being old. The variants are in the order the key reports them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Trouble {
    SignedOut,
    /// The provider is signed in, but T3 Code does not share its limits.
    NotShared,
    Error,
    Down,
    NoAccess,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct View {
    pub environment_id: String,
    pub working: usize,
    /// Threads T3 Code's sidebar shows as "Waiting": held by background work.
    pub waiting: usize,
    pub needs: usize,
    pub plan: usize,
    pub failed: usize,
    pub done_unseen: usize,
    pub unread: usize,
    pub newest_unread: Option<Target>,
    pub most_urgent: Option<Target>,
    pub codex: Option<Windows>,
    pub claude: Option<Windows>,
    pub gemini: Option<Windows>,
    /// The first fresh pool that will go stale because a member resets.
    pub next_reset: Option<Stamp>,
    pub codex_trouble: Option<Trouble>,
    pub claude_trouble: Option<Trouble>,
    pub gemini_trouble: Option<Trouble>,
    /// What the control keys show, while one is on the deck.
    pub controls: Option<ControlView>,
}

impl View {
    pub fn derive(
        threads: &BTreeMap<String, Thread>,
        config: Option<&ServerConfig>,
        now: Stamp,
    ) -> (Self, Option<Stamp>) {
        let mut view = Self::default();
        let mut wake = None;
        if let Some(config) = config {
            view.environment_id
                .clone_from(&config.environment.environment_id);
            for (driver, reading, trouble) in [
                ("codex", &mut view.codex, &mut view.codex_trouble),
                ("claudeAgent", &mut view.claude, &mut view.claude_trouble),
                ("antigravity", &mut view.gemini, &mut view.gemini_trouble),
            ] {
                let [five_hour, weekly] = ["session", "weekly"].map(|kind| {
                    window(config, driver, kind, now).map(|(window, expiry)| {
                        if let Some(expiry) = expiry {
                            wake = wake.into_iter().chain([expiry.at]).min();
                            if expiry.reset {
                                view.next_reset =
                                    view.next_reset.into_iter().chain([expiry.at]).min();
                            }
                        }
                        window
                    })
                });
                *trouble = trouble_of(config, driver, [five_hour.as_ref(), weekly.as_ref()]);
                *reading = (five_hour.is_some() || weekly.is_some())
                    .then_some(Windows { five_hour, weekly });
            }
        }

        let lifted = lifted_requests(threads);
        let mut urgent = None;
        let mut newest = None;
        for thread in threads.values() {
            if thread.archived_at.is_some() || thread.deleted_at.is_some() || subagent(thread) {
                continue;
            }
            let child_request = lifted.get(thread.id.as_str()).copied();
            let status_waiting = child_request.is_some();
            let runtime = runtime_status(thread);
            let settled = thread.settled_override.as_deref() == Some("settled");
            let status_snoozed = snoozed(thread, now, child_request, runtime);
            let activity_snoozed = snoozed(thread, now, child_request, Some(thread.status));
            if status_snoozed || activity_snoozed {
                wake = wake.into_iter().chain(thread.snoozed_until).min();
            }

            let run_active = has_run(thread)
                && thread
                    .activity_run_status
                    .flatten()
                    .unwrap_or(thread.status)
                    .active();
            let own = own_request(thread, runtime);
            let directly_waiting = own.is_some() || status_waiting;
            let completed = completion(thread);
            let seen_completion = completed.zip(thread.last_visited_at);
            let unseen_completion = seen_completion.is_some_and(|(end, visit)| end > visit);

            // T3 Code Status (MIT), src/status.ts. The dedicated Plan tile
            // carries plans, so Needs represents approvals and questions.
            if !status_snoozed
                && (!settled
                    || status_waiting
                    || run_active
                    || thread.pending_runtime_request.is_some()
                    || thread.pending_guest_message_count > 0)
            {
                if directly_waiting {
                    view.needs += 1;
                } else if thread.pending_guest_message_count > 0 {
                    // Status classifies guest messages as input. They are
                    // neither running work nor a blocking approval/question.
                } else if thread.interaction_mode == "plan"
                    && thread.has_actionable_proposed_plan
                    && !run_active
                {
                    view.plan += 1;
                } else if !run_active
                    && runtime == Some(Status::Failed)
                    && thread.last_error_class.as_deref() == Some("usage_limit")
                {
                    // A quota-limited thread has its own sidebar state. T3 Code's
                    // sidebar decides it from the failed run alone, never from
                    // `limitRecovery`, which outlives the run it was set for.
                } else if runtime == Some(Status::Failed) {
                    view.failed += 1;
                } else if (runtime == Some(Status::Idle) && held_by_background(thread))
                    || (runtime == Some(Status::Running) && thread.blocked_on_thread_wait)
                {
                    // T3 Code's sidebar shows "Waiting", not "Working", for a
                    // thread that waits on its background tasks or subagents,
                    // or whose run waits on another thread.
                    view.waiting += 1;
                } else if runtime.is_some_and(Status::active) {
                    view.working += 1;
                } else if unseen_completion {
                    view.done_unseen += 1;
                }
            }

            // T3 lets delegated tasks continue after their owner is settled
            // (Orchestrator.ts settles the owner without stopping its subagents).
            // Keep any live delegated approval or user-only question actionable
            // on that owning thread, as Needs already counts it.
            if (settled && child_request.is_none()) || activity_snoozed {
                continue;
            }
            // Turnkey (MIT), src/core/t3/shell.ts, slots.ts and board.ts.
            let blocker = [own, child_request]
                .into_iter()
                .flatten()
                .min_by_key(|state| attention_rank(*state, Completion::Seen));
            let active = runtime.is_some_and(Status::active);
            let failed = runtime == Some(Status::Failed);
            let done = thread.status == Status::Completed;
            let stopped = matches!(thread.status, Status::Cancelled | Status::Interrupted);
            let parked = runtime == Some(Status::Idle) && held_by_background(thread);
            let unseen = blocker.is_none()
                && !active
                && !parked
                && if failed {
                    seen_completion.is_none_or(|(end, visit)| end > visit)
                } else {
                    (done || stopped) && unseen_completion
                };

            if unseen {
                let order = (
                    Reverse(completed.unwrap_or(thread.updated_at.stamp)),
                    thread.id.as_str(),
                );
                let state = if failed {
                    Attention::Failed
                } else {
                    Attention::Done
                };
                if newest.as_ref().is_none_or(|(best, _, _)| order < *best) {
                    newest = Some((order, thread, state));
                }
            }
            let attention = blocker.or({
                if failed {
                    Some(Attention::Failed)
                } else if done && unseen {
                    Some(Attention::Done)
                } else {
                    None
                }
            });
            if let Some(state) = attention {
                let recency = if active {
                    active_since(thread).unwrap_or(thread.updated_at.stamp)
                } else {
                    thread.updated_at.stamp
                };
                let order = (
                    attention_rank(
                        state,
                        if unseen {
                            Completion::Unseen
                        } else {
                            Completion::Seen
                        },
                    ),
                    Reverse(recency),
                    thread.id.as_str(),
                );
                if urgent.as_ref().is_none_or(|(best, _, _, _)| order < *best) {
                    urgent = Some((order, thread, state, blocker.is_some()));
                }
            }
            view.unread += usize::from(unseen);
        }
        let target = |thread: &Thread, state, waiting| Target {
            id: thread.id.clone(),
            title: thread.title.clone(),
            state,
            waiting,
        };
        view.newest_unread = newest.map(|(_, thread, state)| target(thread, state, false));
        view.most_urgent = urgent.map(|(_, thread, state, waiting)| target(thread, state, waiting));
        (view, wake)
    }

    /// The thread a press on `key` opens, for the keys that open one.
    pub fn target(&self, key: Key) -> Option<&Target> {
        match key {
            Key::Unseen => self.newest_unread.as_ref(),
            Key::MostUrgent => self.most_urgent.as_ref(),
            _ => None,
        }
    }
}

/// Whether the user has seen how a thread ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Completion {
    Unseen,
    Seen,
}

fn attention_rank(state: Attention, completion: Completion) -> u8 {
    match state {
        Attention::Approval => 0,
        Attention::Question => 1,
        Attention::Failed | Attention::Done => {
            if completion == Completion::Unseen {
                4
            } else {
                5
            }
        }
    }
}

// Turnkey (MIT), src/core/board.ts and src/core/t3/shell.ts. The controls
// follow its selection and board order independently of the monitoring tiles.
pub struct ControlCandidates<'a> {
    pub preferred: Option<&'a Thread>,
    pub opened: Option<(&'a Thread, Stamp)>,
    pub desktop_opened: Option<(&'a Thread, Stamp)>,
    pub fallback: Option<&'a Thread>,
    pub wake: Option<Stamp>,
}

pub fn control_candidates<'a>(
    threads: &'a BTreeMap<String, Thread>,
    capabilities: &Capabilities,
    preferred: Option<&str>,
    now: Stamp,
    is_visit_echo: impl Fn(&str) -> bool,
) -> ControlCandidates<'a> {
    let lifted = lifted_requests(threads);
    let mut selected = None;
    let mut opened = None;
    let mut desktop_opened = None;
    let mut fallback = None;
    let mut wake = None;
    for thread in threads.values() {
        if thread.archived_at.is_some()
            || thread.deleted_at.is_some()
            || subagent(thread)
            || (capabilities.thread_settlement
                && thread.settled_override.as_deref() == Some("settled"))
        {
            continue;
        }
        let child = lifted.get(thread.id.as_str()).copied();
        if capabilities.thread_snooze
            && child.is_none()
            && thread.pending_runtime_request.is_none()
            && snoozed(thread, now, child, Some(thread.status))
        {
            wake = wake.into_iter().chain(thread.snoozed_until).min();
            continue;
        }
        if preferred == Some(thread.id.as_str()) {
            selected = Some(thread);
        }
        if let Some(at) = thread.opened_at() {
            if opened.is_none_or(|(_, best)| at > best) {
                opened = Some((thread, at));
            }
            if !is_visit_echo(&thread.id) && desktop_opened.is_none_or(|(_, best)| at > best) {
                desktop_opened = Some((thread, at));
            }
        }
        let runtime = runtime_status(thread);
        let blocker = [own_request(thread, runtime), child].into_iter().flatten();
        let visit = completion(thread).zip(thread.last_visited_at);
        let unseen = visit.is_some_and(|(end, visit)| end > visit);
        let rank = blocker
            .map(|state| attention_rank(state, Completion::Seen))
            .min()
            .unwrap_or_else(|| match runtime {
                Some(Status::Preparing | Status::Starting | Status::Running | Status::Waiting) => 2,
                Some(Status::Queued) => 3,
                Some(Status::Idle) if held_by_background(thread) => 3,
                Some(Status::Failed) if visit.is_none_or(|(end, visit)| end > visit) => 4,
                _ if unseen
                    && matches!(
                        thread.status,
                        Status::Completed | Status::Interrupted | Status::Cancelled
                    ) =>
                {
                    4
                }
                _ => 5,
            });
        let recency = runtime
            .filter(|status| status.active())
            .and_then(|_| active_since(thread))
            .unwrap_or(thread.updated_at.stamp);
        let order = (rank, Reverse(recency), thread.id.as_str());
        if fallback.as_ref().is_none_or(|(best, _)| order < *best) {
            fallback = Some((order, thread));
        }
    }
    ControlCandidates {
        preferred: selected,
        opened,
        desktop_opened,
        fallback: fallback.map(|(_, thread)| thread),
        wake,
    }
}

fn subagent(thread: &Thread) -> bool {
    thread.lineage.relationship_to_parent.as_deref() == Some("subagent")
}

fn has_run(thread: &Thread) -> bool {
    thread.latest_run_id.is_some() || thread.active_provider_thread_id.is_some()
}

fn held_by_background(thread: &Thread) -> bool {
    thread
        .pending_background_tasks
        .iter()
        .any(|task| task.awaited || matches!(task.kind.as_str(), "subagent" | "background_task"))
}

fn runtime_status(thread: &Thread) -> Option<Status> {
    if thread.status != Status::Failed && held_by_background(thread) {
        Some(Status::Idle)
    } else {
        has_run(thread).then(|| {
            thread
                .activity_run_status
                .flatten()
                .unwrap_or(thread.status)
        })
    }
}

fn completion(thread: &Thread) -> Option<Stamp> {
    thread.latest_run_id.as_ref()?;
    thread
        .latest_run_completed_at
        .unwrap_or_else(|| thread.status.terminal().then_some(thread.updated_at.stamp))
}

fn active_since(thread: &Thread) -> Option<Stamp> {
    thread.activity_run_started_at.unwrap_or_else(|| {
        if thread.latest_run_completed_at.flatten().is_none()
            && thread.latest_run_id == thread.active_run_id
        {
            thread
                .latest_run_started_at
                .or(thread.latest_run_requested_at)
        } else {
            None
        }
    })
}

fn request_class(kind: &str) -> Option<Attention> {
    match kind {
        "auth_refresh" => None,
        "user_input" => Some(Attention::Question),
        _ => Some(Attention::Approval),
    }
}

fn own_request(thread: &Thread, runtime: Option<Status>) -> Option<Attention> {
    let request = thread.pending_runtime_request.as_ref()?;
    let class = request_class(&request.kind)?;
    if class == Attention::Question
        && request.blocking == Some(false)
        && runtime.is_some_and(Status::generating)
    {
        None
    } else {
        Some(class)
    }
}

/// What each thread shows for live requests of the subagents it owns. Every
/// thread a request reaches waits on the user, as in T3 Code's sidebar.
fn lifted_requests(threads: &BTreeMap<String, Thread>) -> HashMap<&str, Attention> {
    let mut lifted = HashMap::<_, Attention>::new();
    for child in threads.values() {
        let Some(request) = &child.pending_runtime_request else {
            continue;
        };
        let Some(class) = request_class(&request.kind) else {
            continue;
        };
        // T3 Code (MIT), threadShell.ts, sideChatRequest: a side chat asks its
        // user directly, so its own approvals and questions mark its parent.
        if child.lineage.side_chat {
            if let Some(parent) = child.lineage.parent_thread_id.as_deref() {
                let slot = lifted.entry(parent).or_insert(class);
                if class == Attention::Approval {
                    *slot = class;
                }
            }
            continue;
        }
        // T3 Code (MIT), packages/shared/src/agentAwareness.ts. The coordinator
        // answers ordinary delegated questions; provider-native agents ask on the parent.
        if child.activity_run_status.flatten().is_none()
            || !subagent(child)
            || child.creation_source.as_deref() == Some("provider")
            || (class == Attention::Question && !request.user_only)
        {
            continue;
        }
        let mut seen = HashSet::from([child.id.as_str()]);
        let mut ancestor = child.lineage.parent_thread_id.as_deref();
        while let Some(id) = ancestor.filter(|id| seen.insert(id)) {
            let parent = threads.get(id);
            if class == Attention::Question
                && parent.is_some_and(|thread| subagent(thread) || thread.lineage.side_chat)
            {
                // T3 Code's AgentAwarenessRelay forwards the question past
                // nested agents and side chats to the thread that owns them.
                ancestor = parent.and_then(|parent| parent.lineage.parent_thread_id.as_deref());
                continue;
            }
            let slot = lifted.entry(id).or_insert(class);
            if class == Attention::Approval {
                *slot = class;
            }
            // T3 Code (MIT), packages/client-runtime/src/state/threadShell.ts,
            // pendingSubagentRequestsByThread: an approval climbs through nested
            // subagents and side chats and stops at the thread that owns them,
            // where it can be answered. A fork's source never sees it.
            if class == Attention::Question
                || !parent.is_some_and(|thread| subagent(thread) || thread.lineage.side_chat)
            {
                break;
            }
            ancestor = parent.and_then(|parent| parent.lineage.parent_thread_id.as_deref());
        }
    }
    lifted
}

/// `lifted` is a request lifted from a subagent; `status` is the status that
/// says whether the thread failed.
fn snoozed(thread: &Thread, now: Stamp, lifted: Option<Attention>, status: Option<Status>) -> bool {
    thread.snoozed_until.is_some_and(|until| until > now)
        && lifted.is_none()
        // T3 Code (MIT), threadSettled.ts. An existing question stays snoozed.
        && !thread.pending_runtime_request.as_ref().is_some_and(|request| {
            request.kind != "user_input"
                || request
                    .created_at
                    .as_deref()
                    .and_then(Stamp::from_iso)
                    .zip(thread.snoozed_at)
                    .is_none_or(|(asked, snoozed)| asked > snoozed)
        })
        && thread.pending_guest_message_count == 0
        && (status != Some(Status::Failed)
            || thread.snoozed_at.is_some_and(|start| {
                let failure = if thread.status == Status::Failed {
                    completion(thread).unwrap_or(thread.updated_at.stamp)
                } else {
                    thread.updated_at.stamp
                };
                failure <= start
            }))
}

struct Account<'a> {
    key: String,
    name: &'a str,
    identity: &'a AccountIdentity,
    plan: Option<&'a str>,
    limits: Option<&'a Limits>,
    available: bool,
}

impl Account<'_> {
    fn identity_key(&self) -> Option<String> {
        self.identity
            .email
            .as_deref()
            .map(str::trim)
            .filter(|email| !email.is_empty())
            .map(str::to_lowercase)
            .or_else(|| {
                self.limits?
                    .credential_fingerprint
                    .as_ref()
                    .map(|fingerprint| format!("credential:{fingerprint}"))
            })
    }

    fn reported(&self) -> Option<&Limits> {
        self.limits.filter(|limits| {
            self.available
                && !limits.windows.is_empty()
                && !limits.unavailable.as_ref().is_some_and(|unavailable| {
                    matches!(unavailable.reason.as_str(), "unsupported" | "probeFailed")
                })
        })
    }
}

// T3 Code (MIT), packages/shared/src/usageLimits.ts, the plan capacities:
// Codex's apply to its five-hour and weekly windows, Claude's published
// multipliers to its five-hour (session) window only.
fn capacity(driver: &str, kind: &str, plan: &str) -> Option<f64> {
    match (driver, kind, plan) {
        ("codex", "session" | "weekly", "ChatGPT Plus Subscription")
        | ("claudeAgent", "session", "Pro") => Some(1.0),
        ("codex", "session" | "weekly", "ChatGPT Pro 100 Subscription")
        | ("claudeAgent", "session", "Max") => Some(5.0),
        ("codex", "session" | "weekly", "ChatGPT Pro 200 Subscription")
        | ("claudeAgent", "session", "Ultra") => Some(20.0),
        _ => None,
    }
}

struct Expiry {
    at: Stamp,
    reset: bool,
}

// T3 Code (MIT), packages/shared/src/usageLimits.ts. The limit of every model
// in one window of `driver`, pooled across accounts: `kind` is "session" for
// the five-hour window and "weekly" for the weekly one. T3 Code reports Codex's
// five-hour window as `primary`, Claude's as `five_hour` and its weekly one as
// `seven_day`, apart from model-named windows such as `seven_day_fable`.
// `agy usage` meters Gemini separately from Claude and GPT's `3p-` windows.
fn window(
    config: &ServerConfig,
    driver: &str,
    kind: &str,
    now: Stamp,
) -> Option<(Reading, Option<Expiry>)> {
    pooled(config, driver, now, |window| {
        window.kind == kind
            && window.model_ids.is_none()
            && (kind != "session" || window.window_duration_mins.is_none_or(|mins| mins == 300.0))
            && match (driver, kind) {
                ("codex", "session") => {
                    window.window_duration_mins.is_some() || window.id == "primary"
                }
                ("claudeAgent", "session") => window.id == "five_hour",
                ("claudeAgent", _) => matches!(window.id.as_str(), "seven_day" | "weekly"),
                ("antigravity", "session") => window.id == "gemini-5h",
                ("antigravity", _) => window.id == "gemini-weekly",
                _ => true,
            }
    })
}

// Turnkey (MIT), src/core/usage/{limits,limitsView}.ts. Pool the local
// environment's native and hub accounts without counting one login twice,
// for the first window that is `chosen`.
fn pooled(
    config: &ServerConfig,
    driver: &str,
    now: Stamp,
    chosen: impl Fn(&Window) -> bool,
) -> Option<(Reading, Option<Expiry>)> {
    let native = config
        .providers
        .iter()
        .filter(|p| p.driver == driver && p.enabled)
        .map(|p| Account {
            key: format!("native:{}", p.instance_id),
            name: p
                .display_name
                .as_deref()
                .or(p.auth.email.as_deref())
                .unwrap_or(&p.instance_id),
            identity: &p.auth,
            plan: p.auth.label.as_deref(),
            limits: p.usage_limits.as_ref(),
            available: p.installed && p.availability.as_deref() != Some("unavailable"),
        });
    let sources = config
        .usage_limit_sources
        .iter()
        .flatten()
        .flat_map(|source| {
            source
                .accounts
                .iter()
                .filter(|account| account.driver == driver)
                .map(|account| Account {
                    key: format!(
                        "hub:{}:{}:{}",
                        source.id,
                        account.id,
                        account.identity.workspace_id.as_deref().unwrap_or_default()
                    ),
                    name: account
                        .identity
                        .email
                        .as_deref()
                        .unwrap_or(&account.id)
                        .trim_end_matches(".json"),
                    identity: &account.identity,
                    plan: account.plan.as_deref(),
                    limits: Some(&account.usage_limits),
                    available: true,
                })
        });
    let accounts: Vec<_> = native.chain(sources).collect();
    let mut workspaces = HashMap::<String, HashSet<&str>>::new();
    for account in &accounts {
        if let (Some(identity), Some(workspace)) = (
            account.identity_key(),
            account.identity.workspace_id.as_deref(),
        ) {
            workspaces.entry(identity).or_default().insert(workspace);
        }
    }
    let mut reports = Vec::<(&Account<'_>, &Limits)>::new();
    let mut seen = HashMap::<_, usize>::new();
    for account in &accounts {
        let Some(limits) = account.reported() else {
            continue;
        };
        let login = account.identity_key().and_then(|key| {
            if let Some(workspace) = account.identity.workspace_id.as_deref() {
                Some((key, Some(workspace)))
            } else if let Some(known) = workspaces.get(&key) {
                (known.len() == 1).then(|| (key, known.iter().copied().next()))
            } else {
                Some((key, None))
            }
        });
        if let Some(login) = login {
            if let Some(&index) = seen.get(&login) {
                if Stamp::from_iso(&limits.checked_at)
                    > Stamp::from_iso(&reports[index].1.checked_at)
                {
                    reports[index].1 = limits;
                }
                continue;
            }
            seen.insert(login, reports.len());
        }
        reports.push((account, limits));
    }

    // Turnkey orders accounts by their first shared kind's reset and then
    // their name. For Claude that order also determines the first weekly ID.
    let order_window = reports
        .iter()
        .flat_map(|(_, limits)| &limits.windows)
        .min_by_key(|window| match window.kind.as_str() {
            "session" => 0,
            "weekly" => 1,
            "monthly" => 2,
            _ => 3,
        })?;
    let same_pool =
        |a: &Window, b: &Window| a.kind == b.kind && (driver == "codex" || a.id == b.id);
    reports.sort_by_cached_key(|(account, limits)| {
        let reset = limits
            .windows
            .iter()
            .find(|window| same_pool(window, order_window))
            .and_then(|window| {
                let reported = window.reset()?;
                if window.kind != "session" {
                    return Some(reported);
                }
                let spent = limits.windows.iter().find(|candidate| {
                    candidate.used_percent >= 100.0
                        && if driver == "codex" {
                            candidate.kind == "weekly"
                        } else {
                            candidate.id == "seven_day"
                        }
                });
                let Some(spent) = spent else {
                    return Some(reported);
                };
                let weekly = spent.reset()?;
                let cutoff =
                    Stamp::from_iso(&limits.checked_at).map_or(now, |checked| checked.max(now));
                if reported <= cutoff || weekly <= cutoff {
                    return None;
                }
                Some(if window.used_percent >= 100.0 {
                    reported.max(weekly)
                } else {
                    weekly
                })
            });
        (
            reset.is_none(),
            reset,
            account.name.to_lowercase(),
            &account.key,
        )
    });

    let windows = || reports.iter().flat_map(|(_, limits)| &limits.windows);
    let first = windows().find(|window| chosen(window))?;
    let members: Vec<_> = reports
        .iter()
        .filter_map(|(account, limits)| {
            let window = limits
                .windows
                .iter()
                .find(|window| chosen(window) && same_pool(window, first))?;
            Some((*account, *limits, window))
        })
        .collect();
    // T3 Code (MIT), packages/shared/src/usageLimits.ts, collectLimitPools:
    // weight each member by its plan's capacity when every plan is known,
    // otherwise count each member once.
    let capacities: Option<Vec<f64>> = members
        .iter()
        .map(|(account, _, _)| capacity(driver, &first.kind, account.plan?))
        .collect();
    let weights = capacities.unwrap_or_else(|| vec![1.0; members.len()]);
    let total: f64 = weights.iter().sum();
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "the percentage is rounded and clamped to 0..=100 first"
    )]
    let left = (100.0
        - members
            .iter()
            .zip(&weights)
            .map(|((_, _, window), weight)| window.used_percent * weight)
            .sum::<f64>()
            / total)
        .round()
        .clamp(0.0, 100.0) as u8;
    let resets: Vec<_> = members
        .iter()
        .zip(&weights)
        .filter_map(|((_, _, window), weight)| {
            let stamp = window.reset()?;
            Some(((window.used_percent * weight / total).round() < 1.0, stamp))
        })
        .collect();
    let max_age = Duration::from_secs(15 * 60);
    // Only the reports that supplied the window decide its freshness.
    let status_expiry = members
        .iter()
        .map(|(_, limits, _)| Stamp::from_iso(&limits.checked_at))
        .min()
        .flatten()
        .map(|checked| checked.after(max_age));
    let first_reset = resets.iter().map(|(_, stamp)| *stamp).min();
    let expiry = status_expiry
        .map(|age| {
            let at = first_reset.map_or(age, |reset| reset.min(age));
            Expiry {
                at,
                reset: first_reset == Some(at),
            }
        })
        .filter(|expiry| expiry.at > now);
    // The displayed reset favours accounts with usage. Any member's
    // reset, even one with no usage, expires the pooled reading above.
    let reset = resets.into_iter().min().map(|(_, stamp)| stamp);
    Some((
        Reading {
            left,
            reset,
            stale: expiry.is_none(),
        },
        expiry,
    ))
}

// ServerProvider in T3 Code's packages/contracts/src/server.ts. A provider is
// fine when any enabled instance of its driver is installed, ready or warning,
// and not signed out. Otherwise the owner cannot run it, which the key shows
// even while a hub still reports fresh numbers. A failed or blocked limits read
// (packages/contracts/src/providerUsageLimits.ts; wording after limitsNotice in
// packages/shared/src/usageLimitsCopy.ts) matters only when no fresh figure is
// left to show. Priority: signed out, not shared, error, down, no access.
fn trouble_of(
    config: &ServerConfig,
    driver: &str,
    figures: [Option<&Reading>; 2],
) -> Option<Trouble> {
    let instances: Vec<_> = config
        .providers
        .iter()
        .filter(|provider| provider.driver == driver && provider.enabled)
        .collect();
    let signed_out =
        |provider: &&ProviderStatus| provider.auth.status.as_deref() == Some("unauthenticated");
    let fine = instances.iter().any(|provider| {
        provider.installed
            && matches!(provider.status.as_deref(), None | Some("ready" | "warning"))
            && !signed_out(provider)
    });
    let fresh = figures.into_iter().flatten().any(|figure| !figure.stale);
    let sources = || config.usage_limit_sources.iter().flatten();
    let hub_accounts = || {
        sources()
            .flat_map(|source| &source.accounts)
            .filter(|account| account.driver == driver)
    };
    let reports = || {
        instances
            .iter()
            .filter_map(|provider| provider.usage_limits.as_ref())
            .chain(hub_accounts().map(|account| &account.usage_limits))
    };
    let unreadable = !fresh
        && (sources().any(|source| {
            source.error.is_some()
                && source
                    .accounts
                    .iter()
                    .any(|account| account.driver == driver)
        }) || reports().any(|limits| {
            limits
                .unavailable
                .as_ref()
                .is_some_and(|unavailable| unavailable.reason == "probeFailed")
        }));
    // T3 Code's Antigravity limits need its own Google sign-in, apart from
    // the one its threads run on; without it they come back unavailable with
    // a message asking for it (makeAntigravityUsageProbe, SIGN_IN_MESSAGE).
    // The provider itself is signed in, so the key says T3 Code does not
    // share the limits, not that the owner is signed out.
    let limits_not_shared = || {
        !fresh
            && reports().any(|limits| {
                limits.unavailable.as_ref().is_some_and(|unavailable| {
                    unavailable.reason == "unsupported"
                        && unavailable
                            .message
                            .as_deref()
                            .is_some_and(|message| message.to_lowercase().contains("sign in"))
                })
            })
    };
    if !instances.is_empty() && instances.iter().all(signed_out) {
        Some(Trouble::SignedOut)
    } else if limits_not_shared() {
        Some(Trouble::NotShared)
    } else if (!fine
        && instances
            .iter()
            .any(|provider| provider.status.as_deref() == Some("error")))
        || unreadable
    {
        Some(Trouble::Error)
    } else if !fine {
        Some(Trouble::Down)
    } else if !fresh && reports().any(|limits| limits.needs_usage_access) {
        Some(Trouble::NoAccess)
    } else {
        None
    }
}

/// Why a key cannot show T3 Code right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Offline {
    /// Connecting, or a failure without a face of its own.
    Unknown,
    /// No `origin` is set and T3 Code's runtime file is missing.
    NotRunning,
    /// T3 Code's `t3` command is not installed yet.
    OpenT3Code,
    /// T3 Code rejected the token, or the token file cannot be used.
    BadToken,
    /// The plugin's settings cannot be used.
    Settings,
}

/// What a key shows: the core's `state::Face` for the T3 Code keys, plus why
/// an offline key is offline.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Face {
    /// Not connected to T3 Code. The plugin's log says why.
    Offline(Offline),
    Working {
        working: usize,
        waiting: usize,
    },
    Count(Count, usize),
    Unseen(usize, Option<String>),
    Urgent(Option<(String, Attention, bool)>),
    Overview {
        working: usize,
        needs: usize,
        done: usize,
        failed: usize,
    },
    /// A limits key: the provider's five-hour and weekly windows.
    Limits(Provider, Option<Windows<WindowFace>>),
    LimitsTrouble(Provider, Trouble),
    Control(ControlFace),
    ControlResult(&'static str),
    ControlReview(ReviewFace),
}

impl Face {
    /// What the key shows, and when its text next changes without a new view.
    pub fn for_key(
        context: &str,
        key: Key,
        state: Result<&View, Offline>,
        now: Stamp,
    ) -> (Self, Option<Stamp>) {
        let view = match state {
            Ok(view) => view,
            Err(reason) => return (Self::Offline(reason), None),
        };
        if let Some(control) = Control::for_key(key) {
            let Some(controls) = &view.controls else {
                return (Self::Offline(Offline::Unknown), None);
            };
            // Only a send key reviews; a review left from a send key whose
            // settings changed is not another key's.
            if matches!(key, Key::Send(_))
                && let Some((slot, review)) = &controls.review
                && slot == context
            {
                return (Self::ControlReview(review.clone()), None);
            }
            let face = controls.feedback.get(context).copied().map_or_else(
                || Self::Control(controls.faces[control.index()].clone()),
                Self::ControlResult,
            );
            return (face, None);
        }
        let mut wake = None;
        let face = match key {
            Key::Count(Count::Working) => Self::Working {
                working: view.working,
                waiting: view.waiting,
            },
            Key::Count(state) => Self::Count(
                state,
                match state {
                    Count::Working => view.working,
                    Count::Needs => view.needs,
                    Count::Plan => view.plan,
                    Count::Failed => view.failed,
                },
            ),
            Key::Unseen => Self::Unseen(
                view.unread,
                view.newest_unread
                    .as_ref()
                    .map(|thread| thread.title.clone()),
            ),
            Key::MostUrgent => Self::Urgent(
                view.most_urgent
                    .as_ref()
                    .map(|thread| (thread.title.clone(), thread.state, thread.waiting)),
            ),
            Key::Overview => Self::Overview {
                working: view.working,
                needs: view.needs,
                done: view.done_unseen,
                failed: view.failed,
            },
            Key::WeeklyLimit(provider, display) => {
                let (windows, trouble) = match provider {
                    Provider::Codex => (&view.codex, view.codex_trouble),
                    Provider::ClaudeAgent => (&view.claude, view.claude_trouble),
                    Provider::Antigravity => (&view.gemini, view.gemini_trouble),
                };
                trouble.map_or_else(
                    || {
                        Self::Limits(
                            provider,
                            windows.as_ref().map(|w| display.for_key(w, now, &mut wake)),
                        )
                    },
                    |trouble| Self::LimitsTrouble(provider, trouble),
                )
            }
            #[expect(
                clippy::unreachable,
                reason = "Control::for_key returns a control for each of these keys, handled above"
            )]
            Key::New | Key::Model | Key::Effort | Key::Send(_) | Key::Plan => {
                unreachable!("handled by control faces")
            }
        };
        (face, wake)
    }

    pub fn blinks(&self) -> bool {
        match self {
            Self::Count(Count::Needs, count) | Self::Overview { needs: count, .. } => *count > 0,
            Self::Urgent(Some((_, _, waiting))) => *waiting,
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use anyhow::{Context, Result};
    use serde_json::{Value, json};

    use super::*;
    use crate::{
        protocol::{ConfigItem, Shell, ShellItem},
        testing::read_recording,
    };

    const SNAPSHOT: &[u8] = include_bytes!("../tests/fixtures/snapshot.json");

    #[test]
    fn spent_gemini_weekly_hides_the_time_before_reset_day() -> Result<()> {
        use crate::{Settings, WeeklySettings};

        let settings: WeeklySettings = serde_json::from_value(json!({"provider": "antigravity"}))?;
        let checked = "2026-12-19T12:00:00-10:00";
        let reset = "2026-12-22T09:41:38Z";
        let mut recorded: Value = serde_json::from_slice(SNAPSHOT)?;
        let provider = &mut recorded["serverConfig"]["providers"][0];
        provider["driver"] = "antigravity".into();
        provider["usageLimits"] = json!({
            "checkedAt": checked, "windows": [{
                "id": "gemini-weekly", "kind": "weekly", "usedPercent": 100,
                "resetsAt": reset, "windowDurationMins": 10080
            }]
        });
        let (shell, server) = read_recording(recorded.to_string().as_bytes())?;
        let now = Stamp::from_iso(checked).context("checked")?;
        let (view, _) = View::derive(&shell.threads, server.as_ref(), now);
        let (Face::Limits(Provider::Antigravity, Some(windows)), wake) =
            Face::for_key("gemini", settings.key(), Ok(&view), now)
        else {
            anyhow::bail!("expected Gemini limits");
        };
        let week = windows.weekly.context("weekly window")?;
        assert_eq!((week.left, week.stale), (0, false));
        assert_eq!(
            week.reset_date,
            Stamp::from_iso(reset).context("reset")?.month_day()
        );
        assert_eq!(week.reset_time, None);
        let midnight = wake.context("wake for the local reset date")?;
        assert_eq!(midnight.month_day(), week.reset_date);
        assert_eq!(
            midnight.time_of_day(),
            Some(TimeOfDay {
                hour: 0,
                minute: 0,
                second: 0
            })
        );
        assert!(midnight > now);
        let (Face::Limits(_, Some(on_day)), next) =
            Face::for_key("gemini", settings.key(), Ok(&view), midnight)
        else {
            anyhow::bail!("expected Gemini limits on reset day");
        };
        let on_day = on_day.weekly.context("weekly window")?;
        assert_eq!(on_day.reset_date, week.reset_date);
        assert!(on_day.reset_time.is_some());
        assert!(
            next.is_some_and(|at| at > midnight && at <= midnight.after(Duration::from_secs(60)))
        );
        Ok(())
    }

    #[test]
    fn countdown_wakes_when_the_displayed_unit_changes_and_stops_at_zero() {
        let now = Stamp::from_millis(1000);
        for (millis, text, wait) in [
            (201_600_000, "2d 8h", Some(1000)),
            (201_599_000, "2d 7h", Some(3_600_000)),
            (86_400_000, "1d 0h", Some(1000)),
            (86_399_000, "23h 59m", Some(60_000)),
            (85_298_000, "23h 41m", Some(39_000)),
            (29_100_000, "8h 05m", Some(1000)),
            (3_600_000, "1h 00m", Some(1000)),
            (3_599_000, "59m 59s", Some(1000)),
            (2_468_000, "41m 08s", Some(1000)),
            (250, "0m 01s", Some(250)),
            (0, "0m 00s", None),
            (-1, "0m 00s", None),
        ] {
            let mut wake = None;
            let reset = Stamp::from_millis(1000 + millis);
            let shown = Clock::Countdown.format(reset, now, &mut wake);
            assert_eq!(shown.as_deref(), Some(text), "{millis} ms left");
            assert_eq!(
                wake.map(|at| now.until(at)),
                wait.map(Duration::from_millis),
                "{text}"
            );
        }
    }

    #[test]
    fn reset_day_only_schedules_fresh_spent_windows_with_a_reset() -> Result<()> {
        let now = Stamp::from_iso("2026-12-19T12:00:00-10:00").context("now")?;
        let reset = Stamp::from_iso("2026-12-22T09:41:38Z").context("reset")?;
        let display = ResetDisplay::from_settings(&json!({
            "five_hour_time": "reset_day", "weekly_date": "reset_day", "clock": "24h"
        }));
        assert_eq!(display.weekly_date, Visibility::Always);
        let face = |now, left, stale, reset| {
            let windows = Windows {
                five_hour: Some(Reading { left, reset, stale }),
                weekly: None,
            };
            let mut wake = None;
            let shown = display.for_key(&windows, now, &mut wake).five_hour.unwrap();
            (shown.reset_time, wake)
        };
        assert_eq!(face(now, 5, false, Some(reset)), (None, None));
        assert_eq!(face(now, 0, true, Some(reset)), (None, None));
        assert_eq!(face(now, 0, false, None), (None, None));
        let (hidden, wake) = face(now, 0, false, Some(reset));
        assert_eq!(hidden, None);
        let midnight = wake.context("wake at midnight")?;
        let (time, wake) = face(midnight, 0, false, Some(reset));
        assert!(time.is_some());
        assert_eq!(wake, None, "a fixed clock does not tick");
        Ok(())
    }

    #[test]
    fn provider_only_keys_hide_reset_times_while_usage_remains() -> Result<()> {
        use crate::{Settings, WeeklySettings};

        let settings: WeeklySettings = serde_json::from_value(json!({"provider": "claudeAgent"}))?;
        let mut recorded: Value = serde_json::from_slice(SNAPSHOT)?;
        recorded["serverConfig"]["providers"][2]["usageLimits"]["windows"]
            .as_array_mut()
            .context("Claude windows")?
            .push(json!({
                "id": "five_hour", "kind": "session", "usedPercent": 19,
                "windowDurationMins": 300, "resetsAt": "2026-12-03T15:42:05.000Z"
            }));
        let (shell, server) = read_recording(recorded.to_string().as_bytes())?;
        let now = Stamp::from_iso("2026-12-03T13:10:00.000Z").context("now")?;
        let (view, _) = View::derive(&shell.threads, server.as_ref(), now);
        let Face::Limits(Provider::ClaudeAgent, Some(windows)) =
            Face::for_key("limits", settings.key(), Ok(&view), now).0
        else {
            anyhow::bail!("expected Claude limits");
        };
        let five = windows.five_hour.context("five-hour window")?;
        let week = windows.weekly.context("weekly window")?;
        assert_eq!((five.left, week.left), (81, 22));
        assert!(!five.stale && !week.stale);
        assert!(five.reset_date.is_none() && week.reset_date.is_some());
        assert_eq!((five.reset_time, week.reset_time), (None, None));
        Ok(())
    }

    #[test]
    fn recorded_snapshot_and_shell_updates_match_status_and_activity() -> Result<()> {
        let (mut shell, mut server) = read_recording(SNAPSHOT)?;
        let now = Stamp::from_iso("2026-12-03T13:10:00.000Z").unwrap();
        let (view, wake) = View::derive(&shell.threads, server.as_ref(), now);
        assert!(wake == Stamp::from_iso("2026-12-03T13:15:00.000Z"));
        assert_eq!(
            (
                view.working,
                view.needs,
                view.plan,
                view.failed,
                view.done_unseen
            ),
            (1, 3, 1, 1, 2)
        );
        assert_eq!(view.unread, 2);
        assert_eq!(view.newest_unread.unwrap().id, "unseen");
        assert_eq!(view.most_urgent.unwrap().id, "parent");
        for (reading, expected) in [(view.codex, 63), (view.claude, 22)] {
            let reading = reading.unwrap().weekly.unwrap();
            assert_eq!(reading.left, expected);
            assert!(reading.reset.and_then(Stamp::month_day).is_some());
            assert!(!reading.stale);
        }

        let apply =
            |shell: &mut Shell, item: &str| shell.apply(serde_json::from_str::<ShellItem>(item)?);
        assert!(apply(
            &mut shell,
            r#"{"kind":"thread.removed","location":"active","sequence":83,"threadId":"child"}"#
        )?);
        let (view, _) = View::derive(&shell.threads, server.as_ref(), now);
        let urgent = view.most_urgent.unwrap();
        assert_eq!(urgent.id, "approval");
        assert_eq!(urgent.state, Attention::Approval);
        assert_eq!(view.needs, 2);
        assert!(!apply(
            &mut shell,
            r#"{"kind":"thread.removed","location":"active","sequence":82,"threadId":"approval"}"#
        )?);
        assert!(!apply(
            &mut shell,
            r#"{"kind":"snapshot","snapshot":{"snapshotSequence":90,"threads":[]},"resolvedRepositoryIdentityRoots":[]}"#
        )?);
        assert!(shell.threads.contains_key("approval"));

        let raw: Value = serde_json::from_slice(SNAPSHOT)?;
        let mut late = raw["serverConfig"].clone();
        late.as_object_mut().unwrap().remove("usageLimitSources");
        let update = json!({"type":"snapshot","config":late});
        assert!(serde_json::from_value::<ConfigItem>(update)?.apply(&mut server)?);
        let expiry = Stamp::from_iso("2026-12-03T13:15:00.000Z").unwrap();
        let (view, _) = View::derive(&shell.threads, server.as_ref(), expiry);
        let weekly = view.codex.unwrap().weekly.unwrap();
        assert_eq!(weekly.left, 63);
        assert!(weekly.stale);
        assert!(!view.claude.unwrap().weekly.unwrap().stale);

        let mut updated = raw["snapshot"]["threads"][6].clone();
        updated["lastVisitedAt"] = Value::Null;
        let changed =
            json!({"kind":"thread.updated","location":"active","sequence":84,"thread":updated});
        assert!(apply(&mut shell, &changed.to_string())?);
        assert!(apply(
            &mut shell,
            r#"{"kind":"thread.removed","location":"active","sequence":85,"threadId":"approval"}"#
        )?);
        assert!(apply(
            &mut shell,
            r#"{"kind":"thread.removed","location":"active","sequence":86,"threadId":"answer"}"#
        )?);
        let (view, _) = View::derive(&shell.threads, server.as_ref(), now);
        assert_eq!(view.most_urgent.unwrap().id, "failed");
        assert_eq!(view.newest_unread.unwrap().id, "failed");
        assert_eq!(view.done_unseen, 2);

        let mut child = raw["snapshot"]["threads"][9].clone();
        child["pendingRuntimeRequest"]["kind"] = "user_input".into();
        let changed =
            json!({"kind":"thread.updated","location":"active","sequence":87,"thread":child});
        assert!(apply(&mut shell, &changed.to_string())?);
        let (view, _) = View::derive(&shell.threads, server.as_ref(), now);
        let urgent = view.most_urgent.as_ref().unwrap();
        assert_eq!(urgent.id, "failed");
        assert_eq!(urgent.state, Attention::Failed);
        assert!(
            !Face::for_key("urgent", Key::MostUrgent, Ok(&view), now)
                .0
                .blinks()
        );
        assert_eq!(view.needs, 0);

        let mut card = raw["snapshot"]["threads"][9].clone();
        card["pendingRuntimeRequest"]["kind"] = "user_input".into();
        card["pendingRuntimeRequest"]["userOnly"] = true.into();
        let changed =
            json!({"kind":"thread.updated","location":"active","sequence":88,"thread":card});
        assert!(apply(&mut shell, &changed.to_string())?);
        let (view, _) = View::derive(&shell.threads, server.as_ref(), now);
        assert_eq!(view.needs, 1);
        assert_eq!(view.most_urgent.as_ref().unwrap().id, "parent");
        assert!(
            Face::for_key("urgent", Key::MostUrgent, Ok(&view), now)
                .0
                .blinks()
        );

        // A fork owns its delegated question. Give its source a newer update
        // so the source would win if both inherited the same urgency.
        let mut source = raw["snapshot"]["threads"][5].clone();
        source["updatedAt"] = "2026-11-23T19:00:00.000Z".into();
        let mut fork = raw["snapshot"]["threads"][10].clone();
        fork["lineage"]["parentThreadId"] = source["id"].clone();
        fork["lineage"]["relationshipToParent"] = "fork".into();
        for (sequence, thread) in [(89, source), (90, fork.clone())] {
            let changed = json!({
                "kind": "thread.updated", "location": "active", "sequence": sequence, "thread": thread
            });
            assert!(apply(&mut shell, &changed.to_string())?);
        }
        let (view, _) = View::derive(&shell.threads, server.as_ref(), now);
        assert_eq!(view.needs, 1);
        assert_eq!(view.most_urgent.as_ref().unwrap().id, "parent");
        assert!(
            Face::for_key("urgent", Key::MostUrgent, Ok(&view), now)
                .0
                .blinks()
        );

        fork["settledOverride"] = "settled".into();
        let changed = json!({
            "kind": "thread.updated", "location": "active", "sequence": 91, "thread": fork
        });
        assert!(apply(&mut shell, &changed.to_string())?);
        let (view, _) = View::derive(&shell.threads, server.as_ref(), now);
        assert_eq!(view.needs, 1);
        assert_eq!(view.most_urgent.as_ref().unwrap().id, "parent");
        assert!(
            Face::for_key("urgent", Key::MostUrgent, Ok(&view), now)
                .0
                .blinks()
        );
        Ok(())
    }

    #[test]
    fn only_a_running_thread_counts_as_working_not_one_t3_code_shows_waiting() -> Result<()> {
        // As T3 Code showed them on 2026-12-06: one thread "Working", two
        // "Waiting". One waits on its subagents; the other's run finished and it
        // waits on an awaited background command, while `limitRecovery` still
        // names a run a usage limit stopped hours earlier.
        let recorded: Value = serde_json::from_slice(SNAPSHOT)?;
        let threads = &recorded["snapshot"]["threads"];
        let running = threads[2].clone();
        let mut subagents = threads[4].clone();
        subagents["id"] = "subagents".into();
        subagents["status"] = "waiting".into();
        subagents["pendingBackgroundTasks"] = json!([
            {"taskId": "audit", "kind": "subagent", "description": "Audit", "childThreadId": "audit"}
        ]);
        let mut command = threads[4].clone();
        command["id"] = "command".into();
        command["latestRunId"] = "run:65".into();
        command["pendingBackgroundTasks"] = json!([
            {"taskId": "release", "kind": "command", "description": "Run production release", "awaited": true}
        ]);
        command["limitRecovery"] = json!({
            "runId": "run:56", "resetAt": "2026-12-03T06:00:00.000Z", "autoResume": true
        });
        // T3 Code's sidebar also shows "Waiting" for a run blocked on another thread.
        let mut blocked = threads[2].clone();
        blocked["id"] = "blocked".into();
        blocked["blockedOnThreadWait"] = true.into();
        let recording = json!({
            "snapshotSequence": 82, "threads": [running, subagents, command, blocked]
        });
        let (shell, _) = read_recording(recording.to_string().as_bytes())?;
        let now = Stamp::from_iso("2026-12-03T13:00:00.000Z").unwrap();
        let (view, _) = View::derive(&shell.threads, None, now);
        assert_eq!(
            (
                view.working,
                view.waiting,
                view.needs,
                view.plan,
                view.failed,
                view.done_unseen
            ),
            (1, 3, 0, 0, 0, 0)
        );
        let key = Key::Count(Count::Working);
        assert_eq!(
            Face::for_key("working", key, Ok(&view), now).0,
            Face::Working {
                working: 1,
                waiting: 3
            }
        );
        Ok(())
    }

    #[test]
    fn only_a_new_question_wakes_a_snoozed_thread_early() -> Result<()> {
        let recorded: Value = serde_json::from_slice(SNAPSHOT)?;
        let mut thread = recorded["snapshot"]["threads"][1].clone();
        thread["snoozedAt"] = "2026-11-23T08:45:00.000Z".into();
        thread["snoozedUntil"] = "2026-11-23T12:00:00.000Z".into();
        let recording = json!({"snapshotSequence": 82, "threads": [thread]});
        let (mut shell, _) = read_recording(recording.to_string().as_bytes())?;
        let now = Stamp::from_iso("2026-11-23T10:00:00.000Z").unwrap();
        let deadline = Stamp::from_iso("2026-11-23T12:00:00.000Z").unwrap();

        let (view, wake) = View::derive(&shell.threads, None, now);
        assert_eq!(view.needs, 0);
        assert!(view.most_urgent.is_none());
        assert!(
            !Face::for_key("overview", Key::Overview, Ok(&view), now)
                .0
                .blinks()
        );
        assert!(wake == Some(deadline));
        assert_eq!(View::derive(&shell.threads, None, deadline).0.needs, 1);

        thread["pendingRuntimeRequest"]["createdAt"] = "2026-11-23T09:00:00.000Z".into();
        let update = json!({
            "kind": "thread.updated", "sequence": 83, "location": "active", "thread": thread
        });
        assert!(shell.apply(serde_json::from_value::<ShellItem>(update)?)?);
        let (view, wake) = View::derive(&shell.threads, None, now);
        assert_eq!(view.needs, 1);
        assert_eq!(view.most_urgent.as_ref().unwrap().id, "answer");
        assert!(
            Face::for_key("urgent", Key::MostUrgent, Ok(&view), now)
                .0
                .blinks()
        );
        assert!(wake.is_none());
        Ok(())
    }

    #[test]
    fn a_subagent_approval_stays_on_its_owner_even_when_settled() -> Result<()> {
        let recorded: Value = serde_json::from_slice(SNAPSHOT)?;
        let threads = &recorded["snapshot"]["threads"];
        // `parent` owns a subagent asking for approval, and is itself a fork of a
        // newer thread. The fork's source cannot answer the approval.
        let mut source = threads[5].clone();
        source["updatedAt"] = "2026-12-03T13:00:00.000Z".into();
        let mut owner = threads[10].clone();
        owner["lineage"]["parentThreadId"] = source["id"].clone();
        owner["lineage"]["relationshipToParent"] = "fork".into();
        let child = threads[9].clone();
        let recording = json!({
            "snapshotSequence": 82, "threads": [source, owner.clone(), child]
        });
        let (mut shell, _) = read_recording(recording.to_string().as_bytes())?;
        let now = Stamp::from_iso("2026-12-03T13:10:00.000Z").unwrap();

        let (view, _) = View::derive(&shell.threads, None, now);
        assert_eq!(view.needs, 1);
        let urgent = view.most_urgent.as_ref().unwrap();
        assert_eq!(
            (urgent.id.as_str(), urgent.state),
            ("parent", Attention::Approval)
        );
        assert!(
            Face::for_key("urgent", Key::MostUrgent, Ok(&view), now)
                .0
                .blinks()
        );

        // Settling the owner does not stop its subagent, so the approval stays
        // actionable there.
        owner["settledOverride"] = "settled".into();
        let update = json!({
            "kind": "thread.updated", "sequence": 83, "location": "active", "thread": owner
        });
        assert!(shell.apply(serde_json::from_value::<ShellItem>(update)?)?);
        let (view, _) = View::derive(&shell.threads, None, now);
        assert_eq!(view.needs, 1);
        let urgent = view.most_urgent.as_ref().unwrap();
        assert_eq!(
            (urgent.id.as_str(), urgent.state),
            ("parent", Attention::Approval)
        );
        assert!(
            Face::for_key("urgent", Key::MostUrgent, Ok(&view), now)
                .0
                .blinks()
        );
        Ok(())
    }

    #[test]
    fn a_subagent_approval_reaches_the_owner_through_a_side_chat() -> Result<()> {
        let recorded: Value = serde_json::from_slice(SNAPSHOT)?;
        let threads = &recorded["snapshot"]["threads"];
        let owner = threads[10].clone();
        let mut side_chat = threads[5].clone();
        side_chat["lineage"]["parentThreadId"] = owner["id"].clone();
        side_chat["lineage"]["sideChat"] = true.into();
        let mut child = threads[9].clone();
        child["lineage"]["parentThreadId"] = side_chat["id"].clone();
        let recording = json!({
            "snapshotSequence": 82, "threads": [owner, side_chat, child]
        });
        let (shell, _) = read_recording(recording.to_string().as_bytes())?;
        let now = Stamp::from_iso("2026-12-03T13:10:00.000Z").unwrap();

        // T3 Code flags both the side chat and the thread that owns it.
        let (view, _) = View::derive(&shell.threads, None, now);
        assert_eq!(view.needs, 2);
        assert_eq!(
            view.most_urgent.as_ref().unwrap().state,
            Attention::Approval
        );
        Ok(())
    }

    #[test]
    fn a_side_chats_own_approval_marks_its_parent() -> Result<()> {
        let recorded: Value = serde_json::from_slice(SNAPSHOT)?;
        let threads = &recorded["snapshot"]["threads"];
        let owner = threads[10].clone();
        let mut side_chat = threads[0].clone();
        side_chat["lineage"]["parentThreadId"] = owner["id"].clone();
        side_chat["lineage"]["sideChat"] = true.into();
        let recording = json!({"snapshotSequence": 82, "threads": [owner, side_chat]});
        let (shell, _) = read_recording(recording.to_string().as_bytes())?;
        let now = Stamp::from_iso("2026-12-03T13:10:00.000Z").unwrap();
        assert_eq!(View::derive(&shell.threads, None, now).0.needs, 2);
        Ok(())
    }

    #[test]
    fn pooled_codex_weekly_weighs_plans_and_ignores_accounts_without_a_weekly_window() -> Result<()>
    {
        let mut recorded: Value = serde_json::from_slice(SNAPSHOT)?;
        let config = &mut recorded["serverConfig"];
        // Native login (Pro 200, its hub duplicate reports 49% used) and a Plus
        // account at 25%: T3 Code weighs them 20:1.
        config["providers"][0]["auth"]["label"] = "ChatGPT Pro 200 Subscription".into();
        let accounts = config["usageLimitSources"][0]["accounts"]
            .as_array_mut()
            .unwrap();
        accounts[1]["plan"] = "ChatGPT Plus Subscription".into();
        // A Free account reports a monthly window only, from long ago. It
        // contributes nothing weekly, so it cannot make the weekly tile stale.
        accounts.push(json!({
            "id": "codex-hub-free", "driver": "codex", "email": "free@example.invalid",
            "plan": "ChatGPT Free",
            "usageLimits": {"checkedAt": "2026-12-03T10:00:00.000Z", "windows": [
                {"id": "monthly", "kind": "monthly", "label": "Monthly", "usedPercent": 90,
                 "resetsAt": "2026-12-20T12:00:00.000Z"}
            ]}
        }));
        let (shell, server) = read_recording(recorded.to_string().as_bytes())?;
        let now = Stamp::from_iso("2026-12-03T13:10:00.000Z").unwrap();
        let weekly = View::derive(&shell.threads, server.as_ref(), now)
            .0
            .codex
            .unwrap()
            .weekly
            .unwrap();
        // (49 × 20 + 25 × 1) / 21 = 47.9% used.
        assert_eq!(weekly.left, 52);
        assert!(!weekly.stale);
        Ok(())
    }

    #[test]
    fn five_hour_requires_a_general_session_of_the_right_length() -> Result<()> {
        let mut recorded: Value = serde_json::from_slice(SNAPSHOT)?;
        let config = &mut recorded["serverConfig"];
        config["usageLimitSources"] = json!([]);
        let now = Stamp::from_iso("2026-12-03T13:10:00.000Z").context("now")?;
        for (driver, id) in [
            ("codex", "primary"),
            ("claudeAgent", "five_hour"),
            ("antigravity", "gemini-5h"),
        ] {
            let provider = &mut config["providers"][0];
            provider["driver"] = driver.into();
            provider["usageLimits"] = json!({
                "checkedAt": "2026-12-03T13:08:00.000Z",
                "windows": [
                    {"kind": "session", "id": id, "usedPercent": 99, "windowDurationMins": 60},
                    {"kind": "session", "id": "other", "usedPercent": 98},
                    {"kind": "session", "id": id, "usedPercent": 97, "modelIds": ["only-one"], "windowDurationMins": 300}
                ]
            });
            let read = |config: &Value| -> Result<Option<Reading>> {
                let config = serde_json::from_value(config.clone())?;
                Ok(window(&config, driver, "session", now).map(|(reading, _)| reading))
            };
            assert_eq!(read(config)?, None, "{driver}");
            // A native five-hour window can omit both its duration and its reset.
            config["providers"][0]["usageLimits"]["windows"]
                .as_array_mut()
                .context("windows")?
                .push(json!({"kind": "session", "id": id, "usedPercent": 40}));
            let reading = read(config)?.context("native five-hour window")?;
            assert_eq!(reading.left, 60, "{driver}");
            assert!(reading.reset.is_none());
        }
        Ok(())
    }

    #[test]
    fn malformed_reset_choices_keep_the_provider_and_other_choices() -> Result<()> {
        use crate::{Settings, WeeklySettings};

        let settings: WeeklySettings = serde_json::from_value(json!({
            "provider": "antigravity", "weekly_date": false, "clock": "12",
            "five_hour_time": "always", "weekly_time": "never"
        }))?;
        assert_eq!(
            settings.key(),
            Key::WeeklyLimit(
                Provider::Antigravity,
                ResetDisplay {
                    five_hour_time: Visibility::Always,
                    weekly_time: Visibility::Never,
                    ..Default::default()
                }
            )
        );
        Ok(())
    }

    #[test]
    fn reset_choices_apply_to_each_key_and_only_its_matching_window() -> Result<()> {
        use crate::{Settings, WeeklySettings};

        let dec_8 = Stamp::from_iso("2026-12-08T10:00:00Z").context("December")?;
        let now = dec_8
            .reset_day_from(Stamp::from_millis(0))
            .context("local midnight")?;
        let date = now.month_day().context("reset date")?;
        let time = |hour: u64| Some(now.after(Duration::from_secs(hour * 3600 + 4 * 60 + 9)));
        let mut view = View {
            codex: Some(Windows {
                five_hour: Some(Reading {
                    left: 81,
                    reset: time(14),
                    stale: false,
                }),
                weekly: Some(Reading {
                    left: 0,
                    reset: time(0),
                    stale: false,
                }),
            }),
            ..Default::default()
        };
        let resets = |view: &View, settings: Value| -> Result<_> {
            let settings: WeeklySettings = serde_json::from_value(settings)?;
            let Face::Limits(Provider::Codex, Some(windows)) =
                Face::for_key("limits", settings.key(), Ok(view), now).0
            else {
                anyhow::bail!("expected Codex limits");
            };
            let five = windows.five_hour.context("five-hour window")?;
            let week = windows.weekly.context("weekly window")?;
            Ok((five.reset_time, week.reset_time, week.reset_date))
        };
        let custom = json!({
            "five_hour_time": "always", "weekly_time": "never",
            "weekly_date": "at_zero", "clock": "12h"
        });
        assert_eq!(
            resets(&view, custom.clone())?,
            (Some("2:04:09 PM".into()), None, Some(date.clone()))
        );
        assert_eq!(
            resets(&view, json!({}))?,
            (None, Some("4m 09s".into()), Some(date.clone()))
        );
        assert_eq!(
            resets(&view, json!({"clock": "24h"}))?,
            (None, Some("00:04:09".into()), Some(date.clone()))
        );
        assert_eq!(
            resets(&view, json!({"clock": "12h", "weekly_date": "never"}))?,
            (None, Some("12:04:09 AM".into()), None)
        );

        // A stale zero no longer qualifies for At 0%, even when the
        // other window is freshly spent. Always can still show its reset.
        let windows = view.codex.as_mut().context("Codex")?;
        let five = windows.five_hour.as_mut().context("five-hour window")?;
        five.left = 0;
        five.reset = time(12);
        windows.weekly.as_mut().context("weekly window")?.stale = true;
        assert_eq!(
            resets(&view, custom)?,
            (Some("12:04:09 PM".into()), None, None)
        );
        assert_eq!(
            resets(&view, json!({}))?,
            (Some("12h 04m".into()), None, Some(date.clone()))
        );
        assert_eq!(
            resets(&view, json!({"clock": "24h"}))?,
            (Some("12:04:09".into()), None, Some(date.clone()))
        );
        assert_eq!(
            resets(
                &view,
                json!({"five_hour_time": "never", "weekly_time": "always", "clock":"24h"})
            )?,
            (None, Some("00:04:09".into()), Some(date))
        );
        Ok(())
    }

    #[test]
    fn weekly_keys_say_why_a_provider_is_not_current_in_priority_order() -> Result<()> {
        const FRESH: &str = "2026-12-03T13:10:00.000Z";
        // Every report in the fixture is over 15 minutes old by now.
        const OLD: &str = "2026-12-03T14:00:00.000Z";
        let view = |now: &str, edit: &dyn Fn(&mut Value)| -> Result<View> {
            let mut recorded: Value = serde_json::from_slice(SNAPSHOT)?;
            edit(&mut recorded["serverConfig"]);
            let (shell, server) = read_recording(recorded.to_string().as_bytes())?;
            let now = Stamp::from_iso(now).unwrap();
            Ok(View::derive(&shell.threads, server.as_ref(), now).0)
        };
        let codex = |view: &View| {
            Face::for_key(
                "weekly",
                Key::WeeklyLimit(Provider::Codex, ResetDisplay::default()),
                Ok(view),
                Stamp::from_iso(FRESH).unwrap(),
            )
            .0
        };
        let percent = |view: &View| match codex(view) {
            Face::Limits(
                _,
                Some(Windows {
                    weekly: Some(WindowFace { left, stale, .. }),
                    ..
                }),
            ) => Some((left, stale)),
            _ => None,
        };
        let no_hub = |config: &mut Value| {
            config.as_object_mut().unwrap().remove("usageLimitSources");
        };

        // A fine provider shows its pooled percentage.
        let fine = view(FRESH, &|_| {})?;
        assert_eq!((fine.codex_trouble, fine.claude_trouble), (None, None));
        assert_eq!(percent(&fine), Some((63, false)));

        // Signed out, error and down show although a hub still reports fresh
        // numbers: the owner cannot run that provider.
        for (edit, expected) in [
            (
                &(|c: &mut Value| c["providers"][0]["auth"]["status"] = "unauthenticated".into())
                    as &dyn Fn(&mut Value),
                Trouble::SignedOut,
            ),
            (
                &|c| c["providers"][0]["status"] = "error".into(),
                Trouble::Error,
            ),
            (
                &|c| c["providers"][0]["installed"] = false.into(),
                Trouble::Down,
            ),
            (
                &|c| c["providers"][0]["enabled"] = false.into(),
                Trouble::Down,
            ),
            // The first matching status wins: signed out over error, and a
            // provider that reports an error over one that is not installed.
            (
                &|c| {
                    c["providers"][0]["auth"]["status"] = "unauthenticated".into();
                    c["providers"][0]["status"] = "error".into();
                },
                Trouble::SignedOut,
            ),
            (
                &|c| {
                    c["providers"][0]["installed"] = false.into();
                    c["providers"][0]["status"] = "error".into();
                },
                Trouble::Error,
            ),
        ] {
            let shown = view(FRESH, edit)?;
            assert_eq!(shown.codex_trouble, Some(expected));
            assert_eq!(
                codex(&shown),
                Face::LimitsTrouble(Provider::Codex, expected)
            );
            assert!(
                shown
                    .codex
                    .and_then(|windows| windows.weekly)
                    .is_some_and(|weekly| !weekly.stale),
                "a fresh figure exists"
            );
            assert_eq!(shown.claude_trouble, None);
        }

        // One working instance is enough: Claude has two, and both must be signed out.
        let one = view(FRESH, &|c| {
            c["providers"][1]["auth"]["status"] = "unauthenticated".into()
        })?;
        assert_eq!(one.claude_trouble, None);
        let both = view(FRESH, &|c| {
            c["providers"][1]["auth"]["status"] = "unauthenticated".into();
            c["providers"][2]["auth"]["status"] = "unauthenticated".into();
        })?;
        assert_eq!(both.claude_trouble, Some(Trouble::SignedOut));

        // A failed or blocked limits read matters only when no fresh figure is left.
        let probe_failed = |c: &mut Value| {
            c["providers"][0]["usageLimits"] = json!({
                "checkedAt": FRESH, "windows": [], "unavailable": {"reason": "probeFailed"}
            })
        };
        let needs_access = |c: &mut Value| {
            c["providers"][0]["usageLimits"] = json!({
                "checkedAt": FRESH, "windows": [], "needsUsageAccess": true
            })
        };
        let hub_error =
            |c: &mut Value| c["usageLimitSources"][0]["error"] = "hub unreachable".into();
        assert_eq!(view(FRESH, &probe_failed)?.codex_trouble, None);
        assert_eq!(view(FRESH, &needs_access)?.codex_trouble, None);
        assert_eq!(view(FRESH, &hub_error)?.codex_trouble, None);
        // A weekly reset must not hide a fresh session behind a hub error.
        let partial = view(FRESH, &|c| {
            hub_error(c);
            c["usageLimitSources"][0]["accounts"][0]["usageLimits"]["windows"] = json!([
                {"id": "secondary", "kind": "weekly", "usedPercent": 100, "resetsAt": FRESH},
                {"id": "primary", "kind": "session", "usedPercent": 20, "windowDurationMins": 300}
            ]);
        })?;
        assert_eq!(partial.codex_trouble, None);
        assert!(matches!(
            codex(&partial),
            Face::Limits(
                _,
                Some(Windows {
                    five_hour: Some(WindowFace {
                        left: 80,
                        stale: false,
                        ..
                    }),
                    weekly: Some(WindowFace { stale: true, .. }),
                })
            )
        ));
        let failed = view(FRESH, &|c| {
            no_hub(c);
            probe_failed(c);
        })?;
        assert_eq!(failed.codex_trouble, Some(Trouble::Error));
        assert_eq!(percent(&failed), None);
        let blocked = view(FRESH, &|c| {
            no_hub(c);
            needs_access(c);
        })?;
        assert_eq!(blocked.codex_trouble, Some(Trouble::NoAccess));
        assert_eq!(view(OLD, &hub_error)?.codex_trouble, Some(Trouble::Error));
        // A failed read outranks a blocked one. A disabled provider's old reports
        // do not count, so it is down, not failing.
        let both = |c: &mut Value| {
            no_hub(c);
            needs_access(c);
            c["providers"][0]["usageLimits"]["unavailable"] = json!({"reason": "probeFailed"});
        };
        assert_eq!(view(FRESH, &both)?.codex_trouble, Some(Trouble::Error));
        let down = view(FRESH, &|c| {
            both(c);
            c["providers"][0]["enabled"] = false.into();
        })?;
        assert_eq!(down.codex_trouble, Some(Trouble::Down));

        // An old reading alone is stale, not a provider error.
        let stale = view(OLD, &|_| {})?;
        assert_eq!(stale.codex_trouble, None);
        assert_eq!(percent(&stale), Some((63, true)));
        Ok(())
    }

    #[test]
    fn a_weekly_key_names_its_provider_by_t3_codes_driver() -> Result<()> {
        for (name, provider) in [
            ("codex", Provider::Codex),
            ("claudeAgent", Provider::ClaudeAgent),
            ("antigravity", Provider::Antigravity),
        ] {
            assert_eq!(serde_json::from_value::<Provider>(json!(name))?, provider);
        }
        assert!(serde_json::from_value::<Provider>(json!("gemini")).is_err());
        Ok(())
    }

    #[test]
    fn antigravity_shows_the_gemini_five_hour_and_weekly_windows_not_claude_and_gpts() -> Result<()>
    {
        const CHECKED: &str = "2026-12-09T09:37:00.000Z";
        // The Antigravity provider as T3 Code 0.1.14 sends it: its shipped
        // antigravityUsageOutputToLimits (apps/server/src/provider/
        // antigravityUsageLimits.ts) and makeUsageLimits (packages/
        // provider-core/src/server/usageLimits.ts, sorted by kind, then ID) over
        // `agy usage --json` 1.5.27: Gemini 94% and 64% left, Claude and GPT
        // untouched, so without a reset.
        let antigravity = json!({
            "instanceId": "antigravity", "driver": "antigravity", "enabled": true,
            "installed": true, "version": "1.5.27", "status": "ready",
            "auth": {"status": "authenticated", "email": "gemini@example.invalid"},
            "checkedAt": CHECKED,
            "usageLimits": {"checkedAt": CHECKED, "windows": [
                {"id": "3p-5h", "kind": "session", "label": "Claude and GPT models · 5-hour",
                 "usedPercent": 0, "windowDurationMins": 300},
                {"id": "gemini-5h", "kind": "session", "label": "Gemini Models · 5-hour",
                 "usedPercent": 6.286_466_121_673_584, "resetsAt": "2026-12-09T12:42:05.000Z",
                 "windowDurationMins": 300},
                {"id": "3p-weekly", "kind": "weekly", "label": "Claude and GPT models · Weekly",
                 "usedPercent": 0, "windowDurationMins": 10080},
                {"id": "gemini-weekly", "kind": "weekly", "label": "Gemini Models · Weekly",
                 "usedPercent": 36.120_128_631_591_8, "resetsAt": "2026-12-15T09:41:38.000Z",
                 "windowDurationMins": 10080}
            ]}
        });
        let face = |edit: &dyn Fn(&mut Value)| -> Result<Face> {
            let mut recorded: Value = serde_json::from_slice(SNAPSHOT)?;
            let mut provider = antigravity.clone();
            edit(&mut provider);
            recorded["serverConfig"]["providers"]
                .as_array_mut()
                .context("providers")?
                .push(provider);
            let (shell, server) = read_recording(recorded.to_string().as_bytes())?;
            let now = Stamp::from_iso("2026-12-09T09:40:00.000Z").context("now")?;
            let (view, _) = View::derive(&shell.threads, server.as_ref(), now);
            Ok(Face::for_key(
                "gemini",
                Key::WeeklyLimit(
                    Provider::Antigravity,
                    ResetDisplay {
                        clock: Clock::Hour24,
                        ..Default::default()
                    },
                ),
                Ok(&view),
                now,
            )
            .0)
        };
        let five_hour_reset = Clock::Hour24.format(
            Stamp::from_iso("2026-12-09T12:42:05.000Z").context("reset")?,
            Stamp::from_millis(0),
            &mut None,
        );
        let weekly_reset = Stamp::from_iso("2026-12-15T09:41:38.000Z").context("reset")?;
        let five_hour = |left, reset_time| WindowFace {
            left,
            reset_date: None,
            reset_time,
            stale: false,
        };
        let weekly = WindowFace {
            left: 64,
            reset_date: weekly_reset.month_day(),
            reset_time: None,
            stale: false,
        };
        assert!(
            five_hour_reset
                .as_deref()
                .is_some_and(|time| time.len() == 8
                    && time.as_bytes()[2] == b':'
                    && time.ends_with(":05")),
            "{five_hour_reset:?} is a time of day"
        );
        assert_eq!(
            face(&|_| {})?,
            Face::Limits(
                Provider::Antigravity,
                Some(Windows {
                    five_hour: Some(five_hour(94, None)),
                    weekly: Some(weekly.clone()),
                })
            )
        );

        // A spent five-hour window still says when it comes back.
        assert_eq!(
            face(&|provider| provider["usageLimits"]["windows"][1]["usedPercent"] = 100.into())?,
            Face::Limits(
                Provider::Antigravity,
                Some(Windows {
                    five_hour: Some(five_hour(0, five_hour_reset)),
                    weekly: Some(weekly),
                })
            )
        );

        // Antigravity's trouble is its own, as the other weekly keys'.
        assert_eq!(
            face(&|provider| provider["auth"]["status"] = "unauthenticated".into())?,
            Face::LimitsTrouble(Provider::Antigravity, Trouble::SignedOut)
        );

        // T3 Code reads Antigravity's limits only after its own Google
        // sign-in, even while the provider's threads run; until then it
        // reports them unavailable with its sign-in message
        // (makeAntigravityUsageProbe, SIGN_IN_MESSAGE). The owner is signed
        // in, so the key says T3 Code does not share the limits.
        assert_eq!(
            face(&|provider| {
                provider["usageLimits"] = json!({
                    "checkedAt": CHECKED, "windows": [],
                    "unavailable": {"reason": "unsupported",
                        "message": "Sign in with Google to see Antigravity limits."}
                });
            })?,
            Face::LimitsTrouble(Provider::Antigravity, Trouble::NotShared)
        );
        Ok(())
    }

    #[test]
    fn codex_and_claude_show_their_general_five_hour_and_weekly_windows() -> Result<()> {
        const NOW: &str = "2026-12-03T13:10:00.000Z";
        let face = |driver: Provider, edit: &dyn Fn(&mut Value)| -> Result<Face> {
            let mut recorded: Value = serde_json::from_slice(SNAPSHOT)?;
            edit(&mut recorded["serverConfig"]);
            let (shell, server) = read_recording(recorded.to_string().as_bytes())?;
            let now = Stamp::from_iso(NOW).context("now")?;
            let (view, _) = View::derive(&shell.threads, server.as_ref(), now);
            let display = ResetDisplay {
                five_hour_time: Visibility::Always,
                weekly_time: Visibility::Always,
                clock: Clock::Hour24,
                ..Default::default()
            };
            Ok(Face::for_key("limits", Key::WeeklyLimit(driver, display), Ok(&view), now).0)
        };
        let window = |left, reset: &str, stamp: &str| -> Result<Option<WindowFace>> {
            let stamp = Stamp::from_iso(stamp).context(stamp.to_owned())?;
            Ok(Some(WindowFace {
                left,
                reset_date: (reset == "date").then(|| stamp.month_day()).flatten(),
                reset_time: Clock::Hour24.format(stamp, Stamp::from_millis(0), &mut None),
                stale: false,
            }))
        };

        // Codex as T3 Code sends it: `primary` is the five-hour session
        // window (300 minutes), `secondary` the weekly one. The native login
        // is the newest report of its identity, so it replaces its hub
        // duplicate; the other hub account reports a weekly window that
        // happens to be called `primary`, which is not a five-hour window.
        let codex = face(Provider::Codex, &|config| {
            config["providers"][0]["usageLimits"] = json!({
                "checkedAt": "2026-12-03T13:08:00.000Z",
                "windows": [
                    {"id": "primary", "kind": "session", "label": "5 hours", "usedPercent": 20,
                     "resetsAt": "2026-12-03T16:30:00.000Z", "windowDurationMins": 300},
                    {"id": "secondary", "kind": "weekly", "label": "Weekly", "usedPercent": 41,
                     "resetsAt": "2026-12-06T12:00:00.000Z", "windowDurationMins": 10080}
                ]
            });
        })?;
        // The weekly windows of both logins pool: (41 + 25) / 2 used.
        assert_eq!(
            codex,
            Face::Limits(
                Provider::Codex,
                Some(Windows {
                    five_hour: window(80, "time", "2026-12-03T16:30:00.000Z")?,
                    weekly: window(67, "date", "2026-12-05T12:00:00.000Z")?,
                })
            )
        );

        // Claude as T3 Code sends it: `five_hour` beside `seven_day`, and
        // model-named weekly windows (`claudeUsageResponseToLimits`'
        // `scopedWindow`), which carry no `modelIds`. Those are not the weekly
        // window, even when they come first.
        let claude = face(Provider::ClaudeAgent, &|config| {
            config["providers"][2]["usageLimits"]["windows"] = json!([
                {"id": "seven_day_fable", "kind": "weekly", "label": "Weekly · Fable",
                 "usedPercent": 97, "resetsAt": "2026-12-06T12:00:00.000Z",
                 "windowDurationMins": 10080},
                {"id": "seven_day_sonnet", "kind": "weekly", "label": "Weekly · Sonnet",
                 "usedPercent": 99, "resetsAt": "2026-12-06T12:00:00.000Z",
                 "windowDurationMins": 10080},
                {"id": "five_hour", "kind": "session", "label": "5 hours", "usedPercent": 35,
                 "resetsAt": "2026-12-03T17:15:00.000Z", "windowDurationMins": 300},
                {"id": "seven_day", "kind": "weekly", "label": "Weekly", "usedPercent": 78,
                 "resetsAt": "2026-12-08T12:00:00.000Z", "windowDurationMins": 10080}
            ]);
        })?;
        assert_eq!(
            claude,
            Face::Limits(
                Provider::ClaudeAgent,
                Some(Windows {
                    five_hour: window(65, "time", "2026-12-03T17:15:00.000Z")?,
                    weekly: window(22, "date", "2026-12-08T12:00:00.000Z")?,
                })
            )
        );
        Ok(())
    }
}
