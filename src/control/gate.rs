//! Destructive proposals are held before any motor or native action runs.
use super::*;

const REPEAT_ACTION_LIMIT: usize = 4;
const REPEAT_CLICK_TOLERANCE: f64 = 0.008 + 1e-9;

#[derive(Default)]
pub(super) struct RepeatGuard {
    last: Option<Update>,
    streak: usize,
}

impl RepeatGuard {
    pub(super) fn blocks(&mut self, update: &Update) -> bool {
        if self
            .last
            .as_ref()
            .is_some_and(|last| identical(last, update))
        {
            self.streak = self.streak.saturating_add(1);
        } else {
            self.streak = 1;
        }
        self.last = Some(update.clone());
        self.streak >= REPEAT_ACTION_LIMIT
    }

    pub(super) fn reset(&mut self) {
        *self = Self::default();
    }
}

fn identical(a: &Update, b: &Update) -> bool {
    match (a, b) {
        (
            Update::Ready(Action::Click {
                target: Target::Point(a),
                button: a_button,
                count: a_count,
            }),
            Update::Ready(Action::Click {
                target: Target::Point(b),
                button: b_button,
                count: b_count,
            }),
        ) => {
            a_button == b_button
                && a_count == b_count
                && (a.x - b.x).abs() <= REPEAT_CLICK_TOLERANCE
                && (a.y - b.y).abs() <= REPEAT_CLICK_TOLERANCE
        }
        _ => a == b,
    }
}

fn shell(text: &str) -> bool {
    text.to_ascii_lowercase()
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '-')
        .any(|word| {
            matches!(
                word,
                "rm" | "rmdir"
                    | "del"
                    | "erase"
                    | "shred"
                    | "unlink"
                    | "mkfs"
                    | "dd"
                    | "wipefs"
                    | "truncate"
                    | "chmod"
                    | "chown"
                    | "chgrp"
                    | "setfacl"
                    | "remove-item"
                    | "diskpart"
                    | "icacls"
                    | "revoke"
                    | "grant"
            )
        })
}

pub(super) fn destructive(label: &str) -> bool {
    label
        .to_ascii_lowercase()
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|word| {
            matches!(
                word,
                "delete"
                    | "remove"
                    | "trash"
                    | "erase"
                    | "send"
                    | "submit"
                    | "purchase"
                    | "buy"
                    | "pay"
                    | "checkout"
                    | "publish"
                    | "grant"
                    | "revoke"
                    | "permissions"
                    | "permission"
                    | "approve"
                    | "allow"
            )
        })
}

/// Whether an update acts on the desktop (moves or clicks the pointer, presses
/// keys, types, opens or focuses things) as opposed to looking at it, drawing on
/// the HUD or stopping. Matched exhaustively, so a new kind of update has to be
/// placed on one side or the other.
pub(super) fn acts_on_desktop(update: &Update) -> bool {
    match update {
        Update::SemanticAction { .. } => true,
        Update::Ready(action) => match action {
            Action::Move { .. }
            | Action::Click { .. }
            | Action::Drag { .. }
            | Action::Scroll { .. }
            | Action::Key { .. }
            | Action::Text(_) => true,
            Action::Inspect { .. }
            | Action::Wait(_)
            | Action::Stop
            | Action::Circle { .. }
            | Action::Box { .. }
            | Action::Arrow { .. }
            | Action::Label { .. }
            | Action::Clear => false,
        },
        Update::Begin(_) | Update::Delta(_) | Update::Cancelled(_) | Update::SceneDelta { .. } => {
            false
        }
    }
}

pub(super) fn classify(update: &Update, review_id: u64, timeout: Duration) -> Gate {
    let review = match update {
        Update::Ready(Action::Key { chord }) => {
            if chord.is_empty() || chord.iter().any(|k| k.trim().is_empty()) {
                return Gate::Block("Empty key chord".into());
            }
            let chord = chord.join("+").to_ascii_lowercase();
            chord.split(['+', ' ']).any(|key| {
                matches!(key, "delete" | "del" | "backspace")
                    || (matches!(key, "enter" | "return") && chord.contains('+'))
            })
        }
        Update::Ready(Action::Text(text)) => shell(text),
        Update::Ready(
            Action::Click {
                target: Target::Query(label),
                ..
            }
            | Action::Drag {
                to: Target::Query(label),
                ..
            },
        ) => destructive(label),
        Update::SemanticAction {
            intent,
            target,
            expected_effect,
        } => {
            destructive(intent)
                || shell(target)
                || destructive(target)
                || destructive(expected_effect)
        }
        _ => false,
    };
    if review {
        Gate::Review {
            review_id,
            deadline: Instant::now() + timeout,
        }
    } else {
        Gate::Allow
    }
}

#[cfg(target_os = "macos")]
pub(super) fn submits_input(update: &Update) -> bool {
    match update {
        Update::Ready(Action::Key { chord }) => chord
            .iter()
            .any(|key| key.eq_ignore_ascii_case("enter") || key.eq_ignore_ascii_case("return")),
        Update::Ready(Action::Text(text)) => text.contains(['\n', '\r']),
        _ => false,
    }
}

pub(super) fn summary(update: &Update) -> String {
    let detail = match update {
        Update::Ready(Action::Key { chord }) => chord.join("+"),
        Update::Ready(Action::Text(text)) => format!("Type {text}"),
        Update::Ready(Action::Click {
            target: Target::Query(label),
            ..
        }) => format!("Click {label}"),
        Update::Ready(Action::Drag {
            to: Target::Query(label),
            ..
        }) => format!("Drag to {label}"),
        Update::SemanticAction {
            expected_effect, ..
        } if destructive(expected_effect) => expected_effect.clone(),
        Update::SemanticAction { intent, target, .. } => format!("{intent} {target}"),
        _ => crate::ui_copy::STATUS_REVIEWING.to_owned(),
    };
    detail.split_whitespace().collect::<Vec<_>>().join(" ")
}

// Submitting input targets the focused window. A clock or notification
// outside that window is irrelevant. Keep the full-frame check for other
// reviews and whenever a window spans screens or cannot be mapped exactly.
pub(super) fn recheck(before: &Observation, after: &Observation, submission: bool) -> Gate {
    let blocked = Gate::Block(crate::ui_copy::ERR_DRIFT_CANCELLED.into());
    if before.bounds != after.bounds
        || before.monitors != after.monitors
        || before.active_window != after.active_window
        || before.frame.dimensions() != after.frame.dimensions()
        || (submission && before.active_window.is_none())
    {
        return blocked;
    }
    let region = if submission {
        before
            .active_window
            .as_ref()
            .and_then(|w| w.bounds)
            .filter(|r| {
                let Some(x) = r
                    .width
                    .checked_sub(1)
                    .and_then(|d| r.x.checked_add_unsigned(d))
                else {
                    return false;
                };
                let Some(y) = r
                    .height
                    .checked_sub(1)
                    .and_then(|d| r.y.checked_add_unsigned(d))
                else {
                    return false;
                };
                let covers = |b: crate::desktop::Rect| b.contains(r.x, r.y) && b.contains(x, y);
                covers(before.bounds)
                    && before.monitors.iter().any(|m| covers(m.bounds))
                    && before.frame.dimensions() == (before.bounds.width, before.bounds.height)
            })
    } else {
        None
    };
    let differs = |a: &[u8], b: &[u8]| a.iter().zip(b).any(|(a, b)| a.abs_diff(*b) > 8);
    let changed = if let Some(r) = region {
        let stride = before.bounds.width as usize * 4;
        let x = r.x.abs_diff(before.bounds.x) as usize * 4;
        let y = r.y.abs_diff(before.bounds.y) as usize;
        (y..y + r.height as usize).any(|row| {
            let start = row * stride + x;
            let range = start..start + r.width as usize * 4;
            differs(
                &before.frame.as_raw()[range.clone()],
                &after.frame.as_raw()[range],
            )
        })
    } else {
        before.frame != after.frame && differs(before.frame.as_raw(), after.frame.as_raw())
    };
    if changed { blocked } else { Gate::Allow }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "macos")]
    #[test]
    fn bar_submissions_require_review() {
        for key in ["Enter", "return", "RETURN"] {
            assert!(submits_input(&Update::Ready(Action::Key {
                chord: vec![key.into()]
            })));
        }
        for text in ["line\n", "line\rnext"] {
            assert!(submits_input(&Update::Ready(Action::Text(text.into()))));
        }
        assert!(!submits_input(&Update::Ready(Action::Text("plain".into()))));
    }

    #[test]
    fn submission_checks_the_focused_window_and_rejects_changed_targets() {
        use crate::desktop::{MonitorInfo, Rect, WindowInfo};
        use std::sync::Arc;
        let bounds = Rect {
            x: -10,
            y: 2,
            width: 10,
            height: 10,
        };
        let before = Observation {
            observation_id: 1,
            captured_at: Instant::now(),
            bounds,
            frame: Arc::new(image::RgbaImage::new(10, 10)),
            pointer: None,
            monitors: vec![MonitorInfo {
                id: "1".into(),
                bounds,
                scale_factor: 1.,
                primary: true,
            }],
            active_window: Some(WindowInfo {
                id: "A".into(),
                title: "form".into(),
                app: Some("Demo".into()),
                bounds: Some(Rect {
                    x: -8,
                    y: 4,
                    width: 5,
                    height: 5,
                }),
            }),
        };
        let mut after = before.clone();
        Arc::make_mut(&mut after.frame).get_pixel_mut(0, 0)[0] = 255;
        assert_eq!(recheck(&before, &after, true), Gate::Allow);
        assert!(matches!(recheck(&before, &after, false), Gate::Block(_)));
        Arc::make_mut(&mut after.frame).get_pixel_mut(6, 6)[0] = 255;
        assert!(matches!(recheck(&before, &after, true), Gate::Block(_)));
        let mut moved = before.clone();
        moved.active_window.as_mut().unwrap().id = "B".into();
        assert!(matches!(recheck(&before, &moved, true), Gate::Block(_)));
        moved.active_window = None;
        assert!(matches!(recheck(&moved, &moved, true), Gate::Block(_)));
    }
    fn click(x: f64, y: f64, button: MouseButton, count: u8) -> Update {
        Update::Ready(Action::Click {
            target: Target::Point(NormPoint { x, y }),
            button,
            count,
        })
    }

    #[test]
    fn neighboring_point_clicks_keep_the_streak_even_after_a_block() {
        let mut guard = RepeatGuard::default();
        for step in 0..5 {
            let offset = f64::from(step) * 0.004;
            let update = click(0.25 + offset, 0.5 - offset, MouseButton::Left, 1);
            assert_eq!(guard.blocks(&update), step >= 3);
        }

        let mut boundary = RepeatGuard::default();
        for step in 0..4 {
            let x = if step < 3 { 0.25 } else { 0.258 };
            assert_eq!(
                boundary.blocks(&click(x, 0.5, MouseButton::Left, 1)),
                step == 3
            );
        }
    }

    #[test]
    fn either_axis_button_or_count_can_break_a_point_click_streak() {
        let original = click(0.25, 0.5, MouseButton::Left, 1);
        for different in [
            click(0.259, 0.5, MouseButton::Left, 1),
            click(0.25, 0.509, MouseButton::Left, 1),
            click(0.25, 0.5, MouseButton::Right, 1),
            click(0.25, 0.5, MouseButton::Left, 2),
        ] {
            let mut guard = RepeatGuard::default();
            for _ in 0..3 {
                assert!(!guard.blocks(&original));
            }
            assert!(!guard.blocks(&different));
            assert!(!guard.blocks(&original));
        }
    }
}
