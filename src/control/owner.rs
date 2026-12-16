//! The only writer of session state. Slow work is polled alongside input and
//! HUD events. A second operation cannot start until the first one has drained.
use futures::{StreamExt, future::BoxFuture, stream::BoxStream};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::desktop::{InputEvent, InputKind, InputSource};
use crate::models::{BrainEvent, BrainInput, Ctx, Output, SpeechEvent};
use crate::overlay::{OverlayEvent, PillState, Scene};

use super::{work::Work, *};
use SessionState::*;

mod dialogue;
use dialogue::{Destination, Dialogue, Microphone};
mod review;
use review::Pending;

type Job = BoxFuture<'static, (Work, Completion)>;

enum Completion {
    Prompt(Option<Reply<()>>, Result<BrainInput, ControlError>),
    Proposed(Destination, Result<(), ControlError>),
    Rechecked(Destination, Result<Gate, ControlError>),
    Submitted(Destination, Result<ResultMsg, ControlError>),
    Observed(Reply<Observation>, Result<Observation, ControlError>),
    Annotated(
        Destination,
        Result<Vec<OverlayShape>, ControlError>,
        Option<ResultMsg>,
    ),
}

#[cfg(target_os = "macos")]
#[derive(Clone, Copy, PartialEq)]
enum Handoff {
    Question,
    Manual,
}

pub(super) struct Owner {
    #[cfg(target_os = "macos")]
    handoff: Option<Handoff>,
    bar_turn: bool,
    // Original user text only. Never retain a stale screen, tool call or approval.
    #[cfg(target_os = "macos")]
    bar_goal: Option<String>,
    status: ControlStatus,
    events: broadcast::Sender<SessionEvent>,
    job: Option<Job>,
    last: Option<Observation>,
    capture_request: CaptureRequest,
    token: CancellationToken,
    config: ControlConfig,
    desktop: Arc<dyn DesktopBackend>,
    overlay: Arc<dyn Overlay>,
    audio: Option<Arc<dyn AudioBackend>>,
    models: ModelBundle,
    shapes: Vec<OverlayShape>,
    last_escape: Option<Instant>,
    repeats: gate::RepeatGuard,
    pending: Option<Pending>,
    dialogue: Option<Dialogue>,
    speech: Option<Microphone>,
    playback: Option<BoxFuture<'static, Result<(), AudioError>>>,
}

impl Owner {
    pub(super) fn new(
        config: ControlConfig,
        desktop: Arc<dyn DesktopBackend>,
        overlay: Arc<dyn Overlay>,
        audio: Option<Arc<dyn AudioBackend>>,
        models: ModelBundle,
    ) -> Self {
        Self {
            events: broadcast::channel(256).0,
            bar_turn: false,
            #[cfg(target_os = "macos")]
            bar_goal: None,
            #[cfg(target_os = "macos")]
            handoff: None,
            status: ControlStatus {
                session_id: Uuid::new_v4().to_string(),
                generation_id: 1,
                scene_revision: 0,
                observation_id: None,
                next_seq: 1,
                state: Ready,
                review_id: None,
            },
            token: CancellationToken::new(),
            job: None,
            last: None,
            capture_request: config.capture.clone(),
            config,
            desktop,
            overlay,
            audio,
            models,
            shapes: Vec::new(),
            last_escape: None,
            repeats: gate::RepeatGuard::default(),
            pending: None,
            dialogue: None,
            speech: None,
            playback: None,
        }
    }

    pub(super) async fn run(
        mut self,
        mut controls: mpsc::Receiver<Control>,
        mut requests: mpsc::Receiver<Request>,
        inputs: BoxStream<'static, Result<InputEvent, DesktopError>>,
        hud: BoxStream<'static, Result<OverlayEvent, OverlayError>>,
    ) {
        let mut inputs = inputs.fuse();
        let mut hud = hud.fuse();
        let mut state = self.status.state;
        loop {
            if state != self.status.state {
                state = self.status.state;
                let _ = self.events.send(SessionEvent::State(state));
            }
            #[cfg(target_os = "macos")]
            let waiting = self.handoff.is_some();
            #[cfg(not(target_os = "macos"))]
            let waiting = false;
            let deadline = self
                .pending
                .as_ref()
                .map(|review| review.expires())
                .or_else(|| self.dialogue.as_ref().map(|brain| brain.deadline));
            let audio_sink = self
                .dialogue
                .as_ref()
                .filter(|_| self.speech.is_some())
                .map(|brain| brain.input.clone());
            tokio::select! {
                biased;
                _ = async { tokio::time::sleep_until(deadline.unwrap()).await }, if deadline.is_some() => {
                    #[cfg(target_os = "macos")]
                    if self.bar_turn {
                        self.fail_bar(if self.pending.is_some() {
                            "Confirmation expired"
                        } else {
                            "Model timed out"
                        });
                    }
                    let _ = self.events.send(SessionEvent::Error(if self.pending.is_some() {
                        "Confirmation expired. The action was cancelled.".into()
                    } else {
                        ModelError::DeadlineExceeded.to_string()
                    }));
                    let _ = self.interrupt(Paused).await;
                }
                Some(input) = inputs.next() => match input {
                    Ok(event) => self.input(event).await,
                    Err(_) => { let _ = self.interrupt(Terminated).await; }
                },
                Some(event) = hud.next() => match event {
                    Ok(event) => self.overlay_event(event).await,
                    Err(_) => { let _ = self.interrupt(Terminated).await; }
                },
                control = controls.recv() => match control {
                    Some(control) => self.control(control).await,
                    None => break,
                },
                result = async { self.playback.as_mut().unwrap().await }, if self.playback.is_some() => {
                    self.playback = None;
                    if let Err(error) = result {
                        let _ = self.events.send(SessionEvent::Error(error.to_string()));
                        let _ = self.interrupt(Paused).await;
                    }
                }
                (work, completion) = async { self.job.as_mut().unwrap().await }, if self.job.is_some() => {
                    self.job = None;
                    #[cfg(target_os = "macos")]
                    if self.bar_turn && let Some(dialogue) = &mut self.dialogue {
                        dialogue.focused_pid = work.focused_pid;
                    }
                    self.last = work.last;
                    self.capture_request = work.capture_request;
                    self.status.observation_id = self.last.as_ref().map(|o| o.observation_id);
                    match (work.marker, completion) {
                        (Some(marker), Completion::Submitted(reply, Ok(receipt))) => {
                            self.annotate(reply, vec![marker], Some(receipt));
                        }
                        (_, completion) => self.complete(completion).await,
                    }
                }
                speech = async {
                    if let Some(input) = audio_sink {
                        // We are the only producer. Wait for space for this PCM
                        // chunk plus the outstanding tool result and its frame.
                        drop(input.reserve_many(3).await.ok()?);
                    }
                    self.speech.as_mut().unwrap().events.next().await
                },
                    if self.speech.is_some() && self.pending.is_none() && (self.job.is_none() || self.dialogue.is_some()) => {
                    self.speech_event(speech).await;
                }
                event = async { self.dialogue.as_mut().unwrap().events.next().await },
                    if !waiting && self.dialogue.is_some() && self.job.is_none() && self.pending.is_none() && self.playback.is_none() => {
                    self.brain_event(event).await;
                }
                request = requests.recv(), if self.job.is_none() => match request {
                    Some(Request::Submit(queued_at, envelope, update, reply)) => {
                        let reply = Destination { queued: queued_at.elapsed(), ..reply.into() };
                        self.submit(envelope, update, reply).await;
                    }
                    Some(Request::Observe(request, reply)) => {
                        if blocked(self.status.state) {
                            let _ = reply.send(Err(ControlError::Blocked(self.status.state)));
                            continue;
                        }
                        let mut work = self.work();
                        self.job = Some(Box::pin(async move {
                            let result = work.capture(request).await;
                            (work, Completion::Observed(reply, result))
                        }));
                    }
                    None => break,
                }
            }
        }
        let _ = self.interrupt(Terminated).await;
    }

    async fn control(&mut self, control: Control) {
        match control {
            Control::Confirm(id, reply) => self.confirm_review(id, reply.into()),
            Control::Cancel(id, reply) => {
                let _ = reply.send(self.cancel_review(id).await);
            }
            Control::Status(reply) => {
                let _ = reply.send(Ok(self.status.clone()));
            }
            Control::Subscribe(reply) => {
                let _ = reply.send(Ok(self.events.subscribe()));
            }
            Control::Stop(reply) => {
                let _ = reply.send(self.interrupt(Terminated).await);
            }
            Control::BeginEdit(reply) => {
                let _ = reply.send(self.begin_edit().await);
            }
            Control::Resume(reply) => {
                let _ = reply.send(self.resume().await);
            }
            Control::Interrupt(envelope, update, reply) => {
                self.submit(envelope, update, reply.into()).await;
            }
            Control::Command(text, reply) => self.command(text, Some(reply), false).await,
        }
    }

    async fn overlay_event(&mut self, event: OverlayEvent) {
        match event {
            #[cfg(target_os = "macos")]
            OverlayEvent::SettingsClicked | OverlayEvent::HistoryClicked => {
                if !matches!(self.status.state, Reviewing | Terminated) {
                    self.pause_bar(if event == OverlayEvent::HistoryClicked {
                        "History opened during command"
                    } else {
                        "Settings opened during command"
                    });
                    if self.interrupt(Paused).await.is_err() {
                        return;
                    }
                    if event == OverlayEvent::HistoryClicked {
                        crate::settings::show_history();
                    } else {
                        crate::settings::show();
                    }
                }
            }
            #[cfg(target_os = "macos")]
            OverlayEvent::PauseClicked => {
                if matches!(self.status.state, Running | Listening) {
                    self.pause_for_input("Command paused.").await;
                }
            }
            OverlayEvent::StopClicked => {
                let _ = self.interrupt(Terminated).await;
            }
            #[cfg(target_os = "macos")]
            OverlayEvent::BeginEdit | OverlayEvent::ResumeClicked
                if self.handoff == Some(Handoff::Question) =>
            {
                self.status.state = Editing;
                if self.present().await.is_err() {
                    let _ = self.interrupt(Paused).await;
                }
            }
            #[cfg(target_os = "macos")]
            OverlayEvent::ResumeClicked if self.handoff == Some(Handoff::Manual) => {
                self.continue_bar(
                    "User pressed Play after manual intervention. Verify the result.".into(),
                );
            }
            #[cfg(target_os = "macos")]
            OverlayEvent::SubmitCommand(answer)
                if self.handoff == Some(Handoff::Question) && self.status.state == Editing =>
            {
                if !answer.trim().is_empty() {
                    self.continue_bar(answer);
                }
            }
            OverlayEvent::BeginEdit => {
                #[cfg(target_os = "macos")]
                if crate::settings::enabled()
                    && !crate::settings::configured()
                    && !matches!(self.status.state, Reviewing | Terminated)
                {
                    if self.interrupt(Paused).await.is_ok() {
                        crate::settings::show();
                    }
                    return;
                }
                let _ = self.begin_edit().await;
            }
            OverlayEvent::CancelEdit => {
                if self.status.state == Editing {
                    let _ = self.interrupt(Paused).await;
                }
            }
            OverlayEvent::ResumeClicked => {
                #[cfg(target_os = "macos")]
                if self.status.state == Paused
                    && !crate::settings::open()
                    && let Some(text) = self.bar_goal.take()
                {
                    self.last_escape = None;
                    self.status.state = Ready;
                    self.command(text, None, true).await;
                    return;
                }
                if matches!(self.status.state, Paused | Editing) {
                    let _ = self.resume().await;
                }
            }
            OverlayEvent::ConfirmClicked(id) => self.confirm_review(id, Destination::default()),
            OverlayEvent::CancelClicked(id) => {
                let _ = self.cancel_review(id).await;
            }
            OverlayEvent::SubmitCommand(text) => {
                if self.status.state == Editing {
                    #[cfg(target_os = "macos")]
                    if crate::settings::enabled() {
                        if !crate::settings::configured() {
                            crate::settings::notice("Choose a Brain in Settings");
                            if self.interrupt(Paused).await.is_ok() {
                                crate::settings::show();
                            }
                            return;
                        }
                        crate::settings::notice("");
                    }
                    self.command(text, None, true).await;
                }
            }
        }
    }

    async fn input(&mut self, event: InputEvent) {
        if event.source == InputSource::Synthetic {
            return;
        }
        let takeover = match &event.kind {
            InputKind::Key { key, pressed: true }
                if key.eq_ignore_ascii_case("Escape") || key.eq_ignore_ascii_case("Esc") =>
            {
                if self
                    .last_escape
                    .replace(event.at)
                    .and_then(|last| event.at.checked_duration_since(last))
                    .is_some_and(|gap| gap <= self.config.double_escape_window)
                {
                    self.last_escape = None;
                    let _ = self.interrupt(Terminated).await;
                    return;
                }
                self.status.state == Reviewing
            }
            InputKind::Key { pressed, .. } => *pressed,
            // While reviewing, the user owns the pointer and must reach the Pill.
            InputKind::Motion { dx, dy } => {
                self.status.state == Running && dx.hypot(*dy) > self.config.deadband_px
            }
            InputKind::Button {
                pressed,
                on_overlay,
                ..
            } => *pressed && !on_overlay,
            InputKind::Scroll { delta } => *delta != 0,
        };
        if takeover && matches!(self.status.state, Running | Reviewing) {
            #[cfg(target_os = "macos")]
            self.pause_for_input(match event.kind {
                InputKind::Motion { .. } => "Pointer moved.",
                InputKind::Button { .. } => "Clicked outside DeskDive.",
                InputKind::Scroll { .. } => "Scrolling detected.",
                InputKind::Key { .. } => "Keyboard input detected.",
            })
            .await;
            #[cfg(not(target_os = "macos"))]
            let _ = self.interrupt(Paused).await;
        }
    }

    #[cfg(target_os = "macos")]
    async fn pause_for_input(&mut self, reason: &str) {
        let goal = if self.bar_turn && self.status.state == Running {
            self.bar_goal.take()
        } else {
            None
        };
        let hint = if goal.is_some() {
            "Press Play to recheck the screen and continue."
        } else {
            "Check the result before resubmitting. Play resets."
        };
        self.pause_bar(&format!("{reason} {hint}"));
        if self.interrupt(Paused).await.is_ok() {
            self.bar_goal = goal;
        }
    }

    async fn begin_edit(&mut self) -> Result<(), ControlError> {
        #[cfg(target_os = "macos")]
        if crate::settings::open() {
            return Err(ControlError::Blocked(Paused));
        }
        if self.status.state == Terminated {
            return Err(ControlError::Blocked(Terminated));
        }
        self.interrupt(Editing).await
    }

    async fn resume(&mut self) -> Result<(), ControlError> {
        #[cfg(target_os = "macos")]
        if self.handoff.is_some() || crate::settings::open() {
            return Err(ControlError::Blocked(Paused));
        }
        if self.status.state == Reviewing {
            return Err(ControlError::Blocked(Reviewing));
        }
        if matches!(self.status.state, Terminated | Paused | Editing) {
            self.last_escape = None;
            #[cfg(target_os = "macos")]
            {
                self.bar_goal = None;
                crate::settings::notice("");
            }
            self.status.state = Ready;
            self.listen();
            self.present().await?;
        }
        Ok(())
    }

    #[cfg(target_os = "macos")]
    fn fail_bar(&mut self, reason: &str) {
        self.bar_turn = false;
        crate::settings::history::finish(reason);
        crate::settings::notice(reason);
    }

    #[cfg(target_os = "macos")]
    fn pause_bar(&mut self, reason: &str) {
        if self.bar_turn {
            crate::settings::history::finish(reason);
            crate::settings::feedback::show(crate::settings::feedback::Stage::Paused, reason);
            self.bar_turn = false;
        }
    }

    fn retire_generation(&mut self) {
        #[cfg(target_os = "macos")]
        {
            self.handoff = None;
            if self.bar_goal.take().is_some() && self.status.state == Paused {
                crate::settings::notice("");
            }
            self.pause_bar("Command interrupted");
        }
        self.bar_turn = false;
        self.repeats.reset();
        self.token.cancel();
        self.dialogue = None;
        self.speech = None;
        self.playback = None;
        self.token = CancellationToken::new();
        self.status.generation_id += 1;
    }

    async fn interrupt(&mut self, state: SessionState) -> Result<(), ControlError> {
        self.retire_generation();
        self.status.scene_revision += 1;
        self.status.state = state;
        self.status.review_id = None;
        self.pending = None;
        self.status.observation_id = None;
        self.last = None;
        self.shapes.clear();
        // Poll cancellation while releasing. An in-flight apply may still hold
        // the backend lock that release_all_inputs needs. A hidden HUD also
        // needs its paired restore before we present the new state.
        let job = self.job.take();
        let (drained, released, flushed) = tokio::join!(
            async move {
                match job {
                    Some(job) => Some(job.await.1),
                    None => None,
                }
            },
            self.desktop.release_all_inputs(),
            async {
                if let Some(audio) = &self.audio {
                    audio.flush_playback().await?;
                }
                Ok::<_, AudioError>(())
            }
        );
        if let Some(completion) = drained {
            let interrupted = if blocked(state) {
                ControlError::Blocked(state)
            } else {
                ModelError::Cancelled.into()
            };
            match completion {
                Completion::Proposed(reply, _)
                | Completion::Rechecked(reply, _)
                | Completion::Submitted(reply, _)
                | Completion::Annotated(reply, _, _) => {
                    self.respond(reply, Err(interrupted));
                }
                Completion::Prompt(reply, _) => {
                    if let Some(reply) = reply {
                        let _ = reply.send(Err(interrupted));
                    }
                }
                Completion::Observed(reply, _) => {
                    let _ = reply.send(Err(interrupted));
                }
            }
        }
        if (released.is_err() || flushed.is_err()) && state != Terminated {
            self.status.state = Paused;
        }
        // A replacement command draws Running in its cancellable capture job.
        if self.status.state != Running {
            self.present().await?;
        }
        released?;
        flushed?;
        Ok(())
    }

    pub(super) fn present(&self) -> BoxFuture<'_, Result<(), OverlayError>> {
        self.overlay.present(self.scene())
    }

    fn scene(&self) -> Scene {
        let pill = match self.status.state {
            Ready => PillState::Ready,
            Listening => PillState::Listening,
            Running => PillState::Running,
            Paused => PillState::Paused,
            Editing => PillState::Editing,
            Reviewing => PillState::Reviewing(self.pending.as_ref().unwrap().prompt.clone()),
            Terminated => PillState::Terminated,
        };
        // The reference rectangle is only used by canvas shapes after a capture.
        let bounds = self.last.as_ref().map(|o| o.bounds).unwrap_or(Rect {
            x: 0,
            y: 0,
            width: 1,
            height: 1,
        });
        Scene {
            revision: self.status.scene_revision,
            bounds,
            shapes: self.shapes.clone(),
            pill,
        }
    }

    async fn complete(&mut self, completion: Completion) {
        match completion {
            Completion::Prompt(reply, result) => {
                if result.is_err() {
                    #[cfg(target_os = "macos")]
                    if self.bar_turn {
                        self.fail_bar(
                            "Capture failed. Check the display and Screen Recording permission.",
                        );
                    }
                    let _ = self.interrupt(Paused).await;
                }
                let result = result.map(|input| {
                    #[cfg(target_os = "macos")]
                    if self.bar_turn
                        && let Some(brain) = self.dialogue.as_mut()
                    {
                        // A handoff continues the live stream with a new observation.
                        crate::settings::feedback::waiting();
                        let _ = brain.input.try_send(input);
                        if let Some(observation) = self.last.clone() {
                            let _ = brain.input.try_send(BrainInput::Observation {
                                observation,
                                scene_revision: self.status.scene_revision,
                            });
                        }
                        return;
                    }
                    self.open_brain(input)
                });
                if let Some(reply) = reply {
                    let _ = reply.send(result);
                }
            }
            Completion::Proposed(reply, result) => {
                if result.is_err() {
                    let _ = self.interrupt(Paused).await;
                }
                self.respond(
                    reply,
                    result.map(|()| self.nack("Awaiting confirmation on the desktop")),
                );
            }
            Completion::Rechecked(reply, result) => self.rechecked(reply, result).await,
            Completion::Submitted(reply, result) => {
                if result.is_err() {
                    let _ = self.desktop.release_all_inputs().await;
                }
                let result = match result {
                    Err(ControlError::Desktop(DesktopError::StaleObservation(_))) => {
                        Ok(self.nack("Stale observation"))
                    }
                    result => result,
                };
                self.respond(reply, result);
            }
            Completion::Observed(reply, result) => {
                let _ = reply.send(result);
            }
            Completion::Annotated(reply, result, receipt) => {
                let result = result.map(|shapes| {
                    self.shapes = shapes;
                    self.status.scene_revision += 1;
                    receipt.unwrap_or_else(|| self.ack())
                });
                self.respond(reply, result);
            }
        }
    }

    fn context(&self) -> Ctx {
        Ctx {
            session_id: self.status.session_id.clone(),
            generation_id: self.status.generation_id,
            deadline: Instant::now() + self.config.model_timeout,
            cancellation_token: self.token.child_token(),
        }
    }

    fn work(&self) -> Work {
        Work {
            #[cfg(target_os = "macos")]
            focused_pid: self.dialogue.as_ref().and_then(|d| d.focused_pid),
            ctx: self.context(),
            verify: self.models.verify.clone(),
            motor: self.models.motor.clone(),
            continuous: self.models.capabilities.continuous_motor,
            marker: None,
            desktop: self.desktop.clone(),
            overlay: self.overlay.clone(),
            capture_request: self.capture_request.clone(),
            last: self.last.clone(),
        }
    }

    fn ack(&self) -> ResultMsg {
        let now = Instant::now();
        work::executed(
            Receipt {
                observation_id: self.status.observation_id.unwrap_or_default(),
                started_at: now,
                completed_at: now,
            },
            None,
        )
    }

    fn nack(&self, reason: &str) -> ResultMsg {
        ResultMsg::Nack {
            reason: reason.into(),
            current_generation: self.status.generation_id,
            current_revision: self.status.scene_revision,
        }
    }

    fn reject(
        &self,
        envelope: &Envelope,
        update: &Update,
    ) -> Option<Result<ResultMsg, ControlError>> {
        let status = &self.status;
        if envelope.session_id != status.session_id
            || envelope.generation_id != status.generation_id
        {
            return Some(Ok(self.nack("Stale session or generation")));
        }
        if envelope.scene_revision != status.scene_revision
            || matches!(update, Update::SceneDelta { base_revision, .. } if *base_revision != status.scene_revision)
        {
            return Some(Ok(self.nack("Stale scene revision")));
        }
        if envelope.observation_id.is_some() && envelope.observation_id != status.observation_id {
            return Some(Ok(self.nack("Stale observation")));
        }
        if blocked(status.state) && !matches!(update, Update::Ready(Action::Stop)) {
            return Some(Err(ControlError::Blocked(status.state)));
        }
        None
    }

    async fn submit(&mut self, envelope: Envelope, update: Update, reply: Destination) {
        if let Some(rejected) = self.reject(&envelope, &update) {
            self.respond(reply, rejected);
            return;
        }
        if !self.desktop.capabilities().capture
            && !matches!(update, Update::Ready(Action::Stop) | Update::Cancelled(_))
        {
            self.respond(
                reply,
                Err(DesktopError::Unavailable("No display connected".into()).into()),
            );
            return;
        }
        // A capture-only desktop can be watched but not driven. This runs before
        // anything is proposed for review or handed to a motor or the launcher,
        // so no route to the desktop is left open, semantic actions included.
        if !self.desktop.capabilities().input_injection && gate::acts_on_desktop(&update) {
            self.respond(
                reply,
                Err(DesktopError::Unavailable(
                    "Input control is not available on this desktop. It can be observed only"
                        .into(),
                )
                .into()),
            );
            return;
        }
        self.status.next_seq += 1;
        if matches!(update, Update::Ready(Action::Stop) | Update::Cancelled(_)) {
            let state = if matches!(update, Update::Cancelled(_)) {
                Paused
            } else {
                Terminated
            };
            let result = self.interrupt(state).await.map(|_| self.ack());
            self.respond(reply, result);
            return;
        }
        let gate = gate::classify(
            &update,
            self.status.next_seq - 1,
            self.config.review_timeout,
        );
        if let Gate::Block(reason) = gate {
            self.respond(reply, Ok(ResultMsg::Failed(reason)));
            return;
        }
        if reply.command_id.is_some()
            && gate::acts_on_desktop(&update)
            && self.repeats.blocks(&update)
        {
            self.respond(
                reply,
                Ok(self.nack(
                    "Repeated identical desktop action blocked. Inspect the screen or try a different approach.",
                )),
            );
            return;
        }
        #[cfg(target_os = "macos")]
        let auto_approve = self.bar_turn
            && reply.command_id.is_some()
            && gate == Gate::Allow
            && gate::submits_input(&update);
        #[cfg(not(target_os = "macos"))]
        let auto_approve = false;
        let gate = if auto_approve {
            Gate::Review {
                review_id: self.status.next_seq - 1,
                deadline: Instant::now() + self.config.review_timeout,
            }
        } else {
            gate
        };
        if let Gate::Review {
            deadline,
            review_id,
        } = gate
        {
            self.propose(update, reply, review_id, deadline, auto_approve);
            return;
        }
        self.execute(update, reply);
    }

    fn execute(&mut self, update: Update, reply: Destination) {
        #[cfg(target_os = "macos")]
        if self.bar_turn {
            // Invalidate before dispatch: an interrupted action may have taken
            // effect even if we never received a receipt. Refocusing is safe.
            if gate::acts_on_desktop(&update)
                && !matches!(&update, Update::SemanticAction { intent, .. } if intent == "focus_app")
            {
                self.bar_goal = None;
            }
            crate::settings::feedback::action(&update);
        }
        let entering = self.status.state != Running;
        self.status.state = Running;
        if let Some(changes) = canvas::changes(&update) {
            self.annotate(reply, changes, None);
            return;
        }
        let mut work = self.work();
        let scene = entering.then(|| self.scene());
        let ack = self.ack();
        self.job = Some(Box::pin(async move {
            let result = async {
                if let Some(scene) = scene {
                    work.wait(work.overlay.present(scene)).await?;
                }
                if matches!(update, Update::Begin(_) | Update::Delta(_)) {
                    return Ok(ack);
                }
                let feedback = reply.command_id.is_some()
                    && !matches!(update, Update::Ready(Action::Inspect { .. }));
                let result = work.execute(update).await?;
                // Verification already supplies the post-action observation.
                // Never label the pre-action frame as the Brain's next view.
                if feedback
                    && matches!(result, ResultMsg::Executed { .. })
                    && let Err(failure) = work.after().await
                {
                    return Ok(failure);
                }
                Ok(result)
            }
            .await;
            (work, Completion::Submitted(reply, result))
        }));
    }

    fn annotate(
        &mut self,
        reply: Destination,
        changes: Vec<OverlayShape>,
        receipt: Option<ResultMsg>,
    ) {
        if !changes.iter().all(canvas::valid) {
            self.respond(
                reply,
                Err(ControlError::InvalidRequest("Invalid canvas shape".into())),
            );
            return;
        }
        let mut scene = self.scene();
        scene.revision += 1;
        if changes.is_empty() {
            scene.shapes.clear();
        }
        scene.shapes.extend(changes);
        let mut work = self.work();
        self.job = Some(Box::pin(async move {
            let result = async {
                if !scene.shapes.is_empty() {
                    scene.bounds = work.before().await?.bounds;
                }
                work.wait(work.overlay.present(scene.clone())).await?;
                Ok(scene.shapes)
            }
            .await;
            (work, Completion::Annotated(reply, result, receipt))
        }));
    }
}
