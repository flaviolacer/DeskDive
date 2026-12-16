#[path = "control_support.rs"]
pub mod support;

use std::{
    sync::{Arc, atomic::Ordering},
    time::Duration,
};

use deskdive::{
    control::*,
    desktop::{
        CaptureRequest, DesktopError, InputEvent, InputKind, InputSource, MouseButton, NormPoint,
        PointerState, Primitive,
    },
    models::{
        BrainEvent, BrainInput, ModelCapabilities, ModelError, MotorEvent, MotorGoal, MotorStatus,
        Target, TimedPointerState, Verdict,
    },
    overlay::{OverlayEvent, OverlayShape, PillState},
    ui_copy::ERR_DRIFT_CANCELLED,
};
use tokio::time::{Instant, timeout};

use support::*;

#[tokio::test]
async fn stale_generation_or_scene_is_rejected_without_side_effects() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let status = control.status().await.unwrap();
    let trace = io.trace.lock().unwrap().clone();
    let mut generation = envelope(&status);
    generation.generation_id += 1;
    let mut scene = envelope(&status);
    scene.scene_revision += 1;
    for (header, update) in [
        (generation, Update::Ready(Action::Text("stale".into()))),
        (scene, Update::Ready(Action::Clear)),
        (
            envelope(&status),
            Update::SceneDelta {
                base_revision: status.scene_revision + 1,
                changes: vec![],
            },
        ),
    ] {
        let result = control.submit(header, update).await.unwrap();
        assert!(
            matches!(result, ResultMsg::Nack { current_generation, current_revision, .. }
            if current_generation == status.generation_id && current_revision == status.scene_revision)
        );
    }
    assert_eq!(control.status().await.unwrap(), status);
    assert_eq!(*io.trace.lock().unwrap(), trace);
}

#[tokio::test]
async fn capture_excludes_the_hud_and_restores_even_after_a_backend_error() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let frame = control.observe(CaptureRequest::default()).await.unwrap();
    let result = control
        .observe(CaptureRequest {
            monitor_id: Some("missing".into()),
            max_size: None,
        })
        .await;
    assert!(matches!(
        result,
        Err(ControlError::Desktop(DesktopError::Unavailable(_)))
    ));
    assert_eq!(
        control.status().await.unwrap().observation_id,
        Some(frame.observation_id)
    );
    assert!(
        io.trace
            .lock()
            .unwrap()
            .ends_with(&["hide", "observe", "restore", "hide", "observe", "restore"])
    );
}

fn semantic(intent: &str, target: &str) -> Update {
    Update::SemanticAction {
        intent: intent.into(),
        target: target.into(),
        expected_effect: "Done".into(),
    }
}

async fn submit(control: &ControlHandle, update: Update) -> Result<ResultMsg, ControlError> {
    control
        .submit(envelope(&control.status().await.unwrap()), update)
        .await
}

#[tokio::test]
async fn native_focus_and_paste_bypass_motor_and_use_the_source_observation() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let result = submit(&control, semantic("focus_window", "Editor"))
        .await
        .unwrap();
    assert!(matches!(result, ResultMsg::Verified(_)));
    let id = control.status().await.unwrap().observation_id.unwrap();
    let result = submit(&control, semantic("clipboard_paste", "hello"))
        .await
        .unwrap();
    assert!(matches!(result, ResultMsg::Verified(_)));
    assert_eq!(
        *io.applied.lock().unwrap(),
        [(id, Primitive::Text("hello".into()))]
    );
    let trace = io.trace.lock().unwrap();
    assert!(!trace.contains(&"motor"));
    assert!(trace.contains(&"verify"));
}

/// A desktop that can be captured but not driven, such as native Wayland for
/// now, has no physical-takeover monitoring and no HUD. Nothing may reach the
/// desktop from it: not input, and not the launchers behind semantic actions.
#[tokio::test]
async fn a_capture_only_desktop_can_be_watched_but_never_driven() {
    let io = Arc::new(Harness::default());
    io.capture_only.store(true, Ordering::Relaxed);
    let control = io.start().await;
    control.observe(CaptureRequest::default()).await.unwrap();
    let before = control.status().await.unwrap();
    let query = || Target::Query("OK".into());
    let point = NormPoint { x: 0.5, y: 0.5 };
    let acting = [
        Update::Ready(Action::Move { target: query() }),
        Update::Ready(Action::Click {
            target: query(),
            button: MouseButton::Left,
            count: 1,
        }),
        Update::Ready(Action::Drag {
            from: query(),
            to: query(),
        }),
        Update::Ready(Action::Scroll {
            target: query(),
            delta: 3,
        }),
        Update::Ready(Action::Key {
            chord: vec!["Ctrl".into(), "a".into()],
        }),
        Update::Ready(Action::Text("hello".into())),
        // Each of these would start a process or send input.
        semantic("open_url", "deskdive-test://never"),
        semantic("launch_app", "deskdive-no-such-app"),
        semantic("focus_window", "Editor"),
        semantic("clipboard_paste", "hello"),
        semantic("click", "OK"),
        // Even one that would otherwise be held for review first.
        Update::SemanticAction {
            intent: "click".into(),
            target: "OK".into(),
            expected_effect: "Submit payment".into(),
        },
    ];
    for update in acting {
        let result = submit(&control, update.clone()).await;
        assert!(
            matches!(&result, Err(ControlError::Desktop(DesktopError::Unavailable(m)))
                if m.contains("not available")),
            "{update:?} -> {result:?}"
        );
    }
    let after = control.status().await.unwrap();
    assert_eq!(
        (after.state, after.next_seq),
        (before.state, before.next_seq)
    );
    assert!(io.applied.lock().unwrap().is_empty() && io.goals.lock().unwrap().is_empty());
    assert!(!matches!(
        io.scenes
            .lock()
            .unwrap()
            .last()
            .map(|scene| scene.pill.clone()),
        Some(PillState::Reviewing(_))
    ));

    // Looking, drawing and stopping stay available.
    let drawn = submit(
        &control,
        Update::Ready(Action::Circle {
            center: point,
            radius_px: 10.0,
        }),
    )
    .await;
    assert!(drawn.is_ok(), "{drawn:?}");
    let waited = submit(
        &control,
        Update::Ready(Action::Wait(Duration::from_millis(1))),
    )
    .await;
    assert!(waited.is_ok(), "{waited:?}");
    control.observe(CaptureRequest::default()).await.unwrap();
    let stopped = submit(&control, Update::Ready(Action::Stop)).await;
    assert!(stopped.is_ok(), "{stopped:?}");
}

/// The same updates are not refused where input is available.
#[tokio::test]
async fn the_capture_only_check_leaves_a_driveable_desktop_alone() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    for update in [
        semantic("clipboard_paste", "hello"),
        Update::Ready(Action::Text("typed".into())),
    ] {
        let result = submit(&control, update).await;
        assert!(result.is_ok(), "{result:?}");
    }
    assert_eq!(io.applied.lock().unwrap().len(), 2);
}

async fn until_state(control: &ControlHandle, state: SessionState) -> ControlStatus {
    timeout(Duration::from_secs(2), async {
        loop {
            let status = control.status().await.unwrap();
            if status.state == state {
                break status;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("state transition timed out")
}

async fn until_logged(io: &Harness, entry: &str) {
    timeout(Duration::from_secs(2), async {
        while !io.trace.lock().unwrap().contains(&entry) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("event timed out")
}

#[tokio::test]
async fn only_physical_motion_over_the_deadband_cancels_even_a_blocked_actuator() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    submit(
        &control,
        Update::Ready(Action::Circle {
            center: NormPoint { x: 0.5, y: 0.25 },
            radius_px: 8.,
        }),
    )
    .await
    .unwrap();
    let before = control.status().await.unwrap();
    assert_eq!(io.scenes.lock().unwrap().last().unwrap().shapes.len(), 1);
    let active = control.clone();
    let pending =
        tokio::spawn(
            async move { submit(&active, Update::Ready(Action::Text("slow".into()))).await },
        );
    until_logged(&io, "holding").await;
    io.input.push(InputEvent {
        source: InputSource::Synthetic,
        at: Instant::now(),
        kind: InputKind::Motion { dx: 300., dy: 300. },
    });
    io.physical(InputKind::Motion { dx: 6., dy: 0. });
    assert_eq!(control.status().await.unwrap().state, SessionState::Running);
    io.physical(InputKind::Motion { dx: 5., dy: 5. });
    let paused = until_state(&control, SessionState::Paused).await;
    assert!(paused.generation_id > before.generation_id);
    assert!(paused.scene_revision > before.scene_revision);
    assert!(io.tokens.lock().unwrap()[0].is_cancelled());
    assert!(io.trace.lock().unwrap().contains(&"release"));
    assert!(io.scenes.lock().unwrap().last().unwrap().shapes.is_empty());
    assert!(pending.await.unwrap().is_err());
    assert!(matches!(
        control
            .submit(envelope(&before), Update::Ready(Action::Clear))
            .await,
        Ok(ResultMsg::Nack { .. })
    ));
    assert!(io.applied.lock().unwrap().is_empty());
}

fn key(key: &str) -> InputKind {
    InputKind::Key {
        key: key.into(),
        pressed: true,
    }
}

#[tokio::test(start_paused = true)]
async fn double_escape_ignores_synthetic_keys_and_escapes_outside_the_window() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let mut events = control.events().await.unwrap();
    io.physical(key("Escape"));
    io.input.push(InputEvent {
        kind: key("Escape"),
        source: InputSource::Synthetic,
        at: Instant::now(),
    });
    tokio::time::advance(config().double_escape_window + Duration::from_millis(1)).await;
    io.physical(key("Escape"));
    assert_eq!(control.status().await.unwrap().state, SessionState::Ready);
    io.physical(key("Escape"));
    until_state(&control, SessionState::Terminated).await;
    assert!(matches!(
        events.try_recv(),
        Ok(SessionEvent::State(SessionState::Terminated))
    ));
    assert!(io.trace.lock().unwrap().contains(&"flush"));
    assert!(io.trace.lock().unwrap().contains(&"release"));
    assert!(matches!(
        submit(&control, Update::Ready(Action::Text("blocked".into()))).await,
        Err(ControlError::Blocked(SessionState::Terminated))
    ));
    assert!(matches!(
        control.command("blocked".into()).await,
        Err(ControlError::Blocked(SessionState::Terminated))
    ));
    assert!(control.begin_edit().await.is_err());
    assert!(io.applied.lock().unwrap().is_empty());
    control.resume().await.unwrap();
    submit(&control, Update::Ready(Action::Text("allowed".into())))
        .await
        .unwrap();
    assert_eq!(io.applied.lock().unwrap().len(), 1);
    io.hud.push(OverlayEvent::StopClicked);
    until_state(&control, SessionState::Terminated).await;
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn pause_after_desktop_input_never_replays_it() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    io.hud.push(OverlayEvent::BeginEdit);
    until_state(&control, SessionState::Editing).await;
    io.hud.push(OverlayEvent::SubmitCommand("test".into()));
    until_inputs(&io, 2).await;
    let ctx = io.brains.lock().unwrap()[0].0.clone();
    brain_submit(&io, &control, Update::Ready(Action::Text("once".into()))).await;
    assert_eq!(io.applied.lock().unwrap().len(), 1);
    io.hud.push(OverlayEvent::PauseClicked);
    until_state(&control, SessionState::Paused).await;
    assert!(ctx.cancellation_token.is_cancelled());
    io.hud.push(OverlayEvent::ResumeClicked);
    until_state(&control, SessionState::Ready).await;
    assert_eq!(io.brains.lock().unwrap().len(), 1);
    assert_eq!(io.applied.lock().unwrap().len(), 1);
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn play_rechecks_the_screen_after_pointer_takeover_or_pause() {
    for manual in [false, true] {
        let io = Arc::new(Harness::default());
        let control = io.start().await;
        io.hud.push(OverlayEvent::BeginEdit);
        until_state(&control, SessionState::Editing).await;
        io.hud.push(OverlayEvent::SubmitCommand("check".into()));
        until_inputs(&io, 2).await;
        let ctx = io.brains.lock().unwrap()[0].0.clone();
        if manual {
            io.hud.push(OverlayEvent::PauseClicked);
        } else {
            io.physical(InputKind::Motion { dx: 200., dy: 100. });
        }
        until_state(&control, SessionState::Paused).await;
        assert!(ctx.cancellation_token.is_cancelled());
        let captures = io.captures.load(Ordering::SeqCst);
        io.hud.push(OverlayEvent::ResumeClicked);
        until_inputs(&io, 4).await;
        assert!(io.captures.load(Ordering::SeqCst) > captures);
        assert!(io.brains.lock().unwrap()[1].0.generation_id > ctx.generation_id);
        assert_eq!(
            io.brain_inputs
                .lock()
                .unwrap()
                .iter()
                .filter(|i| matches!(i, BrainInput::Text(t) if t == "check"))
                .count(),
            2
        );
        assert!(io.applied.lock().unwrap().is_empty());
    }
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn editing_or_mcp_resume_discards_the_paused_goal() {
    for edit in [false, true] {
        let io = Arc::new(Harness::default());
        let control = io.start().await;
        io.hud.push(OverlayEvent::BeginEdit);
        until_state(&control, SessionState::Editing).await;
        io.hud.push(OverlayEvent::SubmitCommand("check".into()));
        until_inputs(&io, 2).await;
        io.physical(key("a"));
        until_state(&control, SessionState::Paused).await;
        if edit {
            io.hud.push(OverlayEvent::BeginEdit);
            until_state(&control, SessionState::Editing).await;
            io.hud.push(OverlayEvent::CancelEdit);
            until_state(&control, SessionState::Paused).await;
            io.hud.push(OverlayEvent::ResumeClicked);
        } else {
            control.resume().await.unwrap();
        }
        until_state(&control, SessionState::Ready).await;
        assert_eq!(io.brains.lock().unwrap().len(), 1);
    }
}

#[tokio::test]
async fn cancelling_pill_edit_pauses_and_discards_late_submission() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    io.hud.push(OverlayEvent::BeginEdit);
    until_state(&control, SessionState::Editing).await;
    io.hud.push(OverlayEvent::CancelEdit);
    until_state(&control, SessionState::Paused).await;
    io.hud.push(OverlayEvent::ResumeClicked);
    until_state(&control, SessionState::Ready).await;
    io.hud.push(OverlayEvent::SubmitCommand("stale".into()));
    assert_eq!(control.status().await.unwrap().state, SessionState::Ready);
    assert!(io.brains.lock().unwrap().is_empty());
}

#[tokio::test]
async fn begin_edit_releases_before_focus_and_locks_execution_until_submit_or_resume() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    submit(&control, Update::Begin(Kind::Action)).await.unwrap();
    io.hud.push(OverlayEvent::BeginEdit);
    until_state(&control, SessionState::Editing).await;
    assert_eq!(
        io.scenes.lock().unwrap().last().unwrap().pill,
        PillState::Editing
    );
    assert!(
        io.trace
            .lock()
            .unwrap()
            .ends_with(&["release", "flush", "present"])
    );
    assert!(matches!(
        submit(&control, Update::Ready(Action::Clear)).await,
        Err(ControlError::Blocked(SessionState::Editing))
    ));
    io.hud.push(OverlayEvent::ResumeClicked);
    until_state(&control, SessionState::Ready).await;
    submit(&control, Update::Begin(Kind::Action)).await.unwrap();
    io.physical(key("a"));
    until_state(&control, SessionState::Paused).await;
}

fn delete() -> Update {
    Update::Ready(Action::Key {
        chord: vec!["Shift".into(), "Delete".into()],
    })
}

async fn review(control: &ControlHandle, update: Update) -> u64 {
    let result = submit(control, update).await.unwrap();
    assert!(matches!(result, ResultMsg::Nack { .. }));
    let status = control.status().await.unwrap();
    assert_eq!(status.state, SessionState::Reviewing);
    status.review_id.unwrap()
}

#[tokio::test]
async fn review_frees_the_pointer_before_showing_the_prompt_and_requires_the_matching_id() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let id = review(&control, delete()).await;
    assert!(io.applied.lock().unwrap().is_empty());
    {
        let trace = io.trace.lock().unwrap();
        let released = trace.iter().position(|entry| *entry == "release").unwrap();
        let prompt = trace.iter().rposition(|entry| *entry == "present").unwrap();
        assert!(released < prompt);
    }
    assert!(matches!(&io.scenes.lock().unwrap().last().unwrap().pill,
        PillState::Reviewing(prompt) if prompt.review_id == id && prompt.deadline > Instant::now()));
    // The user must be able to reach Confirm with the pointer.
    io.physical(InputKind::Motion {
        dx: 260.,
        dy: -380.,
    });
    io.physical(InputKind::Button {
        button: MouseButton::Left,
        pressed: true,
        on_overlay: true,
    });
    assert_eq!(control.status().await.unwrap().review_id, Some(id));
    io.hud.push(OverlayEvent::ConfirmClicked(id + 1));
    assert!(control.resume().await.is_err());
    assert!(matches!(
        submit(&control, Update::Ready(Action::Clear)).await,
        Err(ControlError::Blocked(SessionState::Reviewing))
    ));
    assert!(io.applied.lock().unwrap().is_empty());
    io.hud.push(OverlayEvent::ConfirmClicked(id));
    until_logged(&io, "apply").await;
    let after = control.status().await.unwrap();
    assert_eq!(after.state, SessionState::Running);
    assert_eq!(after.review_id, None);
    assert_eq!(
        *io.applied.lock().unwrap(),
        [(
            2,
            Primitive::Key {
                chord: vec!["Shift".into(), "Delete".into()]
            }
        )]
    );
    io.hud.push(OverlayEvent::ConfirmClicked(id));
    control.status().await.unwrap();
    assert_eq!(io.applied.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn changing_the_focus_or_target_pixels_blocks_confirm_and_discards_the_proposal() {
    for focus_changed in [true, false] {
        let io = Arc::new(Harness::default());
        let control = io.start().await;
        let id = review(&control, delete()).await;
        if focus_changed {
            io.window.store(2, Ordering::Relaxed);
        } else {
            io.pixel.store(255, Ordering::Relaxed);
        }
        let result = control.confirm_review(id).await.unwrap();
        assert_eq!(result, ResultMsg::Failed(ERR_DRIFT_CANCELLED.into()));
        let paused = control.status().await.unwrap();
        assert_eq!(paused.state, SessionState::Paused);
        assert_eq!(paused.review_id, None);
        control.resume().await.unwrap();
        assert!(control.confirm_review(id).await.is_err());
        assert!(io.applied.lock().unwrap().is_empty());
    }
}

#[tokio::test(start_paused = true)]
async fn timeout_does_not_execute_and_late_confirmation_cannot_revive_review() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let id = review(
        &control,
        Update::Ready(Action::Text("sudo rm -rf dir".into())),
    )
    .await;
    tokio::time::advance(config().review_timeout - Duration::from_millis(1)).await;
    assert_eq!(control.status().await.unwrap().review_id, Some(id));
    tokio::time::advance(Duration::from_millis(1)).await;
    assert_eq!(control.status().await.unwrap().state, SessionState::Paused);
    assert!(control.confirm_review(id).await.is_err());
    io.hud.push(OverlayEvent::ConfirmClicked(id));
    tokio::time::advance(Duration::from_secs(30)).await;
    assert_eq!(control.status().await.unwrap().review_id, None);
    assert!(io.applied.lock().unwrap().is_empty());
}

#[tokio::test]
async fn cancellation_paths_discard_reviews_including_clicks_outside_the_hud() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    for event in 0..5 {
        let id = review(&control, delete()).await;
        match event {
            0 => control.cancel_review(id).await.unwrap(),
            1 => io.hud.push(OverlayEvent::CancelClicked(id)),
            2 => io.physical(InputKind::Button {
                button: MouseButton::Left,
                pressed: true,
                on_overlay: false,
            }),
            3 => io.physical(InputKind::Scroll { delta: 1 }),
            _ => io.physical(key("Escape")),
        }
        let status = until_state(&control, SessionState::Paused).await;
        assert_eq!(status.review_id, None);
        control.resume().await.unwrap();
        assert!(control.confirm_review(id).await.is_err());
    }
    assert!(io.applied.lock().unwrap().is_empty());
}

#[tokio::test]
async fn destructive_intents_labels_shell_commands_and_chords_all_gate_before_motor() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    for update in [
        semantic("Send", "draft"),
        semantic("Submit", "form"),
        semantic("Purchase", "order"),
        semantic("delete_file", "archive"),
        semantic("grant_permission", "share"),
        semantic("clipboard_paste", "mkfs.ext4 /dev/example"),
        Update::Ready(Action::Text("dd if=example of=target".into())),
        Update::Ready(Action::Text("chmod 777 file".into())),
        Update::Ready(Action::Key {
            chord: vec!["CTRL".into(), "Backspace".into()],
        }),
        Update::Ready(Action::Click {
            target: Target::Query("Send email".into()),
            button: MouseButton::Left,
            count: 1,
        }),
    ] {
        let id = review(&control, update).await;
        control.cancel_review(id).await.unwrap();
        control.resume().await.unwrap();
    }
    assert!(io.applied.lock().unwrap().is_empty());
    assert!(!io.trace.lock().unwrap().contains(&"motor"));
}

#[tokio::test]
async fn emergency_stop_preempts_confirmation_capture_and_restores_the_overlay() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let id = review(&control, delete()).await;
    io.stall_capture.store(true, Ordering::Relaxed);
    io.hud.push(OverlayEvent::ConfirmClicked(id));
    until_logged(&io, "capturing").await;
    io.hud.push(OverlayEvent::StopClicked);
    let stopped = until_state(&control, SessionState::Terminated).await;
    assert_eq!(stopped.review_id, None);
    assert!(io.applied.lock().unwrap().is_empty());
    let trace = io.trace.lock().unwrap();
    assert_eq!(trace.iter().filter(|x| **x == "hide").count(), 2);
    assert_eq!(trace.iter().filter(|x| **x == "restore").count(), 2);
}

#[tokio::test]
async fn confirmed_semantic_send_is_grounded_once_then_verified_against_the_fresh_frame() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let id = review(&control, semantic("send", "Send message")).await;
    let result = control.confirm_review(id).await.unwrap();
    assert!(matches!(
        result,
        ResultMsg::Verified(Evidence {
            observation_id: 3,
            verdict: Verdict::Confirmed { .. },
            ..
        })
    ));
    assert_eq!(
        *io.applied.lock().unwrap(),
        [(
            2,
            Primitive::Click {
                point: NormPoint { x: 0.25, y: 0.75 },
                button: MouseButton::Left,
                count: 1
            }
        )]
    );
    assert_eq!(
        *io.goals.lock().unwrap(),
        [MotorGoal::Click {
            query: Target::Query("Send message".into()),
            button: MouseButton::Left,
            count: 1,
        }]
    );
    let checks = io.checks.lock().unwrap();
    assert_eq!(checks.len(), 1);
    assert_eq!(checks[0].before.observation_id, 2);
    assert_eq!(checks[0].after.observation_id, 3);
    assert_eq!(checks[0].expected_effect, "Done");
}

#[tokio::test]
async fn stale_motor_observation_cannot_inject_into_a_different_frame() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    *io.motor_events.lock().unwrap() = Some(vec![
        MotorEvent::Target {
            observation_id: 77,
            point: NormPoint { x: 0., y: 0. },
            bounds: None,
        },
        MotorEvent::Finished {
            status: MotorStatus::Completed,
        },
    ]);
    let result = submit(
        &control,
        Update::Ready(Action::Move {
            target: Target::Query("icon".into()),
        }),
    )
    .await;
    assert!(matches!(result, Ok(ResultMsg::Nack { .. })));
    assert!(io.applied.lock().unwrap().is_empty());
}

fn samples() -> Vec<MotorEvent> {
    let row = |ms, x, left, scroll| TimedPointerState {
        offset: Duration::from_millis(ms),
        state: PointerState {
            point: NormPoint { x, y: 0.5 },
            left,
            right: false,
            scroll,
        },
    };
    vec![
        MotorEvent::Samples {
            observation_id: 1,
            timed_pointer_states: vec![row(0, 0.2, true, 0), row(500, 0.9, false, 3)],
        },
        MotorEvent::Finished {
            status: MotorStatus::Completed,
        },
    ]
}

async fn trajectory() -> (
    Arc<Harness>,
    ControlHandle,
    tokio::task::JoinHandle<Result<ResultMsg, ControlError>>,
) {
    let io = Arc::new(Harness {
        capabilities: ModelCapabilities {
            continuous_motor: true,
            ..Default::default()
        },
        motor_events: std::sync::Mutex::new(Some(samples())),
        ..Default::default()
    });
    let control = io.start().await;
    let active = control.clone();
    let pending = tokio::spawn(async move {
        submit(
            &active,
            Update::Ready(Action::Drag {
                from: Target::Query("handle".into()),
                to: Target::Query("panel".into()),
            }),
        )
        .await
    });
    timeout(Duration::from_secs(1), async {
        while io.applied.lock().unwrap().len() < 2 {
            assert!(
                !pending.is_finished(),
                "trajectory ended before button down"
            );
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    (io, control, pending)
}

#[tokio::test(start_paused = true)]
async fn timed_trajectory_applies_button_edges_and_scroll_once_at_capture_offsets() {
    let (io, _control, pending) = trajectory().await;
    tokio::time::advance(Duration::from_millis(499)).await;
    assert_eq!(io.applied.lock().unwrap().len(), 2);
    tokio::time::advance(Duration::from_millis(1)).await;
    assert!(matches!(
        pending.await.unwrap().unwrap(),
        ResultMsg::Verified(_)
    ));
    let end = NormPoint { x: 0.9, y: 0.5 };
    assert_eq!(
        *io.applied.lock().unwrap(),
        [
            (
                1,
                Primitive::Move {
                    point: NormPoint { x: 0.2, y: 0.5 }
                }
            ),
            (
                1,
                Primitive::Press {
                    button: MouseButton::Left
                }
            ),
            (1, Primitive::Move { point: end }),
            (
                1,
                Primitive::Release {
                    button: MouseButton::Left
                }
            ),
            (
                1,
                Primitive::Scroll {
                    target: end,
                    delta: 3
                }
            ),
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn physical_takeover_drops_remaining_motor_rows_during_held_drag() {
    let (io, control, pending) = trajectory().await;
    io.physical(InputKind::Motion { dx: -10., dy: 0. });
    until_state(&control, SessionState::Paused).await;
    assert!(pending.await.unwrap().is_err());
    assert!(io.trace.lock().unwrap().contains(&"release"));
    assert!(
        io.tokens
            .lock()
            .unwrap()
            .iter()
            .all(|token| token.is_cancelled())
    );
    tokio::time::advance(Duration::from_secs(4)).await;
    assert_eq!(io.applied.lock().unwrap().len(), 2);
    assert!(!io.trace.lock().unwrap().contains(&"verify"));
}

async fn until_inputs(io: &Harness, count: usize) {
    timeout(Duration::from_secs(2), async {
        while io.brain_inputs.lock().unwrap().len() < count {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("brain input timed out");
}

async fn queue_brain_update(io: &Harness, control: &ControlHandle, update: Update) -> String {
    let envelope = envelope(&control.status().await.unwrap());
    let command_id = envelope.command_id.clone();
    io.brains
        .lock()
        .unwrap()
        .last()
        .unwrap()
        .1
        .unbounded_send(BrainEvent::Update { envelope, update })
        .unwrap();
    command_id
}

async fn brain_submit(io: &Harness, control: &ControlHandle, update: Update) -> ResultMsg {
    let offset = io.brain_inputs.lock().unwrap().len();
    let id = queue_brain_update(io, control, update).await;
    until_inputs(io, offset + 2).await;
    let status = control.status().await.unwrap();
    let inputs = io.brain_inputs.lock().unwrap();
    let BrainInput::ToolResult { command_id, result } = &inputs[offset] else {
        panic!("expected Brain tool result");
    };
    assert_eq!(command_id, &id);
    assert!(matches!(&inputs[offset + 1],
        BrainInput::Observation { observation, scene_revision }
        if Some(observation.observation_id) == status.observation_id
            && *scene_revision == status.scene_revision));
    result.clone()
}

fn repeat_nack(status: &ControlStatus) -> ResultMsg {
    ResultMsg::Nack {
        reason: "Repeated identical desktop action blocked. Inspect the screen or try a different approach.".into(),
        current_generation: status.generation_id,
        current_revision: status.scene_revision,
    }
}

#[tokio::test]
async fn brain_waits_can_repeat_without_injecting_input() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    control.command("wait".into()).await.unwrap();
    until_inputs(&io, 2).await;
    for _ in 0..6 {
        let update = Update::Ready(Action::Wait(Duration::from_millis(1)));
        assert!(matches!(
            brain_submit(&io, &control, update).await,
            ResultMsg::Executed { .. }
        ));
    }
    assert!(io.applied.lock().unwrap().is_empty());
    assert_eq!(control.status().await.unwrap().state, SessionState::Running);
}

#[tokio::test]
async fn fourth_brain_click_or_text_is_blocked_and_a_different_action_can_execute() {
    let clicks = [0.25, 0.254, 0.258, 0.262].map(|x| {
        Update::Ready(Action::Click {
            target: Target::Point(NormPoint { x, y: 0.5 }),
            button: MouseButton::Left,
            count: 1,
        })
    });
    let texts = ["repeat"; 4].map(|text| Update::Ready(Action::Text(text.into())));
    for [first, second, third, fourth] in [clicks, texts] {
        let io = Arc::new(Harness::default());
        let control = io.start().await;
        control.command("repeat".into()).await.unwrap();
        until_inputs(&io, 2).await;
        for (index, update) in [first, second, third].into_iter().enumerate() {
            assert!(matches!(
                brain_submit(&io, &control, update).await,
                ResultMsg::Executed { .. } | ResultMsg::Verified(_)
            ));
            assert_eq!(io.applied.lock().unwrap().len(), index + 1);
        }
        for action in [Action::Inspect { target: None }, Action::Clear] {
            assert!(matches!(
                brain_submit(&io, &control, Update::Ready(action)).await,
                ResultMsg::Executed { .. }
            ));
        }
        let invalid = Update::Ready(Action::Key { chord: vec![] });
        assert_eq!(
            brain_submit(&io, &control, invalid).await,
            ResultMsg::Failed("Empty key chord".into())
        );
        let before = control.status().await.unwrap();
        assert_eq!(
            brain_submit(&io, &control, fourth).await,
            repeat_nack(&before)
        );
        assert_eq!(io.applied.lock().unwrap().len(), 3);
        let after = control.status().await.unwrap();
        assert_eq!(after.state, SessionState::Running);
        assert_eq!(after.generation_id, before.generation_id);
        assert_eq!(after.observation_id, before.observation_id);

        let different = Update::Ready(Action::Text("different".into()));
        assert!(matches!(
            brain_submit(&io, &control, different).await,
            ResultMsg::Executed { .. }
        ));
        assert_eq!(io.applied.lock().unwrap().len(), 4);
        assert_eq!(control.status().await.unwrap().state, SessionState::Running);
    }
}

#[tokio::test]
async fn a_new_command_gets_its_own_repeat_streak() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let update = Update::Ready(Action::Text("repeat".into()));
    for command in ["first", "second"] {
        let inputs = io.brain_inputs.lock().unwrap().len();
        let before = control.status().await.unwrap().generation_id;
        control.command(command.into()).await.unwrap();
        until_inputs(&io, inputs + 2).await;
        assert!(control.status().await.unwrap().generation_id > before);
        for _ in 0..3 {
            assert!(matches!(
                brain_submit(&io, &control, update.clone()).await,
                ResultMsg::Executed { .. }
            ));
        }
    }
    assert_eq!(io.applied.lock().unwrap().len(), 6);
}

#[tokio::test]
async fn direct_desktop_submissions_are_exempt_from_the_repeat_guard() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    for _ in 0..6 {
        assert!(matches!(
            submit(&control, Update::Ready(Action::Text("repeat".into()))).await,
            Ok(ResultMsg::Executed { .. })
        ));
    }
    assert_eq!(io.applied.lock().unwrap().len(), 6);
}

#[tokio::test]
async fn each_physically_confirmed_brain_action_counts_once() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    control.command("review each action".into()).await.unwrap();
    until_inputs(&io, 2).await;
    for applied in 0..3 {
        io.trace.lock().unwrap().clear();
        let command_id = queue_brain_update(&io, &control, delete()).await;
        until_logged(&io, "present").await;
        let reviewing = control.status().await.unwrap();
        assert_eq!(reviewing.state, SessionState::Reviewing);
        assert_eq!(io.applied.lock().unwrap().len(), applied);
        io.hud
            .push(OverlayEvent::ConfirmClicked(reviewing.review_id.unwrap()));
        let result_index = 2 + applied * 2;
        until_inputs(&io, result_index + 2).await;
        assert!(matches!(&io.brain_inputs.lock().unwrap()[result_index],
            BrainInput::ToolResult { command_id: id, result: ResultMsg::Executed { .. } }
            if id == &command_id));
    }
    let before = control.status().await.unwrap();
    assert_eq!(
        brain_submit(&io, &control, delete()).await,
        repeat_nack(&before)
    );
    assert_eq!(io.applied.lock().unwrap().len(), 3);
    let after = control.status().await.unwrap();
    assert_eq!(after.state, SessionState::Running);
    assert_eq!(after.review_id, None);
}

#[tokio::test]
async fn new_command_fences_old_brain_and_tool_result_returns_to_active_stream() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    control.command("first".into()).await.unwrap();
    until_inputs(&io, 2).await;
    let old = control.status().await.unwrap();
    let first = io.brains.lock().unwrap()[0].0.clone();
    assert_eq!(old.generation_id, first.generation_id);
    io.hud.push(OverlayEvent::BeginEdit);
    until_state(&control, SessionState::Editing).await;
    assert!(first.cancellation_token.is_cancelled());
    io.hud.push(OverlayEvent::SubmitCommand("second".into()));
    until_inputs(&io, 4).await;
    let current = control.status().await.unwrap();
    assert!(current.generation_id > old.generation_id);
    assert_eq!(current.state, SessionState::Running);
    assert!(matches!(io.brain_inputs.lock().unwrap().as_slice(),
        [BrainInput::Text(a), BrainInput::Observation { .. }, BrainInput::Text(b),
         BrainInput::Observation { observation, scene_revision }]
        if a == "first" && b == "second" && Some(observation.observation_id) == current.observation_id
        && *scene_revision == current.scene_revision));
    let (ctx, events) = io.brains.lock().unwrap()[1].clone();
    events
        .unbounded_send(BrainEvent::Update {
            envelope: envelope(&old),
            update: Update::Ready(Action::Text("stale".into())),
        })
        .unwrap();
    until_inputs(&io, 5).await;
    assert!(matches!(
        io.brain_inputs.lock().unwrap()[4],
        BrainInput::ToolResult {
            result: ResultMsg::Nack { .. },
            ..
        }
    ));
    events
        .unbounded_send(BrainEvent::Update {
            envelope: envelope(&current),
            update: Update::Ready(Action::Text("written".into())),
        })
        .unwrap();
    until_logged(&io, "apply").await;
    timeout(Duration::from_secs(2), async {
        while !io.brain_inputs.lock().unwrap().iter().any(|i| {
            matches!(
                i,
                BrainInput::ToolResult {
                    result: ResultMsg::Executed { .. },
                    ..
                }
            )
        }) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(io.applied.lock().unwrap().len(), 1);
    events.unbounded_send(BrainEvent::Audio(vec![42])).unwrap();
    until_logged(&io, "play").await;
    io.physical(key("Space"));
    until_state(&control, SessionState::Paused).await;
    assert!(ctx.cancellation_token.is_cancelled());
}

#[tokio::test]
async fn final_speech_starts_brain_and_review_returns_only_the_confirmed_tool_result() {
    let io = Arc::new(Harness {
        capabilities: ModelCapabilities {
            speech_input: true,
            ..Default::default()
        },
        ..Default::default()
    });
    let control = io.start().await;
    assert_eq!(
        control.status().await.unwrap().state,
        SessionState::Listening
    );
    let mic = io.microphones.lock().unwrap()[0].clone();
    mic.unbounded_send(vec![1]).unwrap();
    mic.unbounded_send(vec![2]).unwrap();
    mic.unbounded_send(vec![3]).unwrap();
    until_inputs(&io, 2).await;
    assert!(
        matches!(&io.brain_inputs.lock().unwrap()[0], BrainInput::Text(text) if text == "draft")
    );
    assert_eq!(io.brains.lock().unwrap().len(), 1);
    let (_, events) = io.brains.lock().unwrap()[0].clone();
    let header = envelope(&control.status().await.unwrap());
    events
        .unbounded_send(BrainEvent::Update {
            envelope: header.clone(),
            update: delete(),
        })
        .unwrap();
    let waiting = until_state(&control, SessionState::Reviewing).await;
    assert_eq!(io.brain_inputs.lock().unwrap().len(), 2);
    assert!(io.applied.lock().unwrap().is_empty());
    control
        .confirm_review(waiting.review_id.unwrap())
        .await
        .unwrap();
    until_inputs(&io, 3).await;
    assert!(matches!(&io.brain_inputs.lock().unwrap()[2],
        BrainInput::ToolResult { command_id, result: ResultMsg::Executed { .. } } if command_id == &header.command_id));
    control.stop().await.unwrap();
    assert!(
        io.speech_tokens
            .lock()
            .unwrap()
            .iter()
            .all(|token| token.is_cancelled())
    );
}

#[tokio::test]
async fn duplex_speech_forwards_pcm_and_barge_in_flushes_playback() {
    let io = Arc::new(Harness {
        capabilities: ModelCapabilities {
            speech_input: true,
            brain_audio_input: true,
            ..Default::default()
        },
        ..Default::default()
    });
    let control = io.start().await;
    let mic = io.microphones.lock().unwrap()[0].clone();
    mic.unbounded_send(vec![9, 8]).unwrap();
    until_inputs(&io, 2).await;
    mic.unbounded_send(vec![7, 6]).unwrap();
    until_inputs(&io, 3).await;
    assert!(
        matches!(&io.brain_inputs.lock().unwrap()[2], BrainInput::Audio(pcm) if pcm == &[7, 6])
    );
    let (ctx, events) = io.brains.lock().unwrap()[0].clone();
    events.unbounded_send(BrainEvent::Audio(vec![4])).unwrap();
    until_logged(&io, "play").await;
    io.trace.lock().unwrap().clear();
    mic.unbounded_send(vec![1]).unwrap();
    until_state(&control, SessionState::Listening).await;
    assert!(ctx.cancellation_token.is_cancelled());
    assert!(io.trace.lock().unwrap().contains(&"flush"));
    // The same recognizer that noticed speech owns the start of this utterance.
    mic.unbounded_send(vec![2]).unwrap();
    mic.unbounded_send(vec![3]).unwrap();
    until_inputs(&io, 5).await;
    assert!(matches!(&io.brain_inputs.lock().unwrap()[3], BrainInput::Text(s) if s == "draft"));
    control.stop().await.unwrap();
    assert!(
        io.speech_tokens
            .lock()
            .unwrap()
            .iter()
            .all(|t| t.is_cancelled())
    );
}

#[tokio::test(start_paused = true)]
async fn continuous_motor_supplies_fresh_frames_after_a_slow_reader_drains_the_queue() {
    let io = Arc::new(Harness {
        capabilities: ModelCapabilities {
            continuous_motor: true,
            ..Default::default()
        },
        ..Default::default()
    });
    let control = io.start().await;
    let update = Update::Ready(Action::Move {
        target: Target::Query("icon".into()),
    });
    let result = timeout(Duration::from_secs(1), submit(&control, update))
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(result, ResultMsg::Executed { .. }));
    assert_eq!(
        *io.applied.lock().unwrap(),
        [(
            3,
            Primitive::Move {
                point: NormPoint { x: 0.4, y: 0.5 }
            }
        )]
    );
}

#[tokio::test]
async fn stop_takes_effect_even_if_the_review_window_never_finishes_drawing() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    io.stall_prompt.store(true, Ordering::Relaxed);
    let active = control.clone();
    let proposal = tokio::spawn(async move { submit(&active, delete()).await });
    until_logged(&io, "drawing").await;
    assert!(io.trace.lock().unwrap().contains(&"release"));
    io.hud.push(OverlayEvent::StopClicked);
    until_state(&control, SessionState::Terminated).await;
    assert!(proposal.await.unwrap().is_err());
    assert!(io.applied.lock().unwrap().is_empty());
}

#[tokio::test]
async fn start_subscribes_to_both_sources_before_returning_the_handle() {
    let io = Arc::new(Harness::default());
    let _control = io.start().await;
    let trace = io.trace.lock().unwrap();
    assert!(trace.contains(&"monitor") && trace.contains(&"hud"));
}

#[tokio::test(start_paused = true)]
async fn deadline_cancels_a_stalled_backend_and_releases_held_inputs() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let result = submit(&control, Update::Ready(Action::Text("slow".into()))).await;
    assert!(matches!(
        result,
        Err(ControlError::Model(ModelError::DeadlineExceeded))
    ));
    assert!(io.tokens.lock().unwrap()[0].is_cancelled());
    assert!(io.trace.lock().unwrap().contains(&"release"));
    assert!(io.applied.lock().unwrap().is_empty());
}

#[tokio::test]
async fn keyboard_takeover_preempts_a_stalled_canvas_update() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    io.stall_canvas.store(true, Ordering::Relaxed);
    let active = control.clone();
    let draw = tokio::spawn(async move {
        submit(
            &active,
            Update::Ready(Action::Label {
                at: NormPoint { x: 0.5, y: 0.4 },
                text: "here".into(),
            }),
        )
        .await
    });
    until_logged(&io, "canvas").await;
    io.physical(key("a"));
    until_state(&control, SessionState::Paused).await;
    assert!(draw.await.unwrap().is_err());
    assert!(io.scenes.lock().unwrap().last().unwrap().shapes.is_empty());
}

#[tokio::test]
async fn finishing_a_voice_turn_retires_its_generation_before_the_next_utterance() {
    let io = Arc::new(Harness {
        capabilities: ModelCapabilities {
            speech_input: true,
            ..Default::default()
        },
        ..Default::default()
    });
    let control = io.start().await;
    io.microphones.lock().unwrap()[0]
        .unbounded_send(vec![3])
        .unwrap();
    until_inputs(&io, 2).await;
    let first = control.status().await.unwrap();
    let (old, events) = io.brains.lock().unwrap()[0].clone();
    events.unbounded_send(BrainEvent::Finished).unwrap();
    let idle = until_state(&control, SessionState::Listening).await;
    assert!(old.cancellation_token.is_cancelled());
    assert!(idle.generation_id > first.generation_id);
    io.microphones
        .lock()
        .unwrap()
        .last()
        .unwrap()
        .unbounded_send(vec![3])
        .unwrap();
    until_inputs(&io, 4).await;
    let mut stale = envelope(&first);
    stale.observation_id = None;
    assert!(matches!(
        control
            .submit(stale, Update::Ready(Action::Text("old".into())))
            .await,
        Ok(ResultMsg::Nack { .. })
    ));
    assert!(io.applied.lock().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_command_supersedes_in_flight_and_queued_work_from_other_handles() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let first = control.clone();
    let pending =
        tokio::spawn(
            async move { submit(&first, Update::Ready(Action::Text("slow".into()))).await },
        );
    until_logged(&io, "holding").await;
    let header = envelope(&control.status().await.unwrap());
    let queued = control.submit(header, Update::Ready(Action::Text("queued".into())));
    tokio::pin!(queued);
    assert!(futures::poll!(&mut queued).is_pending());
    control.command("replace both".into()).await.unwrap();
    let status = control.status().await.unwrap();
    assert!(matches!(
        pending.await.unwrap(),
        Err(ControlError::Model(ModelError::Cancelled))
    ));
    assert!(
        matches!(queued.await, Ok(ResultMsg::Nack { current_generation, .. }) if current_generation == status.generation_id)
    );
    assert!(io.applied.lock().unwrap().is_empty());
}

#[tokio::test]
async fn high_risk_expected_effect_requires_review_even_for_a_generic_button_label() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    review(
        &control,
        Update::SemanticAction {
            intent: "click".into(),
            target: "OK".into(),
            expected_effect: "Submit payment".into(),
        },
    )
    .await;
    assert!(matches!(&io.scenes.lock().unwrap().last().unwrap().pill,
        PillState::Reviewing(prompt) if prompt.summary.contains("Submit payment")));
    assert!(io.goals.lock().unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn receipt_includes_the_time_spent_behind_another_request() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let previous = control.clone();
    let wait = tokio::spawn(async move {
        submit(
            &previous,
            Update::Ready(Action::Wait(Duration::from_millis(200))),
        )
        .await
    });
    let status = until_state(&control, SessionState::Running).await;
    let queued = control.submit(
        envelope(&status),
        Update::Ready(Action::Text("after".into())),
    );
    tokio::pin!(queued);
    assert!(futures::poll!(&mut queued).is_pending());
    tokio::time::advance(Duration::from_millis(199)).await;
    assert!(io.applied.lock().unwrap().is_empty());
    tokio::time::advance(Duration::from_millis(1)).await;
    wait.await.unwrap().unwrap();
    assert!(
        matches!(queued.await.unwrap(), ResultMsg::Executed { timings, .. }
        if timings.queued >= Duration::from_millis(200))
    );
}

#[tokio::test]
async fn locate_is_read_only_and_scene_deltas_append_until_a_clear() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    submit(
        &control,
        Update::Ready(Action::Inspect {
            target: Some(Target::Query("icon".into())),
        }),
    )
    .await
    .unwrap();
    let first = control.status().await.unwrap();
    let arrow = OverlayShape::Arrow {
        from: NormPoint { x: 0., y: 0. },
        to: NormPoint { x: 0.25, y: 0.75 },
    };
    let delta = Update::SceneDelta {
        base_revision: first.scene_revision,
        changes: vec![arrow.clone()],
    };
    control
        .submit(envelope(&first), delta.clone())
        .await
        .unwrap();
    let second = control.status().await.unwrap();
    assert_eq!(second.scene_revision, first.scene_revision + 1);
    let scene = io.scenes.lock().unwrap().last().unwrap().clone();
    assert_eq!(scene.bounds.x, -20);
    assert!(matches!(&scene.shapes[..], [OverlayShape::Circle {..}, shape] if *shape == arrow));
    assert!(matches!(
        control.submit(envelope(&second), delta).await.unwrap(),
        ResultMsg::Nack { .. }
    ));
    submit(&control, Update::Ready(Action::Clear))
        .await
        .unwrap();
    assert!(io.scenes.lock().unwrap().last().unwrap().shapes.is_empty());
    assert!(io.applied.lock().unwrap().is_empty());
}

#[tokio::test]
async fn grounded_direct_actions_keep_normalized_coordinates_and_button_details() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let p = NormPoint { x: 0., y: 1. };
    let q = NormPoint { x: 0.85, y: 0.25 };
    for action in [
        Action::Move {
            target: Target::Point(p),
        },
        Action::Click {
            target: Target::Point(q),
            button: MouseButton::Right,
            count: 2,
        },
        Action::Drag {
            from: Target::Point(p),
            to: Target::Point(q),
        },
        Action::Scroll {
            target: Target::Point(p),
            delta: -3,
        },
    ] {
        submit(&control, Update::Ready(action)).await.unwrap();
    }
    assert_eq!(
        *io.applied.lock().unwrap(),
        [
            (1, Primitive::Move { point: p }),
            (
                1,
                Primitive::Click {
                    point: q,
                    button: MouseButton::Right,
                    count: 2
                }
            ),
            (
                2,
                Primitive::Drag {
                    from: p,
                    to: q,
                    button: MouseButton::Left
                }
            ),
            (
                3,
                Primitive::Scroll {
                    target: p,
                    delta: -3
                }
            ),
        ]
    );
    let invalid = Action::Move {
        target: Target::Point(NormPoint { x: 1.1, y: 0.5 }),
    };
    assert!(matches!(
        submit(&control, Update::Ready(invalid)).await,
        Err(ControlError::InvalidRequest(_))
    ));
    assert_eq!(io.applied.lock().unwrap().len(), 4);
}

#[tokio::test]
async fn fragments_do_not_inject_and_cancellation_and_stop_invalidate_the_generation() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let before = control.status().await.unwrap();
    submit(&control, Update::Begin(Kind::Action)).await.unwrap();
    submit(&control, Update::Delta("rm -rf".into()))
        .await
        .unwrap();
    submit(&control, Update::Cancelled("abort".into()))
        .await
        .unwrap();
    let after = control.status().await.unwrap();
    assert_eq!(after.state, SessionState::Paused);
    assert!(after.generation_id > before.generation_id);
    assert_eq!(after.next_seq, before.next_seq + 3);
    control.resume().await.unwrap();
    submit(&control, Update::Ready(Action::Stop)).await.unwrap();
    assert_eq!(
        control.status().await.unwrap().state,
        SessionState::Terminated
    );
    assert!(io.applied.lock().unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn duplex_audio_cannot_displace_an_outstanding_tool_result() {
    let io = Arc::new(Harness {
        capabilities: ModelCapabilities {
            speech_input: true,
            brain_audio_input: true,
            ..Default::default()
        },
        ..Default::default()
    });
    let control = io.start().await;
    let mic = io.microphones.lock().unwrap()[0].clone();
    mic.unbounded_send(vec![9]).unwrap();
    until_inputs(&io, 2).await;
    let old = control.status().await.unwrap();
    let (_, events) = io.brains.lock().unwrap()[0].clone();
    events
        .unbounded_send(BrainEvent::Update {
            envelope: envelope(&old),
            update: Update::Ready(Action::Wait(Duration::from_secs(1))),
        })
        .unwrap();
    for _ in 0..10 {
        tokio::task::yield_now().await;
        if control.status().await.unwrap().next_seq != old.next_seq {
            break;
        }
    }
    assert!(control.status().await.unwrap().next_seq > old.next_seq);
    for _ in 0..64 {
        mic.unbounded_send(vec![9]).unwrap();
    }
    tokio::task::yield_now().await;
    tokio::time::advance(Duration::from_secs(1)).await;
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
    let history = io.brain_inputs.lock().unwrap();
    assert!(history.iter().any(|input| matches!(
        input,
        BrainInput::ToolResult {
            result: ResultMsg::Executed { .. },
            ..
        }
    )));
    assert_eq!(
        history
            .iter()
            .filter(|i| matches!(i, BrainInput::Audio(_)))
            .count(),
        65
    );
}

#[tokio::test]
async fn brain_receives_a_fresh_observation_after_unverified_text_entry() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    control.command("write".into()).await.unwrap();
    until_inputs(&io, 2).await;
    let first = control.status().await.unwrap();
    let (_, brain) = io.brains.lock().unwrap()[0].clone();
    brain
        .unbounded_send(BrainEvent::Update {
            envelope: envelope(&first),
            update: Update::Ready(Action::Text("input".into())),
        })
        .unwrap();
    until_inputs(&io, 4).await;
    assert!(matches!(&io.brain_inputs.lock().unwrap()[3],
        BrainInput::Observation { observation, .. } if observation.observation_id > first.observation_id.unwrap()));
    assert_eq!(io.applied.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn post_action_capture_failure_invalidates_the_old_frame_without_repeating_input() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    control.observe(CaptureRequest::default()).await.unwrap();
    let old = envelope(&control.status().await.unwrap());
    io.fail_capture.store(true, Ordering::Relaxed);
    let result = control
        .submit(old.clone(), semantic("clipboard_paste", "once"))
        .await;
    assert!(matches!(result, Ok(ResultMsg::Failed(reason)) if reason.contains("executed")));
    assert_eq!(control.status().await.unwrap().observation_id, None);
    assert!(matches!(
        control
            .submit(old, Update::Ready(Action::Text("retry".into())))
            .await,
        Ok(ResultMsg::Nack { .. })
    ));
    assert_eq!(io.applied.lock().unwrap().len(), 1);
    assert!(
        io.trace
            .lock()
            .unwrap()
            .ends_with(&["hide", "observe", "restore"])
    );
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn bar_questions_and_manual_input_share_a_stream_without_capturing_while_waiting() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    io.hud.push(OverlayEvent::BeginEdit);
    until_state(&control, SessionState::Editing).await;
    io.hud.push(OverlayEvent::SubmitCommand("plan".into()));
    until_inputs(&io, 2).await;
    let (ctx, events) = io.brains.lock().unwrap()[0].clone();
    for (i, event) in [
        BrainEvent::AskUser("Title?".into()),
        BrainEvent::AskUser("Date?".into()),
        BrainEvent::WaitForUser("Select the window".into()),
    ]
    .into_iter()
    .enumerate()
    {
        events.unbounded_send(event).unwrap();
        until_state(&control, SessionState::Paused).await;
        let captures = io.captures.load(Ordering::SeqCst);
        io.physical(key("x"));
        io.physical(InputKind::Motion { dx: 110., dy: 35. });
        assert!(control.observe(CaptureRequest::default()).await.is_err());
        assert!(control.resume().await.is_err());
        assert_eq!(io.captures.load(Ordering::SeqCst), captures);
        if i < 2 {
            io.hud.push(OverlayEvent::BeginEdit);
            until_state(&control, SessionState::Editing).await;
            io.hud
                .push(OverlayEvent::SubmitCommand(["Demo", "Monday"][i].into()));
        } else {
            io.hud.push(OverlayEvent::ResumeClicked);
        }
        until_inputs(&io, 4 + 2 * i).await;
        assert!(io.captures.load(Ordering::SeqCst) > captures);
        assert!(!ctx.cancellation_token.is_cancelled());
        assert_eq!(io.brains.lock().unwrap().len(), 1);
    }
    events
        .unbounded_send(BrainEvent::TaskResult {
            completed: true,
            message: "Verified".into(),
        })
        .unwrap();
    until_state(&control, SessionState::Ready).await;
    assert!(io.applied.lock().unwrap().is_empty());
    let inputs = io.brain_inputs.lock().unwrap();
    assert!(matches!(&inputs[2], BrainInput::Text(s) if s=="Demo"));
    assert!(matches!(&inputs[4], BrainInput::Text(s) if s=="Monday"));
    assert!(matches!(&inputs[6], BrainInput::Text(s) if s.contains("Play")));
}
