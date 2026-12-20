//! What T3 Code sends over its WebSocket, as BareDeck's core reads it
//! (`src/t3/protocol.rs`): the shell and server config the monitoring keys
//! show, with the models, projects and settings the controls use.

use std::{
    collections::BTreeMap,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Result, ensure};
use serde::{Deserialize, Deserializer, Serialize, de::Error};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Stamp(i64);

impl Stamp {
    pub fn from_millis(millis: i64) -> Self {
        Self(millis)
    }

    #[expect(
        clippy::cast_possible_truncation,
        reason = "milliseconds since 1970 fit in i64 for millions of years"
    )]
    pub fn now() -> Self {
        Self(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as i64,
        )
    }

    pub fn until(self, later: Self) -> Duration {
        Duration::from_millis(u64::try_from(later.0 - self.0).unwrap_or(0))
    }

    #[expect(
        clippy::cast_possible_truncation,
        reason = "callers add deadlines of seconds to minutes, far below i64 milliseconds"
    )]
    pub fn after(self, duration: Duration) -> Self {
        Self(self.0 + duration.as_millis() as i64)
    }

    pub fn from_iso(raw: &str) -> Option<Self> {
        use toml_datetime::Offset;
        let value: toml_datetime::Datetime = raw.parse().ok()?;
        let (date, time, offset) = (value.date?, value.time?, value.offset?);
        let year = i64::from(date.year);
        let leap_days_before = |year: i64| {
            let previous = year - 1;
            previous.div_euclid(4) - previous.div_euclid(100) + previous.div_euclid(400)
        };
        let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
        let days_before_month = [0, 31, 59, 90, 120, 151, 181, 212, 243, 273, 304, 334];
        let days = 365 * (year - 1970) + leap_days_before(year) - leap_days_before(1970)
            + days_before_month[usize::from(date.month - 1)]
            + i64::from(date.day - 1)
            + i64::from(leap && date.month > 2);
        let offset = match offset {
            Offset::Z => 0,
            Offset::Custom { minutes } => i64::from(minutes),
        };
        let seconds = days * 86400
            + i64::from(time.hour) * 3600
            + (i64::from(time.minute) - offset) * 60
            + i64::from(time.second.unwrap_or_default());
        Some(Self(
            seconds * 1000 + i64::from(time.nanosecond.unwrap_or_default() / 1_000_000),
        ))
    }

    /// The local calendar day of this instant, such as "Dec 8".
    pub fn month_day(self) -> Option<String> {
        const MONTHS: [&str; 12] = [
            "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
        ];
        let local = local_time(self.0.div_euclid(1000))?;
        Some(format!("{} {}", MONTHS.get(local.month)?, local.day))
    }

    /// The first instant from `now` on this reset's local date. The offset
    /// at midnight can differ from the reset's (daylight saving), so look
    /// for the date boundary with the same conversion that draws the date.
    pub fn reset_day_from(self, now: Self) -> Option<Self> {
        let date = |seconds| {
            let local = local_time(seconds)?;
            Some((local.year, local.month, local.day))
        };
        let mut before = now.0.div_euclid(1000);
        let mut on_day = self.0.div_euclid(1000);
        let reset_date = date(on_day)?;
        if date(before)? == reset_date {
            return Some(now);
        }
        if now > self {
            return None;
        }
        while on_day - before > 1 {
            let middle = before.midpoint(on_day);
            if date(middle)? == reset_date {
                on_day = middle;
            } else {
                before = middle;
            }
        }
        Some(Self(on_day * 1000))
    }

    /// The local time of day, before a key chooses its clock format.
    pub fn time_of_day(self) -> Option<TimeOfDay> {
        let local = local_time(self.0.div_euclid(1000))?;
        Some(TimeOfDay {
            hour: local.hour,
            minute: local.minute,
            second: local.second,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TimeOfDay {
    pub hour: i32,
    pub minute: i32,
    pub second: i32,
}

/// An instant in the local time zone: the month from 0, the day of the
/// month from 1, and the hour, minute and second.
struct LocalTime {
    year: i32,
    month: usize,
    day: i32,
    hour: i32,
    minute: i32,
    second: i32,
}

#[cfg(unix)]
#[expect(
    unsafe_code,
    reason = "the local time zone is reached only through the C library's localtime_r"
)]
fn local_time(epoch_seconds: i64) -> Option<LocalTime> {
    use std::ffi::{c_char, c_int, c_long};
    use std::mem::MaybeUninit;

    // struct tm as Darwin's <_time.h> and glibc's and musl's <time.h> lay it out,
    // including the UTC offset and zone fields.
    #[repr(C)]
    struct Tm {
        second: c_int,
        minute: c_int,
        hour: c_int,
        day: c_int,
        month: c_int,
        year: c_int,
        weekday: c_int,
        yearday: c_int,
        isdst: c_int,
        offset: c_long,
        zone: *const c_char,
    }
    unsafe extern "C" {
        fn localtime_r(seconds: *const c_long, result: *mut Tm) -> *mut Tm;
    }

    let seconds: c_long = epoch_seconds;
    let mut result = MaybeUninit::<Tm>::uninit();
    // SAFETY: both pointers refer to live, correctly sized storage. On
    // success localtime_r initializes the output, and the zone pointer is
    // never read.
    let local = unsafe {
        if localtime_r(&seconds, result.as_mut_ptr()).is_null() {
            return None;
        }
        result.assume_init()
    };
    Some(LocalTime {
        year: local.year + 1900,
        month: usize::try_from(local.month).ok()?,
        day: local.day,
        hour: local.hour,
        minute: local.minute,
        second: local.second,
    })
}

#[cfg(windows)]
#[expect(
    unsafe_code,
    reason = "the local time zone is reached only through Win32 time calls"
)]
fn local_time(epoch_seconds: i64) -> Option<LocalTime> {
    use windows_sys::Win32::{
        Foundation::{FILETIME, SYSTEMTIME},
        System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime},
    };

    // FILETIME counts 100-nanosecond intervals since 1601-01-01 UTC.
    let ticks = u64::try_from(epoch_seconds.checked_add(11_644_473_600)?)
        .ok()?
        .checked_mul(10_000_000)?;
    #[expect(
        clippy::cast_possible_truncation,
        reason = "FILETIME holds the tick count's low and high 32 bits"
    )]
    let file_time = FILETIME {
        dwLowDateTime: ticks as u32,
        dwHighDateTime: (ticks >> 32) as u32,
    };
    // SAFETY: SYSTEMTIME is plain integers, for which all zeros is valid.
    let mut utc = unsafe { std::mem::zeroed::<SYSTEMTIME>() };
    // SAFETY: SYSTEMTIME is plain integers, for which all zeros is valid.
    let mut local = unsafe { std::mem::zeroed::<SYSTEMTIME>() };
    // SAFETY: both calls read and write only these live structs; a null
    // zone means the zone the user chose in Windows settings.
    let converted = unsafe {
        FileTimeToSystemTime(&file_time, &mut utc) != 0
            && SystemTimeToTzSpecificLocalTime(std::ptr::null(), &utc, &mut local) != 0
    };
    converted.then(|| LocalTime {
        year: i32::from(local.wYear),
        month: usize::from(local.wMonth) - 1,
        day: i32::from(local.wDay),
        hour: i32::from(local.wHour),
        minute: i32::from(local.wMinute),
        second: i32::from(local.wSecond),
    })
}

impl<'de> Deserialize<'de> for Stamp {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::from_iso(&raw).ok_or_else(|| D::Error::custom("invalid timestamp"))
    }
}

// The shell uses omitted timestamps to signal that clients should infer them;
// an explicit null means that the server knows there is no timestamp.
fn present<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    deserializer: D,
) -> Result<Option<Option<T>>, D::Error> {
    Option::deserialize(deserializer).map(Some)
}

#[derive(Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Idle,
    Preparing,
    Queued,
    Starting,
    Running,
    Waiting,
    Completed,
    Interrupted,
    Failed,
    Cancelled,
    RolledBack,
    #[serde(other)]
    Other,
}

impl Status {
    pub fn generating(self) -> bool {
        matches!(self, Self::Preparing | Self::Starting | Self::Running)
    }

    pub fn live(self) -> bool {
        self.generating() || self == Self::Waiting
    }

    pub fn active(self) -> bool {
        self.live() || self == Self::Queued
    }

    pub fn terminal(self) -> bool {
        matches!(
            self,
            Self::Idle
                | Self::Completed
                | Self::Interrupted
                | Self::Failed
                | Self::Cancelled
                | Self::RolledBack
        )
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Snapshot {
    snapshot_sequence: u64,
    threads: Vec<Thread>,
    #[serde(default)]
    projects: Vec<Project>,
}

#[derive(Deserialize)]
#[serde(tag = "kind")]
pub enum ShellItem {
    #[serde(rename = "snapshot", rename_all = "camelCase")]
    Snapshot {
        snapshot: Snapshot,
        resolved_repository_identity_roots: Option<Vec<String>>,
    },
    #[serde(rename = "thread.updated")]
    Updated {
        sequence: u64,
        location: Location,
        thread: Box<Thread>,
    },
    #[serde(rename = "thread.removed", rename_all = "camelCase")]
    Removed {
        sequence: u64,
        location: Location,
        thread_id: String,
    },
    #[serde(rename = "project.updated")]
    ProjectUpdated { sequence: u64, project: Project },
    #[serde(rename = "project.removed", rename_all = "camelCase")]
    ProjectRemoved { sequence: u64, project_id: String },
    #[serde(rename = "synchronized")]
    Synchronized,
    #[serde(rename = "snapshot-required")]
    SnapshotRequired,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Location {
    Active,
    Archive,
}

#[derive(Default)]
pub struct Shell {
    pub sequence: Option<u64>,
    pub threads: BTreeMap<String, Thread>,
    pub projects: BTreeMap<String, Project>,
}

impl Shell {
    pub fn replace(&mut self, snapshot: Snapshot) -> Result<()> {
        let mut threads = BTreeMap::new();
        for thread in snapshot.threads {
            ensure!(!thread.id.is_empty(), "empty shell thread ID");
            ensure!(
                threads.insert(thread.id.clone(), thread).is_none(),
                "duplicate shell thread"
            );
        }
        self.threads = threads;
        self.projects = snapshot
            .projects
            .into_iter()
            .map(|project| (project.id.clone(), project))
            .collect();
        self.sequence = Some(snapshot.snapshot_sequence);
        Ok(())
    }

    pub fn apply(&mut self, item: ShellItem) -> Result<bool> {
        let sequence = match &item {
            ShellItem::Snapshot {
                resolved_repository_identity_roots: Some(_),
                ..
            }
            | ShellItem::Synchronized => return Ok(false),
            ShellItem::Snapshot { .. } => None,
            ShellItem::SnapshotRequired => {
                anyhow::bail!("T3 Code requires a fresh shell subscription")
            }
            ShellItem::Updated { sequence, .. }
            | ShellItem::Removed { sequence, .. }
            | ShellItem::ProjectUpdated { sequence, .. }
            | ShellItem::ProjectRemoved { sequence, .. } => Some(*sequence),
        };
        if let Some(next) = sequence {
            let current = self
                .sequence
                .ok_or_else(|| anyhow::anyhow!("T3 Code sent a shell delta before the snapshot"))?;
            if next <= current {
                return Ok(false);
            }
            self.sequence = Some(next);
        }

        match item {
            ShellItem::Snapshot { snapshot, .. } => self.replace(snapshot)?,
            ShellItem::Updated {
                location: Location::Active,
                thread,
                ..
            } => {
                ensure!(!thread.id.is_empty(), "empty shell thread ID");
                self.threads.insert(thread.id.clone(), *thread);
            }
            ShellItem::Updated {
                location: Location::Archive,
                thread,
                ..
            } => {
                return Ok(self.threads.remove(&thread.id).is_some());
            }
            ShellItem::Removed {
                location: Location::Active,
                thread_id,
                ..
            } => {
                return Ok(self.threads.remove(&thread_id).is_some());
            }
            ShellItem::ProjectUpdated { project, .. } => {
                self.projects.insert(project.id.clone(), project);
            }
            ShellItem::ProjectRemoved { project_id, .. } => {
                return Ok(self.projects.remove(&project_id).is_some());
            }
            _ => return Ok(false),
        }
        Ok(true)
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Thread {
    pub id: String,
    pub title: String,
    pub status: Status,
    pub lineage: Lineage,
    pub creation_source: Option<String>,
    pub interaction_mode: String,
    pub project_id: Option<String>,
    pub model_selection: Option<ModelSelection>,
    #[serde(default, deserialize_with = "present")]
    pub opens: Option<Option<Opens>>,
    pub latest_run_id: Option<String>,
    pub active_run_id: Option<String>,
    pub active_provider_thread_id: Option<String>,
    pub latest_run_started_at: Option<Stamp>,
    pub latest_run_requested_at: Option<Stamp>,
    #[serde(default, deserialize_with = "present")]
    pub activity_run_status: Option<Option<Status>>,
    #[serde(default, deserialize_with = "present")]
    pub activity_run_started_at: Option<Option<Stamp>>,
    #[serde(default, deserialize_with = "present")]
    pub latest_run_completed_at: Option<Option<Stamp>>,
    pub last_visited_at: Option<Stamp>,
    pub last_error_class: Option<String>,
    pub pending_runtime_request: Option<RuntimeRequest>,
    #[serde(default)]
    pub pending_guest_message_count: u64,
    pub has_actionable_proposed_plan: bool,
    #[serde(default)]
    pub pending_background_tasks: Vec<Task>,
    #[serde(default)]
    pub blocked_on_thread_wait: bool,
    pub updated_at: WireStamp,
    pub deleted_at: Option<Stamp>,
    pub archived_at: Option<Stamp>,
    pub settled_override: Option<String>,
    pub snoozed_until: Option<Stamp>,
    pub snoozed_at: Option<Stamp>,
}

pub struct WireStamp {
    pub stamp: Stamp,
    pub iso: String,
}

impl<'de> Deserialize<'de> for WireStamp {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let iso = String::deserialize(deserializer)?;
        let stamp = Stamp::from_iso(&iso).ok_or_else(|| D::Error::custom("invalid timestamp"))?;
        Ok(Self { stamp, iso })
    }
}

impl Thread {
    pub fn opened_at(&self) -> Option<Stamp> {
        match &self.opens {
            Some(opens) => opens
                .as_ref()
                .map(|opens| Stamp::from_millis(opens.opened_at)),
            None => self.last_visited_at,
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Opens {
    opened_at: i64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Project {
    id: String,
    pub default_model_selection: Option<ModelSelection>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ModelSelection {
    pub instance_id: String,
    pub model: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<ModelOption>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct ModelOption {
    pub id: String,
    pub value: OptionValue,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(untagged)]
pub enum OptionValue {
    Text(String),
    Toggle(bool),
}

impl OptionValue {
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::Text(value) => Some(value),
            Self::Toggle(_) => None,
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Lineage {
    pub parent_thread_id: Option<String>,
    pub relationship_to_parent: Option<String>,
    #[serde(default)]
    pub side_chat: bool,
}

#[derive(Deserialize)]
pub struct RuntimeRequest {
    pub kind: String,
    pub blocking: Option<bool>,
    #[serde(rename = "createdAt")]
    pub created_at: Option<String>,
    #[serde(default, rename = "userOnly")]
    pub user_only: bool,
}

#[derive(Deserialize)]
pub struct Task {
    pub kind: String,
    #[serde(default)]
    pub awaited: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerConfig {
    pub environment: Environment,
    pub providers: Vec<ProviderStatus>,
    pub usage_limit_sources: Option<Vec<LimitSource>>,
    pub scratch_workspace_root: Option<String>,
    #[serde(default)]
    pub settings: ServerSettings,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Environment {
    pub environment_id: String,
    #[serde(default)]
    pub capabilities: Capabilities,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Capabilities {
    pub server_resolved_command_context: bool,
    pub thread_visited_tracking: bool,
    pub thread_settlement: bool,
    pub thread_snooze: bool,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ServerSettings {
    pub default_model_selection: Option<ModelSelection>,
    pub default_runtime_mode: Option<String>,
    pub project_settings_overrides: BTreeMap<String, ProjectSettings>,
    pub favorites: Option<Vec<Favorite>>,
    pub provider_model_preferences: Option<BTreeMap<String, ModelPreferences>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectSettings {
    pub default_model_selection: Option<ModelSelection>,
    pub default_runtime_mode: Option<String>,
}

#[derive(Deserialize)]
pub struct Favorite {
    pub provider: String,
    pub model: String,
}

#[derive(Deserialize)]
#[serde(default, rename_all = "camelCase")]
#[derive(Default)]
pub struct ModelPreferences {
    pub hidden_models: Vec<String>,
    pub model_order: Vec<String>,
}

#[derive(Deserialize)]
#[serde(tag = "type")]
pub enum ConfigItem {
    #[serde(rename = "snapshot")]
    Snapshot { config: ServerConfig },
    #[serde(rename = "providerStatuses")]
    Providers { payload: Providers },
    #[serde(rename = "usageLimitSourcesUpdated")]
    Sources { payload: Sources },
    #[serde(rename = "settingsUpdated")]
    Settings { payload: Settings },
    #[serde(other)]
    Other,
}

impl ConfigItem {
    pub fn apply(self, current: &mut Option<ServerConfig>) -> Result<bool> {
        match (self, current.as_mut()) {
            (Self::Snapshot { config: mut next }, previous) => {
                ensure!(
                    !next.environment.environment_id.is_empty(),
                    "T3 Code config has no environment ID"
                );
                // Late discovery emits config snapshots without the hub usage stream's data.
                if next.usage_limit_sources.is_none() {
                    next.usage_limit_sources =
                        previous.and_then(|config| config.usage_limit_sources.take());
                }
                *current = Some(next);
                Ok(true)
            }
            (Self::Providers { payload }, Some(config)) => {
                config.providers = payload.providers;
                Ok(true)
            }
            (Self::Sources { payload }, Some(config)) => {
                config.usage_limit_sources = Some(payload.sources);
                Ok(true)
            }
            (Self::Settings { payload }, Some(config)) => {
                config.settings = payload.settings;
                Ok(true)
            }
            _ => Ok(false),
        }
    }
}

#[derive(Deserialize)]
pub struct Settings {
    settings: ServerSettings,
}

#[derive(Deserialize)]
pub struct Providers {
    pub providers: Vec<ProviderStatus>,
}

#[derive(Deserialize)]
pub struct Sources {
    pub sources: Vec<LimitSource>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderStatus {
    pub instance_id: String,
    pub driver: String,
    pub display_name: Option<String>,
    pub enabled: bool,
    pub installed: bool,
    pub availability: Option<String>,
    pub auth: AccountIdentity,
    pub usage_limits: Option<Limits>,
    pub status: Option<String>,
    pub accent_color: Option<String>,
    pub show_interaction_mode_toggle: Option<bool>,
    #[serde(default)]
    pub models: Vec<Model>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Model {
    pub slug: String,
    pub name: String,
    pub short_name: Option<String>,
    pub sub_provider: Option<String>,
    #[serde(default)]
    pub is_custom: bool,
    #[serde(default)]
    pub is_legacy: bool,
    #[serde(default)]
    pub is_default: bool,
    pub capabilities: Option<ModelCapabilities>,
}

impl Model {
    pub fn options(&self) -> &[OptionDescriptor] {
        self.capabilities
            .as_ref()
            .map_or(&[], |capabilities| &capabilities.option_descriptors)
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelCapabilities {
    #[serde(default)]
    option_descriptors: Vec<OptionDescriptor>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OptionDescriptor {
    pub id: String,
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub options: Vec<OptionChoice>,
    pub current_value: Option<OptionValue>,
    #[serde(default)]
    pub prompt_injected_values: Vec<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OptionChoice {
    pub id: String,
    pub label: String,
    #[serde(default)]
    pub is_default: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountIdentity {
    pub email: Option<String>,
    pub workspace_id: Option<String>,
    pub label: Option<String>,
    /// `ServerProviderAuth.status`; a hub account has none.
    pub status: Option<String>,
}

#[derive(Deserialize)]
pub struct LimitSource {
    pub id: String,
    pub accounts: Vec<SourceAccount>,
    pub error: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SourceAccount {
    pub id: String,
    pub driver: String,
    pub plan: Option<String>,
    #[serde(flatten)]
    pub identity: AccountIdentity,
    pub usage_limits: Limits,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Limits {
    pub checked_at: String,
    pub credential_fingerprint: Option<String>,
    pub windows: Vec<Window>,
    pub unavailable: Option<Unavailable>,
    #[serde(default)]
    pub needs_usage_access: bool,
}

#[derive(Deserialize)]
pub struct Unavailable {
    pub reason: String,
    pub message: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Window {
    pub id: String,
    pub kind: String,
    pub window_duration_mins: Option<f64>,
    pub used_percent: f64,
    pub resets_at: Option<String>,
    pub model_ids: Option<Vec<String>>,
}

impl Window {
    pub fn reset(&self) -> Option<Stamp> {
        Stamp::from_iso(self.resets_at.as_deref()?)
    }
}
