//! Both native windows and the in-memory preview use premultiplied RGBA.

use cosmic_text::{
    Align, Attrs, Buffer, Color, Ellipsize, EllipsizeHeightLimit, FontSystem, Metrics, Shaping,
    SwashCache, Weight, Wrap,
};
use tiny_skia::{FillRule, LineCap, LineJoin, Paint, Path, PathBuilder, Pixmap, Stroke, Transform};

use super::*;
use crate::ui_copy::*;

const INK: Color = Color::rgb(244, 241, 234);
const MUTED: Color = Color::rgb(156, 160, 168);
const ACCENT: Color = Color::rgb(217, 78, 40);
const DARK: Color = Color::rgba(20, 21, 24, 248);
const RIM: Color = Color::rgba(47, 50, 56, 220);
const WHITE: Color = Color::rgb(255, 255, 255);

pub struct RenderedScene {
    pub canvas: Pixmap,
    pub pill: Pixmap,
    pub layout: PillLayout,
}

#[derive(Clone, Copy, PartialEq)]
enum TextMode {
    Label,
    Editing,
    Reply,
}
pub(super) struct Renderer {
    fonts: FontSystem,
    cache: SwashCache,
    #[cfg(target_os = "macos")]
    pub(super) selection: super::native::editor::Selection,
    #[cfg(target_os = "macos")]
    scroll_x: i32,
}

fn paint(color: Color) -> Paint<'static> {
    let mut paint = Paint::default();
    paint.set_color_rgba8(color.r(), color.g(), color.b(), color.a());
    paint
}

fn stroke(pixels: &mut Pixmap, path: &Path, color: Color, width: f32) {
    let stroke = Stroke {
        width,
        line_cap: LineCap::Round,
        line_join: LineJoin::Round,
        ..Default::default()
    };
    pixels.stroke_path(path, &paint(color), &stroke, Transform::identity(), None);
}

fn outline(canvas: &mut Pixmap, path: &Path) {
    stroke(canvas, path, Color::rgba(17, 18, 20, 210), 5.0);
    stroke(canvas, path, ACCENT, 2.5);
}

fn fill(pixels: &mut Pixmap, path: &Path, color: Color) {
    pixels.fill_path(
        path,
        &paint(color),
        FillRule::Winding,
        Transform::identity(),
        None,
    );
}

fn rounded(b: Rect, radius: f32) -> Option<Path> {
    let (x, y, w, h) = (b.x as f32, b.y as f32, b.width as f32, b.height as f32);
    if w <= 0.0 || h <= 0.0 {
        return None;
    }
    let r = radius.min(w.min(h) * 0.5);
    let mut p = PathBuilder::new();
    p.move_to(x + r, y);
    p.line_to(x + w - r, y);
    p.quad_to(x + w, y, x + w, y + r);
    p.line_to(x + w, y + h - r);
    p.quad_to(x + w, y + h, x + w - r, y + h);
    p.line_to(x + r, y + h);
    p.quad_to(x, y + h, x, y + h - r);
    p.line_to(x, y + r);
    p.quad_to(x, y, x + r, y);
    p.close();
    p.finish()
}

fn inset(b: Rect, dx: u32, dy: u32) -> Rect {
    Rect {
        x: b.x.saturating_add_unsigned(dx),
        y: b.y.saturating_add_unsigned(dy),
        width: b.width.saturating_sub(2 * dx),
        height: b.height.saturating_sub(2 * dy),
    }
}

fn raster(bounds: Rect) -> Result<Pixmap, OverlayError> {
    Pixmap::new(bounds.width, bounds.height)
        .ok_or_else(|| OverlayError::Backend(format!("pixmap {bounds:?}")))
}

fn arrow(a: (f32, f32), b: (f32, f32)) -> Option<Path> {
    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
    let len = dx.hypot(dy);
    if len < 1.0 {
        return PathBuilder::from_circle(a.0, a.1, 2.0);
    }
    let (ux, uy) = (dx / len, dy / len);
    let head = (0.42 * len).min(18.0);
    let mut p = PathBuilder::new();
    p.move_to(a.0, a.1);
    p.line_to(b.0, b.1);
    for side in [-0.55, 0.55] {
        p.move_to(b.0, b.1);
        p.line_to(b.0 - head * (ux + side * uy), b.1 - head * (uy - side * ux));
    }
    p.finish()
}

impl Renderer {
    pub(super) fn new() -> Self {
        Self {
            fonts: FontSystem::new(),
            cache: SwashCache::new(),
            #[cfg(target_os = "macos")]
            selection: Default::default(),
            #[cfg(target_os = "macos")]
            scroll_x: 0,
        }
    }

    /// Source-over compositing into the premultiplied tiny-skia byte buffer.
    fn text(
        &mut self,
        pixels: &mut Pixmap,
        b: Rect,
        text: &str,
        color: Color,
        style: (f32, Weight, Align),
        mode: TextMode,
    ) -> i32 {
        if b.width == 0 || b.height == 0 || text.is_empty() {
            return 0;
        }
        let (size, weight, align) = style;
        let reply = mode == TextMode::Reply;
        let mut buffer = Buffer::new_empty(Metrics::new(
            size,
            if reply { 18. } else { b.height as f32 },
        ));
        let editing = mode == TextMode::Editing;
        let scrolling = cfg!(target_os = "macos") && editing;
        buffer.set_size(
            (!scrolling).then_some(b.width as f32),
            Some(b.height as f32),
        );
        buffer.set_wrap(if reply { Wrap::WordOrGlyph } else { Wrap::None });
        let limit = EllipsizeHeightLimit::Lines(if reply { (b.height / 18) as _ } else { 1 });
        if !scrolling {
            buffer.set_ellipsize(if editing {
                Ellipsize::Start(limit)
            } else {
                Ellipsize::End(limit)
            });
        }
        buffer.set_text(
            text.lines().next().unwrap_or_default(),
            &Attrs::new().weight(weight),
            Shaping::Advanced,
            Some(align),
        );
        buffer.shape_until_scroll(&mut self.fonts, false);
        // The bar reserves space before shaping. Center the lines that actually
        // wrapped, including short answers that use only one of several rows.
        let vertical_offset = if reply {
            let used = buffer
                .layout_runs()
                .last()
                .map_or(0., |r| r.line_top + r.line_height);
            ((b.height as f32 - used).max(0.) / 2.).round() as i32
        } else {
            0
        };
        let width = buffer
            .layout_runs()
            .next()
            .map_or(0, |r| r.line_w.ceil() as i32);
        #[cfg(target_os = "macos")]
        let (width, offset) = if editing && let Some(run) = buffer.layout_runs().next() {
            use cosmic_text::Cursor;
            let anchor = self.selection.anchor;
            let caret = self.selection.caret;
            let cursor = run
                .cursor_position(&Cursor::new(0, caret))
                .unwrap_or(run.line_w)
                .round() as i32;
            let visible = (b.width as i32 - 2).max(0);
            self.scroll_x = self
                .scroll_x
                .min((width - visible).max(0))
                .clamp((cursor - visible).max(0), cursor.max(0));
            if anchor != caret {
                for (left, span) in run.highlight(
                    Cursor::new(0, anchor.min(caret)),
                    Cursor::new(0, anchor.max(caret)),
                ) {
                    let start = (left - self.scroll_x as f32).max(0.);
                    let end = (left + span - self.scroll_x as f32).min(b.width as f32);
                    if let Some(rect) = tiny_skia::Rect::from_xywh(
                        b.x as f32 + start,
                        b.y as f32 + 8.,
                        end - start,
                        20.,
                    ) {
                        pixels.fill_rect(
                            rect,
                            &paint(Color::rgb(48, 88, 148)),
                            Transform::identity(),
                            None,
                        );
                    }
                }
            }
            (cursor - self.scroll_x, self.scroll_x)
        } else {
            (width, 0)
        };
        #[cfg(not(target_os = "macos"))]
        let offset = 0;
        let (pw, ph) = (pixels.width() as i32, pixels.height() as i32);
        let dst = pixels.data_mut();
        buffer.draw(&mut self.fonts, &mut self.cache, color, |x, y, w, h, c| {
            let y = y + vertical_offset;
            for py in y..y + h as i32 {
                for px in x - offset..x - offset + w as i32 {
                    let (dx, dy) = (b.x + px, b.y + py);
                    if px < 0
                        || py < 0
                        || px >= b.width as i32
                        || py >= b.height as i32
                        || !(0..pw).contains(&dx)
                        || !(0..ph).contains(&dy)
                    {
                        continue;
                    }
                    let i = 4 * (dy as usize * pw as usize + dx as usize);
                    let alpha = u32::from(c.a());
                    for (d, s) in dst[i..i + 4].iter_mut().zip([c.r(), c.g(), c.b(), 255]) {
                        *d = ((u32::from(s) * alpha + u32::from(*d) * (255 - alpha) + 127) / 255)
                            as u8;
                    }
                }
            }
        });
        width
    }

    pub(super) fn render(
        &mut self,
        scene: &Scene,
        workspace: Rect,
        command: &str,
    ) -> Result<RenderedScene, OverlayError> {
        let mut canvas = raster(workspace)?;
        let pos = |p: NormPoint| -> Result<_, OverlayError> {
            let (x, y) = p
                .to_pixel(scene.bounds)
                .map_err(|e| OverlayError::Backend(e.to_string()))?;
            Ok((
                (i64::from(x) - i64::from(workspace.x)) as f32 + 0.5,
                (i64::from(y) - i64::from(workspace.y)) as f32 + 0.5,
            ))
        };
        for shape in &scene.shapes {
            let path = match shape {
                OverlayShape::Circle { center, radius_px } => {
                    let (x, y) = pos(*center)?;
                    if !radius_px.is_finite() || *radius_px <= 0.0 {
                        return Err(OverlayError::Backend(format!("radius_px {radius_px}")));
                    }
                    PathBuilder::from_circle(x, y, *radius_px as f32)
                }
                OverlayShape::Box { bounds } => rounded(
                    Rect {
                        x: bounds.x.saturating_sub(workspace.x),
                        y: bounds.y.saturating_sub(workspace.y),
                        ..*bounds
                    },
                    6.0,
                ),
                OverlayShape::Arrow { from, to } => arrow(pos(*from)?, pos(*to)?),
                OverlayShape::Label { at, text } => {
                    let (x, y) = pos(*at)?;
                    let width =
                        (text.chars().count().min(40) as u32 * 10 + 24).min(workspace.width);
                    let b = Rect {
                        x: (x as i32).min((workspace.width - width) as i32),
                        y: (y as i32).min(workspace.height.saturating_sub(32) as i32),
                        width,
                        height: 32,
                    };
                    if let Some(bg) = rounded(b, 8.0) {
                        fill(&mut canvas, &bg, DARK);
                        outline(&mut canvas, &bg);
                        self.text(
                            &mut canvas,
                            inset(b, 8, 0),
                            text,
                            INK,
                            (14.0, Weight::SEMIBOLD, Align::Center),
                            TextMode::Label,
                        );
                    }
                    continue;
                }
            }
            .ok_or_else(|| OverlayError::Backend("annotation path".into()))?;
            outline(&mut canvas, &path);
        }
        let layout = PillLayout::new(scene, workspace);
        let pill = self.pill(&scene.pill, &layout, command)?;
        Ok(RenderedScene {
            canvas,
            pill,
            layout,
        })
    }

    pub(super) fn pill(
        &mut self,
        state: &PillState,
        layout: &PillLayout,
        command: &str,
    ) -> Result<Pixmap, OverlayError> {
        let mut p = raster(layout.bounds)?;
        let b = Rect {
            x: 0,
            y: 0,
            ..layout.bounds
        };
        if let Some(bg) = rounded(inset(b, 1, 1), 23.0) {
            fill(&mut p, &bg, DARK);
            stroke(&mut p, &bg, RIM, 1.25);
        }
        let orb = match state {
            PillState::Running => Color::rgb(34, 197, 94),
            PillState::Listening | PillState::Editing => ACCENT,
            PillState::Reviewing(_) | PillState::Paused => Color::rgb(229, 154, 43),
            PillState::Ready => Color::rgb(214, 211, 203),
            PillState::Terminated => Color::rgb(113, 117, 126),
        };
        let (cx, cy) = (24.0, layout.orb.y as f32 + 18.0);
        for (radius, color) in [
            (11.0, Color::rgba(orb.r(), orb.g(), orb.b(), 45)),
            (6.0, orb),
        ] {
            fill(
                &mut p,
                &PathBuilder::from_circle(cx, cy, radius).unwrap(),
                color,
            );
        }
        let status = layout.status;
        if let PillState::Reviewing(prompt) = state {
            let row = Rect {
                y: 14,
                height: 22,
                ..status
            };
            let timer = state.countdown(Instant::now()).unwrap();
            self.text(
                &mut p,
                Rect {
                    width: row.width.min(134),
                    ..row
                },
                state.status(),
                INK,
                (14.0, Weight::BOLD, Align::Left),
                TextMode::Label,
            );
            self.text(
                &mut p,
                Rect {
                    x: row.x + 134,
                    width: row.width.saturating_sub(134),
                    ..row
                },
                &timer,
                orb,
                (13.0, Weight::MEDIUM, Align::Left),
                TextMode::Label,
            );
            self.text(
                &mut p,
                Rect { y: 39, ..row },
                &prompt.summary,
                MUTED,
                (14.0, Weight::NORMAL, Align::Left),
                TextMode::Label,
            );
        } else {
            self.text(
                &mut p,
                status,
                match state {
                    #[cfg(target_os = "macos")]
                    PillState::Editing if layout.settings.is_some() => "Editing",
                    #[cfg(target_os = "macos")]
                    PillState::Paused if layout.settings.is_some() => {
                        match layout.feedback.as_ref().map(|f| f.stage) {
                            Some(crate::settings::feedback::Stage::Question) => "Question",
                            Some(crate::settings::feedback::Stage::Waiting) => "Waiting",
                            _ => "Paused",
                        }
                    }
                    _ => state.status(),
                },
                INK,
                (14.0, Weight::SEMIBOLD, Align::Left),
                TextMode::Label,
            );
        }
        if let Some(input) = layout.editor
            && let Some(bg) = rounded(input, 12.0)
        {
            let editing = *state == PillState::Editing;
            fill(&mut p, &bg, Color::rgb(30, 32, 37));
            if editing {
                stroke(&mut p, &bg, ACCENT, 1.5);
            }
            #[cfg(target_os = "macos")]
            let hint = match layout.feedback.as_ref().map(|f| f.stage) {
                Some(crate::settings::feedback::Stage::Question) => {
                    Some("Click to answer. Never enter secrets.".to_owned())
                }
                Some(crate::settings::feedback::Stage::Waiting) => {
                    Some("Press Play when ready to share the screen".to_owned())
                }
                _ => crate::settings::hint(),
            };
            #[cfg(not(target_os = "macos"))]
            let hint: Option<String> = None;
            let (text, color) = if command.is_empty()
                && !editing
                && let Some(ref label) = hint
            {
                (label.as_str(), INK)
            } else if command.is_empty() && !editing && input.width < 228 {
                (STATUS_EDITING, MUTED)
            } else if command.is_empty() && !editing {
                (PLACEHOLDER_INPUT, MUTED)
            } else {
                (command, INK)
            };
            let area = inset(input, 11, 0);
            let width = self.text(
                &mut p,
                area,
                text,
                color,
                (13.0, Weight::NORMAL, Align::Left),
                if editing {
                    TextMode::Editing
                } else {
                    TextMode::Label
                },
            );
            if editing && area.width > 0 {
                let x = area.x + width.min(area.width as i32);
                if let Some(cursor) =
                    tiny_skia::Rect::from_xywh(x as f32, area.y as f32 + 8.0, 1.5, 20.0)
                {
                    p.fill_rect(cursor, &paint(ACCENT), Transform::identity(), None);
                }
            }
        }
        #[cfg(target_os = "macos")]
        if let Some(r) = layout.history {
            let x = r.x as f32 + 18.;
            let y = r.y as f32 + 18.;
            if let Some(path) = rounded(r, 12.) {
                fill(&mut p, &path, Color::rgb(44, 47, 54));
            }
            stroke(
                &mut p,
                &PathBuilder::from_circle(x, y, 9.).unwrap(),
                INK,
                1.6,
            );
            let mut hand = PathBuilder::new();
            hand.move_to(x, y - 6.);
            hand.line_to(x, y);
            hand.line_to(x + 4., y + 3.);
            stroke(&mut p, &hand.finish().unwrap(), INK, 1.8);
        }
        #[cfg(target_os = "macos")]
        if let Some(r) = layout.settings {
            let x = r.x as f32 + 18.;
            let y = r.y as f32 + 18.;
            let bg = Color::rgb(44, 47, 54);
            if let Some(path) = rounded(r, 12.) {
                fill(&mut p, &path, bg);
            }
            let mut teeth = PathBuilder::new();
            for i in 0..8 {
                for (angle, radius) in [(-0.5, 8.), (-0.24, 10.), (0.24, 10.), (0.5, 8.)] {
                    let a = (i as f32 + angle) * std::f32::consts::FRAC_PI_4;
                    let (u, v) = (x + radius * a.cos(), y + radius * a.sin());
                    if i == 0 && angle == -0.5 {
                        teeth.move_to(u, v);
                    } else {
                        teeth.line_to(u, v);
                    }
                }
            }
            teeth.close();
            stroke(&mut p, &teeth.finish().unwrap(), INK, 1.6);
            stroke(
                &mut p,
                &PathBuilder::from_circle(x, y, 3.3).unwrap(),
                INK,
                1.6,
            );
        }
        #[cfg(target_os = "macos")]
        if let Some(info) = &layout.feedback {
            use crate::settings::feedback::Stage;
            let (label, color) = match info.stage {
                Stage::Question => ("Prompt", Color::rgb(110, 208, 245)),
                Stage::Waiting => ("Manual", Color::rgb(255, 190, 90)),
                Stage::Completed => ("Done", Color::rgb(122, 218, 164)),
                Stage::Failed => ("Failed", Color::rgb(255, 127, 112)),
                Stage::Working => ("Working", Color::rgb(110, 208, 245)),
                Stage::Reply => ("Reply", Color::rgb(122, 218, 164)),
                Stage::Error => ("Error", Color::rgb(255, 127, 112)),
                Stage::Paused => ("Paused", Color::rgb(255, 190, 90)),
            };
            let reply = info.stage.multiline();
            let height = info.height(b.width);
            // Share a center line between the editor's lower edge and the
            // bottom of the panel for the label, message and elapsed time.
            let top = layout
                .editor
                .map_or((b.height - height) as i32, |r| r.y + r.height as i32);
            let center = (top + b.height as i32) / 2;
            let row = Rect {
                x: 20,
                y: center - 9,
                width: 66,
                height: 18,
            };
            self.text(
                &mut p,
                row,
                label,
                color,
                (12., Weight::BOLD, Align::Left),
                TextMode::Label,
            );
            let elapsed = if info.stage == Stage::Working {
                self.text(
                    &mut p,
                    Rect {
                        x: b.width as i32 - 76,
                        width: 54,
                        ..row
                    },
                    &format!("{}s", info.since.elapsed().as_secs()),
                    MUTED,
                    (12., Weight::MEDIUM, Align::Right),
                    TextMode::Label,
                );
                58
            } else {
                0
            };
            let message_height = if reply { height - 10 } else { 18 };
            self.text(
                &mut p,
                Rect {
                    x: 90,
                    y: center - message_height as i32 / 2,
                    width: b.width.saturating_sub(108 + elapsed),
                    height: message_height,
                },
                &info.text,
                INK,
                (13., Weight::NORMAL, Align::Left),
                if reply {
                    TextMode::Reply
                } else {
                    TextMode::Label
                },
            );
        }
        #[cfg(target_os = "macos")]
        if let Some(r) = layout
            .stop
            .or(layout.pause)
            .or(layout.resume)
            .or(layout.submit)
            && let Some(bg) = rounded(r, 12.)
        {
            let x = r.x as f32;
            let y = r.y as f32;
            if layout.pause.is_some() {
                fill(&mut p, &bg, Color::rgb(175, 91, 22));
                for left in [11, 20] {
                    if let Some(path) = rounded(
                        Rect {
                            x: r.x + left,
                            y: r.y + 10,
                            width: 5,
                            height: 16,
                        },
                        1.5,
                    ) {
                        fill(&mut p, &path, WHITE);
                    }
                }
            } else if layout.resume == Some(r) || layout.submit == Some(r) {
                let enabled = layout.resume.is_some()
                    || (*state == PillState::Editing && !command.trim().is_empty());
                let (background, icon) = if enabled {
                    (Color::rgb(24, 136, 87), WHITE)
                } else {
                    (Color::rgb(39, 42, 48), Color::rgb(112, 116, 124))
                };
                fill(&mut p, &bg, background);
                let mut play = PathBuilder::new();
                play.move_to(x + 13., y + 9.);
                play.line_to(x + 27., y + 18.);
                play.line_to(x + 13., y + 27.);
                play.close();
                fill(&mut p, &play.finish().unwrap(), icon);
            } else {
                fill(&mut p, &bg, Color::rgb(200, 30, 30));
                if let Some(square) = rounded(inset(r, 11, 11), 2.5) {
                    fill(&mut p, &square, WHITE);
                }
            }
        }
        for (rect, label, background, foreground) in [
            #[cfg(not(target_os = "macos"))]
            (layout.stop, BTN_STOP, Color::rgb(200, 30, 30), WHITE),
            #[cfg(not(target_os = "macos"))]
            (layout.resume, BTN_RESUME, ACCENT, WHITE),
            (layout.confirm, BTN_CONFIRM, INK, Color::rgb(20, 21, 24)),
            (layout.cancel, BTN_CANCEL, Color::rgb(39, 42, 48), INK),
        ] {
            if let Some(rect) = rect
                && let Some(bg) = rounded(rect, 12.0)
            {
                fill(&mut p, &bg, background);
                self.text(
                    &mut p,
                    rect,
                    label,
                    foreground,
                    (14.0, Weight::BOLD, Align::Center),
                    TextMode::Label,
                );
            }
        }
        Ok(p)
    }
}
