use std::{
    cmp::Reverse,
    collections::{BTreeMap, HashMap, HashSet},
    sync::Arc,
    time::Duration,
};

use anyhow::Result;
use tokio::time::Instant;

use crate::{
    config::{Count, KEYS, Key, Provider},
    device::{ButtonTargets, Deck, ThreadLink},
    render::Renderer,
    t3::protocol::{AccountIdentity, Limits, ServerConfig, Stamp, Status, Thread, Window},
};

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

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct View {
    pub environment_id: String,
    pub working: usize,
    pub needs: usize,
    pub plan: usize,
    pub failed: usize,
    pub done_unseen: usize,
    pub unread: usize,
    pub newest_unread: Option<Target>,
    pub most_urgent: Option<Target>,
    pub codex_weekly: Option<Weekly>,
    pub claude_weekly: Option<Weekly>,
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
            for (driver, reading) in [
                ("codex", &mut view.codex_weekly),
                ("claudeAgent", &mut view.claude_weekly),
            ] {
                if let Some((weekly, reset)) = weekly(config, driver, now) {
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
            let status_snoozed =
                snoozed(thread, now, status_waiting, runtime == Some(Status::Failed));
            let activity_snoozed = snoozed(
                thread,
                now,
                child_request.is_some(),
                thread.status == Status::Failed,
            );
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
                    && (thread.limit_recovery.is_some()
                        || (runtime == Some(Status::Failed)
                            && thread.last_error_class.as_deref() == Some("usage_limit")))
                {
                    // A quota-limited thread has its own sidebar state.
                } else if runtime == Some(Status::Failed) {
                    view.failed += 1;
                } else if runtime.is_some_and(Status::active) || held_by_background(thread) {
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
                .min_by_key(|state| attention_rank(*state, false));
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
                    Reverse(completed.unwrap_or(thread.updated_at)),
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
                    active_since(thread).unwrap_or(thread.updated_at)
                } else {
                    thread.updated_at
                };
                let order = (
                    attention_rank(state, unseen),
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

    pub fn target(&self, key: Key) -> Option<&Target> {
        match key {
            Key::Unseen => self.newest_unread.as_ref(),
            Key::MostUrgent => self.most_urgent.as_ref(),
            _ => None,
        }
    }
}

fn attention_rank(state: Attention, unseen: bool) -> u8 {
    match state {
        Attention::Approval => 0,
        Attention::Question => 1,
        Attention::Failed | Attention::Done => {
            if unseen {
                4
            } else {
                5
            }
        }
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
        .unwrap_or_else(|| thread.status.terminal().then_some(thread.updated_at))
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

fn snoozed(thread: &Thread, now: Stamp, lifted: bool, failed: bool) -> bool {
    thread.snoozed_until.is_some_and(|until| until > now)
        && !lifted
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
        && (!failed
            || thread.snoozed_at.is_some_and(|start| {
                let failure = if thread.status == Status::Failed {
                    completion(thread).unwrap_or(thread.updated_at)
                } else {
                    thread.updated_at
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
                let reported = window.reset()?.0;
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
                let weekly = spent.reset()?.0;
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
            let (stamp, date) = window.reset()?;
            Some((
                (window.used_percent * weight / total).round() < 1.0,
                stamp,
                date,
            ))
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
    let expiry = status_expiry.map(|age| {
        resets
            .iter()
            .map(|(_, stamp, _)| *stamp)
            .fold(age, Stamp::min)
    });
    let stale = expiry.is_none_or(|expiry| expiry <= now);
    let reset_date = resets
        .into_iter()
        .min()
        .and_then(|(_, stamp, date)| stamp.month_day(date));
    Some((
        Weekly {
            left,
            reset_date,
            stale,
        },
        expiry.filter(|_| !stale),
    ))
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Face {
    Empty,
    Offline,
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
}

impl Face {
    pub fn for_key(key: Key, view: Option<&View>) -> Self {
        if matches!(key, Key::Empty) {
            return Self::Empty;
        }
        let Some(view) = view else {
            return Self::Offline;
        };
        match key {
            Key::Empty => Self::Empty,
            Key::Count { state } => Self::Count(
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
            Key::WeeklyLimit { provider } => Self::Weekly(
                provider,
                match provider {
                    Provider::Codex => view.codex_weekly.clone(),
                    Provider::ClaudeAgent => view.claude_weekly.clone(),
                },
            ),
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

const BLINK: Duration = Duration::from_millis(500);
type Jpeg = Arc<[u8]>;

pub struct Controller<D> {
    deck: D,
    keys: [Key; KEYS],
    button_targets: ButtonTargets,
    renderer: Renderer,
    faces: [Face; KEYS],
    frames: HashMap<Face, (Jpeg, Option<Jpeg>)>,
    shown: [Option<Jpeg>; KEYS],
    alternate: bool,
    deadline: Option<Instant>,
}

impl<D: Deck> Controller<D> {
    pub fn new(deck: D, keys: [Key; KEYS], button_targets: ButtonTargets) -> Result<Self> {
        Ok(Self {
            deck,
            keys,
            button_targets,
            renderer: Renderer::new()?,
            faces: std::array::from_fn(|_| Face::Empty),
            frames: HashMap::new(),
            shown: Default::default(),
            alternate: false,
            deadline: None,
        })
    }

    pub fn update(&mut self, view: Option<&View>, now: Instant) -> Result<()> {
        let faces = self.keys.map(|key| Face::for_key(key, view));
        self.frames.retain(|face, _| faces.contains(face));
        for face in &faces {
            if !self.frames.contains_key(face) {
                let primary = self.renderer.jpeg(face, false)?.into();
                let alternate = face
                    .blinks()
                    .then(|| self.renderer.jpeg(face, true))
                    .transpose()?
                    .map(Arc::from);
                self.frames.insert(face.clone(), (primary, alternate));
            }
        }
        self.faces = faces;
        if self.faces.iter().any(Face::blinks) {
            self.deadline.get_or_insert(now + BLINK);
        } else {
            self.deadline = None;
            self.alternate = false;
        }
        self.write(false, view)
    }

    pub fn blink_deadline(&self) -> Option<Instant> {
        self.deadline
    }

    pub fn tick(&mut self, now: Instant) -> Result<()> {
        if self.deadline.is_some_and(|deadline| now >= deadline) {
            self.alternate = !self.alternate;
            self.deadline = Some(now + BLINK);
            self.write(true, None)?;
        }
        Ok(())
    }

    fn write(&mut self, blink_only: bool, view: Option<&View>) -> Result<()> {
        for (index, face) in self.faces.iter().enumerate() {
            let (primary, alternate) = &self.frames[face];
            if blink_only && alternate.is_none() {
                continue;
            }
            let next = if self.alternate {
                alternate.as_ref().unwrap_or(primary)
            } else {
                primary
            };
            if self.shown[index].as_deref() != Some(next.as_ref()) {
                self.deck.set_key_image(index as u8, next)?;
                self.shown[index] = Some(next.clone());
            }
            // Publish the new destination after the corresponding image has
            // been written. The input thread captures it before queuing a press.
            let key = self.keys[index];
            if !blink_only && matches!(key, Key::Unseen | Key::MostUrgent) {
                let target = view.and_then(|view| {
                    view.target(key).map(|target| ThreadLink {
                        environment_id: view.environment_id.clone(),
                        thread_id: target.id.clone(),
                    })
                });
                self.button_targets.show(index, target);
            }
        }
        Ok(())
    }
}
