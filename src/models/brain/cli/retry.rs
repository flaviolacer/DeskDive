//! Retry inference only. Never rewind the input stream or resubmit an action.
use super::*;
use std::cell::Cell;
use tokio::time::Instant;

const DELAYS: [u64; 4] = [5, 10, 20, 40];
tokio::task_local! {
    static ATTEMPT: (usize,Cell<u64>);
}

pub(super) fn hint(seconds: u64) {
    let _ = ATTEMPT.try_with(|(_, min)| min.set(min.get().max(seconds)));
}
pub(super) fn hint_from_message(message: &str) {
    for name in ["retry-after:", "retry_after:", "retry after "] {
        if let Some((_, tail)) = message.split_once(name)
            && let Some(word) = tail.split_whitespace().next()
            && let Ok(n) = word.trim_end_matches([',', '.', 's']).parse::<u64>()
        {
            hint(n);
        }
    }
}
pub(super) fn attempt_number() -> usize {
    ATTEMPT.try_with(|(n, _)| n + 1).unwrap_or(1)
}
pub(super) fn throttled(err: &ModelError) -> bool {
    matches!(err,ModelError::Transport(s) if matches!(s.as_str(),"CLI HTTP 429"|"CLI rate limit"))
}
pub(super) fn provider_failure(e: &Value, message: &str) -> ModelError {
    diagnostics::provider_error(e);
    if let Some(seconds) = e["retry_after"]
        .as_u64()
        .or_else(|| e["retryAfterSeconds"].as_u64())
    {
        hint(seconds);
    }
    let err = cli_failure(message.as_bytes());
    let code = e["code"]
        .as_str()
        .or_else(|| e["type"].as_str())
        .unwrap_or_default();
    if matches!(
        code,
        "insufficient_quota" | "usage_limit_reached" | "quota_exceeded"
    ) || e["codexErrorInfo"] == "usageLimitExceeded"
    {
        return ModelError::Transport("CLI usage limit".into());
    }
    if matches!(&err, ModelError::Unavailable(_))
        || matches!(&err,ModelError::Transport(s) if s=="CLI usage limit")
    {
        return err;
    }
    if ["status", "statusCode", "httpStatusCode", "code"]
        .iter()
        .any(|k| e[*k] == 429 || e[*k] == "429")
        || e["codexErrorInfo"]
            .as_object()
            .is_some_and(|info| info.values().any(|v| v["httpStatusCode"] == 429))
    {
        return ModelError::Transport("CLI HTTP 429".into());
    }
    if matches!(code, "rate_limit_error" | "rate_limit_exceeded") {
        return ModelError::Transport("CLI rate limit".into());
    }
    err
}

#[derive(Default)]
pub(super) struct Backoff {
    failures: usize,
}
impl Backoff {
    pub(super) fn pending(&self) -> bool {
        self.failures != 0
    }
    pub(super) fn reset(&mut self) {
        self.failures = 0;
    }

    // None requests a new observation, not another action. The controller's
    // task deadline and cancellation token still cover every sleep and call.
    pub(super) async fn attempt<T>(
        &mut self,
        ctx: &Ctx,
        stage: &str,
        call: impl Future<Output = Result<T>>,
    ) -> Result<Option<T>> {
        let (result, minimum) = ATTEMPT
            .scope((self.failures, Cell::new(0)), async {
                let result = timeout(Duration::from_secs(60), call).await;
                (result, ATTEMPT.with(|(_, min)| min.get()))
            })
            .await;
        let err = match result.map_err(|_| ModelError::DeadlineExceeded)? {
            Ok(v) => {
                self.reset();
                return Ok(Some(v));
            }
            Err(e) if throttled(&e) => e,
            Err(e) => return Err(e),
        };
        let Some(base) = DELAYS.get(self.failures) else {
            return Err(err);
        };
        let seconds = minimum.max(*base);
        let Some(until) = Instant::now()
            .checked_add(Duration::from_secs(seconds))
            .filter(|t| *t < ctx.deadline)
        else {
            return Err(err);
        };
        self.failures += 1;
        let reason = if matches!(&err,ModelError::Transport(s) if s=="CLI HTTP 429") {
            "HTTP 429"
        } else {
            "Rate limit"
        };
        crate::settings::feedback::working(&format!(
            "{reason} · {stage} retry {}/{} in {seconds}s",
            self.failures,
            DELAYS.len()
        ));
        tokio::select! {
            biased;
            _=ctx.cancellation_token.cancelled()=>return Err(ModelError::Cancelled),
            _=tokio::time::sleep_until(until)=>{}
        }
        crate::settings::feedback::working(&format!("Retrying {stage} · checking current state…"));
        Ok(None)
    }
}

#[derive(Default)]
pub(super) struct Receipts {
    completed: Vec<crate::control::Update>,
    protected: usize,
}
impl Receipts {
    pub(super) fn protect(&mut self) {
        self.protected = self.completed.len();
    }
    pub(super) fn check(&self, update: &crate::control::Update) -> Result<()> {
        if self.completed[..self.protected].contains(update) {
            return Err(ModelError::Protocol("Repeated action blocked".into()));
        }
        Ok(())
    }
    pub(super) fn record(&mut self, update: crate::control::Update) {
        use crate::control::{Action, Update};
        if matches!(
            update,
            Update::Ready(
                Action::Text(_)
                    | Action::Key { .. }
                    | Action::Click { .. }
                    | Action::Drag { .. }
                    | Action::Scroll { .. }
            ) | Update::SemanticAction { .. }
        ) {
            self.completed.push(update);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn ctx() -> Ctx {
        Ctx {
            session_id: "retry".into(),
            generation_id: 1,
            deadline: Instant::now() + Duration::from_secs(150),
            cancellation_token: tokio_util::sync::CancellationToken::new(),
        }
    }
    #[tokio::test(start_paused = true)]
    async fn delays_are_bounded_and_respect_retry_after_and_cancellation() {
        let c = ctx();
        let mut b = Backoff::default();
        for (i, seconds) in [7, 10, 20, 40].into_iter().enumerate() {
            let start = Instant::now();
            let result = b
                .attempt(&c, "planner", async {
                    assert_eq!(attempt_number(), i + 1);
                    Err::<(), _>(cli_failure(b"HTTP 429 Retry-After: 7"))
                })
                .await
                .unwrap();
            assert_eq!(result, None);
            assert_eq!(start.elapsed(), Duration::from_secs(seconds));
        }
        let limited = async { Err::<(), _>(cli_failure(b"HTTP 429")) };
        assert!(b.attempt(&c, "planner", limited).await.is_err());
        b.reset();
        for message in [
            "HTTP 429 insufficient_quota",
            "401 unauthorized",
            "network is unreachable",
            "CLI usage limit",
        ] {
            assert!(
                b.attempt(&c, "reviewer", async {
                    Err::<(), _>(cli_failure(message.as_bytes()))
                })
                .await
                .is_err()
            );
            assert!(!b.pending());
        }
        c.cancellation_token.cancel();
        assert!(matches!(
            b.attempt(&c, "reviewer", async {
                Err::<(), _>(cli_failure(b"HTTP 429"))
            })
            .await,
            Err(ModelError::Cancelled)
        ));
    }
    #[test]
    fn structured_limits_and_replay_protection() {
        assert!(throttled(&provider_failure(
            &json!({"codexErrorInfo":{"responseTooManyFailedAttempts":{"httpStatusCode":429}}}),
            "error"
        )));
        assert!(!throttled(&provider_failure(
            &json!({"status":429,"code":"insufficient_quota"}),
            "429 Too Many Requests"
        )));
        use crate::control::{Action, Update};
        let text = Update::Ready(Action::Text("once".into()));
        let mut receipts = Receipts::default();
        receipts.record(text.clone());
        receipts.protect();
        assert!(receipts.check(&text).is_err());
        assert!(
            receipts
                .check(&Update::Ready(Action::Inspect { target: None }))
                .is_ok()
        );
    }
}
