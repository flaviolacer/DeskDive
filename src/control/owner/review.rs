use crate::overlay::ReviewPrompt;

use super::*;

pub(super) struct Pending {
    pub prompt: ReviewPrompt,
    pub update: Update,
    tool_id: Option<String>,
}

impl Pending {
    // The HUD requests approval at zero. Bound the extra time for a fresh
    // capture and fail closed if the HUD stalls or never sends its event.
    pub(super) fn expires(&self) -> Instant {
        if self.prompt.auto_approve {
            self.prompt.deadline + std::time::Duration::from_secs(3)
        } else {
            self.prompt.deadline
        }
    }
}

impl Owner {
    pub(super) fn propose(
        &mut self,
        update: Update,
        mut reply: Destination,
        review_id: u64,
        deadline: Instant,
        auto_approve: bool,
    ) {
        self.status.state = Reviewing;
        self.status.review_id = Some(review_id);
        self.pending = Some(Pending {
            prompt: ReviewPrompt {
                auto_approve,
                review_id,
                deadline,
                summary: gate::summary(&update),
            },
            update,
            tool_id: reply.command_id.take(),
        });
        let mut scene = self.scene();
        let mut work = self.work();
        self.job = Some(Box::pin(async move {
            let result = async {
                work.wait(work.desktop.release_all_inputs()).await?;
                scene.bounds = work.before().await?.bounds;
                work.wait(work.overlay.present(scene)).await
            }
            .await;
            (work, Completion::Proposed(reply, result))
        }));
    }

    pub(super) async fn cancel_review(&mut self, id: u64) -> Result<(), ControlError> {
        if self.status.review_id != Some(id) {
            return Err(ControlError::InvalidRequest("No matching review".into()));
        }
        #[cfg(target_os = "macos")]
        self.pause_bar("Confirmation cancelled or expired.");
        self.interrupt(Paused).await
    }

    pub(super) fn confirm_review(&mut self, id: u64, reply: Destination) {
        if self.status.review_id != Some(id) || self.job.is_some() {
            self.respond(
                reply,
                Err(ControlError::InvalidRequest("No matching review".into())),
            );
            return;
        }
        let submission = self.pending.as_ref().is_some_and(|p| p.prompt.auto_approve);
        let mut work = self.work();
        let mut scene = self.scene();
        scene.pill = PillState::Running;
        self.job = Some(Box::pin(async move {
            let result = async {
                let before = work.last.clone().expect("review has a baseline");
                let after = work.capture(work.capture_request.clone()).await?;
                let gate = gate::recheck(&before, &after, submission);
                if gate == Gate::Allow {
                    work.wait(work.overlay.present(scene)).await?;
                }
                Ok(gate)
            }
            .await;
            (work, Completion::Rechecked(reply, result))
        }));
    }

    pub(super) async fn rechecked(
        &mut self,
        mut reply: Destination,
        result: Result<Gate, ControlError>,
    ) {
        let pending = self
            .pending
            .take()
            .expect("recheck belongs to active review");
        let expires = pending.expires();
        reply.command_id = pending.tool_id;
        self.status.review_id = None;
        let result = match result {
            Ok(Gate::Allow) if Instant::now() < expires => {
                self.status.state = Running;
                self.execute(pending.update, reply);
                return;
            }
            Ok(Gate::Block(reason)) => Ok(ResultMsg::Failed(reason)),
            Ok(_) => Ok(ResultMsg::Failed("Review expired".into())),
            Err(err) => Err(err),
        };
        #[cfg(target_os = "macos")]
        self.pause_bar("Could not confirm the action. Check the screen and try again.");
        let _ = self.interrupt(Paused).await;
        self.respond(reply, result);
    }
}
