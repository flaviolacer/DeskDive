//! A Brain stream stays open across tool calls. Both the initiating Brain and
//! a local confirmer can receive the final outcome of a reviewed action.
use futures::stream;

use super::*;

#[derive(Default)]
pub(super) struct Destination {
    pub caller: Option<Reply<ResultMsg>>,
    pub command_id: Option<String>,
    pub queued: Duration,
}

impl From<Reply<ResultMsg>> for Destination {
    fn from(caller: Reply<ResultMsg>) -> Self {
        Self {
            caller: Some(caller),
            ..Self::default()
        }
    }
}

pub(super) struct Dialogue {
    #[cfg(target_os = "macos")]
    pub focused_pid: Option<i32>,
    pub events: Output<BrainEvent>,
    pub deadline: Instant,
    pub input: mpsc::Sender<BrainInput>,
    token: CancellationToken,
}

/// A barge-in cancels the reply, but the recognizer still owns the new utterance.
pub(super) struct Microphone {
    pub events: Output<SpeechEvent>,
    _cancel: tokio_util::sync::DropGuard,
}

impl Drop for Dialogue {
    fn drop(&mut self) {
        self.token.cancel();
    }
}

impl Owner {
    pub(super) async fn command(&mut self, text: String, reply: Option<Reply<()>>, bar: bool) {
        let error = if matches!(self.status.state, Terminated | Paused | Reviewing) {
            ControlError::Blocked(self.status.state)
        } else if text.trim().is_empty() {
            ControlError::InvalidRequest("Empty command".into())
        } else if let Err(error) = self.interrupt(Running).await {
            error
        } else {
            self.bar_turn = bar;
            #[cfg(target_os = "macos")]
            if bar {
                self.bar_goal = Some(text.clone());
            }
            self.listen();
            self.prepare_brain(BrainInput::Text(text), reply);
            return;
        };
        if let Some(reply) = reply {
            let _ = reply.send(Err(error));
        }
    }

    #[cfg(target_os = "macos")]
    async fn request_handoff(&mut self, kind: Handoff, message: String) {
        if !self.bar_turn || self.status.state != Running || self.dialogue.is_none() {
            let _ = self.interrupt(Paused).await;
            return;
        }
        // Leave annotations up. Block capture and desktop work while the user
        // controls the screen. Only an explicit HUD reply can resume this stream.
        self.speech = None;
        self.bar_goal = None;
        self.handoff = Some(kind);
        self.status.state = Paused;
        use crate::settings::feedback::{self, Stage};
        match kind {
            Handoff::Question => feedback::show(Stage::Question, &message),
            Handoff::Manual => feedback::show(Stage::Waiting, &message),
        }
        if self.desktop.release_all_inputs().await.is_err() || self.present().await.is_err() {
            let _ = self.interrupt(Paused).await;
        }
    }

    #[cfg(target_os = "macos")]
    pub(super) fn continue_bar(&mut self, answer: String) {
        self.handoff = None;
        self.status.state = Running;
        self.shapes.clear();
        self.status.scene_revision += 1;
        self.last_escape = None;
        self.prepare_brain(BrainInput::Text(answer), None);
    }

    fn prepare_brain(&mut self, input: BrainInput, reply: Option<Reply<()>>) {
        let mut work = self.work();
        let request = self.config.capture.clone();
        #[cfg(target_os = "macos")]
        let (input, request) = {
            let (mut input, mut request) = (input, request);
            if self.bar_turn
                && let BrainInput::Text(ref mut text) = input
            {
                crate::settings::feedback::working("Capturing the current screen…");
                if self.dialogue.is_some() {
                    request = self.capture_request.clone();
                } else {
                    crate::settings::begin(
                        &self.status.session_id,
                        self.status.generation_id,
                        text,
                    );
                    crate::settings::prepare(text, &mut request);
                }
            }
            (input, request)
        };
        #[cfg(target_os = "macos")]
        let bar = self.bar_turn;
        let scene = self.scene();
        self.job = Some(Box::pin(async move {
            let result = async {
                work.wait(work.overlay.present(scene)).await?;
                if work.desktop.capabilities().capture {
                    let capture = work.capture(request.clone()).await;
                    // Retry only the initial ScreenCaptureKit observation.
                    // Never replay an action or bypass window exclusion.
                    #[cfg(target_os = "macos")]
                    let capture = match capture {
                        Err(ControlError::Desktop(DesktopError::Backend(message)))
                            if bar && message.starts_with("ScreenCaptureKit display ") =>
                        {
                            crate::settings::feedback::working(
                                "Screen capture failed. Trying once more…",
                            );
                            tokio::time::sleep(Duration::from_millis(160)).await;
                            work.capture(request).await
                        }
                        result => result,
                    };
                    capture?;
                }
                Ok(input)
            }
            .await;
            (work, Completion::Prompt(reply, result))
        }));
    }

    pub(super) fn open_brain(&mut self, prompt: BrainInput) {
        let (input, mut rx) = mpsc::channel(32);
        let _ = input.try_send(prompt);
        if let Some(observation) = self.last.clone() {
            let _ = input.try_send(BrainInput::Observation {
                observation,
                scene_revision: self.status.scene_revision,
            });
        }
        let ctx = self.context();
        #[cfg(target_os = "macos")]
        let ctx = if self.bar_turn && crate::settings::uses_cli() {
            // One bounded session includes human response time. Individual
            // CLI processes have their own shorter deadline.
            Ctx {
                deadline: Instant::now() + Duration::from_secs(900),
                ..ctx
            }
        } else {
            ctx
        };
        let token = ctx.cancellation_token.clone();
        let deadline = ctx.deadline;
        let brain = &self.models.brain;
        #[cfg(target_os = "macos")]
        let selected = self.bar_turn.then(crate::settings::brain).flatten();
        #[cfg(target_os = "macos")]
        if self.bar_turn {
            crate::settings::feedback::waiting();
        }
        #[cfg(target_os = "macos")]
        let brain = selected.as_ref().unwrap_or(brain);
        let events = brain.open(ctx, stream::poll_fn(move |cx| rx.poll_recv(cx)).boxed());
        self.dialogue = Some(Dialogue {
            #[cfg(target_os = "macos")]
            focused_pid: None,
            input,
            events,
            token,
            deadline,
        });
    }

    pub(super) fn respond(&self, reply: Destination, mut result: Result<ResultMsg, ControlError>) {
        if let Ok(ResultMsg::Executed { timings, .. }) = &mut result {
            timings.queued = reply.queued;
        }
        if let (Some(command_id), Some(brain)) = (reply.command_id, &self.dialogue) {
            let result = match &result {
                Ok(msg) => msg.clone(),
                Err(error) => ResultMsg::Failed(error.to_string()),
            };
            #[cfg(target_os = "macos")]
            if self.bar_turn && self.pending.is_none() {
                crate::settings::feedback::working(
                    "Checking the action result and the updated screen…",
                );
            }
            let _ = brain
                .input
                .try_send(BrainInput::ToolResult { command_id, result });
            if let Some(observation) = self.last.clone() {
                let _ = brain.input.try_send(BrainInput::Observation {
                    observation,
                    scene_revision: self.status.scene_revision,
                });
            }
        }
        if let Some(caller) = reply.caller {
            let _ = caller.send(result);
        }
    }

    pub(super) async fn brain_event(&mut self, event: Option<Result<BrainEvent, ModelError>>) {
        match event {
            #[cfg(target_os = "macos")]
            Some(Ok(BrainEvent::AskUser(message))) => {
                self.request_handoff(Handoff::Question, message).await
            }
            #[cfg(target_os = "macos")]
            Some(Ok(BrainEvent::WaitForUser(message))) => {
                self.request_handoff(Handoff::Manual, message).await
            }
            #[cfg(target_os = "macos")]
            Some(Ok(BrainEvent::TaskResult { completed, message })) => {
                if self.bar_turn {
                    use crate::settings::feedback::{self, Stage};
                    self.bar_turn = false;
                    crate::settings::history::answer(&message);
                    crate::settings::history::finish(if completed { "Answered" } else { "Failed" });
                    feedback::show(
                        if completed {
                            Stage::Completed
                        } else {
                            Stage::Failed
                        },
                        &message,
                    );
                }
                let _ = self.events.send(SessionEvent::Text(message));
                self.retire_generation();
                self.shapes.clear();
                self.status.state = Ready;
                self.listen();
                let _ = self.present().await;
            }
            Some(Ok(BrainEvent::Update { envelope, update })) => {
                let command_id = (!matches!(update, Update::Begin(_) | Update::Delta(_)))
                    .then(|| envelope.command_id.clone());
                self.submit(
                    envelope,
                    update,
                    Destination {
                        command_id,
                        ..Destination::default()
                    },
                )
                .await;
            }
            Some(Ok(BrainEvent::Audio(pcm))) => {
                if let Some(audio) = self.audio.clone() {
                    self.playback = Some(Box::pin(async move { audio.play_24k(pcm).await }));
                }
            }
            Some(Ok(BrainEvent::Finished)) | None => {
                #[cfg(target_os = "macos")]
                if self.bar_turn {
                    self.shapes.clear();
                    use crate::settings::feedback::{self, Stage};
                    self.bar_turn = false;
                    if feedback::current()
                        .is_some_and(|f| f.stage == Stage::Reply && !f.text.trim().is_empty())
                    {
                        crate::settings::history::finish("Answered");
                    } else {
                        crate::settings::history::finish("No reply");
                        crate::settings::notice("The model finished without a text reply.");
                    }
                }
                self.retire_generation();
                self.status.state = Ready;
                self.listen();
                let _ = self.present().await;
            }
            Some(Err(error)) => {
                #[cfg(target_os = "macos")]
                if self.bar_turn {
                    self.fail_bar(crate::settings::error_hint(&error));
                }
                let _ = self.events.send(SessionEvent::Error(error.to_string()));
                let _ = self.interrupt(Paused).await;
            }
            Some(Ok(BrainEvent::Interrupted)) => {
                #[cfg(target_os = "macos")]
                self.pause_bar("The model interrupted the request.");
                let _ = self.interrupt(Paused).await;
            }
            Some(Ok(BrainEvent::TextDelta(text))) => {
                #[cfg(target_os = "macos")]
                if self.bar_turn {
                    crate::settings::history::answer(&text);
                    crate::settings::answer(&text);
                }
                let _ = self.events.send(SessionEvent::Text(text));
            }
        }
    }
}

impl Owner {
    pub(in crate::control) fn listen(&mut self) {
        let Some(audio) = self.audio.clone() else {
            return;
        };
        if !self.models.capabilities.speech_input {
            return;
        }
        let duplex = self.models.capabilities.brain_audio_input;
        let pcm = audio
            .capture_16k()
            .inspect(|chunk| {
                if let Err(error) = chunk {
                    tracing::warn!("Microphone stopped. {error}");
                }
            })
            .take_while(|chunk| futures::future::ready(chunk.is_ok()))
            .filter_map(move |chunk| {
                // A duplex adapter distinguishes speaker echo from near-end speech.
                futures::future::ready(chunk.ok().filter(|_| duplex || !audio.is_playing()))
            })
            .boxed();
        let ctx = Ctx {
            cancellation_token: CancellationToken::new(),
            ..self.context()
        };
        self.speech = Some(Microphone {
            _cancel: ctx.cancellation_token.clone().drop_guard(),
            events: self.models.speech.open(ctx, pcm),
        });
        if self.status.state == Ready {
            self.status.state = Listening;
        }
    }

    pub(super) async fn speech_event(&mut self, event: Option<Result<SpeechEvent, ModelError>>) {
        let prompt = match event {
            Some(Ok(SpeechEvent::Final(text))) if !text.trim().is_empty() => {
                if self.status.state == Running {
                    self.command(text, None, false).await;
                    return;
                }
                BrainInput::Text(text)
            }
            Some(Ok(SpeechEvent::Audio(pcm))) if self.models.capabilities.brain_audio_input => {
                let input = BrainInput::Audio(pcm);
                if let Some(brain) = &self.dialogue {
                    let _ = brain.input.try_send(input);
                    return;
                }
                if self.audio.as_ref().is_some_and(|audio| audio.is_playing()) {
                    return;
                }
                input
            }
            Some(Ok(SpeechEvent::SpeechStarted)) if self.status.state == Running => {
                let microphone = self.speech.take();
                if self.interrupt(Listening).await.is_ok() {
                    self.speech = microphone;
                }
                return;
            }
            Some(Err(ModelError::DeadlineExceeded)) => {
                self.speech = None;
                self.listen();
                return;
            }
            None | Some(Err(_)) => {
                if let Some(Err(error)) = event {
                    tracing::warn!("Voice input stopped. {error}");
                }
                self.speech = None;
                if self.status.state == Listening {
                    self.status.state = Ready;
                    let _ = self.present().await;
                }
                return;
            }
            _ => return,
        };
        self.status.state = Running;
        self.prepare_brain(prompt, None);
    }
}
