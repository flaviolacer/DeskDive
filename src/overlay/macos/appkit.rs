//! The application, both panels and their views stay on the main run loop.
use super::*;
use crate::desktop::macos::{
    HUD, Hud, capture_capabilities,
    objc::{Id, class, msg, sel_registerName},
};
use crate::overlay::native::editor::Edit;
use core_graphics::{
    display::{
        CGDisplayRegisterReconfigurationCallback, CGDisplayRemoveReconfigurationCallback, CGPoint,
        CGRect, CGSize,
    },
    event::KeyCode,
};
use std::{
    ffi::{CStr, c_char, c_void},
    ptr::{null, null_mut},
    sync::atomic::{AtomicBool, Ordering},
};

#[link(name = "Foundation", kind = "framework")]
unsafe extern "C" {
    static NSDefaultRunLoopMode: Id;
}
#[link(name = "AppKit", kind = "framework")]
unsafe extern "C" {
    static NSDeviceRGBColorSpace: Id;
    static NSPasteboardTypeString: Id;
}
unsafe extern "C" {
    fn dd_bar_frame(panel: Id, frame: *mut CGRect);
    fn dd_move_bar(panel: Id, pointer: CGPoint, offset: CGPoint, dropped: bool, frame: *mut CGRect);
    fn pthread_main_np() -> i32;
    fn objc_allocateClassPair(parent: Id, name: *const c_char, extra: usize) -> Id;
    fn objc_registerClassPair(class: Id);
    fn class_addMethod(
        class: Id,
        selector: Id,
        implementation: extern "C" fn(Id, Id) -> bool,
        types: *const c_char,
    ) -> bool;
}

// Called on the AppKit thread only for explicit editor shortcuts.
pub(super) fn read_clipboard() -> Option<String> {
    unsafe {
        let board = msg!(class(c"NSPasteboard"), c"generalPasteboard", Id);
        let value = msg!(board,c"stringForType:",Id,Id=>NSPasteboardTypeString);
        if value.is_null() {
            return None;
        }
        let bytes = msg!(value, c"UTF8String", *const c_char);
        if bytes.is_null() {
            return None;
        }
        Some(CStr::from_ptr(bytes).to_string_lossy().into_owned())
    }
}
pub(super) fn write_clipboard(text: &str) -> bool {
    let Ok(value) = std::ffi::CString::new(text) else {
        return false;
    };
    unsafe {
        let string =
            msg!(class(c"NSString"),c"stringWithUTF8String:",Id,*const c_char=>value.as_ptr());
        if string.is_null() {
            return false;
        }
        let board = msg!(class(c"NSPasteboard"), c"generalPasteboard", Id);
        msg!(board, c"clearContents", isize);
        msg!(board,c"setString:forType:",bool,Id=>string,Id=>NSPasteboardTypeString)
    }
}

static REDRAW: AtomicBool = AtomicBool::new(false);
unsafe extern "C" fn display_changed(_: u32, flags: u32, _: *const c_void) {
    if flags & 1 == 0 {
        REDRAW.store(true, Ordering::Release);
    }
}

pub(super) struct Application(Id);
impl Application {
    pub(super) fn launch() -> Result<Self, OverlayError> {
        unsafe {
            if pthread_main_np() == 0 {
                return Err(disconnected());
            }
            let app = msg!(class(c"NSApplication"), c"sharedApplication", Id);
            if app.is_null() {
                return Err(OverlayError::Unavailable("NSApplication".into()));
            }
            msg!(app, c"setActivationPolicy:", bool, isize => 1); // Accessory
            msg!(app, c"finishLaunching", ());
            if crate::settings::is_app() {
                unsafe extern "C" {
                    fn dd_app_menu();
                }
                dd_app_menu();
            }
            CGDisplayRegisterReconfigurationCallback(display_changed, null());
            Ok(Self(app))
        }
    }

    pub(super) fn pump(&self, mut windows: Option<&mut Windows>) {
        unsafe {
            let until = msg!(class(c"NSDate"), c"dateWithTimeIntervalSinceNow:", Id, f64 => 0.004);
            let e = msg!(self.0, c"nextEventMatchingMask:untilDate:inMode:dequeue:", Id,
                usize => usize::MAX, Id => until, Id => NSDefaultRunLoopMode, bool => true);
            if !e.is_null() && !windows.as_mut().is_some_and(|w| w.handle(e)) {
                msg!(self.0, c"sendEvent:", (), Id => e);
            }
            if let Some(w) = windows {
                if w.visible && w.editing && !msg!(w.pill.0, c"isKeyWindow", bool) {
                    w.submit_key = None;
                    w.editing = false;
                    w.events.push(UiInput::FocusLost);
                }
                if REDRAW.swap(false, Ordering::AcqRel) || crate::settings::redraw() {
                    w.events.push(UiInput::Redraw);
                }
                if !crate::settings::open()
                    && let Some(text) = crate::settings::history::take_reuse()
                {
                    w.events.push(UiInput::Reuse(text));
                }
            }
            msg!(self.0, c"updateWindows", ());
        }
    }
}

impl Drop for Application {
    fn drop(&mut self) {
        unsafe {
            CGDisplayRemoveReconfigurationCallback(display_changed, null());
        }
    }
}

// A borderless panel normally cannot become key. Permit it for the command
// panel alone. Passive mouse clicks are consumed before AppKit can focus it.
fn command_class() -> Result<Id, OverlayError> {
    extern "C" fn can_key(_: Id, _: Id) -> bool {
        true
    }
    let name = c"DeskDiveCommandPanel";
    let existing = class(name);
    if !existing.is_null() {
        return Ok(existing);
    }
    unsafe {
        let cls = objc_allocateClassPair(class(c"NSPanel"), name.as_ptr(), 0);
        let encoding = if cfg!(target_arch = "aarch64") {
            c"B@:"
        } else {
            c"c@:"
        };
        if cls.is_null()
            || !class_addMethod(
                cls,
                sel_registerName(c"canBecomeKeyWindow".as_ptr()),
                can_key,
                encoding.as_ptr(),
            )
        {
            return Err(OverlayError::Unavailable(
                "objc_allocateClassPair (NSPanel)".into(),
            ));
        }
        objc_registerClassPair(cls);
        Ok(cls)
    }
}

struct Panel(Id);

impl Panel {
    fn new(canvas: bool) -> Result<Self, OverlayError> {
        let cls = if canvas {
            class(c"NSPanel")
        } else {
            command_class()?
        };
        unsafe {
            let p = msg!(cls, c"alloc", Id);
            let p = msg!(p, c"initWithContentRect:styleMask:backing:defer:", Id,
                CGRect => rect(0., 0., 1., 1.), usize => 1 << 7, usize => 2, bool => false); // nonactivating, buffered
            if p.is_null() {
                return Err(OverlayError::Unavailable("NSPanel".into()));
            }
            msg!(p, c"setReleasedWhenClosed:", (), bool => false);
            msg!(p, c"setOpaque:", (), bool => false);
            msg!(p, c"setBackgroundColor:", (), Id => msg!(class(c"NSColor"), c"clearColor", Id));
            msg!(p, c"setHasShadow:", (), bool => false);
            msg!(p, c"setHidesOnDeactivate:", (), bool => false);
            msg!(p, c"setLevel:", (), isize => 25); // NSStatusWindowLevel
            msg!(p, c"setCollectionBehavior:", (), usize => 1 | (1 << 8)); // all Spaces, full-screen auxiliary
            msg!(p, c"setBecomesKeyOnlyIfNeeded:", (), bool => true);
            msg!(p, c"setIgnoresMouseEvents:", (), bool => canvas);
            Ok(Self(p))
        }
    }

    fn place(&self, frame: CGRect, content: Id) {
        unsafe {
            msg!(self.0, c"setFrame:display:", (), CGRect => frame, bool => false);
            msg!(self.0, c"setContentView:", (), Id => content);
            msg!(self.0, c"display", ());
        }
    }
}

impl Drop for Panel {
    fn drop(&mut self) {
        unsafe {
            msg!(self.0, c"close", ());
            msg!(self.0, c"release", ());
        }
    }
}

fn rect(x: f64, y: f64, width: f64, height: f64) -> CGRect {
    CGRect::new(&CGPoint::new(x, y), &CGSize::new(width, height))
}

// NSBitmapImageRep's default layout is premultiplied RGBA, as in tiny-skia.
// AppKit retains the image. No view borrows bytes from the renderer.
fn bitmap_image(bitmap: &Pixmap, crop: Rect, frame: CGRect) -> Result<Id, OverlayError> {
    let row = crop.width as usize * 4;
    let stride = bitmap.width() as usize * 4;
    if crop.x < 0
        || crop.y < 0
        || crop.x as u32 + crop.width > bitmap.width()
        || crop.y as u32 + crop.height > bitmap.height()
    {
        return Err(OverlayError::Backend("NSBitmapImageRep bounds".into()));
    }
    unsafe {
        let rep = msg!(class(c"NSBitmapImageRep"), c"alloc", Id);
        let rep = msg!(rep, c"initWithBitmapDataPlanes:pixelsWide:pixelsHigh:bitsPerSample:samplesPerPixel:hasAlpha:isPlanar:colorSpaceName:bytesPerRow:bitsPerPixel:", Id,
            Id => null_mut(), isize => crop.width as isize, isize => crop.height as isize,
            isize => 8, isize => 4, bool => true, bool => false, Id => NSDeviceRGBColorSpace, isize => row as isize, isize => 32);
        msg!(rep, c"autorelease", Id);
        let dst = msg!(rep, c"bitmapData", *mut u8);
        if dst.is_null() {
            return Err(OverlayError::Backend("NSBitmapImageRep".into()));
        }
        for y in 0..crop.height as usize {
            let start = (crop.y as usize + y) * stride + crop.x as usize * 4;
            std::ptr::copy_nonoverlapping(bitmap.data().as_ptr().add(start), dst.add(y * row), row);
        }
        let image =
            msg!(msg!(class(c"NSImage"), c"alloc", Id), c"initWithSize:", Id, CGSize => frame.size);
        msg!(image, c"autorelease", Id);
        msg!(image, c"addRepresentation:", (), Id => rep);
        Ok(image)
    }
}

fn new_image_view(frame: CGRect) -> Id {
    unsafe {
        let view =
            msg!(msg!(class(c"NSImageView"), c"alloc", Id), c"initWithFrame:", Id, CGRect => frame);
        msg!(view, c"autorelease", Id);
        msg!(view, c"setImageScaling:", (), usize => 1); // NSImageScaleAxesIndependently
        view
    }
}

struct Drag {
    start: CGPoint,
    offset: CGPoint,
    moved: bool,
}

pub(super) struct Windows {
    canvas: Panel,
    pill: Panel,
    bounds: CGRect,
    drag: Option<Drag>,
    submit_key: Option<u16>,
    visible: bool,
    pub(super) excluded: bool,
    editing: bool,
    pub(super) events: Vec<UiInput>,
}

impl Windows {
    pub(super) fn new() -> Result<Self, OverlayError> {
        Ok(Self {
            canvas: Panel::new(true)?,
            pill: Panel::new(false)?,
            bounds: CGRect::default(),
            drag: None,
            submit_key: None,
            visible: false,
            excluded: capture_capabilities().1,
            editing: false,
            events: vec![],
        })
    }

    pub(super) fn draw(
        &mut self,
        canvas: Option<&Pixmap>,
        pill: &Pixmap,
        workspace: Rect,
        b: Rect,
    ) -> Result<(), OverlayError> {
        let screens = screens().map_err(|e| OverlayError::Backend(e.to_string()))?;
        // Quartz starts at the top left, AppKit at the bottom left of screen 0.
        let flip = |r: CGRect| {
            rect(
                r.origin.x,
                screens[0].points.size.height - r.origin.y - r.size.height,
                r.size.width,
                r.size.height,
            )
        };
        if let Some(canvas) = canvas {
            let (mut x, mut y, mut right, mut bottom) = (0f64, 0f64, 0f64, 0f64);
            for s in &screens {
                let r = s.points;
                x = x.min(r.origin.x);
                y = y.min(r.origin.y);
                right = right.max(r.origin.x + r.size.width);
                bottom = bottom.max(r.origin.y + r.size.height);
            }
            let frame = flip(rect(x, y, right - x, bottom - y));
            unsafe {
                let content = msg!(msg!(class(c"NSView"), c"alloc", Id), c"initWithFrame:", Id, CGRect => frame);
                msg!(content, c"autorelease", Id);
                for s in &screens {
                    let mut crop = s.pixels;
                    crop.x -= workspace.x;
                    crop.y -= workspace.y;
                    let mut local = flip(s.points);
                    local.origin.x -= frame.origin.x;
                    local.origin.y -= frame.origin.y;
                    let image = bitmap_image(canvas, crop, local)?;
                    let view = new_image_view(local);
                    msg!(view, c"setImage:", (), Id => image);
                    msg!(content, c"addSubview:", (), Id => view);
                }
                self.canvas.place(frame, content);
            }
        }
        // Treat HUD layout units as points. The desktop canvas above remains
        // in backing pixels, but the bar and its hit regions keep their size.
        let mut frame = rect(0., 0., b.width.into(), b.height.into());
        unsafe {
            dd_bar_frame(self.pill.0, &mut frame);
        }
        if self.drag.as_ref().is_some_and(|drag| drag.moved) {
            frame.origin = flip(self.bounds).origin;
        }
        let image = bitmap_image(pill, Rect { x: 0, y: 0, ..b }, frame)?;
        let bounds = flip(frame);
        // Keep the same content view during typing and progress updates.
        unsafe {
            let panel = self.pill.0;
            if self.bounds.size.width == 0. {
                let view = new_image_view(frame);
                msg!(view, c"setImage:", (), Id => image);
                self.pill.place(frame, view);
            } else {
                let view = msg!(panel, c"contentView", Id);
                let old = self.bounds;
                if bounds.origin.x != old.origin.x
                    || bounds.origin.y != old.origin.y
                    || bounds.size.width != old.size.width
                    || bounds.size.height != old.size.height
                {
                    msg!(panel, c"setFrame:display:", (), CGRect => frame, bool => false);
                }
                msg!(view, c"setImage:", (), Id => image);
                msg!(panel, c"displayIfNeeded", ());
            }
        }
        self.bounds = bounds;
        if self.visible {
            self.publish();
        }
        Ok(())
    }

    fn publish(&self) {
        let ids =
            [&self.canvas, &self.pill].map(|p| unsafe { msg!(p.0, c"windowNumber", isize) as u32 });
        *HUD.lock().unwrap() = Some(Hud {
            ids,
            pill: self.bounds,
        });
    }

    pub(super) fn set_visible(&mut self, visible: bool) -> Result<(), OverlayError> {
        // Quartz can composite a window list with both panel IDs removed. Only
        // order out the panels on hosts where that capture path is unavailable.
        if self.visible == visible {
            return Ok(());
        }
        self.visible = visible;
        unsafe {
            if visible {
                msg!(self.canvas.0, c"orderFrontRegardless", ());
                msg!(self.pill.0, c"orderFrontRegardless", ());
                self.publish();
                if self.editing {
                    msg!(self.pill.0, c"makeKeyWindow", ());
                }
            } else {
                msg!(self.pill.0, c"orderOut:", (), Id => null_mut());
                msg!(self.canvas.0, c"orderOut:", (), Id => null_mut());
                HUD.lock().unwrap().take();
            }
        }
        Ok(())
    }

    pub(super) fn set_editing(&mut self, editing: bool) -> Result<(), OverlayError> {
        if self.visible && editing != self.editing {
            unsafe {
                if editing {
                    msg!(self.pill.0, c"makeKeyWindow", ());
                    if !msg!(self.pill.0, c"isKeyWindow", bool) {
                        return Err(OverlayError::Backend("NSPanel.makeKeyWindow".into()));
                    }
                } else if msg!(self.pill.0, c"isKeyWindow", bool) {
                    // Release keyboard focus without hiding the bar on submit.
                    msg!(self.pill.0, c"resignKeyWindow", ());
                }
            }
        }
        self.submit_key = None;
        self.editing = editing;
        Ok(())
    }

    fn handle(&mut self, event: Id) -> bool {
        unsafe {
            if !self.visible || msg!(event, c"window", Id) != self.pill.0 {
                return false;
            }
            let kind = msg!(event, c"type", usize);
            let input = match kind {
                1 => {
                    let p = msg!(event, c"locationInWindow", CGPoint);
                    let y = self.bounds.size.height - p.y;
                    // Delay the orb's normal click only until release. Other
                    // controls, especially Stop, stay active on mouse down.
                    if p.x < 120. && y < 48. && self.bounds.size.width >= 350. {
                        let start =
                            msg!(self.pill.0,c"convertPointToScreen:",CGPoint, CGPoint => p);
                        self.drag = Some(Drag {
                            start,
                            offset: p,
                            moved: false,
                        });
                        return true;
                    }
                    UiInput::Click(p.x.floor() as i32, y.floor() as i32)
                }
                6 | 2 if self.drag.is_some() => {
                    let mut drag = self.drag.take().unwrap();
                    let pointer = msg!(class(c"NSEvent"), c"mouseLocation", CGPoint);
                    drag.moved |= (pointer.x - drag.start.x).hypot(pointer.y - drag.start.y) >= 4.;
                    if drag.moved {
                        dd_move_bar(
                            self.pill.0,
                            pointer,
                            drag.offset,
                            kind == 2,
                            &mut self.bounds,
                        );
                        self.publish();
                    }
                    if kind == 6 {
                        self.drag = Some(drag);
                        return true;
                    }
                    if drag.moved {
                        return true;
                    }
                    UiInput::Click(
                        drag.offset.x.floor() as i32,
                        (self.bounds.size.height - drag.offset.y).floor() as i32,
                    )
                }
                // Wait for the matching release before starting a generation.
                // Quartz can deliver the physical key-down to the takeover
                // monitor after AppKit has already handled that same press.
                11 if self.editing && self.submit_key == Some(msg!(event, c"keyCode", u16)) => {
                    self.submit_key = None;
                    UiInput::Enter
                }
                10 if self.editing => {
                    let key = msg!(event, c"keyCode", u16);
                    let flags = msg!(event, c"modifierFlags", usize);
                    let shift = flags & (1 << 17) != 0;
                    let cmd = flags & (1 << 20) != 0;
                    let other = flags & ((1 << 18) | (1 << 19)) != 0;
                    match key {
                        KeyCode::LEFT_ARROW | KeyCode::RIGHT_ARROW if !other => {
                            UiInput::Edit(Edit::Move {
                                right: key == KeyCode::RIGHT_ARROW,
                                extend: shift,
                                edge: cmd,
                            })
                        }
                        _ if cmd && !other => {
                            let chars = msg!(event, c"charactersIgnoringModifiers", Id);
                            let bytes = msg!(chars, c"UTF8String", *const c_char);
                            if bytes.is_null() {
                                return true;
                            }
                            let letter = CStr::from_ptr(bytes).to_bytes();
                            let edit = match (letter, shift) {
                                (b"a" | b"A", false) => Edit::SelectAll,
                                (b"c" | b"C", false) => Edit::Copy,
                                (b"x" | b"X", false) => Edit::Cut,
                                (b"v" | b"V", false) => Edit::Paste,
                                (b"z" | b"Z", false) => Edit::Undo,
                                (b"z" | b"Z", true) => Edit::Redo,
                                _ => return false,
                            };
                            UiInput::Edit(edit)
                        }
                        _ if cmd => return false,
                        KeyCode::FORWARD_DELETE => UiInput::Edit(Edit::Delete),
                        KeyCode::UP_ARROW => UiInput::Recall(true),
                        KeyCode::DOWN_ARROW => UiInput::Recall(false),
                        KeyCode::DELETE => UiInput::Backspace,
                        KeyCode::ESCAPE => UiInput::Escape,
                        KeyCode::RETURN | KeyCode::ANSI_KEYPAD_ENTER => {
                            if !msg!(event, c"isARepeat", bool) {
                                self.submit_key = Some(key);
                            }
                            return true;
                        }
                        _ => {
                            let chars = msg!(event, c"characters", Id);
                            let text = msg!(chars, c"UTF8String", *const c_char);
                            if text.is_null() {
                                return true;
                            }
                            let text = CStr::from_ptr(text).to_string_lossy();
                            if text.is_empty()
                                || text.chars().any(|c| {
                                    c.is_control() || ('\u{f700}'..='\u{f8ff}').contains(&c)
                                })
                            {
                                return true;
                            }
                            UiInput::Text(text.into_owned())
                        }
                    }
                }
                _ => return false,
            };
            self.events.push(input);
            true
        }
    }
}

impl Drop for Windows {
    fn drop(&mut self) {
        let _ = self.set_visible(false);
    }
}
