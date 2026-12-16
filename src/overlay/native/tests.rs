use super::*;
use crate::ui_copy::*;
use futures::{FutureExt, StreamExt};

const SCREEN: Rect = Rect {
    x: -320,
    y: 0,
    width: 320,
    height: 480,
};

fn scene(pill: PillState) -> Scene {
    Scene {
        revision: 1,
        bounds: SCREEN,
        shapes: Vec::new(),
        pill,
    }
}

#[derive(Default)]
struct TestSurfaces {
    excluded: bool,
    visible: bool,
    editing: bool,
    lost_target: bool,
    inputs: Vec<UiInput>,
    canvas_updates: usize,
    #[cfg(target_os = "macos")]
    clipboard: Option<String>,
}

impl Surfaces for TestSurfaces {
    fn capture_excluded(&self) -> ResultOf<bool> {
        Ok(self.excluded)
    }
    fn workspace(&self) -> ResultOf<Rect> {
        Ok(SCREEN)
    }
    fn draw(&mut self, canvas: Option<&Pixmap>, pill: &Pixmap, _: Rect, b: Rect) -> ResultOf<()> {
        assert_eq!((pill.width(), pill.height()), (b.width, b.height));
        self.canvas_updates += usize::from(canvas.is_some());
        Ok(())
    }
    fn set_visible(&mut self, visible: bool) -> ResultOf<()> {
        self.visible = visible;
        Ok(())
    }
    fn set_editing(&mut self, editing: bool) -> ResultOf<()> {
        assert!(!editing || self.visible);
        if !editing && self.lost_target {
            return Err(OverlayError::Backend("BadWindow".into()));
        }
        self.editing = editing;
        Ok(())
    }
    #[cfg(target_os = "macos")]
    fn read_clipboard(&mut self) -> Option<String> {
        self.clipboard.clone()
    }
    #[cfg(target_os = "macos")]
    fn write_clipboard(&mut self, text: &str) -> bool {
        if let Some(s) = self.clipboard.as_mut() {
            *s = text.into();
            true
        } else {
            false
        }
    }
    fn poll(&mut self) -> ResultOf<Vec<UiInput>> {
        Ok(std::mem::take(&mut self.inputs))
    }
}

fn click(region: Option<Rect>) -> UiInput {
    let b = region.unwrap();
    UiInput::Click(b.x + b.width as i32 / 2, b.y + b.height as i32 / 2)
}

#[test]
fn narrow_pill_preserves_status_and_review_controls() {
    for (state, status) in [
        (PillState::Ready, STATUS_READY),
        (PillState::Listening, STATUS_LISTENING),
        (PillState::Running, STATUS_RUNNING),
        (PillState::Editing, STATUS_EDITING),
        (PillState::Paused, STATUS_PAUSED),
        (
            PillState::Reviewing(ReviewPrompt {
                auto_approve: false,
                review_id: 1,
                summary: String::new(),
                deadline: Instant::now(),
            }),
            STATUS_REVIEWING,
        ),
        (PillState::Terminated, STATUS_TERMINATED),
    ] {
        assert_eq!(state.status(), status);
        let s = scene(state);
        let layout = PillLayout::new(&s, SCREEN);
        assert!(layout.bounds.x >= SCREEN.x && layout.bounds.x + layout.bounds.width as i32 <= 0);
        for item in [
            layout.stop,
            layout.confirm,
            layout.cancel,
            layout.resume,
            layout.editor,
        ]
        .into_iter()
        .flatten()
        {
            assert!(item.x >= 0 && item.x + item.width as i32 <= layout.bounds.width as i32);
            assert!(item.y >= layout.status.height as i32);
        }
    }
}

#[test]
fn focus_requires_ack_and_unfocused_keystrokes_are_ignored() {
    let mut hud = Hud::new(TestSurfaces::default(), Events::default());
    let mut events = hud.events.stream();
    hud.present(scene(PillState::Running)).unwrap();
    let edit = click(hud.layout.as_ref().unwrap().editor);
    hud.windows.inputs = vec![edit, UiInput::Text("x".into())];
    hud.poll().unwrap();
    assert_eq!(
        events.next().now_or_never().unwrap().unwrap().unwrap(),
        OverlayEvent::BeginEdit
    );
    assert!(!hud.windows.editing && hud.command.is_empty());
    hud.present(scene(PillState::Editing)).unwrap();
    assert!(hud.windows.editing);
    hud.windows.inputs = vec![
        UiInput::Text("界a".into()),
        UiInput::Backspace,
        UiInput::Enter,
    ];
    hud.poll().unwrap();
    assert!(!hud.windows.editing);
    assert_eq!(
        events.next().now_or_never().unwrap().unwrap().unwrap(),
        OverlayEvent::SubmitCommand("界".into())
    );
    assert_eq!(hud.windows.canvas_updates, 1);
}

#[test]
fn leaving_the_editor_notifies_control_without_submitting_a_draft() {
    for exit in [UiInput::FocusLost, UiInput::Escape] {
        let mut hud = Hud::new(TestSurfaces::default(), Events::default());
        let mut events = hud.events.stream();
        hud.present(scene(PillState::Editing)).unwrap();
        hud.windows.inputs = vec![UiInput::Text("draft".into()), exit, UiInput::Enter];
        hud.poll().unwrap();
        assert!(!hud.windows.editing);
        assert_eq!(
            events.next().now_or_never().unwrap().unwrap().unwrap(),
            OverlayEvent::CancelEdit
        );
        assert!(events.next().now_or_never().is_none());
    }
}

#[test]
fn capture_barrier_defers_mapping_until_the_outermost_restore() {
    let mut hud = Hud::new(TestSurfaces::default(), Events::default());
    hud.request(Command::Hide).unwrap();
    hud.request(Command::Hide).unwrap();
    hud.present(scene(PillState::Editing)).unwrap();
    hud.request(Command::Restore).unwrap();
    assert!(!hud.windows.visible && !hud.windows.editing);
    hud.request(Command::Restore).unwrap();
    assert!(hud.windows.visible && hud.windows.editing);
    hud.request(Command::Hide).unwrap();
    assert!(!hud.windows.visible && !hud.windows.editing);
    hud.present(scene(PillState::Running)).unwrap();
    hud.request(Command::Restore).unwrap();
    assert!(hud.windows.visible && !hud.windows.editing);
}

#[test]
fn native_capture_exclusion_keeps_stop_live() {
    let mut hud = Hud::new(
        TestSurfaces {
            excluded: true,
            ..Default::default()
        },
        Events::default(),
    );
    let mut events = hud.events.stream();
    hud.present(scene(PillState::Running)).unwrap();
    hud.request(Command::Hide).unwrap();
    assert!(hud.windows.visible);
    hud.windows
        .inputs
        .push(click(hud.layout.as_ref().unwrap().stop));
    hud.poll().unwrap();
    assert_eq!(
        events.next().now_or_never().unwrap().unwrap().unwrap(),
        OverlayEvent::StopClicked
    );
    hud.request(Command::Restore).unwrap();
    assert!(hud.windows.visible);
}

#[test]
fn stop_survives_a_capture_race_or_a_destroyed_focus_target() {
    for lost_target in [true, false] {
        let mut hud = Hud::new(
            TestSurfaces {
                lost_target,
                ..Default::default()
            },
            Events::default(),
        );
        let mut events = hud.events.stream();
        hud.present(scene(PillState::Editing)).unwrap();
        hud.windows
            .inputs
            .push(click(hud.layout.as_ref().unwrap().stop));
        if !lost_target {
            hud.request(Command::Hide).unwrap();
        }
        assert_eq!(hud.poll().is_err(), lost_target);
        assert_eq!(
            events.next().now_or_never().unwrap().unwrap().unwrap(),
            OverlayEvent::StopClicked
        );
    }
}

#[test]
fn scene_origin_is_independent_of_workspace_origin() {
    let mut s = scene(PillState::Ready);
    s.bounds = Rect {
        x: -200,
        y: 100,
        width: 100,
        height: 50,
    };
    s.shapes = vec![OverlayShape::Circle {
        center: NormPoint { x: 0.0, y: 0.0 },
        radius_px: 15.0,
    }];
    let mut renderer = Renderer::new();
    let image = renderer.render(&s, SCREEN, "").unwrap();
    assert!(image.canvas.pixel(135, 100).unwrap().alpha() > 0);
    assert_eq!(image.canvas.pixel(15, 0).unwrap().alpha(), 0);
    s.shapes.push(OverlayShape::Arrow {
        from: NormPoint { x: -1.0, y: 0.0 },
        to: NormPoint { x: 0.0, y: 0.0 },
    });
    assert!(renderer.render(&s, SCREEN, "").is_err());
}

#[cfg(target_os = "macos")]
#[test]
fn paste_and_cut_require_explicit_submit_and_successful_copy() {
    use UiInput::Edit as key;
    let mut hud = Hud::new(TestSurfaces::default(), Events::default());
    let mut events = hud.events.stream();
    hud.present(scene(PillState::Editing)).unwrap();
    hud.windows.clipboard = Some("Olá\r\nmundo\t👩‍💻".into());
    hud.windows.inputs = vec![
        key(Edit::Paste),
        key(Edit::Move {
            right: false,
            extend: true,
            edge: false,
        }),
        key(Edit::Copy),
    ];
    hud.poll().unwrap();
    assert_eq!(hud.command, "Olá mundo 👩‍💻");
    assert_eq!(hud.windows.clipboard.as_deref(), Some("👩‍💻"));
    hud.windows.clipboard = None;
    hud.windows.inputs = vec![key(Edit::Cut), key(Edit::Paste)];
    hud.poll().unwrap();
    assert_eq!(hud.command, "Olá mundo 👩‍💻");
    hud.windows.clipboard = Some(String::new());
    hud.windows.inputs = vec![key(Edit::Cut)];
    hud.poll().unwrap();
    assert_eq!(hud.command, "Olá mundo ");
    assert_eq!(hud.windows.clipboard.as_deref(), Some("👩‍💻"));
    hud.windows.inputs = vec![
        key(Edit::Undo),
        key(Edit::SelectAll),
        UiInput::Text("novo".into()),
        key(Edit::Undo),
    ];
    hud.poll().unwrap();
    assert_eq!(hud.command, "Olá mundo 👩‍💻");
    assert!(events.next().now_or_never().is_none());
    hud.windows.inputs = vec![key(Edit::Redo), UiInput::Enter];
    hud.poll().unwrap();
    assert_eq!(
        events.next().now_or_never().unwrap().unwrap().unwrap(),
        OverlayEvent::SubmitCommand("novo".into())
    );
    hud.present(scene(PillState::Editing)).unwrap();
    hud.windows.inputs = vec![key(Edit::Undo)];
    hud.poll().unwrap();
    assert!(hud.command.is_empty());
}

#[cfg(target_os = "macos")]
#[test]
fn play_ignores_blank_input_and_submits_once_like_enter() {
    let mut hud = Hud::new(TestSurfaces::default(), Events::default());
    let mut events = hud.events.stream();
    let editing = scene(PillState::Editing);
    hud.present(editing.clone()).unwrap();
    let layout = PillLayout::with_settings(&editing, SCREEN, true);
    let play = layout.submit;
    hud.layout = Some(layout);
    hud.windows.inputs = vec![click(play), UiInput::Text(" ".into()), click(play)];
    hud.poll().unwrap();
    assert!(hud.windows.editing && events.next().now_or_never().is_none());
    hud.windows.inputs = vec![
        UiInput::Backspace,
        UiInput::Text("Teste".into()),
        click(play),
        click(play),
        UiInput::Enter,
    ];
    hud.poll().unwrap();
    assert_eq!(
        events.next().now_or_never().unwrap().unwrap().unwrap(),
        OverlayEvent::SubmitCommand("Teste".into())
    );
    assert!(!hud.windows.editing && events.next().now_or_never().is_none());
}

#[test]
fn timed_submission_emits_once_and_cancel_takes_precedence() {
    for cancel in [false, true] {
        let mut hud = Hud::new(TestSurfaces::default(), Events::default());
        let mut events = hud.events.stream();
        let state = PillState::Reviewing(ReviewPrompt {
            review_id: 42,
            summary: "Submit".into(),
            auto_approve: true,
            deadline: Instant::now(),
        });
        assert_eq!(
            state.countdown(Instant::now()).as_deref(),
            Some("Approves in 0s")
        );
        hud.present(scene(state)).unwrap();
        if cancel {
            hud.windows
                .inputs
                .push(click(hud.layout.as_ref().unwrap().cancel));
        }
        hud.poll().unwrap();
        hud.poll().unwrap();
        let event = events.next().now_or_never().unwrap().unwrap().unwrap();
        assert_eq!(
            event,
            if cancel {
                OverlayEvent::CancelClicked(42)
            } else {
                OverlayEvent::ConfirmClicked(42)
            }
        );
        assert!(events.next().now_or_never().is_none());
    }
}
