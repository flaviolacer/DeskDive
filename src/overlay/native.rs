//! Single owner for native windows. Present/hide/restore acknowledgements are
//! sent only after the platform call completes, including server round trips.

use std::{sync::mpsc, thread, time::Duration};
use tiny_skia::Pixmap;
use tokio::sync::{broadcast, oneshot};

use super::{render::Renderer, *};

#[cfg(target_os = "macos")]
pub(super) mod editor;
#[cfg(target_os = "macos")]
mod lease;
#[cfg(test)]
mod tests;
#[cfg(target_os = "macos")]
use editor::{Edit, Editor};

type ResultOf<T> = Result<T, OverlayError>;

pub(super) trait Surfaces {
    fn capture_excluded(&self) -> ResultOf<bool> {
        Ok(false)
    }
    fn workspace(&self) -> ResultOf<Rect>;
    fn draw(
        &mut self,
        canvas: Option<&Pixmap>,
        pill: &Pixmap,
        workspace: Rect,
        pill_bounds: Rect,
    ) -> ResultOf<()>;
    fn set_visible(&mut self, visible: bool) -> ResultOf<()>;
    fn set_editing(&mut self, editing: bool) -> ResultOf<()>;
    #[cfg(target_os = "macos")]
    fn read_clipboard(&mut self) -> Option<String> {
        None
    }
    #[cfg(target_os = "macos")]
    fn write_clipboard(&mut self, _text: &str) -> bool {
        false
    }
    fn poll(&mut self) -> ResultOf<Vec<UiInput>>;
}

#[cfg(target_os = "macos")]
#[derive(Default)]
struct Recall {
    depth: usize,
    draft: String,
}
#[cfg(target_os = "macos")]
impl Recall {
    fn navigate(&mut self, up: bool, text: &mut String, get: impl Fn(usize) -> Option<String>) {
        if up {
            if let Some(item) = get(self.depth) {
                if self.depth == 0 {
                    self.draft = std::mem::take(text);
                }
                self.depth += 1;
                *text = item;
            }
        } else if self.depth > 0 {
            self.depth -= 1;
            *text = self
                .depth
                .checked_sub(1)
                .and_then(get)
                .unwrap_or_else(|| std::mem::take(&mut self.draft));
        }
    }
}
pub(super) enum UiInput {
    Click(i32, i32),
    Text(String),
    #[cfg(target_os = "macos")]
    Recall(bool),
    #[cfg(target_os = "macos")]
    Edit(Edit),
    #[cfg(target_os = "macos")]
    Reuse(String),
    Backspace,
    Enter,
    Escape,
    FocusLost,
    Redraw,
}

#[derive(Clone)]
pub(super) struct Events(broadcast::Sender<Result<OverlayEvent, String>>);

impl Default for Events {
    fn default() -> Self {
        Self(broadcast::channel(64).0)
    }
}

impl Events {
    pub(super) fn send(&self, event: OverlayEvent) {
        let _ = self.0.send(Ok(event));
    }

    pub(super) fn stream(&self) -> BoxStream<'static, ResultOf<OverlayEvent>> {
        Box::pin(futures::stream::unfold(
            self.0.subscribe(),
            |mut rx| async move {
                let item = match rx.recv().await {
                    Ok(value) => value.map_err(OverlayError::Backend),
                    Err(broadcast::error::RecvError::Closed) => return None,
                    Err(error) => Err(OverlayError::Backend(error.to_string())),
                };
                Some((item, rx))
            },
        ))
    }
}

fn interrupts(event: &OverlayEvent) -> bool {
    match event {
        OverlayEvent::StopClicked => true,
        #[cfg(target_os = "macos")]
        OverlayEvent::PauseClicked => true,
        _ => false,
    }
}

enum Command {
    Present(Scene),
    Hide,
    Restore,
}

type Request = (Command, oneshot::Sender<ResultOf<()>>);

pub struct NativeOverlay {
    requests: Option<mpsc::Sender<Request>>,
    events: Events,
    worker: Option<thread::JoinHandle<()>>,
}

fn closed() -> OverlayError {
    OverlayError::Unavailable("overlay thread".into())
}

impl NativeOverlay {
    pub fn new() -> ResultOf<Self> {
        #[cfg(target_os = "linux")]
        let create = x11::Windows::new;
        #[cfg(target_os = "windows")]
        let create = win32::Windows::new;
        #[cfg(target_os = "macos")]
        let create = macos::Panels::new;
        Self::start(create)
    }

    fn start<S: Surfaces + 'static>(create: fn() -> ResultOf<S>) -> ResultOf<Self> {
        let (ready, started) = mpsc::sync_channel(1);
        let (tx, rx) = mpsc::channel::<Request>();
        let events = Events::default();
        let sink = events.clone();
        let worker = thread::Builder::new()
            .name("deskdive-overlay".into())
            .spawn(move || {
                #[cfg(target_os = "macos")]
                let lease = match lease::Lease::current() {
                    Ok(l) => l,
                    Err(e) => {
                        let _ = ready.send(Err(e));
                        return;
                    }
                };
                let windows = match create() {
                    Ok(w) => w,
                    Err(e) => {
                        let _ = ready.send(Err(e));
                        return;
                    }
                };
                let mut hud = Hud::new(windows, sink.clone());
                #[cfg(target_os = "macos")]
                {
                    hud.lease = lease;
                }
                if ready.send(Ok(())).is_err() {
                    return;
                }
                loop {
                    let request = rx.recv_timeout(Duration::from_millis(8));
                    if matches!(request, Err(mpsc::RecvTimeoutError::Disconnected)) {
                        break;
                    }
                    // Resolve pending clicks against the scene the person saw,
                    // before swapping review IDs or hiding the surfaces.
                    if let Err(e) = hud.poll() {
                        let _ = sink.0.send(Err(e.to_string()));
                        break;
                    }
                    if let Ok((command, done)) = request {
                        let _ = done.send(hud.request(command));
                    }
                }
                let _ = hud.windows.set_editing(false);
            })
            .map_err(|e| OverlayError::Unavailable(e.to_string()))?;
        started.recv().map_err(|_| closed())??;
        Ok(Self {
            requests: Some(tx),
            events,
            worker: Some(worker),
        })
    }

    fn request(&self, command: Command) -> BoxFuture<'_, ResultOf<()>> {
        Box::pin(async move {
            let (done, ack) = oneshot::channel();
            self.requests
                .as_ref()
                .ok_or_else(closed)?
                .send((command, done))
                .map_err(|_| closed())?;
            ack.await.map_err(|_| closed())?
        })
    }
}

impl Drop for NativeOverlay {
    fn drop(&mut self) {
        self.requests.take();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl Overlay for NativeOverlay {
    fn present(&self, scene: Scene) -> BoxFuture<'_, ResultOf<()>> {
        self.request(Command::Present(scene))
    }
    fn events(&self) -> BoxStream<'static, ResultOf<OverlayEvent>> {
        self.events.stream()
    }
    fn hide_for_capture(&self) -> BoxFuture<'_, ResultOf<()>> {
        self.request(Command::Hide)
    }
    fn restore_after_capture(&self) -> BoxFuture<'_, ResultOf<()>> {
        self.request(Command::Restore)
    }
}

struct Hud<S> {
    #[cfg(target_os = "macos")]
    lease: Option<lease::Lease>,
    windows: S,
    events: Events,
    renderer: Renderer,
    scene: Option<Scene>,
    workspace: Rect,
    layout: Option<PillLayout>,
    hidden: usize,
    editing: bool,
    #[cfg(target_os = "macos")]
    recall: Recall,
    #[cfg(target_os = "macos")]
    editor: Editor,
    command: String,
    countdown: Option<String>,
    answered: Option<u64>,
}

impl<S: Surfaces> Hud<S> {
    fn new(windows: S, events: Events) -> Self {
        Self {
            windows,
            events,
            #[cfg(target_os = "macos")]
            lease: None,
            renderer: Renderer::new(),
            scene: None,
            workspace: Rect {
                x: 0,
                y: 0,
                width: 0,
                height: 0,
            },
            layout: None,
            hidden: 0,
            editing: false,
            #[cfg(target_os = "macos")]
            recall: Recall::default(),
            #[cfg(target_os = "macos")]
            editor: Editor::default(),
            command: String::new(),
            countdown: None,
            answered: None,
        }
    }

    fn owns_bar(&self) -> bool {
        #[cfg(target_os = "macos")]
        if let Some(l) = &self.lease {
            return l.owned();
        }
        true
    }

    fn request(&mut self, command: Command) -> ResultOf<()> {
        match command {
            Command::Present(scene) => self.present(scene),
            Command::Hide => {
                // Native exclusion keeps the HUD interactive during capture.
                if self.windows.capture_excluded()? {
                    return Ok(());
                }
                if self.hidden == 0 && self.scene.is_some() && self.owns_bar() {
                    if self.editing {
                        self.windows.set_editing(false)?;
                    }
                    self.windows.set_visible(false)?;
                }
                self.hidden += 1;
                Ok(())
            }
            Command::Restore => {
                if self.hidden == 1 && self.scene.is_some() && self.owns_bar() {
                    self.windows.set_visible(true)?;
                    if self.editing {
                        self.windows.set_editing(true)?;
                    }
                }
                self.hidden = self.hidden.saturating_sub(1);
                Ok(())
            }
        }
    }

    fn present(&mut self, scene: Scene) -> ResultOf<()> {
        let workspace = self.windows.workspace()?;
        let editing = scene.pill == PillState::Editing;
        if !editing {
            #[cfg(target_os = "macos")]
            {
                self.recall = Recall::default();
            }
            self.command.clear();
        }
        #[cfg(target_os = "macos")]
        {
            if !editing || !self.editing {
                self.editor.reset(&self.command);
            }
            self.renderer.selection = self.editor.selection;
        }
        let layout = if workspace == self.workspace
            && self
                .scene
                .as_ref()
                .is_some_and(|old| old.bounds == scene.bounds && old.shapes == scene.shapes)
        {
            let layout = PillLayout::new(&scene, workspace);
            let pill = self.renderer.pill(&scene.pill, &layout, &self.command)?;
            self.windows.draw(None, &pill, workspace, layout.bounds)?;
            layout
        } else {
            let frame = self.renderer.render(&scene, workspace, &self.command)?;
            self.windows.draw(
                Some(&frame.canvas),
                &frame.pill,
                workspace,
                frame.layout.bounds,
            )?;
            frame.layout
        };
        let initial = self.scene.is_none();
        #[cfg(target_os = "macos")]
        let initial = initial && self.lease.is_none();
        #[cfg(target_os = "macos")]
        if let Some(l) = &mut self.lease {
            l.update(
                !matches!(scene.pill, PillState::Ready | PillState::Terminated)
                    || !scene.shapes.is_empty(),
                true,
                |v| {
                    if self.hidden == 0 {
                        self.windows.set_visible(v)
                    } else {
                        Ok(())
                    }
                },
            )?;
        }
        if self.hidden == 0 && self.owns_bar() {
            if initial {
                self.windows.set_visible(true)?;
            }
            if editing != self.editing {
                // Only the controller's Editing scene acknowledges that automation
                // has paused. BeginEdit itself never takes keyboard focus.
                self.windows.set_editing(editing)?;
            }
        }
        if !matches!(scene.pill, PillState::Reviewing(_)) {
            self.answered = None;
        }
        self.countdown = scene.pill.countdown(Instant::now());
        self.editing = editing;
        self.workspace = workspace;
        self.layout = Some(layout);
        self.scene = Some(scene);
        Ok(())
    }

    fn finish_edit(&mut self) -> ResultOf<String> {
        if self.editing {
            if self.hidden == 0 {
                self.windows.set_editing(false)?;
            }
            self.editing = false;
        }
        #[cfg(target_os = "macos")]
        {
            self.editor.reset("");
            self.recall = Recall::default();
        }
        Ok(std::mem::take(&mut self.command))
    }

    fn emit(&mut self, event: OverlayEvent) -> ResultOf<()> {
        match event {
            OverlayEvent::ConfirmClicked(id) | OverlayEvent::CancelClicked(id) => {
                if self.answered == Some(id) {
                    return Ok(());
                }
                self.answered = Some(id);
            }
            OverlayEvent::StopClicked => {
                // A disappearing focus target must never swallow Stop.
                let result = self.finish_edit();
                self.events.send(event);
                return result.map(drop);
            }
            OverlayEvent::BeginEdit if self.editing => return Ok(()),
            _ => {}
        }
        self.events.send(event);
        Ok(())
    }

    fn poll(&mut self) -> ResultOf<()> {
        let inputs = self.windows.poll()?;
        let Some(scene) = &self.scene else {
            return Ok(());
        };
        #[cfg(target_os = "macos")]
        if let Some(l) = &mut self.lease {
            if self.hidden == 0
                && inputs.is_empty()
                && !crate::settings::open()
                && scene.pill == PillState::Ready
                && scene.shapes.is_empty()
            {
                l.update(false, false, |v| self.windows.set_visible(v))?;
            }
            if !l.owned() {
                return Ok(());
            }
        }
        let state = scene.pill.clone();
        let now = Instant::now();
        let countdown = state.countdown(now);
        #[cfg(target_os = "macos")]
        let countdown = countdown.or_else(|| {
            self.layout
                .as_ref()?
                .feedback
                .as_ref()
                .filter(|info| info.stage == crate::settings::feedback::Stage::Working)
                .map(|info| info.since.elapsed().as_secs().to_string())
        });
        let mut repaint = self.countdown != countdown;
        if let PillState::Reviewing(prompt) = &state
            && !prompt.auto_approve
            && now >= prompt.deadline
        {
            self.emit(OverlayEvent::CancelClicked(prompt.review_id))?;
        }
        for input in inputs {
            #[cfg(target_os = "macos")]
            let input = match input {
                UiInput::Click(x, y)
                    if self
                        .layout
                        .as_ref()
                        .and_then(|l| l.submit)
                        .is_some_and(|r| r.contains(x, y)) =>
                {
                    UiInput::Enter
                }
                other => other,
            };
            match input {
                UiInput::Redraw => {
                    let scene = self.scene.clone().unwrap();
                    // A submit can synchronously resign focus before the owner
                    // has replaced the Editing scene. Do not reopen that editor.
                    if self.editing == (scene.pill == PillState::Editing) {
                        self.present(scene)?;
                    }
                }
                UiInput::Click(x, y) => {
                    if let Some(event) = self
                        .layout
                        .as_ref()
                        .and_then(|layout| layout.hit_test(&state, x, y, Instant::now()))
                        && (self.hidden == 0 || interrupts(&event))
                    {
                        self.emit(event)?;
                    }
                }
                _ if self.hidden != 0 => {}
                #[cfg(target_os = "macos")]
                UiInput::Reuse(text) => {
                    self.command = text;
                    self.emit(OverlayEvent::BeginEdit)?;
                }
                #[cfg(target_os = "macos")]
                UiInput::Recall(up) if self.editing => {
                    self.recall
                        .navigate(up, &mut self.command, crate::settings::history::command);
                    self.editor.reset(&self.command);
                    repaint = true;
                }
                #[cfg(target_os = "macos")]
                UiInput::Edit(edit) if self.editing => {
                    let text = &mut self.command;
                    match edit {
                        Edit::Copy | Edit::Cut => {
                            let selected = self.editor.selected(text);
                            if !selected.is_empty()
                                && self.windows.write_clipboard(selected)
                                && matches!(edit, Edit::Cut)
                            {
                                self.editor.delete(text, false);
                            }
                        }
                        Edit::Paste => {
                            if let Some(value) = self.windows.read_clipboard() {
                                self.editor.insert(text, &value);
                            }
                        }
                        Edit::SelectAll => self.editor.select_all(text),
                        Edit::Move {
                            right,
                            extend,
                            edge,
                        } => self.editor.move_caret(text, right, extend, edge),
                        Edit::Undo | Edit::Redo => {
                            self.editor.undo(text, matches!(edit, Edit::Redo))
                        }
                        Edit::Delete => self.editor.delete(text, true),
                    }
                    repaint = true;
                }
                UiInput::Text(s) if self.editing => {
                    #[cfg(target_os = "macos")]
                    self.editor.insert(&mut self.command, &s);
                    #[cfg(not(target_os = "macos"))]
                    self.command.extend(s.chars().filter(|c| !c.is_control()));
                    repaint = true;
                }
                UiInput::Backspace if self.editing => {
                    #[cfg(target_os = "macos")]
                    self.editor.delete(&mut self.command, false);
                    #[cfg(not(target_os = "macos"))]
                    self.command.pop();
                    repaint = true;
                }
                UiInput::Enter if self.editing && !self.command.trim().is_empty() => {
                    let command = self.finish_edit()?;
                    self.emit(OverlayEvent::SubmitCommand(command))?;
                    repaint = true;
                }
                UiInput::Escape | UiInput::FocusLost if self.editing => {
                    self.finish_edit()?;
                    self.emit(OverlayEvent::CancelEdit)?;
                    repaint = true;
                }
                UiInput::Escape => {
                    if let PillState::Reviewing(p) = &state {
                        self.emit(OverlayEvent::CancelClicked(p.review_id))?;
                    }
                }
                _ => {}
            }
        }
        // Process Cancel and Escape first. emit() deduplicates responses.
        if let PillState::Reviewing(prompt) = &state
            && prompt.auto_approve
            && now >= prompt.deadline
            && self.hidden == 0
        {
            self.emit(OverlayEvent::ConfirmClicked(prompt.review_id))?;
        }
        if repaint && let Some(layout) = &self.layout {
            #[cfg(target_os = "macos")]
            {
                self.renderer.selection = self.editor.selection;
            }
            let pill = self.renderer.pill(&state, layout, &self.command)?;
            self.windows
                .draw(None, &pill, self.workspace, layout.bounds)?;
            self.countdown = countdown;
        }
        Ok(())
    }
}

#[cfg(all(test, target_os = "macos"))]
#[test]
fn arrows_preserve_unsent_draft_and_stop_at_history_bounds() {
    let mut recall = Recall::default();
    let mut text = "draft".to_owned();
    for (up, expected) in [
        (false, "draft"),
        (true, "new"),
        (true, "old"),
        (true, "old"),
        (false, "new"),
        (false, "draft"),
    ] {
        recall.navigate(up, &mut text, |i| {
            ["new", "old"].get(i).map(|s| s.to_string())
        });
        assert_eq!(text, expected);
    }
}
