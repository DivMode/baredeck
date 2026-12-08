//! What a press on a control key sends T3 Code, and the replies' feedback,
//! as BareDeck's core does it (`src/t3/control_rpc.rs`). Feedback and the
//! Send review belong to a key by its context.

use std::{
    collections::{BTreeMap, HashMap},
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use serde::Deserialize;
use serde_json::{Value, json, value::RawValue};
use tokio::sync::mpsc::UnboundedSender;

use crate::{
    controls::{Action, Board, Control, ControlView, LaunchIn, Panel, SendDraft, Ultrathink},
    protocol::{ServerConfig, Shell, Stamp},
};

use super::{Input, Socket, ThreadLink, request, send};

const DISPATCH: &str = "orchestration.dispatchCommand";
const LAUNCH: &str = "orchestration.launchThread";
const SCRATCH: &str = "projects.ensureScratch";
const FLASH: Duration = Duration::from_millis(1200);
const REPLY_WAIT: Duration = Duration::from_secs(15);
const REVIEW_MIN: Duration = Duration::from_millis(750);
const REVIEW_MAX: Duration = Duration::from_secs(10);

enum Step {
    Scratch,
    Launch(String),
    Dispatch { disarm: Option<String> },
}

struct Pending {
    slot: Slot,
    step: Step,
    deadline: Instant,
}

#[derive(PartialEq, Eq)]
struct Slot {
    /// The key's context.
    key: String,
    thread: Option<String>,
    // Model and Effort both send the thread's whole model selection, built
    // from the shell's last report. While one is in flight that report is
    // stale, so a press of the other would undo it.
    sets_model: bool,
}

struct Review {
    slot: Slot,
    draft: SendDraft,
    at: Instant,
}

impl Review {
    fn same_content(&self, draft: &SendDraft) -> bool {
        self.draft.thread_id == draft.thread_id && self.draft.face.text == draft.face.text
    }
}

pub(super) struct ControlSession<'a> {
    board: &'a mut Board,
    opens: &'a UnboundedSender<ThreadLink>,
    pending: HashMap<String, Pending>,
    // Threads whose model selection T3 Code accepted at an event sequence the
    // shell has not reported yet, with a deadline in case it never does.
    settling: HashMap<String, (u64, Instant)>,
    /// A result flash on a key, by its context, until its deadline.
    feedback: BTreeMap<String, (&'static str, Instant)>,
    request_number: u64,
    review: Option<Review>,
}

impl<'a> ControlSession<'a> {
    pub(super) fn new(board: &'a mut Board, opens: &'a UnboundedSender<ThreadLink>) -> Self {
        Self {
            board,
            opens,
            pending: HashMap::new(),
            settling: HashMap::new(),
            feedback: BTreeMap::new(),
            request_number: 0,
            review: None,
        }
    }

    pub(super) fn refresh(
        &mut self,
        shell: &Shell,
        config: &ServerConfig,
        now: Stamp,
    ) -> Option<Stamp> {
        let wake = self.board.refresh(shell, config, now);
        if self.review.as_ref().is_some_and(|review| {
            !self
                .board
                .panel(shell, config)
                .send_draft(Duration::ZERO)
                .is_ok_and(|draft| review.same_content(&draft))
        }) {
            self.review = None;
        }
        wake
    }

    pub(super) fn view(&self, shell: &Shell, config: &ServerConfig) -> ControlView {
        let mut view = self.board.panel(shell, config).view(
            self.feedback
                .iter()
                .map(|(key, (label, _))| (key.clone(), *label))
                .collect(),
        );
        view.review = self
            .review
            .as_ref()
            .map(|review| (review.slot.key.clone(), review.draft.face.clone()));
        view
    }

    pub(super) fn input(
        &mut self,
        socket: &mut Socket,
        input: Input,
        shell: &Shell,
        config: &ServerConfig,
    ) -> Result<()> {
        let (key, control, thread, held) = match input {
            Input::Press {
                context,
                control,
                thread,
                held,
            } => (context, control, thread, held),
            Input::Select(target) => {
                if target.environment_id == config.environment.environment_id {
                    self.board.select(target.thread_id);
                    self.board.refresh(shell, config, Stamp::now());
                }
                return Ok(());
            }
            // The socket loop owns provider refreshes.
            Input::Refresh => return Ok(()),
        };
        let slot = Slot {
            key: key.clone(),
            thread,
            sets_model: matches!(control, Control::Model | Control::Effort),
        };
        let now = Instant::now();
        self.settling.retain(|_, (sequence, until)| {
            now < *until && shell.sequence.is_none_or(|seen| seen < *sequence)
        });
        let settling = slot.sets_model
            && slot
                .thread
                .as_ref()
                .is_some_and(|thread| self.settling.contains_key(thread));
        if settling
            || self.pending.values().any(|pending| {
                pending.slot == slot
                    || (slot.sets_model
                        && pending.slot.sets_model
                        && pending.slot.thread == slot.thread)
            })
        {
            self.refuse(&key, "Waiting");
            return Ok(());
        }
        self.feedback.remove(&key);
        let panel = self.board.panel(shell, config);
        match panel.press(control, slot.thread.as_deref(), held) {
            Ok(Some(Action::Launch(Some(project)))) => {
                self.launch(socket, slot, &project, &panel, LaunchIn::ThreadProject)?
            }
            Ok(Some(Action::Launch(None))) => {
                self.submit(socket, slot, Step::Scratch, SCRATCH, json!({}))?
            }
            Ok(Some(Action::Dispatch {
                mut payload,
                disarm,
            })) => {
                payload["commandId"] = json!(uuid()?);
                self.submit(socket, slot, Step::Dispatch { disarm }, DISPATCH, payload)?;
            }
            Ok(Some(Action::Arm(thread, arm))) => self.board.select_effort(thread, arm),
            Ok(Some(Action::Review(draft))) => self.review_send(socket, slot, draft)?,
            Ok(None) => {}
            Err(reason) => self.refuse(&key, reason),
        }
        Ok(())
    }

    fn review_send(&mut self, socket: &mut Socket, slot: Slot, draft: SendDraft) -> Result<()> {
        let now = Instant::now();
        if let Some(review) = &self.review
            && review.slot == slot
            && review.same_content(&draft)
            && now < review.at + REVIEW_MAX
        {
            if now >= review.at + REVIEW_MIN
                && let Some(Review { draft, .. }) = self.review.take()
            {
                let payload = json!({
                    "type": "message.dispatch", "commandId": uuid()?, "messageId": uuid()?,
                    "createdBy": "user", "creationSource": "mobile", "threadId": draft.thread_id,
                    "text": draft.face.text, "attachments": [], "dispatchMode": { "type": "start_immediately" },
                    "deliveryIntent": if draft.face.restart { "restart" } else { "auto" },
                });
                self.submit(
                    socket,
                    slot,
                    Step::Dispatch { disarm: None },
                    DISPATCH,
                    payload,
                )?;
            }
        } else {
            self.review = Some(Review {
                slot,
                draft,
                at: now,
            });
        }
        Ok(())
    }

    fn launch(
        &mut self,
        socket: &mut Socket,
        slot: Slot,
        project: &str,
        panel: &Panel<'_>,
        launch_in: LaunchIn,
    ) -> Result<()> {
        let thread = uuid()?;
        match panel.launch_payload(project, &thread, &uuid()?, launch_in) {
            Ok(payload) => self.submit(socket, slot, Step::Launch(thread), LAUNCH, payload),
            Err(reason) => {
                self.refuse(&slot.key, reason);
                Ok(())
            }
        }
    }

    fn next_id(&mut self) -> String {
        self.request_number += 1;
        format!("control-{}", self.request_number)
    }

    fn submit(
        &mut self,
        socket: &mut Socket,
        slot: Slot,
        step: Step,
        method: &str,
        payload: Value,
    ) -> Result<()> {
        let id = self.next_id();
        send(socket, request(&id, method, payload))?;
        self.pending.insert(
            id,
            Pending {
                slot,
                step,
                deadline: Instant::now() + REPLY_WAIT,
            },
        );
        Ok(())
    }

    pub(super) fn reply(
        &mut self,
        socket: &mut Socket,
        id: &str,
        raw: &RawValue,
        shell: &Shell,
        config: &ServerConfig,
    ) -> Result<bool> {
        let Some(Pending { slot, step, .. }) = self.pending.remove(id) else {
            return Ok(false);
        };
        let key = slot.key.clone();
        self.feedback.remove(&key);
        let exit = serde_json::from_str(raw.get()).context("decode T3 Code control result")?;
        match exit {
            Exit::Failure { cause } => self.refuse(
                &key,
                if cause.iter().any(Cause::scope_refused) {
                    "Read-only"
                } else {
                    "Failed"
                },
            ),
            Exit::Success { value } => match step {
                Step::Scratch => {
                    if let Some(project_id) = value
                        .get("projectId")
                        .and_then(Value::as_str)
                        .filter(|id| !id.is_empty())
                    {
                        let panel = self.board.panel(shell, config);
                        self.launch(socket, slot, project_id, &panel, LaunchIn::Scratch)?;
                    } else {
                        self.refuse(&key, "No scratch project");
                    }
                }
                Step::Launch(thread_id) => {
                    self.board.select(thread_id.clone());
                    #[expect(
                        clippy::let_underscore_must_use,
                        reason = "the plugin's loop that opens links is gone only while it stops"
                    )]
                    let _ = self.opens.send(ThreadLink {
                        environment_id: config.environment.environment_id.clone(),
                        thread_id: thread_id.clone(),
                    });
                    // Turnkey visits a selection only if its row is already in
                    // the shell. The desktop also stamps an open on mount.
                    if config.environment.capabilities.thread_visited_tracking
                        && let Some(thread) = shell.threads.get(&thread_id)
                    {
                        self.board.visiting(thread_id.clone(), Stamp::now());
                        let id = self.next_id();
                        send(
                            socket,
                            request(
                                &id,
                                DISPATCH,
                                json!({
                                    "type": "thread.visit", "threadId": thread_id, "commandId": uuid()?,
                                    "visitedAt": thread.updated_at.iso, "opened": true,
                                }),
                            ),
                        )?;
                    }
                }
                Step::Dispatch { disarm } => {
                    if let Some(thread) = disarm {
                        self.board.select_effort(thread, Ultrathink::Disarm);
                    }
                    // The reply carries the commit sequence; the shell
                    // stream reports the new selection at that sequence.
                    if slot.sets_model
                        && let (Some(thread), Some(sequence)) = (
                            slot.thread.clone(),
                            value.get("sequence").and_then(Value::as_u64),
                        )
                        && shell.sequence.is_none_or(|seen| seen < sequence)
                    {
                        self.settling
                            .insert(thread, (sequence, Instant::now() + REPLY_WAIT));
                    }
                }
            },
        }
        Ok(true)
    }

    fn refuse(&mut self, key: &str, label: &'static str) {
        self.feedback
            .insert(key.to_owned(), (label, Instant::now() + FLASH));
    }

    pub(super) fn expire(&mut self, now: Instant) -> bool {
        let mut dirty = false;
        if self
            .review
            .as_ref()
            .is_some_and(|review| review.at + REVIEW_MAX <= now)
        {
            self.review = None;
            dirty = true;
        }
        self.pending.retain(|_, pending| {
            if pending.deadline > now {
                return true;
            }
            self.feedback
                .insert(pending.slot.key.clone(), ("Timed out", now + FLASH));
            dirty = true;
            false
        });
        self.feedback.retain(|_, (_, deadline)| {
            if *deadline <= now {
                dirty = true;
                return false;
            }
            true
        });
        dirty
    }

    pub(super) fn deadline(&self) -> Option<Instant> {
        self.pending
            .values()
            .map(|pending| pending.deadline)
            .chain(self.feedback.values().map(|(_, deadline)| *deadline))
            .chain(self.review.as_ref().map(|review| review.at + REVIEW_MAX))
            .min()
    }
}

#[derive(Deserialize)]
#[serde(tag = "_tag")]
enum Exit {
    Success {
        #[serde(default)]
        value: Value,
    },
    Failure {
        cause: Vec<Cause>,
    },
}

#[derive(Deserialize)]
#[serde(tag = "_tag")]
enum Cause {
    Fail {
        error: RpcError,
    },
    #[serde(other)]
    Other,
}

impl Cause {
    fn scope_refused(&self) -> bool {
        matches!(self, Self::Fail { error } if error.tag.as_deref() == Some("EnvironmentAuthorizationError")
            || error.required_permission.as_deref().or(error.required_scope.as_deref()) == Some("orchestration:operate"))
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RpcError {
    #[serde(rename = "_tag")]
    tag: Option<String>,
    required_permission: Option<String>,
    required_scope: Option<String>,
}

fn uuid() -> Result<String> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes)
        .map_err(|error| anyhow::anyhow!("generate T3 Code command ID: {error}"))?;
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let value = u128::from_be_bytes(bytes);
    Ok(format!(
        "{:08x}-{:04x}-{:04x}-{:04x}-{:012x}",
        value >> 96,
        u16::from_be_bytes([bytes[4], bytes[5]]),
        u16::from_be_bytes([bytes[6], bytes[7]]),
        u16::from_be_bytes([bytes[8], bytes[9]]),
        value & 0xffff_ffff_ffff
    ))
}
