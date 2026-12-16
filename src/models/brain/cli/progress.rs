//! Monitor recent outcomes, not the length of the conversation. Only the
//! controller's receipts advance this window. Questions and retries don't.
use super::*;
use std::collections::VecDeque;

pub(super) const POLICY: &str = "Keep working while a safe authorized step can advance the task. Check each result and change approach if stuck. When several meaningful choices exist, the target is ambiguous, or details are missing, use ask_user with a concise specific question and useful options. Continue from the answer and fresh screen. Ask follow-up questions as needed. Do not stop with a question in a final message or declare failure when clarification could help. If the latest tool was withheld, it did not run. Do not treat clarification as approval.";

struct View {
    window: Value,
    samples: Vec<u8>,
}

impl View {
    fn capture(window: &Value, frame: &image::RgbaImage) -> Self {
        // Small, short-lived luminance samples. No screen data goes to logs.
        let mut samples = Vec::with_capacity(128 * 80);
        if frame.width() > 0 && frame.height() > 0 {
            for y in 0..80 {
                for x in 0..128 {
                    let [r, g, b, _] = frame
                        .get_pixel(
                            (2 * x + 1) * frame.width() / 256,
                            (2 * y + 1) * frame.height() / 160,
                        )
                        .0;
                    samples.push(((u16::from(r) + 2 * u16::from(g) + u16::from(b)) / 4) as u8);
                }
            }
        }
        Self {
            window: window.clone(),
            samples,
        }
    }
    fn similar(&self, other: &Self) -> bool {
        self.window == other.window
            && self.samples.len() == other.samples.len()
            && self
                .samples
                .iter()
                .zip(&other.samples)
                .filter(|(a, b)| a.abs_diff(**b) > 20)
                .take(12)
                .count()
                < 12
    }
}

#[derive(Default)]
pub(super) struct Progress {
    views: VecDeque<View>,
    stagnant: usize,
    actions: VecDeque<(String, String)>,
}

impl Progress {
    pub(super) fn observe(&mut self, window: &Value, frame: &image::RgbaImage) {
        let current = View::capture(window, frame);
        if !self.actions.is_empty() && self.views.iter().any(|v| v.similar(&current)) {
            self.stagnant += 1;
        } else {
            self.stagnant = 0;
        }
        if self.views.len() == 6 {
            self.views.pop_front();
        }
        self.views.push_back(current);
    }

    pub(super) fn record(&mut self, d: &Decision) {
        if self.actions.len() == 8 {
            self.actions.pop_front();
        }
        self.actions
            .push_back((d.tool.clone(), d.arguments.clone()));
    }

    pub(super) fn guidance(&self) -> &'static str {
        if self.stagnant >= 3 {
            "Recent views repeat. Verify progress. Try a different safe route or ask the user a specific question before repeating any action."
        } else {
            "Continue if safe. Ask about unresolved choices and verify the outcome."
        }
    }

    pub(super) fn stalled(&self, d: &Decision) -> bool {
        if matches!(
            d.tool.as_str(),
            "done" | "failed" | "completed" | "ask_user" | "wait_for_user"
        ) {
            return false;
        }
        let n = self.actions.len();
        let same = |i: usize| self.actions[i].0 == d.tool && self.actions[i].1 == d.arguments;
        // Intervene before the controller blocks a fourth identical input.
        // Screen changes alone (e.g. animations) must not defeat this guard.
        if n >= 3 && (n - 3..n).all(same) {
            return true;
        }
        if self.stagnant >= 6 {
            return true;
        }
        // Two matching cycles with no new view, e.g. switching A/B/A/B.
        self.stagnant >= 2
            && (1..=n / 2).any(|period| {
                same(n - period)
                    && self
                        .actions
                        .iter()
                        .skip(n - 2 * period)
                        .take(period)
                        .eq(self.actions.iter().skip(n - period))
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn action(n: usize) -> Decision {
        Decision {
            tool: "key".into(),
            arguments: format!("key{n}"),
            text: String::new(),
        }
    }
    fn frame(n: u8) -> image::RgbaImage {
        image::RgbaImage::from_pixel(128, 80, image::Rgba([n, n, n, 255]))
    }
    #[test]
    fn progress_can_continue_past_sixteen() {
        let mut p = Progress::default();
        for i in 0..64 {
            p.observe(&json!({"window":i}), &frame(20));
            assert!(!p.stalled(&action(i % 2)));
            p.record(&action(i % 2));
        }
    }
    #[test]
    fn static_views_and_cycles_ask_before_replaying() {
        let mut p = Progress::default();
        for i in 0..4 {
            p.observe(&Value::Null, &frame((i % 2 * 100) as u8));
            assert!(!p.stalled(&action(i % 2)));
            p.record(&action(i % 2));
        }
        p.observe(&Value::Null, &frame(0));
        assert!(p.stalled(&action(0)));
        assert!(!p.stalled(&action(2)));
        let mut q = action(0);
        q.tool = "ask_user".into();
        assert!(!p.stalled(&q));
        for i in 0..4 {
            p.record(&action(i + 5));
            p.observe(&Value::Null, &frame(0));
        }
        assert!(p.stalled(&action(99)));
        assert!(!p.stalled(&q));
        p.observe(&Value::Null, &frame(255));
        assert!(!p.stalled(&action(99)));
    }
}
