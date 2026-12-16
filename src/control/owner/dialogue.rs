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
            self.listen();
            self.prepare_brain(BrainInput::Text(text), reply);
            return;
        };
        if let Some(reply) = reply {
            let _ = reply.send(Err(error));
        }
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
                crate::settings::begin(&self.status.session_id, self.status.generation_id, text);
                crate::settings::prepare(text, &mut request);
            }
            (input, request)
        };
        let scene = self.scene();
        self.job = Some(Box::pin(async move {
            let result = async {
                work.wait(work.overlay.present(scene)).await?;
                if work.desktop.capabilities().capture {
                    work.capture(request).await?;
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
        let token = ctx.cancellation_token.clone();
        let deadline = ctx.deadline;
        let brain = &self.models.brain;
        #[cfg(target_os = "macos")]
        let selected = self.bar_turn.then(crate::settings::brain).flatten();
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
                    crate::settings::history::finish("Answered");
                }
                self.retire_generation();
                self.status.state = Ready;
                self.listen();
                let _ = self.present().await;
            }
            Some(Err(error)) => {
                #[cfg(target_os = "macos")]
                if self.bar_turn {
                    let reason = crate::settings::error_hint(&error);
                    crate::settings::history::finish(reason);
                    crate::settings::notice(reason);
                }
                let _ = self.events.send(SessionEvent::Error(error.to_string()));
                let _ = self.interrupt(Paused).await;
            }
            Some(Ok(BrainEvent::Interrupted)) => {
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
