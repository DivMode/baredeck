//! The control keys (New, Model, Effort, Send and Plan): which thread they
//! act on, what they show, and what a press asks of T3 Code, as BareDeck's
//! core works it out (`src/controls.rs`).

// Turnkey v1.3.0 (MIT), src/core/{board,models,power,ultrathink}.ts
// and src/core/keys/{threads,power,prompt}.ts.
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    time::Duration,
};

use serde_json::{Value, json};

use crate::{
    protocol::{
        Model, ModelOption, ModelSelection, OptionChoice, OptionDescriptor, OptionValue,
        ProviderStatus, ServerConfig, Shell, Stamp, Thread,
    },
    state::{Key, SendTemplate, control_candidates},
};

const LONG_PRESS: Duration = Duration::from_millis(500);
const VISIT_ECHO: Duration = Duration::from_secs(5);
const ULTRATHINK: &str = "ultrathink";
const EFFORT_IDS: [&str; 5] = [
    "reasoningEffort",
    "effort",
    "reasoning",
    "variant",
    "reasoning_effort",
];
pub const EFFORT_MIDDLE: f32 = 0.55;
pub const ULTRATHINK_COLORS: [[u8; 3]; 3] = [[91, 140, 255], [231, 121, 193], [255, 201, 107]];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Control {
    New,
    Model,
    Effort,
    Send(SendTemplate),
    Plan,
}

impl Control {
    pub fn for_key(key: Key) -> Option<Self> {
        Some(match key {
            Key::New => Self::New,
            Key::Model => Self::Model,
            Key::Effort => Self::Effort,
            Key::Send(template) => Self::Send(template),
            Key::Plan => Self::Plan,
            _ => return None,
        })
    }

    pub fn index(self) -> usize {
        match self {
            Self::New => 0,
            Self::Model => 1,
            Self::Effort => 2,
            Self::Send(_) => 3,
            Self::Plan => 4,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Icon {
    Compose,
    Model,
    Codex,
    Claude,
    Initials(String),
    Effort,
    Spark,
    Build,
    Plan,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Cue {
    Models(usize, usize),
    Efforts(usize, usize, [[u8; 3]; 3]),
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Badge {
    pub initials: String,
    pub accent: Option<[u8; 3]>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ControlFace {
    pub icon: Icon,
    pub label: String,
    pub color: Option<[u8; 3]>,
    pub disabled: Option<&'static str>,
    pub cue: Option<Cue>,
    pub active: bool,
    pub ultrathink: bool,
    pub badge: Option<Badge>,
}

impl ControlFace {
    fn new(icon: Icon, label: impl Into<String>, disabled: Option<&'static str>) -> Self {
        Self {
            icon,
            label: label.into(),
            color: None,
            disabled,
            cue: None,
            active: false,
            ultrathink: false,
            badge: None,
        }
    }
}

/// What the control keys show. Feedback and the review belong to one key
/// each, by its context.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ControlView {
    pub thread_id: Option<String>,
    pub faces: [ControlFace; 5],
    pub feedback: BTreeMap<String, &'static str>,
    pub review: Option<(String, ReviewFace)>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ReviewFace {
    pub title: String,
    pub text: &'static str,
    pub restart: bool,
}

pub struct SendDraft {
    pub thread_id: String,
    pub face: ReviewFace,
}

#[derive(Default)]
pub struct Board {
    environment: String,
    preferred: Option<String>,
    newest_open: Option<Stamp>,
    selected: Option<String>,
    visits: HashMap<String, Stamp>,
    armed: HashSet<String>,
}

impl Board {
    pub fn select(&mut self, thread: String) {
        self.preferred = Some(thread);
    }

    pub fn visiting(&mut self, thread: String, now: Stamp) {
        self.visits.insert(thread, now.after(VISIT_ECHO));
    }

    pub fn refresh(&mut self, shell: &Shell, config: &ServerConfig, now: Stamp) -> Option<Stamp> {
        if self.environment != config.environment.environment_id {
            *self = Self {
                environment: config.environment.environment_id.clone(),
                ..Self::default()
            };
        }
        self.visits.retain(|_, until| *until > now);
        let candidates = control_candidates(
            &shell.threads,
            &config.environment.capabilities,
            self.preferred.as_deref(),
            now,
            |id| self.visits.contains_key(id),
        );
        let mut selected = candidates
            .preferred
            .or_else(|| candidates.opened.map(|(thread, _)| thread))
            .or(candidates.fallback);
        if let Some((thread, when)) = candidates.desktop_opened
            && self.newest_open.is_none_or(|last| when > last)
        {
            self.select(thread.id.clone());
            selected = Some(thread);
        }
        if let Some((_, when)) = candidates.opened {
            self.newest_open = Some(self.newest_open.map_or(when, |last| last.max(when)));
        }
        self.selected = selected.map(|thread| thread.id.clone());
        self.armed.retain(|id| {
            shell.threads.get(id).is_some_and(|thread| {
                find_model(config, thread).is_none_or(|(_, model)| {
                    effort_option(model).is_some_and(|option| {
                        option
                            .prompt_injected_values
                            .iter()
                            .any(|value| value == ULTRATHINK)
                    })
                })
            })
        });
        candidates.wake
    }

    pub fn select_effort(&mut self, thread_id: String, ultrathink: Ultrathink) {
        match ultrathink {
            Ultrathink::Arm => {
                self.armed.insert(thread_id);
            }
            Ultrathink::Disarm => {
                self.armed.remove(&thread_id);
            }
        }
    }

    pub fn panel<'a>(&self, shell: &'a Shell, config: &'a ServerConfig) -> Panel<'a> {
        let thread = self.selected.as_ref().and_then(|id| shell.threads.get(id));
        let model = thread.and_then(|thread| find_model(config, thread));
        let armed = thread.is_some_and(|thread| self.armed.contains(&thread.id))
            && model.is_some_and(|(_, model)| {
                effort_option(model).is_some_and(|option| {
                    option
                        .prompt_injected_values
                        .iter()
                        .any(|value| value == ULTRATHINK)
                })
            });
        Panel {
            shell,
            config,
            thread,
            model,
            armed,
        }
    }
}

pub enum Action {
    Launch(Option<String>),
    Dispatch {
        payload: Value,
        disarm: Option<String>,
    },
    Arm(String, Ultrathink),
    Review(SendDraft),
}

/// Whether the Effort key arms Ultrathink for a thread's next send or
/// disarms it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ultrathink {
    Arm,
    Disarm,
}

/// Where a new thread is launched: in the selected thread's project, whose
/// model it may fall back to, or in a scratch project.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LaunchIn {
    ThreadProject,
    Scratch,
}

pub struct Panel<'a> {
    shell: &'a Shell,
    config: &'a ServerConfig,
    thread: Option<&'a Thread>,
    model: Option<(&'a ProviderStatus, &'a Model)>,
    armed: bool,
}

impl Panel<'_> {
    pub fn view(&self, feedback: BTreeMap<String, &'static str>) -> ControlView {
        ControlView {
            thread_id: self.thread.map(|thread| thread.id.clone()),
            faces: [
                Control::New,
                Control::Model,
                Control::Effort,
                Control::Send(SendTemplate::Continue),
                Control::Plan,
            ]
            .map(|control| self.face(control)),
            feedback,
            review: None,
        }
    }

    fn face(&self, control: Control) -> ControlFace {
        let no_thread = self.thread.is_none().then_some("No thread");
        match control {
            Control::New => ControlFace::new(Icon::Compose, "", self.new_unavailable()),
            Control::Send(SendTemplate::Continue) => {
                let mut face = ControlFace::new(
                    Icon::Spark,
                    "Continue",
                    no_thread.or(self.send_unavailable()),
                );
                face.ultrathink = self.armed;
                face
            }
            Control::Plan => {
                let planning = self
                    .thread
                    .is_some_and(|thread| thread.interaction_mode == "plan");
                let (icon, label) = if planning {
                    (Icon::Plan, "Plan")
                } else {
                    (Icon::Build, "Build")
                };
                let mut face = ControlFace::new(icon, label, no_thread.or(self.plan_unavailable()));
                face.active = planning;
                face
            }
            Control::Model => {
                let catalog = self.catalog();
                let selection = self
                    .thread
                    .and_then(|thread| thread.model_selection.as_ref());
                let label = self
                    .model
                    .map(|(_, model)| model_name(model))
                    .or_else(|| selection.map(|selection| selection.model.as_str()))
                    .unwrap_or("Model");
                let icon = self.model.map_or(Icon::Model, |(provider, _)| {
                    match provider.driver.as_str() {
                        "codex" => Icon::Codex,
                        "claudeAgent" => Icon::Claude,
                        _ => Icon::Initials(provider_initials(provider)),
                    }
                });
                let mut face = ControlFace::new(
                    icon,
                    label,
                    no_thread.or(catalog.is_empty().then_some("No models")),
                );
                face.color = self.model.and_then(|(provider, _)| model_color(provider));
                if let Some((provider, _)) = self.model
                    && matches!(face.icon, Icon::Codex | Icon::Claude)
                {
                    let accent = model_accent(provider);
                    if accent.is_some()
                        || self
                            .config
                            .providers
                            .iter()
                            .filter(|other| other.driver == provider.driver)
                            .count()
                            > 1
                    {
                        face.badge = Some(Badge {
                            initials: provider_initials(provider),
                            accent,
                        });
                    }
                }
                face.cue = model_position(&catalog, selection)
                    .filter(|_| catalog.len() > 1)
                    .map(|index| Cue::Models(catalog.len(), index));
                face
            }
            Control::Effort => {
                let effort = self.effort();
                let mut face = ControlFace::new(
                    Icon::Effort,
                    "Effort",
                    no_thread.or(effort.is_none().then_some("No effort")),
                );
                if let Some(effort) = effort {
                    if let Some(index) = effort.position() {
                        face.label.clone_from(&effort.choices[index].label);
                        let real = effort.real_count;
                        let palette = if self.armed {
                            ULTRATHINK_COLORS
                        } else {
                            let colors = effort_palette(
                                self.model.and_then(|(provider, _)| model_color(provider)),
                            );
                            let place = if real == 1 {
                                1.0
                            } else {
                                index as f32 / (real - 1) as f32
                            };
                            face.color = Some(sample_effort(colors, place));
                            colors
                        };
                        face.cue = (effort.choices.len() > 1).then_some(Cue::Efforts(
                            effort.choices.len(),
                            index,
                            palette,
                        ));
                    } else if let Some(value) = effort.current {
                        let mut chars = value.chars();
                        if let Some(first) = chars.next() {
                            face.label = first.to_uppercase().chain(chars).collect();
                        }
                    }
                    face.ultrathink = self.armed;
                }
                face
            }
        }
    }

    pub fn press(
        &self,
        control: Control,
        shown: Option<&str>,
        held: Duration,
    ) -> Result<Option<Action>, &'static str> {
        if shown != self.thread.map(|thread| thread.id.as_str()) {
            return Err("Thread changed");
        }
        if let Control::New = control {
            return self.new_unavailable().map_or_else(
                || Ok(Some(Action::Launch(self.project().map(str::to_owned)))),
                Err,
            );
        }
        let thread = self.thread.ok_or("No thread")?;
        let dispatch = |payload| {
            Ok(Some(Action::Dispatch {
                payload,
                disarm: None,
            }))
        };
        match control {
            #[expect(
                clippy::unreachable,
                reason = "New returns above, before a thread is required"
            )]
            Control::New => unreachable!("handled before checking for a thread"),
            Control::Model => {
                let catalog = self.catalog();
                if catalog.is_empty() {
                    return Err("No models");
                }
                let selection = thread.model_selection.as_ref().ok_or("No models")?;
                let index = model_position(&catalog, Some(selection));
                let next = index.map_or(0, |index| (index + 1) % catalog.len());
                if Some(next) == index {
                    return Ok(None);
                }
                let (provider, model) = catalog[next];
                let selection = ModelSelection {
                    instance_id: provider.instance_id.clone(),
                    model: model.slug.clone(),
                    options: selection
                        .options
                        .iter()
                        .filter(|option| {
                            model.options().iter().any(|descriptor| {
                                descriptor.id == option.id
                                    && option_allowed(descriptor, &option.value)
                            })
                        })
                        .cloned()
                        .collect(),
                };
                dispatch(model_command(thread, selection))
            }
            Control::Effort => {
                let effort = self.effort().ok_or("No effort")?;
                let index = effort
                    .position()
                    .map_or(0, |index| (index + 1) % effort.choices.len());
                let next = &effort.choices[index].id;
                if effort.option.prompt_injected_values.contains(next) {
                    return Ok((next == ULTRATHINK && !self.armed)
                        .then(|| Action::Arm(thread.id.clone(), Ultrathink::Arm)));
                }
                if effort.actual == Some(next.as_str()) {
                    return Ok(self
                        .armed
                        .then(|| Action::Arm(thread.id.clone(), Ultrathink::Disarm)));
                }
                let mut selection = effort.selection.clone();
                selection
                    .options
                    .retain(|option| option.id != effort.option.id);
                selection.options.push(ModelOption {
                    id: effort.option.id.clone(),
                    value: OptionValue::Text(next.clone()),
                });
                Ok(Some(Action::Dispatch {
                    payload: model_command(thread, selection),
                    disarm: self.armed.then(|| thread.id.clone()),
                }))
            }
            Control::Send(SendTemplate::Continue) => self
                .send_draft(held)
                .map(|draft| Some(Action::Review(draft))),
            Control::Plan => {
                if let Some(reason) = self.plan_unavailable() {
                    return Err(reason);
                }
                dispatch(json!({
                    "type": "thread.interaction-mode.set", "threadId": thread.id,
                    "interactionMode": if thread.interaction_mode == "plan" { "default" } else { "plan" },
                }))
            }
        }
    }

    pub fn send_draft(&self, held: Duration) -> Result<SendDraft, &'static str> {
        let thread = self.thread.ok_or("No thread")?;
        if let Some(reason) = self.send_unavailable() {
            return Err(reason);
        }
        Ok(SendDraft {
            thread_id: thread.id.clone(),
            face: ReviewFace {
                title: thread.title.clone(),
                text: if self.armed {
                    "Ultrathink:\nContinue."
                } else {
                    "Continue."
                },
                restart: held >= LONG_PRESS,
            },
        })
    }

    pub fn launch_payload(
        &self,
        project_id: &str,
        thread_id: &str,
        command_id: &str,
        launch_in: LaunchIn,
    ) -> Result<Value, &'static str> {
        let selection = self
            .launch_model(project_id, launch_in)
            .ok_or("No default model")?;
        let settings = &self.config.settings;
        let runtime = settings
            .project_settings_overrides
            .get(project_id)
            .and_then(|entry| entry.default_runtime_mode.as_deref())
            .or(settings.default_runtime_mode.as_deref())
            .unwrap_or("full-access");
        Ok(json!({
            "commandId": command_id, "creationSource": "mobile", "threadId": thread_id,
            "projectId": project_id, "title": "New thread", "generateTitle": false,
            "modelSelection": selection, "runtimeMode": runtime, "interactionMode": "default",
            "workspaceStrategy": { "type": "root" },
        }))
    }

    fn launch_model(&self, project: &str, launch_in: LaunchIn) -> Option<ModelSelection> {
        let settings = &self.config.settings;
        settings
            .project_settings_overrides
            .get(project)
            .and_then(|entry| entry.default_model_selection.as_ref())
            .or(settings.default_model_selection.as_ref())
            .or(self
                .shell
                .projects
                .get(project)
                .and_then(|entry| entry.default_model_selection.as_ref()))
            .or(self
                .thread
                .filter(|_| launch_in == LaunchIn::ThreadProject)
                .and_then(|thread| thread.model_selection.as_ref()))
            .cloned()
            .or_else(|| {
                self.config
                    .providers
                    .iter()
                    .filter(|provider| provider.enabled)
                    .find_map(|provider| {
                        provider
                            .models
                            .iter()
                            .find(|model| model.is_default)
                            .or(provider.models.first())
                            .map(|model| ModelSelection {
                                instance_id: provider.instance_id.clone(),
                                model: model.slug.clone(),
                                options: Vec::new(),
                            })
                    })
            })
    }

    fn project(&self) -> Option<&str> {
        self.thread.and_then(|thread| thread.project_id.as_deref())
    }

    fn new_unavailable(&self) -> Option<&'static str> {
        (self.project().is_none() && self.config.scratch_workspace_root.is_none())
            .then_some("No scratch project")
    }

    fn send_unavailable(&self) -> Option<&'static str> {
        (!self
            .config
            .environment
            .capabilities
            .server_resolved_command_context)
            .then_some("Update T3 Code")
    }

    fn plan_unavailable(&self) -> Option<&'static str> {
        let selection = self.thread?.model_selection.as_ref();
        self.config
            .providers
            .iter()
            .find(|provider| {
                selection.is_some_and(|selection| selection.instance_id == provider.instance_id)
            })
            .and_then(|provider| {
                (provider.show_interaction_mode_toggle == Some(false)).then_some("No plan mode")
            })
    }

    fn catalog(&self) -> Vec<(&ProviderStatus, &Model)> {
        let current = self
            .thread
            .and_then(|thread| thread.model_selection.as_ref());
        let Some(current) = current else {
            return Vec::new();
        };
        let favorites: Vec<_> = self.config.settings.favorites.iter().flatten().collect();
        let mut catalog = Vec::new();
        let mut same_provider = Vec::new();
        for provider in self.config.providers.iter().filter(|provider| {
            provider.enabled
                && provider.availability.as_deref() != Some("unavailable")
                && provider
                    .status
                    .as_deref()
                    .is_none_or(|status| status == "ready")
        }) {
            let preferences = self
                .config
                .settings
                .provider_model_preferences
                .as_ref()
                .and_then(|entries| entries.get(&provider.instance_id));
            let mut visible: Vec<_> = provider
                .models
                .iter()
                .filter(|model| {
                    model.is_custom
                        || preferences
                            .is_none_or(|prefs| !prefs.hidden_models.contains(&model.slug))
                })
                .collect();
            if let Some(prefs) = preferences {
                visible.sort_by_key(|model| {
                    prefs
                        .model_order
                        .iter()
                        .position(|slug| *slug == model.slug)
                        .unwrap_or(usize::MAX)
                });
            }
            for model in visible {
                if favorites.iter().any(|favorite| {
                    favorite.provider == provider.instance_id && favorite.model == model.slug
                }) {
                    catalog.push((provider, model));
                }
                if current.instance_id == provider.instance_id && !model.is_legacy {
                    same_provider.push((provider, model));
                }
            }
        }
        if catalog.is_empty() {
            same_provider
        } else {
            catalog
        }
    }

    fn effort(&self) -> Option<Effort<'_>> {
        let selection = self.thread?.model_selection.as_ref()?;
        let option = effort_option(self.model?.1)?;
        let (injected, mut choices): (Vec<_>, Vec<_>) = option
            .options
            .iter()
            .partition(|choice| option.prompt_injected_values.contains(&choice.id));
        let real_count = choices.len();
        choices.extend(injected);
        let actual = selection
            .options
            .iter()
            .find(|entry| entry.id == option.id)
            .map(|entry| &entry.value)
            .or(option.current_value.as_ref())
            .and_then(OptionValue::as_str)
            .or_else(|| {
                option
                    .options
                    .iter()
                    .find(|choice| choice.is_default)
                    .map(|choice| choice.id.as_str())
            });
        let current = if self.armed { Some(ULTRATHINK) } else { actual };
        Some(Effort {
            selection,
            option,
            choices,
            real_count,
            current,
            actual,
        })
    }
}

struct Effort<'a> {
    selection: &'a ModelSelection,
    option: &'a OptionDescriptor,
    choices: Vec<&'a OptionChoice>,
    real_count: usize,
    current: Option<&'a str>,
    actual: Option<&'a str>,
}

impl Effort<'_> {
    fn position(&self) -> Option<usize> {
        self.choices
            .iter()
            .position(|choice| Some(choice.id.as_str()) == self.current)
    }
}

fn effort_option(model: &Model) -> Option<&OptionDescriptor> {
    EFFORT_IDS.iter().find_map(|id| {
        model.options().iter().find(|option| {
            option.id == *id
                && option.kind == "select"
                && option
                    .options
                    .iter()
                    .any(|choice| !option.prompt_injected_values.contains(&choice.id))
        })
    })
}

fn find_model<'a>(
    config: &'a ServerConfig,
    thread: &Thread,
) -> Option<(&'a ProviderStatus, &'a Model)> {
    let selection = thread.model_selection.as_ref()?;
    let provider = config
        .providers
        .iter()
        .find(|provider| provider.instance_id == selection.instance_id)?;
    Some((
        provider,
        provider
            .models
            .iter()
            .find(|model| model.slug == selection.model)?,
    ))
}

fn model_position(
    catalog: &[(&ProviderStatus, &Model)],
    selection: Option<&ModelSelection>,
) -> Option<usize> {
    let selection = selection?;
    catalog.iter().position(|(provider, model)| {
        provider.instance_id == selection.instance_id && model.slug == selection.model
    })
}

fn option_allowed(descriptor: &OptionDescriptor, value: &OptionValue) -> bool {
    match descriptor.kind.as_str() {
        "boolean" => matches!(value, OptionValue::Toggle(_)),
        "select" => descriptor.options.iter().any(|choice| {
            value.as_str() == Some(&choice.id)
                && !descriptor.prompt_injected_values.contains(&choice.id)
        }),
        _ => false,
    }
}

fn model_command(thread: &Thread, selection: ModelSelection) -> Value {
    json!({ "type": "thread.model-selection.set", "threadId": thread.id, "modelSelection": selection })
}

fn model_name(model: &Model) -> &str {
    let name = model
        .short_name
        .as_deref()
        .filter(|name| !name.is_empty())
        .unwrap_or(&model.name);
    let Some(qualifier) = model
        .sub_provider
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
    else {
        return name;
    };
    let Some(prefix) = name.get(..qualifier.len()) else {
        return name;
    };
    let rest = &name[prefix.len()..];
    if prefix.eq_ignore_ascii_case(qualifier)
        && rest.starts_with(|ch: char| ch.is_whitespace() || ".:/-".contains(ch))
    {
        let rest = rest
            .trim_start()
            .trim_start_matches(['.', ':', '/', '-'])
            .trim();
        if !rest.is_empty() {
            return rest;
        }
    }
    name
}

fn model_accent(provider: &ProviderStatus) -> Option<[u8; 3]> {
    let hex = provider.accent_color.as_deref()?.trim().strip_prefix('#')?;
    if hex.len() != 6 || !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    let [_, red, green, blue] = u32::from_str_radix(hex, 16).ok()?.to_be_bytes();
    Some([red, green, blue])
}

fn model_color(provider: &ProviderStatus) -> Option<[u8; 3]> {
    model_accent(provider).or(match provider.driver.as_str() {
        "codex" => Some([76, 155, 255]),
        "claudeAgent" => Some([217, 119, 87]),
        "antigravity" => Some([91, 135, 191]),
        "muse" => Some([0, 129, 251]),
        _ => None,
    })
}

fn provider_initials(provider: &ProviderStatus) -> String {
    let name = provider
        .display_name
        .as_deref()
        .filter(|name| {
            provider.instance_id == provider.driver || !name.eq_ignore_ascii_case(&provider.driver)
        })
        .unwrap_or(&provider.instance_id);
    let mut words = name
        .split(|ch: char| !ch.is_alphanumeric())
        .filter(|word| !word.is_empty());
    let Some(first) = words.next() else {
        return String::new();
    };
    match words.next() {
        Some(second) => first
            .chars()
            .take(1)
            .chain(second.chars().take(1))
            .flat_map(char::to_uppercase)
            .collect(),
        None => first.chars().take(2).flat_map(char::to_uppercase).collect(),
    }
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "a rounded colour channel; `as` saturates any overshoot to 0 or 255"
)]
pub fn mix_rgb(a: [u8; 3], b: [u8; 3], fraction: f32) -> [u8; 3] {
    std::array::from_fn(|index| {
        let from = f32::from(a[index]);
        let to = f32::from(b[index]);
        (from + (to - from) * fraction).round() as u8
    })
}

fn sample_effort(colors: [[u8; 3]; 3], place: f32) -> [u8; 3] {
    let [low, middle, top] = colors;
    if place <= EFFORT_MIDDLE {
        mix_rgb(low, middle, place / EFFORT_MIDDLE)
    } else {
        mix_rgb(middle, top, (place - EFFORT_MIDDLE) / (1.0 - EFFORT_MIDDLE))
    }
}

// Turnkey, src/core/render.ts. The top stop turns the provider hue up
// to 40 degrees toward violet, with a small saturation increase.
fn effort_palette(accent: Option<[u8; 3]>) -> [[u8; 3]; 3] {
    let Some(accent) = accent else {
        return [[100, 143, 253], [173, 123, 249], [139, 132, 251]];
    };
    let [r, g, b] = accent.map(|channel| f32::from(channel) / 255.0);
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let lightness = (max + min) / 2.0;
    let chroma = max - min;
    let low = mix_rgb(accent, [255; 3], 0.5);
    if chroma == 0.0 {
        return [low, accent, accent];
    }
    let hue = 60.0
        * if max == r {
            ((g - b) / chroma).rem_euclid(6.0)
        } else if max == g {
            (b - r) / chroma + 2.0
        } else {
            (r - g) / chroma + 4.0
        };
    let turn = ((270.0 - hue + 540.0).rem_euclid(360.0) - 180.0).clamp(-40.0, 40.0);
    let hue = (hue + turn).rem_euclid(360.0) / 60.0;
    let light_factor = 1.0 - (2.0 * lightness - 1.0).abs();
    let c = light_factor * (chroma / light_factor * 1.1).min(1.0);
    let x = c * (1.0 - (hue.rem_euclid(2.0) - 1.0).abs());
    let m = lightness - c / 2.0;
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "hue is in 0..6 and truncating it picks its sextant; a rounded colour \
                  channel saturates to 0..=255"
    )]
    let top = match hue as u8 {
        0 => [c, x, 0.0],
        1 => [x, c, 0.0],
        2 => [0.0, c, x],
        3 => [0.0, x, c],
        4 => [x, 0.0, c],
        _ => [c, 0.0, x],
    }
    .map(|channel| ((channel + m) * 255.0).round() as u8);
    [low, accent, top]
}

#[cfg(test)]
mod tests {
    use anyhow::Result;
    use serde_json::{Value, json};

    use super::*;
    use crate::{protocol::ShellItem, testing::read_recording};

    const CONTROLS: &[u8] = include_bytes!("../tests/fixtures/controls.json");

    #[test]
    fn controls_follow_open_stamps_then_fall_back_to_the_listed_board() -> Result<()> {
        let (mut shell, config) = read_recording(CONTROLS)?;
        let config = config.unwrap();
        let mut board = Board::default();
        let now = Stamp::from_iso("2026-12-03T10:30:00Z").unwrap();
        board.refresh(&shell, &config, now);
        let before = board.panel(&shell, &config).view(BTreeMap::new());
        assert_eq!(before.thread_id.as_deref(), Some("selected"));
        assert_eq!(before.faces[1].label, "Atlas 6");
        assert_eq!(before.faces[1].color, Some([47, 157, 234]));
        assert_eq!(before.faces[1].cue, Some(Cue::Models(3, 1)));
        assert_eq!(before.faces[1].badge.as_ref().unwrap().initials, "CO");
        assert_eq!(before.faces[2].label, "Medium");
        assert_eq!(before.faces[4].icon, Icon::Build);
        assert!(!before.faces[4].active);

        let fixture: Value = serde_json::from_slice(CONTROLS)?;
        let mut urgent = fixture["snapshot"]["threads"][1].clone();
        urgent["opens"] = json!({ "openedAt": 1796296200000i64 });
        let upsert = |thread: Value| {
            serde_json::from_value::<ShellItem>(json!({
                "kind":"thread.updated", "sequence":11, "location":"active", "thread":thread
            }))
        };
        shell.apply(upsert(urgent)?)?;
        board.refresh(&shell, &config, now);
        let after = board.panel(&shell, &config).view(BTreeMap::new());
        assert_eq!(after.thread_id.as_deref(), Some("urgent"));
        assert_eq!(after.faces[4].disabled, Some("No plan mode"));
        assert!(
            board
                .panel(&shell, &config)
                .press(Control::Model, Some("selected"), Duration::ZERO)
                .is_err()
        );

        let mut unopened = fixture;
        unopened["snapshot"]["threads"][0]["opens"] = Value::Null;
        let (shell, _) = read_recording(&serde_json::to_vec(&unopened)?)?;
        let mut board = Board::default();
        board.refresh(&shell, &config, now);
        assert_eq!(
            board
                .panel(&shell, &config)
                .view(BTreeMap::new())
                .thread_id
                .as_deref(),
            Some("urgent")
        );

        unopened["snapshot"]["threads"][0]
            .as_object_mut()
            .unwrap()
            .remove("opens");
        let (shell, _) = read_recording(&serde_json::to_vec(&unopened)?)?;
        let mut board = Board::default();
        board.refresh(&shell, &config, now);
        assert_eq!(
            board
                .panel(&shell, &config)
                .view(BTreeMap::new())
                .thread_id
                .as_deref(),
            Some("selected")
        );
        let rows = unopened["snapshot"]["threads"].as_array_mut().unwrap();
        rows[0]["opens"] = Value::Null;
        rows[1]["status"] = json!("failed");
        rows[1]["updatedAt"] = json!("2026-12-03T09:00:00.000Z");
        rows[1]["pendingRuntimeRequest"] = Value::Null;
        let (shell, _) = read_recording(&serde_json::to_vec(&unopened)?)?;
        let mut board = Board::default();
        board.refresh(&shell, &config, now);
        assert_eq!(
            board
                .panel(&shell, &config)
                .view(BTreeMap::new())
                .thread_id
                .as_deref(),
            Some("selected")
        );
        Ok(())
    }

    #[test]
    fn cycles_wrap_in_picker_order_and_ultrathink_only_changes_the_prompt() -> Result<()> {
        let (mut shell, config) = read_recording(CONTROLS)?;
        let mut config = config.unwrap();
        let now = Stamp::from_iso("2026-12-03T10:30:00Z").unwrap();
        let mut board = Board::default();
        board.refresh(&shell, &config, now);
        let dispatch = |action: std::result::Result<Option<Action>, &'static str>| match action {
            Ok(Some(Action::Dispatch { payload, .. })) => payload,
            _ => panic!("expected an orchestration command"),
        };

        let atlas = shell.threads.get_mut("selected").unwrap();
        atlas.model_selection.as_mut().unwrap().options[1].value = OptionValue::Text("high".into());
        atlas.interaction_mode = "plan".into();
        let panel = board.panel(&shell, &config);
        let press = |control| panel.press(control, Some("selected"), Duration::ZERO);
        let view = panel.view(BTreeMap::new());
        assert_eq!(view.faces[2].label, "High");
        assert_eq!(view.faces[2].color, Some([54, 38, 243]));
        assert!(view.faces[4].active);
        let effort = dispatch(press(Control::Effort));
        assert_eq!(
            effort["modelSelection"]["options"][2],
            json!({"id":"effort","value":"low"})
        );
        assert_eq!(
            dispatch(press(Control::Plan)),
            json!({
                "type":"thread.interaction-mode.set", "threadId":"selected", "interactionMode":"default"
            })
        );

        config.settings.favorites = Some(vec![]);
        let panel = board.panel(&shell, &config);
        let next = dispatch(panel.press(Control::Model, Some("selected"), Duration::ZERO));
        assert_eq!(
            next["modelSelection"],
            json!({
                "instanceId":"codex","model":"nova","options":[{"id":"fastMode","value":true}]
            })
        );

        board.select("urgent".into());
        board.refresh(&shell, &config, now);
        let panel = board.panel(&shell, &config);
        assert_eq!(panel.view(BTreeMap::new()).faces[2].label, "High");
        let Ok(Some(Action::Arm(id, Ultrathink::Arm))) =
            panel.press(Control::Effort, Some("urgent"), Duration::ZERO)
        else {
            panic!("Ultrathink must arm without sending a model option");
        };
        board.select_effort(id, Ultrathink::Arm);
        let panel = board.panel(&shell, &config);
        assert_eq!(panel.view(BTreeMap::new()).faces[2].label, "Ultrathink");
        let Ok(Some(Action::Review(draft))) = panel.press(
            Control::Send(SendTemplate::Continue),
            Some("urgent"),
            Duration::ZERO,
        ) else {
            panic!("Send must review the Ultrathink prompt");
        };
        assert_eq!(draft.face.text, "Ultrathink:\nContinue.");
        let Ok(Some(Action::Dispatch {
            payload,
            disarm: Some(id),
        })) = panel.press(Control::Effort, Some("urgent"), Duration::ZERO)
        else {
            panic!("wrapping from Ultrathink must select the first real effort");
        };
        assert_eq!(id, "urgent");
        assert_eq!(
            payload["modelSelection"]["options"],
            json!([{"id":"effort","value":"medium"}])
        );
        Ok(())
    }
}
