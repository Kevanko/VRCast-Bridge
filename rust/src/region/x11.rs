//! Short-lived X11 connection. The outline uses only shaped, input-transparent
//! windows. On a server without a compositor the selector omits the tinted
//! layers so that it can never cover the desktop with an opaque black window.

use super::{Drag, HIDE_DELAY, Input, Mode, Rect};
use anyhow::{Context, Result, ensure};
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;
use x11rb::{
    COPY_DEPTH_FROM_PARENT, CURRENT_TIME, NONE,
    connection::Connection,
    protocol::{Event, shape::{ConnectionExt as ShapeExt, SK, SO}, xproto::*},
    rust_connection::RustConnection,
    wrapper::ConnectionExt as PropertyExt,
};

struct Desk<'a> {
    conn: &'a RustConnection,
    root: Window,
    screen: Rect,
    opacity: Option<Atom>,
    layers: Vec<Window>,
    hidden: Option<Window>,
    pointer: bool,
    keyboard: bool,
}

impl Drop for Desk<'_> {
    fn drop(&mut self) {
        let c = self.conn;
        if self.pointer { let _ = c.ungrab_pointer(CURRENT_TIME); }
        if self.keyboard { let _ = c.ungrab_keyboard(CURRENT_TIME); }
        for id in self.layers.iter().rev() { let _ = c.destroy_window(*id); }
        if let Some(window) = self.hidden {
            let _ = c.map_window(window);
            let _ = c.configure_window(window, &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE));
            let _ = c.set_input_focus(InputFocus::PARENT, window, CURRENT_TIME);
        }
        let _ = c.flush();
    }
}

fn atom(c: &RustConnection, key: &str) -> Result<Atom> {
    Ok(c.intern_atom(false, key.as_bytes())?.reply()?.atom)
}

fn property(c: &RustConnection, id: Window, key: Atom) -> Option<u32> {
    let reply = c.get_property(false, id, key, AtomEnum::ANY, 0, 1).ok()?.reply().ok()?;
    reply.value32()?.next()
}

fn shape(c: &RustConnection, id: Window, area: &[Rect]) -> Result<()> {
    let rectangles = area.iter().map(|r| Rectangle {
        x: r.x as i16, y: r.y as i16, width: r.width as u16, height: r.height as u16,
    }).collect::<Vec<_>>();
    c.shape_rectangles(SO::SET, SK::BOUNDING, ClipOrdering::UNSORTED, id, 0, 0, &rectangles)?;
    Ok(())
}

impl<'a> Desk<'a> {
    fn new(c: &'a RustConnection, screen_index: usize) -> Result<Self> {
        let root = &c.setup().roots[screen_index];
        let width = i32::from(root.width_in_pixels);
        let height = i32::from(root.height_in_pixels);
        ensure!(width <= i16::MAX as i32 && height <= i16::MAX as i32, "Рабочий стол выходит за пределы координат X11.");
        let screen = Rect::new(0, 0, width, height).context("Не удалось определить границы рабочего стола.")?;
        let shape = c.shape_query_version()?.reply().context("Для выделения области нужен X11 Shape.")?;
        ensure!((shape.major_version, shape.minor_version) >= (1, 1), "Нужен X11 Shape версии 1.1.");
        let manager = atom(c, &format!("_NET_WM_CM_S{screen_index}"))?;
        let opacity = if c.get_selection_owner(manager)?.reply()?.owner != NONE {
            Some(atom(c, "_NET_WM_WINDOW_OPACITY")?)
        } else { None };
        Ok(Self { conn: c, root: root.root, screen, opacity, layers: vec![], hidden: None,
            pointer: false, keyboard: false })
    }

    fn hide_parent(&mut self) -> Result<()> {
        let c = self.conn;
        let Some(window) = property(c, self.root, atom(c, "_NET_ACTIVE_WINDOW")?) else { return Ok(()) };
        if window != NONE && property(c, window, atom(c, "_NET_WM_PID")?) == Some(std::process::id()) {
            c.unmap_window(window)?.check()?;
            self.hidden = Some(window);
            std::thread::sleep(HIDE_DELAY);
        }
        Ok(())
    }

    fn layer(&mut self, bounds: Rect, pixels: u32, opacity: u32, areas: &[Rect]) -> Result<Window> {
        let c = self.conn;
        let id = c.generate_id()?;
        let flags = CreateWindowAux::new().override_redirect(1u32)
            .background_pixel(pixels).event_mask(EventMask::EXPOSURE | EventMask::STRUCTURE_NOTIFY);
        c.create_window(COPY_DEPTH_FROM_PARENT, id, self.root, bounds.x as i16, bounds.y as i16,
            bounds.width as u16, bounds.height as u16, 0, WindowClass::INPUT_OUTPUT, 0, &flags)?.check()?;
        self.layers.push(id);
        if let Some(key) = self.opacity {
            c.change_property32(PropMode::REPLACE, id, key, AtomEnum::CARDINAL, &[opacity])?;
        }
        // Never intercept clicks on a highlight (including its border).
        c.shape_rectangles(SO::SET, SK::INPUT, ClipOrdering::UNSORTED, id, 0, 0, &[])?.check()?;
        shape(c, id, areas)?;
        c.map_window(id)?.check()?;
        Ok(id)
    }

    fn controls(&mut self) -> Result<()> {
        let c = self.conn;
        let font = c.generate_id()?;
        let cursor = c.generate_id()?;
        c.open_font(font, b"cursor")?.check()?;
        // XC_crosshair and its matching mask glyph.
        c.create_glyph_cursor(cursor, font, font, 34, 35, 0, 0, 0, 65535, 65535, 65535)?.check()?;
        c.close_font(font)?;
        let events = EventMask::BUTTON_PRESS | EventMask::BUTTON_RELEASE | EventMask::BUTTON1_MOTION;
        let pointer = c.grab_pointer(false, self.root, events, GrabMode::ASYNC, GrabMode::ASYNC,
            NONE, cursor, CURRENT_TIME)?.reply()?;
        ensure!(pointer.status == GrabStatus::SUCCESS, "Мышь уже занята другим окном.");
        self.pointer = true;
        let keyboard = c.grab_keyboard(false, self.root, CURRENT_TIME, GrabMode::ASYNC, GrabMode::ASYNC)?.reply()?;
        ensure!(keyboard.status == GrabStatus::SUCCESS, "Завершите действие в другом окне.");
        self.keyboard = true;
        Ok(())
    }

    fn hint(&mut self) -> Result<Hint> {
        let c = self.conn;
        let font = c.generate_id()?;
        let unicode = c.open_font(font, b"-misc-fixed-medium-r-normal--14-*-*-*-*-*-iso10646-1")?.check().is_ok();
        let text = if unicode {
            "Выделите область мышью · Esc — отмена"
        } else {
            c.open_font(font, b"fixed")?.check()?;
            "Drag to select a region - Esc to cancel"
        };
        let text = text.encode_utf16().map(|n| Char2b { byte1: (n >> 8) as u8, byte2: n as u8 }).collect::<Vec<_>>();
        let metrics = c.query_text_extents(font, &text)?.reply()?;
        let width = (metrics.overall_width + 28).max(64).min(self.screen.width);
        let bounds = Rect::new((self.screen.width - width) / 2, 24, width, 32).unwrap();
        let id = self.layer(bounds, 0x0e0c18, 0xd999_9999, &[bounds.local()])?;
        let gc = c.generate_id()?;
        c.create_gc(gc, id, &CreateGCAux::new().font(font).foreground(0xe6e0ffu32).background(0x0e0c18u32))?.check()?;
        Ok(Hint { id, gc, text })
    }
}

struct Hint {
    id: Window,
    gc: Gcontext,
    text: Vec<Char2b>,
}

fn escape(c: &RustConnection) -> Result<u8> {
    let first = c.setup().min_keycode;
    let count = c.setup().max_keycode.saturating_sub(first).saturating_add(1);
    let mapping = c.get_keyboard_mapping(first, count)?.reply()?;
    let width = mapping.keysyms_per_keycode.max(1) as usize;
    let offset = mapping.keysyms.chunks(width).position(|row| row.contains(&0xff1b))
        .context("Не удалось определить клавишу Esc.")?;
    Ok(first.saturating_add(offset as u8))
}

#[cfg(test)]
fn fixture(c: &RustConnection, id: Window, root: Window, key: u8, input: Input) -> Result<()> {
    // Send only to our own test window. The fixture never grabs input, changes
    // focus, reads the desktop or starts a process on the host machine.
    ensure!(c.shape_get_rectangles(id, SK::INPUT)?.reply()?.rectangles.is_empty(), "Expected an input-transparent window.");
    match input {
        Input::Drag => {
            let down = ButtonPressEvent { response_type: BUTTON_PRESS_EVENT, event: id, root, detail: 1,
                root_x: 164, root_y: 116, same_screen: true, ..Default::default() };
            let motion = MotionNotifyEvent { response_type: MOTION_NOTIFY_EVENT, event: id, root,
                root_x: 20, root_y: 20, same_screen: true, ..Default::default() };
            let up = ButtonReleaseEvent { response_type: BUTTON_RELEASE_EVENT, root_x: 20, root_y: 20, ..down };
            c.send_event(false, id, EventMask::NO_EVENT, down)?.check()?;
            c.send_event(false, id, EventMask::NO_EVENT, motion)?.check()?;
            c.send_event(false, id, EventMask::NO_EVENT, up)?.check()?;
        }
        Input::Escape => {
            let event = KeyPressEvent { response_type: KEY_PRESS_EVENT, event: id, root, detail: key,
                same_screen: true, ..Default::default() };
            c.send_event(false, id, EventMask::NO_EVENT, event)?.check()?;
        }
        Input::AutoClose => {
            ensure!(!c.shape_get_rectangles(id, SK::BOUNDING)?.reply()?.rectangles.is_empty(), "Empty outline.");
        }
        Input::User => {}
    }
    Ok(())
}

pub(super) fn run(mode: Mode, stop: CancellationToken, input: Input) -> Result<Option<Rect>> {
    if stop.is_cancelled() { return Ok(None); }
    let (c, screen_index) = x11rb::connect(None).context("Для выделения области нужен рабочий стол X11.")?;
    let mut desk = Desk::new(&c, screen_index)?;
    let screen = desk.screen;
    let mut hint = None;
    let mut tint = None;
    let mut key = 0;
    let frame = match mode {
        Mode::Outline(area) => {
            let area = area.clipped(screen).context("Источник за пределами рабочего стола.")?;
            desk.layer(area, 0x0a0c14, 0xcccc_cccc, &area.local().frame(3))?;
            desk.layer(area, 0xa78bff, 0xf333_3333, &area.local().frame(2))?
        }
        Mode::Select => {
            if input == Input::User {
                desk.hide_parent()?;
                if stop.is_cancelled() { return Ok(None); }
            }
            key = escape(&c)?;
            if desk.opacity.is_some() {
                desk.layer(screen, 0, 0x5999_9999, &[screen])?;
                tint = Some(desk.layer(screen, 0x8f6bff, 0x5999_9999, &[])?);
            }
            let frame = desk.layer(screen, 0x8f6bff, u32::MAX, &[])?;
            hint = desk.hint().ok();
            if input == Input::User { desk.controls()?; }
            frame
        }
    };
    c.flush()?;
    #[cfg(test)]
    if input != Input::User {
        fixture(&c, frame, desk.root, key, input)?;
        if input == Input::AutoClose { return Ok(None); }
    }
    let mut drag = Drag::default();
    let start = Instant::now();
    let timeout = if input == Input::User { mode.timeout() } else { Duration::from_secs(3) };
    while !stop.is_cancelled() && start.elapsed() < timeout {
        let mut dirty = false;
        // Coalesce high-rate pointer events into at most one shape update per
        // pass, with a bounded delay for Esc, cancellation and timeout.
        for _ in 0..128 {
            let Some(event) = c.poll_for_event()? else { break; };
            match event {
                Event::KeyPress(e) if e.detail == key => return Ok(None),
                Event::ButtonPress(e) if e.detail == 3 => return Ok(None),
                Event::ButtonPress(e) if e.detail == 1 => drag.start(e.root_x.into(), e.root_y.into()),
                Event::MotionNotify(e) => dirty |= drag.update(e.root_x.into(), e.root_y.into(), screen),
                Event::ButtonRelease(e) if e.detail == 1 && drag.origin.is_some() => {
                    return Ok(drag.end(e.root_x.into(), e.root_y.into(), screen));
                }
                Event::Expose(e) => {
                    if let Some(hint) = &hint && e.window == hint.id {
                        c.image_text16(hint.id, hint.gc, 14, 21, &hint.text)?;
                    }
                }
                Event::DestroyNotify(e) if e.window == frame => return Ok(None),
                Event::Error(_) => anyhow::bail!("Не удалось показать рамку выделения."),
                _ => {}
            }
        }
        if dirty {
            if let Some(area) = drag.selection {
                shape(&c, frame, &area.frame(4))?;
                if let Some(id) = tint { shape(&c, id, &[area])?; }
            } else {
                shape(&c, frame, &[])?;
                if let Some(id) = tint { shape(&c, id, &[])?; }
            }
        }
        c.flush()?;
        let delay = if !mode.selecting() { 100 } else if drag.origin.is_some() { 8 } else { 24 };
        std::thread::sleep(Duration::from_millis(delay).min(timeout.saturating_sub(start.elapsed())));
    }
    Ok(None)
}
