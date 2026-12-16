use super::*;
use crate::ui_copy::*;

impl PillState {
    pub fn status(&self) -> &'static str {
        match self {
            Self::Ready => STATUS_READY,
            Self::Listening => STATUS_LISTENING,
            Self::Running => STATUS_RUNNING,
            Self::Paused => STATUS_PAUSED,
            Self::Editing => STATUS_EDITING,
            Self::Reviewing(_) => STATUS_REVIEWING,
            Self::Terminated => STATUS_TERMINATED,
        }
    }

    pub fn countdown(&self, now: Instant) -> Option<String> {
        let Self::Reviewing(prompt) = self else {
            return None;
        };
        let remaining = prompt.deadline.saturating_duration_since(now);
        let seconds = remaining.as_secs() + u64::from(remaining.subsec_nanos() > 0);
        Some(if prompt.auto_approve {
            format!("Approves in {seconds}s")
        } else {
            FMT_AUTO_CANCEL.replace("{}", &seconds.to_string())
        })
    }
}

/// The surface bounds are global. Hit regions are local to the Pill, in pixels.
/// Painting and interaction use the same layout, including on narrow displays.
#[derive(Debug, Clone)]
pub struct PillLayout {
    pub bounds: Rect,
    pub orb: Rect,
    pub editor: Option<Rect>,
    #[cfg(target_os = "macos")]
    pub settings: Option<Rect>,
    #[cfg(target_os = "macos")]
    pub history: Option<Rect>,
    #[cfg(target_os = "macos")]
    pub(super) feedback: Option<crate::settings::feedback::Feedback>,
    #[cfg(target_os = "macos")]
    pub pause: Option<Rect>,
    #[cfg(target_os = "macos")]
    pub(super) submit: Option<Rect>,
    pub stop: Option<Rect>,
    pub resume: Option<Rect>,
    pub confirm: Option<Rect>,
    pub cancel: Option<Rect>,
    pub(super) status: Rect,
}

impl PillLayout {
    pub fn new(scene: &Scene, workspace: Rect) -> Self {
        #[cfg(target_os = "macos")]
        let enabled = crate::settings::enabled();
        #[cfg(not(target_os = "macos"))]
        let enabled = false;
        let layout = Self::with_settings(scene, workspace, enabled);
        #[cfg(target_os = "macos")]
        if enabled
            && matches!(
                scene.pill,
                PillState::Running
                    | PillState::Paused
                    | PillState::Ready
                    | PillState::Listening
                    | PillState::Editing
            )
            && let Some(info) = crate::settings::feedback::current()
            && (scene.pill != PillState::Editing
                || info.stage == crate::settings::feedback::Stage::Question)
        {
            return layout.with_feedback(info);
        }
        layout
    }

    #[cfg(target_os = "macos")]
    fn with_feedback(mut self, info: crate::settings::feedback::Feedback) -> Self {
        self.bounds.height += info.height(self.bounds.width);
        self.feedback = Some(info);
        self
    }

    pub(super) fn with_settings(scene: &Scene, workspace: Rect, enabled: bool) -> Self {
        let paused = scene.pill == PillState::Paused;
        let review = matches!(scene.pill, PillState::Reviewing(_));
        let stopped = scene.pill == PillState::Terminated;
        let gear = enabled && !review && !stopped && workspace.width >= 350;
        let width = (match &scene.pill {
            PillState::Reviewing(_) => 656,
            PillState::Paused if !enabled => 672,
            PillState::Terminated => 148,
            _ => 512,
        } + if gear { 88 } else { 0 })
        .min(workspace.width);
        // Keep the countdown and review summary on their own rows if the
        // controls would crowd them out. Paused has the longest status label.
        let stacked =
            !stopped && (width < 460 || ((review || (paused && !enabled)) && width < 600));
        let height = match (review, stacked) {
            (true, true) => 120,
            (true, false) => 76,
            (false, true) => 98,
            (false, false) => 56,
        };
        // Scene bounds describe the last capture and can be 1x1 before a
        // command or after interruption. Dock the Pill to the workspace.
        let bounds = Rect {
            x: workspace
                .x
                .saturating_add_unsigned((workspace.width - width) / 2),
            y: workspace
                .y
                .saturating_add_unsigned(18.min(workspace.height.saturating_sub(height))),
            width,
            height,
        };
        let mut edge = width as i32 - 10;
        let mut control = |w: i32| {
            edge -= w;
            let rect = Rect {
                x: edge,
                y: if stacked {
                    height as i32 - 46
                } else {
                    (height as i32 - 36) / 2
                },
                width: w as u32,
                height: 36,
            };
            edge -= 8;
            rect
        };
        #[cfg(target_os = "macos")]
        let settings = gear.then(|| control(36));
        #[cfg(target_os = "macos")]
        let history = gear.then(|| control(36));
        let pausable = enabled && matches!(scene.pill, PillState::Running | PillState::Listening);
        let stop = (!stopped && !pausable && !(cfg!(target_os = "macos") && paused))
            .then(|| control(if cfg!(target_os = "macos") { 36 } else { 76 }));
        #[cfg(target_os = "macos")]
        let pause = pausable.then(|| control(36));
        // The native editor handles Play like Enter, never as a session stop.
        #[cfg(target_os = "macos")]
        let (stop, submit) =
            if enabled && matches!(scene.pill, PillState::Ready | PillState::Editing) {
                (None, stop)
            } else {
                (stop, None)
            };
        let cancel = review.then(|| control(74));
        let confirm = review.then(|| control(88));
        let resume = paused.then(|| control(if cfg!(target_os = "macos") { 36 } else { 84 }));
        let orb = Rect {
            x: 8,
            y: if stacked {
                if review { 19 } else { 8 }
            } else {
                (height as i32 - 36) / 2
            },
            width: 32,
            height: 36,
        };
        let mut status = Rect {
            x: 44,
            y: 0,
            width: if stacked {
                width.saturating_sub(54)
            } else {
                (edge - 44).max(0) as u32
            },
            height: if stacked { 52 } else { height },
        };
        let editor = if review || stopped {
            None
        } else if stacked {
            Some(Rect {
                x: 10,
                y: height as i32 - 46,
                width: (edge - 10).max(0) as u32,
                height: 36,
            })
        } else {
            let label = if enabled {
                84
            } else if paused {
                194
            } else if scene.pill == PillState::Editing {
                148
            } else {
                84
            };
            status.width = label.min(status.width.saturating_sub(104));
            let x = status.x + status.width as i32 + 8;
            Some(Rect {
                x,
                y: 10,
                width: (edge - x).max(0) as u32,
                height: 36,
            })
        };
        Self {
            bounds,
            orb,
            #[cfg(target_os = "macos")]
            settings,
            #[cfg(target_os = "macos")]
            history,
            #[cfg(target_os = "macos")]
            feedback: None,
            editor,
            #[cfg(target_os = "macos")]
            pause,
            #[cfg(target_os = "macos")]
            submit,
            stop,
            resume,
            confirm,
            cancel,
            status,
        }
    }

    pub fn hit_test(
        &self,
        state: &PillState,
        x: i32,
        y: i32,
        now: Instant,
    ) -> Option<OverlayEvent> {
        use OverlayEvent::*;
        if x < 0 || y < 0 || x as u32 >= self.bounds.width || y as u32 >= self.bounds.height {
            return None;
        }
        let hit = |r: Option<Rect>| r.is_some_and(|rect| rect.contains(x, y));
        #[cfg(target_os = "macos")]
        if hit(self.pause) {
            return Some(PauseClicked);
        }
        if hit(self.stop) {
            return Some(StopClicked);
        }
        #[cfg(target_os = "macos")]
        if hit(self.history) {
            return Some(HistoryClicked);
        }
        #[cfg(target_os = "macos")]
        if hit(self.settings) {
            return Some(SettingsClicked);
        }
        if let PillState::Reviewing(p) = state {
            if hit(self.cancel) || (hit(self.confirm) && !p.auto_approve && p.deadline <= now) {
                return Some(CancelClicked(p.review_id));
            }
            if hit(self.confirm) {
                return Some(ConfirmClicked(p.review_id));
            }
            return None;
        }
        #[cfg(target_os = "macos")]
        let orb_resume = self.settings.is_none();
        #[cfg(not(target_os = "macos"))]
        let orb_resume = true;
        if hit(self.resume)
            || (orb_resume && self.orb.contains(x, y) && *state == PillState::Paused)
        {
            return Some(ResumeClicked);
        }
        if *state != PillState::Terminated && (hit(self.editor) || self.orb.contains(x, y)) {
            return Some(BeginEdit);
        }
        None
    }
}

#[cfg(all(test, target_os = "macos"))]
mod settings_tests {
    use super::*;
    fn layout(pill: PillState, width: u32) -> PillLayout {
        let bounds = Rect {
            x: 0,
            y: 0,
            width,
            height: 720,
        };
        PillLayout::with_settings(
            &Scene {
                revision: 0,
                bounds,
                pill,
                shapes: vec![],
            },
            bounds,
            true,
        )
    }
    #[test]
    fn editor_stays_fixed_across_command_states() {
        for width in [350, 459, 460, 512, 599, 600, 1920] {
            let ready = layout(PillState::Ready, width);
            for state in [
                PillState::Editing,
                PillState::Listening,
                PillState::Running,
                PillState::Paused,
            ] {
                let next = layout(state, width);
                assert_eq!(next.bounds, ready.bounds);
                assert_eq!(next.editor, ready.editor);
            }
        }
    }
    #[test]
    fn idle_control_is_inert_and_active_controls_keep_the_same_position() {
        for state in [
            PillState::Ready,
            PillState::Editing,
            PillState::Running,
            PillState::Listening,
            PillState::Paused,
        ] {
            for width in [350, 459, 460, 600, 1920] {
                let layout = layout(state.clone(), width);
                let gear = layout.settings.unwrap();
                let editor = layout.editor.unwrap();
                let controls = [layout.submit, layout.pause, layout.resume];
                assert!(layout.stop.is_none());
                assert_eq!(controls.iter().flatten().count(), 1);
                let button = controls.into_iter().flatten().next().unwrap();
                assert_eq!(button.width, 36);
                assert_eq!(editor.x + editor.width as i32 + 8, button.x);
                assert_eq!(button.x + 44, layout.history.unwrap().x);
                assert_eq!(layout.history.unwrap().x + 44, gear.x);
                for (r, event) in [
                    (layout.history.unwrap(), OverlayEvent::HistoryClicked),
                    (gear, OverlayEvent::SettingsClicked),
                ] {
                    assert_eq!(
                        layout.hit_test(&state, r.x + 18, r.y + 18, Instant::now()),
                        Some(event)
                    );
                }
                let expected = match state {
                    PillState::Running | PillState::Listening => Some(OverlayEvent::PauseClicked),
                    PillState::Paused => Some(OverlayEvent::ResumeClicked),
                    _ => None,
                };
                assert_eq!(
                    layout.hit_test(&state, button.x + 18, button.y + 18, Instant::now()),
                    expected
                );
            }
        }
    }
    #[test]
    fn feedback_adds_space_below_the_existing_controls() {
        use crate::settings::feedback::{Feedback, Stage};
        for state in [PillState::Running, PillState::Ready, PillState::Paused] {
            let base = layout(state.clone(), 1920);
            for stage in [Stage::Working, Stage::Reply, Stage::Error, Stage::Paused] {
                let info = Feedback {
                    stage,
                    text: "Test".into(),
                    since: std::time::Instant::now(),
                };
                let expanded = base.clone().with_feedback(info);
                assert_eq!(expanded.editor, base.editor);
                assert_eq!(expanded.stop, base.stop);
                assert_eq!(expanded.resume, base.resume);
                assert_eq!(expanded.pause, base.pause);
                assert!(expanded.bounds.height > base.bounds.height);
                assert_eq!(
                    expanded.hit_test(&state, 55, base.bounds.height as i32 + 4, Instant::now()),
                    None
                );
            }
        }
    }

    #[test]
    fn feedback_pixels_are_centered_below_the_editor() {
        use crate::settings::feedback::{Feedback, Stage};
        let mut renderer = super::super::render::Renderer::new();
        for (stage, text) in [
            (Stage::Working, "Checking the screen".to_owned()),
            (Stage::Question, "Qual é o título da reunião?".to_owned()),
            (Stage::Reply, "Alinhamento do projeto. ".repeat(5)),
            (Stage::Failed, "Verifique a janela selecionada. ".repeat(7)),
        ] {
            let layout = layout(PillState::Ready, 600).with_feedback(Feedback {
                stage,
                text,
                since: std::time::Instant::now(),
            });
            let image = renderer.pill(&PillState::Ready, &layout, "").unwrap();
            let editor = layout.editor.unwrap();
            let top = editor.y as u32 + editor.height;
            let center = (top + image.height()) / 2;
            let check = |start, end| {
                let rows: Vec<_> = (top..image.height())
                    .filter(|&y| (start..end).any(|x| image.pixel(x, y).unwrap().green() > 110))
                    .collect();
                let middle = (rows[0] + rows.last().unwrap()) / 2;
                assert!(
                    middle.abs_diff(center) <= 2,
                    "{stage:?} center {middle}, expected {center}"
                );
            };
            check(20, 86);
            check(90, if stage == Stage::Working { 520 } else { 582 });
            if stage == Stage::Working {
                check(524, 580);
            }
        }
    }

    #[test]
    fn gear_is_absent_during_confirmation_and_after_stop() {
        let review = layout(
            PillState::Reviewing(ReviewPrompt {
                auto_approve: false,
                review_id: 1,
                summary: "Remove".into(),
                deadline: Instant::now(),
            }),
            1920,
        );
        assert!(review.settings.is_none() && review.confirm.is_some() && review.cancel.is_some());
        assert!(layout(PillState::Terminated, 1920).settings.is_none());
    }
}
