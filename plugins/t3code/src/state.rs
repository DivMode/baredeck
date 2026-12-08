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
        Window,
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

/// Whose weekly limit a key shows (the core's `config::Provider`).
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "camelCase")]
pub enum Provider {
    #[default]
    Codex,
    ClaudeAgent,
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
    WeeklyLimit(Provider),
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

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Weekly {
    pub left: u8,
    pub reset_date: Option<String>,
    pub stale: bool,
}

/// Why a weekly-limit key cannot show a usable figure, apart from the figure
/// merely being old. The variants are in the order the key reports them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Trouble {
    SignedOut,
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
    pub codex_weekly: Option<Weekly>,
    pub claude_weekly: Option<Weekly>,
    pub codex_trouble: Option<Trouble>,
    pub claude_trouble: Option<Trouble>,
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
                ("codex", &mut view.codex_weekly, &mut view.codex_trouble),
                (
                    "claudeAgent",
                    &mut view.claude_weekly,
                    &mut view.claude_trouble,
                ),
            ] {
                let figure = weekly(config, driver, now);
                *trouble = trouble_of(config, driver, figure.as_ref().map(|(weekly, _)| weekly));
                if let Some((weekly, reset)) = figure {
                    *reading = Some(weekly);
                    wake = wake.into_iter().chain(reset).min();
                }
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

// T3 Code (MIT), packages/shared/src/usageLimits.ts, CODEX_PLAN_CAPACITY.
// Claude's published plan multipliers describe the session allowance only.
fn weekly_capacity(driver: &str, plan: &str) -> Option<f64> {
    match (driver, plan) {
        ("codex", "ChatGPT Plus Subscription") => Some(1.0),
        ("codex", "ChatGPT Pro 100 Subscription") => Some(5.0),
        ("codex", "ChatGPT Pro 200 Subscription") => Some(20.0),
        _ => None,
    }
}

// Turnkey (MIT), src/core/usage/{limits,limitsView}.ts. Pool the local
// environment's native and hub accounts without counting one login twice.
fn weekly(config: &ServerConfig, driver: &str, now: Stamp) -> Option<(Weekly, Option<Stamp>)> {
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
    let weekly = windows().find(|window| {
        window.kind == "weekly"
            && window.model_ids.is_none()
            && (driver != "claudeAgent" || matches!(window.id.as_str(), "seven_day" | "weekly"))
    })?;
    let members: Vec<_> = reports
        .iter()
        .filter_map(|(account, limits)| {
            let window = limits
                .windows
                .iter()
                .find(|window| window.model_ids.is_none() && same_pool(window, weekly))?;
            Some((*account, *limits, window))
        })
        .collect();
    // T3 Code (MIT), packages/shared/src/usageLimits.ts, collectLimitPools:
    // weight each member by its plan's capacity when every plan is known,
    // otherwise count each member once.
    let capacities: Option<Vec<f64>> = members
        .iter()
        .map(|(account, _, _)| weekly_capacity(driver, account.plan?))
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
    // Only the reports that supplied the weekly window decide its freshness.
    let status_expiry = members
        .iter()
        .map(|(_, limits, _)| Stamp::from_iso(&limits.checked_at))
        .min()
        .flatten()
        .map(|checked| checked.after(max_age));
    let expiry =
        status_expiry.map(|age| resets.iter().map(|(_, stamp)| *stamp).fold(age, Stamp::min));
    let stale = expiry.is_none_or(|expiry| expiry <= now);
    let reset_date = resets
        .into_iter()
        .min()
        .and_then(|(_, stamp)| stamp.month_day());
    Some((
        Weekly {
            left,
            reset_date,
            stale,
        },
        expiry.filter(|_| !stale),
    ))
}

// ServerProvider in T3 Code's packages/contracts/src/server.ts. A provider is
// fine when any enabled instance of its driver is installed, ready or warning,
// and not signed out. Otherwise the owner cannot run it, which the key shows
// even while a hub still reports fresh numbers. A failed or blocked limits read
// (packages/contracts/src/providerUsageLimits.ts; wording after limitsNotice in
// packages/shared/src/usageLimitsCopy.ts) matters only when no fresh figure is
// left to show. Priority: signed out, error, down, no access.
fn trouble_of(config: &ServerConfig, driver: &str, weekly: Option<&Weekly>) -> Option<Trouble> {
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
    let fresh = weekly.is_some_and(|weekly| !weekly.stale);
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
    if !instances.is_empty() && instances.iter().all(signed_out) {
        Some(Trouble::SignedOut)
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
    Weekly(Provider, Option<Weekly>),
    WeeklyTrouble(Provider, Trouble),
    Control(ControlFace),
    ControlResult(&'static str),
    ControlReview(ReviewFace),
}

impl Face {
    /// What the key `context`, a `key`, shows while T3 Code shows `state`.
    pub fn for_key(context: &str, key: Key, state: Result<&View, Offline>) -> Self {
        let view = match state {
            Ok(view) => view,
            Err(reason) => return Self::Offline(reason),
        };
        if let Some(control) = Control::for_key(key) {
            let Some(controls) = &view.controls else {
                return Self::Offline(Offline::Unknown);
            };
            // Only a send key reviews; a review left from a send key whose
            // settings changed is not another key's.
            if matches!(key, Key::Send(_))
                && let Some((slot, review)) = &controls.review
                && slot == context
            {
                return Self::ControlReview(review.clone());
            }
            return controls.feedback.get(context).copied().map_or_else(
                || Self::Control(controls.faces[control.index()].clone()),
                Self::ControlResult,
            );
        }
        match key {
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
            Key::WeeklyLimit(provider) => {
                let (weekly, trouble) = match provider {
                    Provider::Codex => (&view.codex_weekly, view.codex_trouble),
                    Provider::ClaudeAgent => (&view.claude_weekly, view.claude_trouble),
                };
                trouble.map_or_else(
                    || Self::Weekly(provider, weekly.clone()),
                    |trouble| Self::WeeklyTrouble(provider, trouble),
                )
            }
            #[expect(
                clippy::unreachable,
                reason = "Control::for_key returns a control for each of these keys, handled above"
            )]
            Key::New | Key::Model | Key::Effort | Key::Send(_) | Key::Plan => {
                unreachable!("handled by control faces")
            }
        }
    }

    pub fn blinks(&self) -> bool {
        match self {
            Self::Count(Count::Needs, count) | Self::Overview { needs: count, .. } => *count > 0,
            Self::Urgent(Some((_, _, waiting))) => *waiting,
            _ => false,
        }
    }
}
