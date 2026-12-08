use std::{cell::RefCell, fs, path::Path, rc::Rc, time::Duration};

use image::GenericImageView;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::time::Instant;

use super::*;
use crate::{
    config::{Config, Count, KEYS, Key, Provider},
    controls::{Action, Board, Control, Cue, Icon, Ultrathink},
    device::{ButtonTarget, ButtonTargets, Deck},
    plugin::Image,
    state::{Attention, Controller, Face, PluginFace, PluginNote, Shown, Trouble, View, Weekly},
    t3::protocol::{ConfigItem, OptionValue, ServerConfig, Shell, ShellItem, Snapshot, Stamp},
};

const SNAPSHOT: &[u8] = include_bytes!("../tests/fixtures/snapshot.json");
const CONTROLS: &[u8] = include_bytes!("../tests/fixtures/controls.json");

#[derive(Deserialize)]
#[serde(untagged)]
enum Recording {
    WithConfig {
        snapshot: Snapshot,
        #[serde(rename = "serverConfig")]
        server_config: Box<ServerConfig>,
    },
    Bare(Snapshot),
}

fn read_recording(bytes: &[u8]) -> Result<(Shell, Option<ServerConfig>)> {
    let (snapshot, config) =
        match serde_json::from_slice(bytes).context("parse recorded T3 Code snapshot")? {
            Recording::Bare(snapshot) => (snapshot, None),
            Recording::WithConfig {
                snapshot,
                server_config,
            } => (snapshot, Some(*server_config)),
        };
    let mut shell = Shell::default();
    shell.replace(snapshot)?;
    Ok((shell, config))
}

#[test]
fn controls_follow_open_stamps_then_fall_back_to_the_listed_board() -> Result<()> {
    let (mut shell, config) = read_recording(CONTROLS)?;
    let config = config.unwrap();
    let mut board = Board::default();
    let now = Stamp::from_iso("2026-12-03T10:30:00Z").unwrap();
    board.refresh(&shell, &config, now);
    let before = board.panel(&shell, &config).view([None; KEYS]);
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
    let after = board.panel(&shell, &config).view([None; KEYS]);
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
            .view([None; KEYS])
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
            .view([None; KEYS])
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
            .view([None; KEYS])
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
    let view = panel.view([None; KEYS]);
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
    assert_eq!(panel.view([None; KEYS]).faces[2].label, "High");
    let Ok(Some(Action::Arm(id, Ultrathink::Arm))) =
        panel.press(Control::Effort, Some("urgent"), Duration::ZERO)
    else {
        panic!("Ultrathink must arm without sending a model option");
    };
    board.select_effort(id, Ultrathink::Arm);
    let panel = board.panel(&shell, &config);
    assert_eq!(panel.view([None; KEYS]).faces[2].label, "Ultrathink");
    let Ok(Some(Action::Review(draft))) = panel.press(
        Control::Send(config::SendTemplate::Continue),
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
    for (reading, expected) in [(view.codex_weekly, 63), (view.claude_weekly, 22)] {
        let reading = reading.unwrap();
        assert_eq!(reading.left, expected);
        assert!(reading.reset_date.is_some());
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

    let raw: serde_json::Value = serde_json::from_slice(SNAPSHOT)?;
    let mut late = raw["serverConfig"].clone();
    late.as_object_mut().unwrap().remove("usageLimitSources");
    let update = serde_json::json!({"type":"snapshot","config":late});
    assert!(serde_json::from_value::<ConfigItem>(update)?.apply(&mut server)?);
    let expiry = Stamp::from_iso("2026-12-03T13:15:00.000Z").unwrap();
    let (view, _) = View::derive(&shell.threads, server.as_ref(), expiry);
    let weekly = view.codex_weekly.unwrap();
    assert_eq!(weekly.left, 63);
    assert!(weekly.stale);
    assert!(!view.claude_weekly.unwrap().stale);

    let mut updated = raw["snapshot"]["threads"][6].clone();
    updated["lastVisitedAt"] = serde_json::Value::Null;
    let changed = serde_json::json!({"kind":"thread.updated","location":"active","sequence":84,"thread":updated});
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
    let changed = serde_json::json!({"kind":"thread.updated","location":"active","sequence":87,"thread":child});
    assert!(apply(&mut shell, &changed.to_string())?);
    let (view, _) = View::derive(&shell.threads, server.as_ref(), now);
    let urgent = view.most_urgent.as_ref().unwrap();
    assert_eq!(urgent.id, "failed");
    assert_eq!(urgent.state, Attention::Failed);
    assert!(!Face::for_key(6, &Key::MostUrgent, Some(&view)).blinks());
    assert_eq!(view.needs, 0);

    let mut card = raw["snapshot"]["threads"][9].clone();
    card["pendingRuntimeRequest"]["kind"] = "user_input".into();
    card["pendingRuntimeRequest"]["userOnly"] = true.into();
    let changed = serde_json::json!({"kind":"thread.updated","location":"active","sequence":88,"thread":card});
    assert!(apply(&mut shell, &changed.to_string())?);
    let (view, _) = View::derive(&shell.threads, server.as_ref(), now);
    assert_eq!(view.needs, 1);
    assert_eq!(view.most_urgent.as_ref().unwrap().id, "parent");
    assert!(Face::for_key(6, &Key::MostUrgent, Some(&view)).blinks());

    // A fork owns its delegated question. Give its source a newer update
    // so the source would win if both inherited the same urgency.
    let mut source = raw["snapshot"]["threads"][5].clone();
    source["updatedAt"] = "2026-11-23T19:00:00.000Z".into();
    let mut fork = raw["snapshot"]["threads"][10].clone();
    fork["lineage"]["parentThreadId"] = source["id"].clone();
    fork["lineage"]["relationshipToParent"] = "fork".into();
    for (sequence, thread) in [(89, source), (90, fork.clone())] {
        let changed = serde_json::json!({
            "kind": "thread.updated", "location": "active", "sequence": sequence, "thread": thread
        });
        assert!(apply(&mut shell, &changed.to_string())?);
    }
    let (view, _) = View::derive(&shell.threads, server.as_ref(), now);
    assert_eq!(view.needs, 1);
    assert_eq!(view.most_urgent.as_ref().unwrap().id, "parent");
    assert!(Face::for_key(6, &Key::MostUrgent, Some(&view)).blinks());

    fork["settledOverride"] = "settled".into();
    let changed = serde_json::json!({
        "kind": "thread.updated", "location": "active", "sequence": 91, "thread": fork
    });
    assert!(apply(&mut shell, &changed.to_string())?);
    let (view, _) = View::derive(&shell.threads, server.as_ref(), now);
    assert_eq!(view.needs, 1);
    assert_eq!(view.most_urgent.as_ref().unwrap().id, "parent");
    assert!(Face::for_key(6, &Key::MostUrgent, Some(&view)).blinks());
    Ok(())
}

#[test]
fn only_a_running_thread_counts_as_working_not_one_t3_code_shows_waiting() -> Result<()> {
    // As T3 Code showed them on 2026-12-06: one thread "Working", two
    // "Waiting". One waits on its subagents; the other's run finished and it
    // waits on an awaited background command, while `limitRecovery` still
    // names a run a usage limit stopped hours earlier.
    let recorded: serde_json::Value = serde_json::from_slice(SNAPSHOT)?;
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
    let key = Key::Count {
        state: Count::Working,
    };
    assert_eq!(
        Face::for_key(0, &key, Some(&view)),
        Face::Working {
            working: 1,
            waiting: 3
        }
    );
    Ok(())
}

#[test]
fn only_a_new_question_wakes_a_snoozed_thread_early() -> Result<()> {
    let recorded: serde_json::Value = serde_json::from_slice(SNAPSHOT)?;
    let mut thread = recorded["snapshot"]["threads"][1].clone();
    thread["snoozedAt"] = "2026-11-23T08:45:00.000Z".into();
    thread["snoozedUntil"] = "2026-11-23T12:00:00.000Z".into();
    let recording = serde_json::json!({"snapshotSequence": 82, "threads": [thread]});
    let (mut shell, _) = read_recording(recording.to_string().as_bytes())?;
    let now = Stamp::from_iso("2026-11-23T10:00:00.000Z").unwrap();
    let deadline = Stamp::from_iso("2026-11-23T12:00:00.000Z").unwrap();

    let (view, wake) = View::derive(&shell.threads, None, now);
    assert_eq!(view.needs, 0);
    assert!(view.most_urgent.is_none());
    assert!(!Face::for_key(5, &Key::Overview, Some(&view)).blinks());
    assert!(wake == Some(deadline));
    assert_eq!(View::derive(&shell.threads, None, deadline).0.needs, 1);

    thread["pendingRuntimeRequest"]["createdAt"] = "2026-11-23T09:00:00.000Z".into();
    let update = serde_json::json!({
        "kind": "thread.updated", "sequence": 83, "location": "active", "thread": thread
    });
    assert!(shell.apply(serde_json::from_value::<ShellItem>(update)?)?);
    let (view, wake) = View::derive(&shell.threads, None, now);
    assert_eq!(view.needs, 1);
    assert_eq!(view.most_urgent.as_ref().unwrap().id, "answer");
    assert!(Face::for_key(6, &Key::MostUrgent, Some(&view)).blinks());
    assert!(wake.is_none());
    Ok(())
}

#[test]
fn a_subagent_approval_stays_on_its_owner_even_when_settled() -> Result<()> {
    let recorded: serde_json::Value = serde_json::from_slice(SNAPSHOT)?;
    let threads = &recorded["snapshot"]["threads"];
    // `parent` owns a subagent asking for approval, and is itself a fork of a
    // newer thread. The fork's source cannot answer the approval.
    let mut source = threads[5].clone();
    source["updatedAt"] = "2026-12-03T13:00:00.000Z".into();
    let mut owner = threads[10].clone();
    owner["lineage"]["parentThreadId"] = source["id"].clone();
    owner["lineage"]["relationshipToParent"] = "fork".into();
    let child = threads[9].clone();
    let recording = serde_json::json!({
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
    assert!(Face::for_key(6, &Key::MostUrgent, Some(&view)).blinks());

    // Settling the owner does not stop its subagent, so the approval stays
    // actionable there.
    owner["settledOverride"] = "settled".into();
    let update = serde_json::json!({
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
    assert!(Face::for_key(6, &Key::MostUrgent, Some(&view)).blinks());
    Ok(())
}

#[test]
fn a_subagent_approval_reaches_the_owner_through_a_side_chat() -> Result<()> {
    let recorded: serde_json::Value = serde_json::from_slice(SNAPSHOT)?;
    let threads = &recorded["snapshot"]["threads"];
    let owner = threads[10].clone();
    let mut side_chat = threads[5].clone();
    side_chat["lineage"]["parentThreadId"] = owner["id"].clone();
    side_chat["lineage"]["sideChat"] = true.into();
    let mut child = threads[9].clone();
    child["lineage"]["parentThreadId"] = side_chat["id"].clone();
    let recording = serde_json::json!({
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
    let recorded: serde_json::Value = serde_json::from_slice(SNAPSHOT)?;
    let threads = &recorded["snapshot"]["threads"];
    let owner = threads[10].clone();
    let mut side_chat = threads[0].clone();
    side_chat["lineage"]["parentThreadId"] = owner["id"].clone();
    side_chat["lineage"]["sideChat"] = true.into();
    let recording = serde_json::json!({"snapshotSequence": 82, "threads": [owner, side_chat]});
    let (shell, _) = read_recording(recording.to_string().as_bytes())?;
    let now = Stamp::from_iso("2026-12-03T13:10:00.000Z").unwrap();
    assert_eq!(View::derive(&shell.threads, None, now).0.needs, 2);
    Ok(())
}

#[test]
fn pooled_codex_weekly_weighs_plans_and_ignores_accounts_without_a_weekly_window() -> Result<()> {
    let mut recorded: serde_json::Value = serde_json::from_slice(SNAPSHOT)?;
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
    accounts.push(serde_json::json!({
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
        .codex_weekly
        .unwrap();
    // (49 × 20 + 25 × 1) / 21 = 47.9% used.
    assert_eq!(weekly.left, 52);
    assert!(!weekly.stale);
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
            12,
            &Key::WeeklyLimit {
                provider: Provider::Codex,
            },
            Some(view),
        )
    };
    let percent = |view: &View| match codex(view) {
        Face::Weekly(_, Some(Weekly { left, stale, .. })) => Some((left, stale)),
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
            Face::WeeklyTrouble(Provider::Codex, expected)
        );
        assert!(
            shown.codex_weekly.is_some_and(|weekly| !weekly.stale),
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
    let hub_error = |c: &mut Value| c["usageLimitSources"][0]["error"] = "hub unreachable".into();
    assert_eq!(view(FRESH, &probe_failed)?.codex_trouble, None);
    assert_eq!(view(FRESH, &needs_access)?.codex_trouble, None);
    assert_eq!(view(FRESH, &hub_error)?.codex_trouble, None);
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

    // With nothing else wrong, an old figure is only stale: the percentage stays.
    let stale = view(OLD, &|_| {})?;
    assert_eq!(stale.codex_trouble, None);
    assert_eq!(percent(&stale), Some((63, true)));
    Ok(())
}

#[test]
fn each_weekly_trouble_has_its_own_face() -> Result<()> {
    let renderer = render::Renderer::new()?;
    let faces = [
        Trouble::SignedOut,
        Trouble::Error,
        Trouble::Down,
        Trouble::NoAccess,
    ]
    .map(|trouble| {
        renderer.jpeg(
            &Face::WeeklyTrouble(Provider::Codex, trouble),
            render::Phase::Normal,
        )
    });
    for (index, face) in faces.iter().enumerate() {
        for other in &faces[index + 1..] {
            assert_ne!(face.as_ref().unwrap(), other.as_ref().unwrap());
        }
    }
    Ok(())
}

fn scratch_file(name: &str) -> Result<PathBuf> {
    let directory = Path::new(env!("CARGO_MANIFEST_DIR")).join("target");
    fs::create_dir_all(&directory)?;
    Ok(directory.join(format!("test-{}-{name}", std::process::id())))
}

#[test]
fn config_load_rejects_a_malformed_explicit_port() -> Result<()> {
    let path = scratch_file("origin.toml")?;
    let example = include_str!("../examples/t3-deck.toml");
    let malformed = example.replace(
        "# origin = \"http://127.0.0.1:3773\"",
        "origin = \"http://127.0.0.1:37730x\"",
    );
    assert_ne!(malformed, example, "the example names an origin");
    fs::write(&path, malformed)?;
    let result = Config::load(&path);
    fs::remove_file(&path)?;
    assert!(result.is_err(), "invalid port was silently accepted");
    Ok(())
}

#[test]
fn config_poll_reports_changes_and_recovers_after_invalid_or_missing_edits() -> Result<()> {
    let path = scratch_file("live-reload.toml")?;
    let replacement = scratch_file("live-reload-replacement.toml")?;
    let example = include_str!("../examples/t3-deck.toml");
    fs::write(&path, example)?;
    let (mut file, initial) = ConfigFile::open(path.clone())?;
    assert_eq!(initial.brightness, 60);
    assert!(file.poll().is_none());

    let edited = example.replace("brightness = 60", "brightness = 45");
    fs::write(&path, &edited)?;
    assert_eq!(file.poll().expect("edited config")?.brightness, 45);
    assert!(file.poll().is_none());

    fs::write(&path, "keys = [")?;
    let invalid = file.poll().expect("invalid TOML edit").err().unwrap();
    assert_eq!(invalid.to_string(), "parse deck config");
    assert!(file.poll().is_none());

    fs::write(
        &path,
        example.replace("brightness = 60", "brightness = 101"),
    )?;
    let invalid = file.poll().expect("invalid brightness edit").err().unwrap();
    assert_eq!(invalid.to_string(), "brightness must be in 0..=100");
    assert!(file.poll().is_none());

    fs::write(&replacement, &edited)?;
    fs::rename(&replacement, &path)?;
    assert_eq!(file.poll().expect("replaced config")?.brightness, 45);

    fs::remove_file(&path)?;
    let missing = file.poll().expect("missing file").err().unwrap();
    assert_eq!(
        missing.downcast_ref::<std::io::Error>().unwrap().kind(),
        std::io::ErrorKind::NotFound
    );
    assert!(file.poll().is_none());

    fs::write(&path, edited)?;
    assert_eq!(file.poll().expect("restored config")?.brightness, 45);
    assert!(file.poll().is_none());
    fs::remove_file(path)?;
    Ok(())
}

#[cfg(unix)]
#[test]
fn config_poll_follows_a_retargeted_link_in_the_chain() -> Result<()> {
    use std::os::unix::fs::symlink;

    let path = scratch_file("live-link.toml")?;
    let intermediate = scratch_file("live-link-intermediate.toml")?;
    let first = scratch_file("live-link-first.toml")?;
    let second = scratch_file("live-link-second.toml")?;
    let example = include_str!("../examples/t3-deck.toml");
    fs::write(&first, example)?;
    fs::write(
        &second,
        example.replace("brightness = 60", "brightness = 25"),
    )?;
    symlink(&first, &intermediate)?;
    symlink(&intermediate, &path)?;

    let (mut file, initial) = ConfigFile::open(path.clone())?;
    assert_eq!(initial.brightness, 60);
    assert!(file.poll().is_none());

    fs::remove_file(&intermediate)?;
    symlink(&second, &intermediate)?;
    assert_eq!(file.poll().expect("retargeted config")?.brightness, 25);
    assert!(file.poll().is_none());
    for path in [path, intermediate, first, second] {
        fs::remove_file(path)?;
    }
    Ok(())
}

#[tokio::test]
async fn the_deck_toml_thread_sends_each_state_of_the_file_once() -> Result<()> {
    use crate::config::FileState;
    use std::sync::atomic::{AtomicBool, Ordering};

    static WRITABLE: AtomicBool = AtomicBool::new(true);
    let path = scratch_file("watched.toml")?;
    #[expect(
        clippy::let_underscore_must_use,
        reason = "a file left by an earlier run may or may not be there"
    )]
    let _ = fs::remove_file(&path);
    let (mut states, _) = ConfigFile::watch(
        path.clone(),
        |_| WRITABLE.load(Ordering::SeqCst),
        Config::load,
    )?;
    // Replaced whole, so the thread never reads a half-written file.
    let put = |text: &str| -> Result<()> {
        let new = path.with_extension("new");
        fs::write(&new, text)?;
        fs::rename(new, &path)?;
        Ok(())
    };

    assert!(matches!(
        next_state(&mut states).await,
        Some(FileState::Missing)
    ));
    put("keys = [")?;
    assert!(matches!(
        next_state(&mut states).await,
        Some(FileState::Unreadable(reason)) if reason.starts_with("parse deck config")
    ));
    let example = include_str!("../examples/t3-deck.toml");
    put(example)?;
    assert!(matches!(
        next_state(&mut states).await,
        Some(FileState::Loaded { file, writable: true }) if file.brightness == 60
    ));
    // Same contents, no longer writable: a link retargeted into a read-only store.
    WRITABLE.store(false, Ordering::SeqCst);
    assert!(matches!(
        next_state(&mut states).await,
        Some(FileState::Loaded {
            writable: false,
            ..
        })
    ));
    // Nothing changed: nothing is sent.
    put(example)?;
    assert!(
        tokio::time::timeout(Duration::from_millis(1200), states.recv())
            .await
            .is_err()
    );
    fs::remove_file(&path)?;
    assert!(matches!(
        next_state(&mut states).await,
        Some(FileState::Missing)
    ));
    Ok(())
}

/// The next state the `deck.toml` thread sends, within five seconds.
async fn next_state<T>(
    states: &mut tokio::sync::mpsc::UnboundedReceiver<crate::config::FileState<T>>,
) -> Option<crate::config::FileState<T>> {
    tokio::time::timeout(Duration::from_secs(5), states.recv())
        .await
        .ok()
        .flatten()
}

/// A read that never returns, as when macOS holds back its file-access check,
/// is reported as outstanding and sends nothing until it completes.
#[cfg(unix)]
#[tokio::test]
async fn a_blocked_read_is_outstanding_until_the_file_can_be_read() -> Result<()> {
    use crate::config::FileState;

    let path = scratch_file("blocked.toml")?;
    #[expect(
        clippy::let_underscore_must_use,
        reason = "a file left by an earlier run may or may not be there"
    )]
    let _ = fs::remove_file(&path);
    let made = std::process::Command::new("mkfifo").arg(&path).status()?;
    assert!(made.success());
    // Opening the FIFO blocks until something opens it for writing.
    let (mut states, reading) = ConfigFile::watch(path.clone(), |_| true, |_| Ok(()))?;
    let started = std::time::Instant::now();
    while reading
        .outstanding()
        .is_none_or(|outstanding| outstanding < Duration::from_millis(300))
    {
        assert!(started.elapsed() < Duration::from_secs(5), "no read began");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(states.try_recv().is_err());

    let writer = std::thread::spawn({
        let path = path.clone();
        move || fs::write(path, "anything")
    });
    let state = tokio::time::timeout(Duration::from_secs(5), states.recv()).await?;
    assert!(matches!(state, Some(FileState::Loaded { .. })));
    writer.join().expect("FIFO writer")?;
    // The thread's next read blocks again; removing the FIFO leaves it there.
    fs::remove_file(&path)?;
    Ok(())
}

#[cfg(unix)]
#[test]
fn token_reader_rejects_a_publicly_readable_file() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let path = scratch_file("bearer")?;
    fs::write(&path, "synthetic-token\n")?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644))?;
    let public = t3::read_token_file(&path);
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
    let private = t3::read_token_file(&path);
    fs::remove_file(&path)?;
    let error = public.expect_err("publicly readable token file was accepted");
    assert!(error.to_string().contains("0600"));
    assert_eq!(private?, "synthetic-token");
    Ok(())
}

type Write = (u8, Vec<u8>);

#[derive(Clone, Default)]
struct RecordingDeck {
    writes: Rc<RefCell<Vec<Write>>>,
    brightness: Rc<RefCell<Vec<u8>>>,
}

impl RecordingDeck {
    fn take(&self) -> Vec<Write> {
        self.writes.take()
    }
}

impl Deck for RecordingDeck {
    fn set_brightness(&mut self, brightness: u8) -> Result<()> {
        self.brightness.borrow_mut().push(brightness);
        Ok(())
    }

    fn set_key_image(&mut self, index: u8, jpeg: &[u8]) -> Result<()> {
        self.writes.borrow_mut().push((index, jpeg.to_vec()));
        Ok(())
    }
}

fn plugin_key(action: &str) -> Key {
    Key::Plugin {
        action: action.to_owned(),
        settings: Default::default(),
    }
}

fn shown_face(action: &str, name: &str, title: &str) -> PluginFace {
    PluginFace {
        action: action.to_owned(),
        name: name.to_owned(),
        note: PluginNote::Running,
        shown: Some(Shown {
            image: None,
            title: Some(title.to_owned()),
            alert: None,
            attention: false,
            flash: None,
        }),
    }
}

#[test]
fn only_changed_keys_write_to_the_device() -> Result<()> {
    let mut keys: [Key; KEYS] = std::array::from_fn(|_| Key::Empty);
    keys[0] = plugin_key("com.example.net.clients");
    keys[1] = plugin_key("com.example.net.alerts");
    keys[5] = plugin_key("com.example.net.speed");
    keys[6] = plugin_key("com.example.net.urgent");

    let flash_svg = br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 10 10">
        <rect width="10" height="10" fill="#f00"/></svg>"##;
    let mut plugins: [Option<PluginFace>; KEYS] = Default::default();
    plugins[0] = Some(shown_face("com.example.net.clients", "Clients", "4"));
    let mut alerts = shown_face("com.example.net.alerts", "Alerts", "2");
    alerts.shown.as_mut().unwrap().attention = true;
    plugins[1] = Some(alerts);
    plugins[5] = Some(shown_face("com.example.net.speed", "Speed", "100M"));
    let mut urgent = shown_face("com.example.net.urgent", "Urgent", "Check");
    let urgent_shown = urgent.shown.as_mut().unwrap();
    urgent_shown.attention = true;
    urgent_shown.flash = Some(Image::parse(flash_svg.to_vec()));
    plugins[6] = Some(urgent);

    let deck = RecordingDeck::default();
    let targets = ButtonTargets::default();
    let mut controller = Controller::new(deck.clone(), keys.clone(), targets.clone())?;
    let now = Instant::now();
    controller.set_plugins(plugins.clone());

    controller.update(None, now)?;
    let first = deck.take();
    assert_eq!(first.len(), KEYS);
    for (key, jpeg) in &first {
        let image = image::load_from_memory_with_format(jpeg, image::ImageFormat::Jpeg)?;
        assert_eq!(image.dimensions(), (72, 72), "key {key}");
    }
    assert!(matches!(targets.capture(6), Some(ButtonTarget::Plugin)));

    controller.update(None, now)?;
    assert!(deck.take().is_empty());

    let indices = |writes: &[Write]| writes.iter().map(|(key, _)| *key).collect::<Vec<_>>();

    plugins[0].as_mut().unwrap().shown.as_mut().unwrap().title = Some("5".to_owned());
    controller.set_plugins(plugins.clone());
    controller.update(None, now)?;
    assert_eq!(indices(&deck.take()), [0]);

    // A face change whose rendered pixels are identical writes nothing.
    plugins[5].as_mut().unwrap().name = "Link speed".to_owned();
    controller.set_plugins(plugins);
    controller.update(None, now)?;
    assert!(deck.take().is_empty());

    controller.tick(now + Duration::from_millis(500))?;
    let alternate = deck.take();
    assert_eq!(indices(&alternate), [1, 6]);
    assert_ne!(alternate[0].1, first[1].1);
    assert_ne!(alternate[1].1, first[6].1);

    controller.tick(now + Duration::from_secs(1))?;
    assert_eq!(deck.take(), vec![first[1].clone(), first[6].clone()]);

    // Live edits can remove a plugin key, rewriting only that slot.
    let mut edited = keys;
    edited[6] = Key::Empty;
    controller.set_keys(edited, None, now + Duration::from_secs(1))?;
    assert_eq!(indices(&deck.take()), [6]);
    assert!(targets.capture(6).is_none());

    controller.set_brightness(35)?;
    assert_eq!(deck.brightness.take(), [35]);
    assert!(deck.take().is_empty());
    Ok(())
}

#[test]
fn control_feedback_repaints_only_the_key_that_was_refused() -> Result<()> {
    let keys = Config::load(Path::new(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/examples/t3-deck.toml"
    )))?
    .keys;
    let (shell, server) = read_recording(CONTROLS)?;
    let config = server.unwrap();
    let now = Stamp::from_iso("2026-12-03T10:30:00.000Z").unwrap();
    let mut board = Board::default();
    board.refresh(&shell, &config, now);
    let (mut view, _) = View::derive(&shell.threads, Some(&config), now);
    view.controls = Some(board.panel(&shell, &config).view([None; KEYS]));
    let deck = RecordingDeck::default();
    let mut controller = Controller::new(deck.clone(), keys, ButtonTargets::default())?;
    controller.update(Some(&view), Instant::now())?;
    deck.take();
    view.controls.as_mut().unwrap().feedback[11] = Some("Read-only");
    controller.update(Some(&view), Instant::now())?;
    let writes = deck.take();
    assert_eq!(
        writes.iter().map(|(index, _)| *index).collect::<Vec<_>>(),
        [11]
    );
    Ok(())
}

#[test]
fn waiting_arms_the_blink_and_clearing_waiting_disarms_it() -> Result<()> {
    let mut keys: [Key; KEYS] = std::array::from_fn(|_| Key::Empty);
    keys[0] = plugin_key("com.example.net.alerts");
    keys[1] = plugin_key("com.example.net.clients");

    let mut plugins: [Option<PluginFace>; KEYS] = Default::default();
    plugins[0] = Some(shown_face("com.example.net.alerts", "Alerts", "0"));
    plugins[1] = Some(shown_face("com.example.net.clients", "Clients", "1"));

    let deck = RecordingDeck::default();
    let mut controller = Controller::new(deck.clone(), keys, ButtonTargets::default())?;
    let now = Instant::now();
    controller.set_plugins(plugins.clone());
    controller.update(None, now)?;
    deck.take();
    assert_eq!(controller.blink_deadline(), None);

    let indices = |writes: &[Write]| writes.iter().map(|(key, _)| *key).collect::<Vec<_>>();

    let alert = plugins[0].as_mut().unwrap().shown.as_mut().unwrap();
    alert.title = Some("1".to_owned());
    alert.attention = true;
    controller.set_plugins(plugins.clone());
    controller.update(None, now)?;
    assert_eq!(indices(&deck.take()), [0]);
    let first_tick = now + Duration::from_millis(500);
    assert_eq!(controller.blink_deadline(), Some(first_tick));
    controller.tick(first_tick - Duration::from_millis(1))?;
    assert!(deck.take().is_empty());
    controller.tick(first_tick)?;
    assert_eq!(indices(&deck.take()), [0]);

    let alert = plugins[0].as_mut().unwrap().shown.as_mut().unwrap();
    alert.title = Some("0".to_owned());
    alert.attention = false;
    controller.set_plugins(plugins.clone());
    controller.update(None, first_tick)?;
    assert_eq!(indices(&deck.take()), [0]);
    assert_eq!(controller.blink_deadline(), None);
    controller.tick(first_tick + Duration::from_secs(1))?;
    assert!(deck.take().is_empty());

    plugins[0]
        .as_mut()
        .unwrap()
        .shown
        .as_mut()
        .unwrap()
        .attention = true;
    controller.set_plugins(plugins.clone());
    controller.update(None, first_tick)?;
    deck.take();
    assert!(controller.blink_deadline().is_some());

    // A plugin stopping clears its shown face and disarms the blink.
    let stopped = plugins[0].as_mut().unwrap();
    stopped.note = PluginNote::NotRunning;
    stopped.shown = None;
    controller.set_plugins(plugins);
    controller.update(None, first_tick)?;
    assert_eq!(indices(&deck.take()), [0]);
    assert_eq!(controller.blink_deadline(), None);
    controller.tick(first_tick + Duration::from_secs(1))?;
    assert!(deck.take().is_empty());
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn service_agent_keeps_paths_with_xml_characters_intact() -> Result<()> {
    let program = Path::new("/Users/a&b/bin/baredeck");
    let config = Path::new("/Users/a&b/decks/<main>.toml");
    let log = Path::new("/Users/a&b/Library/Logs/baredeck.log");
    let path = scratch_file("agent.plist")?;
    fs::write(&path, service::agent_plist(program, config, log))?;
    // macOS's own parser is the contract launchd reads the file with.
    let output = std::process::Command::new("/usr/bin/plutil")
        .args(["-convert", "json", "-o", "-"])
        .arg(&path)
        .output()?;
    fs::remove_file(&path)?;
    assert!(output.status.success(), "plutil rejected the agent plist");
    let agent: serde_json::Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(agent["Label"], service::LABEL);
    assert_eq!(
        agent["ProgramArguments"],
        serde_json::json!([
            "/Users/a&b/bin/baredeck",
            "--hidden",
            "--config",
            "/Users/a&b/decks/<main>.toml"
        ])
    );
    assert_eq!(
        agent["StandardErrorPath"],
        "/Users/a&b/Library/Logs/baredeck.log"
    );
    // Started again after a crash, never after Quit's exit status 0.
    assert_eq!(
        agent["KeepAlive"],
        serde_json::json!({ "SuccessfulExit": false })
    );
    assert_eq!(agent["ThrottleInterval"], 30);
    Ok(())
}

/// The app opens with no arguments, and the window takes `--config` on its
/// own; a deck command's `--config` is that command's.
#[test]
fn no_command_opens_the_window_and_config_belongs_to_it() {
    let parse = |args: &[&str]| Cli::try_parse_from(args.iter().copied());

    let bare = parse(&["baredeck"]).unwrap();
    assert!(bare.config.is_none() && bare.command.is_none() && !bare.hidden);

    let window = parse(&["baredeck", "--config", "deck.toml"]).unwrap();
    assert_eq!(window.config, Some(PathBuf::from("deck.toml")));
    assert!(window.command.is_none());

    // The login item's command line: the app without its window.
    let hidden = parse(&["baredeck", "--hidden", "--config", "deck.toml"]).unwrap();
    assert!(hidden.hidden && hidden.command.is_none());
    assert_eq!(hidden.config, Some(PathBuf::from("deck.toml")));

    let run = parse(&["baredeck", "run", "--config", "deck.toml"]).unwrap();
    assert!(run.config.is_none() && matches!(run.command, Some(Mode::Run { .. })));

    assert!(
        parse(&[
            "baredeck", "--config", "a.toml", "run", "--config", "b.toml"
        ])
        .is_err()
    );
}

#[test]
fn a_plugin_key_shows_its_plugin_whether_or_not_t3_code_is_connected() {
    let key = Key::Plugin {
        action: "com.example.net.clients".to_owned(),
        settings: Default::default(),
    };
    // T3 Code offline (no view) does not turn a plugin key OFFLINE.
    let finding = Face::for_key(0, &key, None);
    assert!(
        matches!(&finding, Face::Plugin(face) if face.note == PluginNote::Finding && face.name == "clients"),
        "{finding:?}"
    );
    let found = PluginFace {
        action: "com.example.net.clients".to_owned(),
        name: "Clients".to_owned(),
        note: PluginNote::NotRunning,
        shown: None,
    };
    assert_eq!(
        Face::for_key(0, &key, None).with_plugin(Some(&found)),
        Face::Plugin(found.clone())
    );
    // A face left from the action that used to be in this slot is not this key's.
    let other = PluginFace {
        action: "com.example.other.go".to_owned(),
        ..found.clone()
    };
    assert_eq!(
        Face::for_key(0, &key, None).with_plugin(Some(&other)),
        finding
    );
    assert_eq!(
        Face::for_key(0, &Key::Overview, None).with_plugin(Some(&found)),
        Face::Offline
    );
}

/// `count` real plugin faces, as the T3 Code plugin sends them: its golden
/// 216x216 PNGs, in name order and repeated, so no two in a row are the same.
/// For the ignored latency measurements.
pub fn plugin_faces(count: usize) -> Result<Vec<Vec<u8>>> {
    let folder = Path::new(env!("CARGO_MANIFEST_DIR")).join("plugins/t3code/tests/golden");
    let mut paths = fs::read_dir(&folder)
        .with_context(|| format!("read {}", folder.display()))?
        .map(|entry| Ok(entry?.path()))
        .filter(|path| {
            path.as_ref().map_or(true, |path: &std::path::PathBuf| {
                path.extension().is_some_and(|ext| ext == "png")
            })
        })
        .collect::<Result<Vec<_>>>()?;
    paths.sort();
    let goldens = paths
        .iter()
        .map(fs::read)
        .collect::<std::io::Result<Vec<_>>>()?;
    anyhow::ensure!(
        goldens.len() > 1,
        "no plugin goldens in {}",
        folder.display()
    );
    for golden in &goldens {
        let decoded = image::load_from_memory_with_format(golden, image::ImageFormat::Png)?;
        anyhow::ensure!(decoded.dimensions() == (216, 216), "a golden isn't 216x216");
    }
    // A face the same as the one before would change nothing, and its sample
    // would time nothing.
    anyhow::ensure!(
        goldens
            .iter()
            .zip(goldens.iter().cycle().skip(1))
            .all(|(face, next)| face != next),
        "two goldens in a row are the same"
    );
    Ok(goldens.iter().cycle().take(count).cloned().collect())
}

/// Prints `samples`' nearest-rank p50 and p99 and their maximum, in
/// microseconds.
pub fn report_latency(label: &str, samples: &mut [Duration]) {
    let percentile = |sorted: &[Duration], percent: usize| {
        sorted[(sorted.len() * percent).div_ceil(100).saturating_sub(1)].as_micros()
    };
    samples.sort_unstable();
    let (p50, p99) = (percentile(samples, 50), percentile(samples, 99));
    let max = samples.last().map_or(0, Duration::as_micros);
    println!(
        "{label} ({} samples): p50={p50} us p99={p99} us max={max} us",
        samples.len()
    );
}

/// Measures the time from `Controller::set_plugins` plus `update` until a
/// changed 216x216 plugin PNG is downscaled, JPEG-encoded and handed to the
/// deck (ADR 0006 decision 11). The USB transfer to a real deck isn't in it.
///
/// Run with:
/// `cargo test --release --locked -- --ignored --nocapture plugin_face_write_latency`
#[test]
#[ignore]
fn plugin_face_write_latency() -> Result<()> {
    const SAMPLES: usize = 500;
    const ACTION: &str = "com.example.net.clients";

    let pngs = plugin_faces(SAMPLES + 1)?;

    let mut images = pngs.into_iter().map(|png| {
        Image::raster(png)
            .ok()
            .context("216x216 PNG was not recognized as a raster image")
    });
    let initial = images.next().context("initial image")??;
    let images: Vec<Image> = images.collect::<Result<_>>()?;
    assert_eq!(images.len(), SAMPLES);

    let face_with = |image: Image| PluginFace {
        action: ACTION.to_owned(),
        name: "Clients".to_owned(),
        note: PluginNote::Running,
        shown: Some(Shown {
            image: Some(image),
            title: None,
            alert: None,
            attention: false,
            flash: None,
        }),
    };

    let mut keys: [Key; KEYS] = std::array::from_fn(|_| Key::Empty);
    keys[0] = plugin_key(ACTION);
    let deck = RecordingDeck::default();
    let mut controller = Controller::new(deck.clone(), keys, ButtonTargets::default())?;
    let now = Instant::now();

    let mut plugins: [Option<PluginFace>; KEYS] = Default::default();
    plugins[0] = Some(face_with(initial));
    controller.set_plugins(plugins);
    controller.update(None, now)?;
    let initial_writes = deck.take();
    assert_eq!(initial_writes.len(), KEYS);
    let mut previous_jpeg = initial_writes[0].1.clone();

    let mut samples = Vec::with_capacity(SAMPLES);
    for image in images {
        let mut plugins: [Option<PluginFace>; KEYS] = Default::default();
        plugins[0] = Some(face_with(image));
        let started = std::time::Instant::now();
        controller.set_plugins(plugins);
        controller.update(None, now)?;
        let elapsed = started.elapsed();

        let writes = deck.take();
        assert_eq!(writes.len(), 1);
        assert_eq!(writes[0].0, 0);
        assert_ne!(writes[0].1, previous_jpeg);
        if samples.is_empty() {
            let jpeg = image::load_from_memory_with_format(&writes[0].1, image::ImageFormat::Jpeg)?;
            assert_eq!(jpeg.dimensions(), (72, 72));
        }
        previous_jpeg = writes[0].1.clone();
        samples.push(elapsed);
    }

    report_latency("plugin face -> device write", &mut samples);
    Ok(())
}
