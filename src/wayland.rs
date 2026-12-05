use std::{
    collections::{HashMap, VecDeque},
    fs::File,
    os::fd::AsFd,
    time::Duration,
};

use calloop::EventLoop;
use calloop_wayland_source::WaylandSource;

use log::{debug, trace, warn};
use memmap2::{MmapMut, MmapOptions};
use wayland_client::{
    Connection, Dispatch, Proxy, QueueHandle, WEnum, delegate_noop,
    protocol::{
        wl_buffer, wl_callback, wl_compositor, wl_output, wl_pointer, wl_registry, wl_seat, wl_shm,
        wl_shm_pool, wl_surface,
    },
};
use wayland_protocols::wp::relative_pointer::zv1::client::{
    zwp_relative_pointer_manager_v1::ZwpRelativePointerManagerV1,
    zwp_relative_pointer_v1::{self, ZwpRelativePointerV1},
};
use wayland_protocols_wlr::layer_shell::v1::client::{
    zwlr_layer_shell_v1::{self, Layer, ZwlrLayerShellV1},
    zwlr_layer_surface_v1::{self, Anchor, ZwlrLayerSurfaceV1},
};

use crate::{
    canvas::{Snapshot, WidgetId, WidgetSpec},
    platform::{
        POPUP_ID_BASE, PlatformError, PlatformEvent, PlatformEventSource, PlatformHost, PopupId,
        PopupSpec,
    },
    task::PointerKind,
};

const BTN_LEFT: u32 = 0x110;
const BTN_RIGHT: u32 = 0x111;
const BTN_MIDDLE: u32 = 0x112;

const ANCHOR_TOP: u32 = 0x1;
const ANCHOR_BOTTOM: u32 = 0x2;
const ANCHOR_LEFT: u32 = 0x4;
const ANCHOR_RIGHT: u32 = 0x8;

fn anchor_from_flags(flags: u32) -> Anchor {
    let mut anchor = Anchor::empty();
    if flags & ANCHOR_TOP != 0 {
        anchor |= Anchor::Top;
    }
    if flags & ANCHOR_BOTTOM != 0 {
        anchor |= Anchor::Bottom;
    }
    if flags & ANCHOR_LEFT != 0 {
        anchor |= Anchor::Left;
    }
    if flags & ANCHOR_RIGHT != 0 {
        anchor |= Anchor::Right;
    }
    anchor
}

/// A zero-sized dimension is stretched by the layer-shell protocol, which
/// requires both opposite edges to be anchored.
fn resolve_anchor(flags: u32, width: u32, height: u32) -> Anchor {
    let mut anchor = anchor_from_flags(flags);
    if width == 0 {
        anchor |= Anchor::Left | Anchor::Right;
    }
    if height == 0 {
        anchor |= Anchor::Top | Anchor::Bottom;
    }
    anchor
}

pub struct WaylandState {
    pub qh: QueueHandle<WaylandState>,
    pub wl_compositor: Option<wl_compositor::WlCompositor>,
    pub wl_shm: Option<wl_shm::WlShm>,
    pub wlr_layer_shell: Option<ZwlrLayerShellV1>,
    pub wl_seat: Option<wl_seat::WlSeat>,
    pub wl_pointer: Option<wl_pointer::WlPointer>,
    /// The relative pointer manager of the compositor.
    relative_pointer_manager: Option<ZwpRelativePointerManagerV1>,
    /// The relative pointer of the seat.
    ///
    /// A relative pointer reports how far the pointer moved, in a frame that
    /// does not depend on any surface. That is what a drag has to be built
    /// from: the coordinates of a `wl_pointer` event are local to a surface
    /// that the drag itself moves.
    relative_pointer: Option<ZwpRelativePointerV1>,
    /// The movement the relative pointer reported since the last pointer
    /// event was pushed.
    movement_x: f64,
    movement_y: f64,
    /// The outputs of the compositor.
    ///
    /// The layer shell places a surface relative to the edges of an output,
    /// so the size of the output is what turns the anchor and the margins
    /// of a surface into a place on the screen.
    outputs: Vec<OutputInfo>,
    /// The output objects, kept alive for as long as the compositor lives.
    output_resources: Vec<wl_output::WlOutput>,
    windows: HashMap<WidgetId, WlWindow>,
    pointer_focus: Option<WidgetId>,
    pointer_pressed: Option<WidgetId>,
    pointer_buttons: u32,
    events: VecDeque<PlatformEvent>,
    /// The open popup surfaces: popup id -> the widget that owns it.
    popups: HashMap<PopupId, WidgetId>,
    /// The routing of the pointer between the widget surfaces and the popup
    /// surfaces.
    router: PointerRouter,
    /// The number of `wl_surface.commit()` calls made so far.
    ///
    /// The log carries this number so the order of the commits of one
    /// surface can be read off a log file.
    commit_seq: u64,
}

/// One line per `wl_surface.commit()`, with everything that decides what the
/// compositor shows for it.
///
/// The requested geometry next to the configured size shows whether a commit
/// carried a geometry change, a buffer, or both, which is what a layout
/// flicker looks like in a log.
fn trace_commit(
    window: &WlWindow,
    id: WidgetId,
    seq: u64,
    step: &str,
    buffer: Option<(u32, u32)>,
    ack: Option<u32>,
    frame_driven: bool,
) {
    let spec = window.pending_spec.unwrap_or(window.sent);
    trace!(
        "commit #{seq} widget {id} [{step}] requested {}x{} anchor {:#x} | configured {}x{} | buffer {} | ack {} | mapped {} | frame driven {}",
        spec.width,
        spec.height,
        spec.anchor,
        window.width,
        window.height,
        match buffer {
            Some((width, height)) => format!("{width}x{height}"),
            None => "none".to_string(),
        },
        match ack {
            Some(serial) => serial.to_string(),
            None => "none".to_string(),
        },
        window.has_buffer,
        frame_driven,
    );
}

#[derive(Clone, Copy, Debug)]
struct FrameRequest {
    widget: WidgetId,
}

/// What the runtime knows about one output.
///
/// The size of an output is the size of its surface area in logical pixels,
/// which is what the margins of the layer shell are counted in.
#[derive(Clone, Copy, Debug, Default)]
struct OutputInfo {
    /// The position of the output in the global compositor space.
    x: i32,
    y: i32,
    /// The size of the current mode in physical pixels.
    mode_width: i32,
    mode_height: i32,
    /// The scale factor of the output.
    scale: i32,
    /// The width of the output in logical pixels.
    width: i32,
    /// The height of the output in logical pixels.
    height: i32,
    /// Whether the compositor has told the size of the output.
    known: bool,
}

impl OutputInfo {
    /// The logical size of the output.
    ///
    /// The mode of an output counts physical pixels, while the margins of
    /// the layer shell count logical ones, so the scale is the divisor.
    fn update_size(&mut self) {
        if self.mode_width <= 0 || self.mode_height <= 0 {
            return;
        }
        let scale = if self.scale > 0 { self.scale } else { 1 };
        self.width = self.mode_width / scale;
        self.height = self.mode_height / scale;
        self.known = true;
    }
}

struct WlWindow {
    surface: wl_surface::WlSurface,
    layer_surface: ZwlrLayerSurfaceV1,
    width: u32,
    height: u32,
    /// The configuration that the compositor has seen.
    ///
    /// The script thread sends the whole spec on every revision change, so
    /// this is what the next spec is compared against.
    sent: WidgetSpec,
    /// The configuration that the script asked for but that did not reach
    /// the compositor yet.
    ///
    /// It is applied by the next buffer, so the new geometry and the new
    /// pixels arrive in one commit.
    pending_spec: Option<WidgetSpec>,
    /// Whether the compositor answered a frame callback since the last
    /// commit.
    ///
    /// This is what tells a frame driven commit apart from a commit that only
    /// carried the first buffer of a surface.
    frame_callback_done: bool,
    anchor: u32,
    margin_top: i32,
    margin_right: i32,
    margin_bottom: i32,
    margin_left: i32,
    configured: bool,
    has_buffer: bool,
    frame_callback: Option<wl_callback::WlCallback>,
    // One shm pool per WidgetCanvas. It is recreated only when the canvas
    // dimensions change and no buffer is in flight, then dropped with the
    // widget surface.
    pool: Option<WidgetShmPool>,
}

#[derive(Clone, Copy, Debug)]
struct BufferSlot {
    widget: WidgetId,
    offset: usize,
}

struct WidgetShmPool {
    pool: wl_shm_pool::WlShmPool,
    file: File,
    map: MmapMut,
    slot_len: usize,
    slots: usize,
    free: Vec<usize>,
    in_flight: Vec<wl_buffer::WlBuffer>,
}

impl WidgetShmPool {
    fn new(
        shm: &wl_shm::WlShm,
        qh: &QueueHandle<WaylandState>,
        slot_len: usize,
        slots: usize,
    ) -> Option<Self> {
        let total_len = slot_len.checked_mul(slots)?;
        let file = tempfile::tempfile().ok()?;
        file.set_len(total_len as u64).ok()?;
        let map = unsafe { MmapOptions::new().len(total_len).map_mut(&file) }.ok()?;
        let pool = shm.create_pool(file.as_fd(), total_len as i32, qh, ());
        let free = (0..slots).rev().map(|slot| slot * slot_len).collect();
        Some(Self {
            pool,
            file,
            map,
            slot_len,
            slots,
            free,
            in_flight: Vec::new(),
        })
    }

    fn alloc_offset(&mut self) -> Option<usize> {
        if let Some(offset) = self.free.pop() {
            return Some(offset);
        }

        // All slots are in flight. Grow the pool by one slot; existing buffer
        // offsets stay valid because wl_shm_pool.resize only extends the pool.
        let offset = self.slots.checked_mul(self.slot_len)?;
        self.slots = self.slots.checked_add(1)?;
        let total_len = self.slots.checked_mul(self.slot_len)?;
        self.file.set_len(total_len as u64).ok()?;
        self.pool.resize(total_len as i32);
        self.map = unsafe { MmapOptions::new().len(total_len).map_mut(&self.file) }.ok()?;
        Some(offset)
    }

    fn write_snapshot(&mut self, offset: usize, snapshot: &Snapshot) {
        let byte_len = snapshot.size.width as usize * snapshot.size.height as usize * 4;
        let destination = &mut self.map[offset..offset + byte_len];
        for (destination, source) in destination
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .zip(snapshot.data.as_chunks::<4>().0)
        {
            destination[0] = source[2];
            destination[1] = source[1];
            destination[2] = source[0];
            destination[3] = source[3];
        }
    }

    fn create_buffer(
        &self,
        qh: &QueueHandle<WaylandState>,
        slot: BufferSlot,
        width: u32,
        height: u32,
        stride: i32,
    ) -> wl_buffer::WlBuffer {
        self.pool.create_buffer(
            slot.offset as i32,
            width as i32,
            height as i32,
            stride,
            wl_shm::Format::Argb8888,
            qh,
            slot,
        )
    }

    fn release(&mut self, buffer: &wl_buffer::WlBuffer, offset: usize) {
        let released = buffer.id();
        self.in_flight
            .retain(|in_flight| in_flight.id() != released);
        self.free.push(offset);
    }
}

impl Drop for WidgetShmPool {
    fn drop(&mut self) {
        self.pool.destroy();
    }
}

impl WlWindow {
    fn prepare_pool(
        &mut self,
        shm: &wl_shm::WlShm,
        qh: &QueueHandle<WaylandState>,
        byte_len: usize,
    ) -> bool {
        if let Some(pool) = &self.pool {
            if pool.slot_len == byte_len {
                return true;
            }

            // Shrinking (or growing) changes slot offsets, so only rebuild when
            // nothing is in flight. While waiting, reuse the old slots if they
            // are large enough.
            if !pool.in_flight.is_empty() {
                return pool.slot_len >= byte_len;
            }
        }

        self.pool = WidgetShmPool::new(shm, qh, byte_len, 4);
        self.pool.is_some()
    }

    /// Send the geometry requests of a spec to the layer surface.
    ///
    /// The requests only make the compositor send a configure event; the new
    /// geometry takes effect when that configure is acknowledged.
    fn apply_geometry(&mut self, spec: &WidgetSpec) {
        self.layer_surface.set_size(spec.width, spec.height);
        self.layer_surface
            .set_anchor(resolve_anchor(spec.anchor, spec.width, spec.height));
        self.layer_surface.set_exclusive_zone(spec.exclusive_zone);
        self.layer_surface.set_margin(
            spec.margin_top,
            spec.margin_right,
            spec.margin_bottom,
            spec.margin_left,
        );
        self.width = spec.width;
        self.height = spec.height;
        // A popup is placed relative to the anchor and the margins of the
        // widget it belongs to, so they have to be remembered here: a widget
        // that moved after it was created would leave its popup behind.
        self.anchor = spec.anchor;
        self.margin_top = spec.margin_top;
        self.margin_right = spec.margin_right;
        self.margin_bottom = spec.margin_bottom;
        self.margin_left = spec.margin_left;
    }
}

/// Whether a new configuration has to be sent to the compositor.
///
/// Every difference matters: the anchor and the margins move the surface just
/// as much as a new size does, and both are negotiated through a configure
/// event.
fn needs_geometry_request(sent: &WidgetSpec, next: &WidgetSpec) -> bool {
    sent != next
}

/// The place of a surface inside its output.
///
/// The layer shell places a surface relative to the edges of the output: an
/// anchored edge puts the surface at the margin of that edge, an edge the
/// surface is not anchored to puts it against the opposite edge or in the
/// middle of the output.
#[allow(clippy::too_many_arguments)]
fn origin_in_output(
    anchor: u32,
    margin_left: i32,
    margin_right: i32,
    margin_top: i32,
    margin_bottom: i32,
    width: f64,
    height: f64,
    output_width: f64,
    output_height: f64,
) -> (f64, f64) {
    let x = if anchor & ANCHOR_LEFT != 0 {
        margin_left as f64
    } else if anchor & ANCHOR_RIGHT != 0 {
        output_width - margin_right as f64 - width
    } else {
        (output_width - width) / 2.0
    };
    let y = if anchor & ANCHOR_TOP != 0 {
        margin_top as f64
    } else if anchor & ANCHOR_BOTTOM != 0 {
        output_height - margin_bottom as f64 - height
    } else {
        (output_height - height) / 2.0
    };
    (x, y)
}

/// The kind of surface a pointer event belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SurfaceKind {
    /// A surface of a widget.
    Widget(WidgetId),
    /// A surface of a popup.
    Popup(PopupId),
    /// A surface that is neither, e.g. one that is already gone.
    Unknown,
}

/// Where a pointer event has to be delivered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PointerTarget {
    Widget(WidgetId),
    Popup(PopupId),
    None,
}

/// What an enter on a surface means for the popup layer.
#[derive(Debug, Clone, PartialEq, Eq)]
enum EnterDecision {
    /// The pointer entered a popup surface: the popup owns the pointer.
    EnterPopup(PopupId),
    /// The pointer entered a widget surface while popups were open. They all
    /// close, and the press that follows belongs to the outside click.
    OutsideClick {
        widget_id: WidgetId,
        close: Vec<PopupId>,
    },
    /// The pointer entered a widget surface and no popup is open.
    EnterWidget(WidgetId),
    /// The surface is unknown, so there is nothing to report.
    None,
}

/// What a leave on a surface means for the popup layer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LeaveDecision {
    /// The pointer left a popup surface.
    LeftPopup(PopupId),
    /// The pointer left a widget surface.
    LeftWidget(WidgetId),
    /// The surface is unknown, so there is nothing to report.
    None,
}

/// The routing of the pointer between the widget surfaces and the popup
/// surfaces.
///
/// The rules live here, free of any Wayland type, so that they can be
/// tested without a compositor.
#[derive(Debug, Default)]
struct PointerRouter {
    /// The popup whose surface owns the pointer.
    pointer_in_popup: Option<PopupId>,
    /// The widget whose next press has to be swallowed, because the press
    /// outside of a popup closed it.
    swallow_next_press: Option<WidgetId>,
    /// The pointer position inside the widget surface.
    widget_x: f64,
    widget_y: f64,
    /// The pointer position inside the popup surface.
    popup_x: f64,
    popup_y: f64,
    /// Whether the left button is held down inside the popup.
    popup_pressed: bool,
}

impl PointerRouter {
    /// Decide what an enter on a surface means.
    fn enter(&mut self, surface: SurfaceKind, open_popups: &[PopupId]) -> EnterDecision {
        match surface {
            SurfaceKind::Popup(popup_id) => {
                self.pointer_in_popup = Some(popup_id);
                self.popup_pressed = false;
                EnterDecision::EnterPopup(popup_id)
            }
            SurfaceKind::Widget(widget_id) => {
                if open_popups.is_empty() {
                    return EnterDecision::EnterWidget(widget_id);
                }
                // The press that follows an outside click belongs to the
                // click, not to the widget underneath the popup.
                self.swallow_next_press = Some(widget_id);
                EnterDecision::OutsideClick {
                    widget_id,
                    close: open_popups.to_vec(),
                }
            }
            SurfaceKind::Unknown => EnterDecision::None,
        }
    }

    /// Decide what a leave on a surface means.
    ///
    /// A popup that the pointer has left does not own the pointer anymore:
    /// a click outside must not be attributed to it.
    fn leave(&mut self, surface: SurfaceKind) -> LeaveDecision {
        match surface {
            SurfaceKind::Popup(popup_id) => {
                self.forget_popup(popup_id);
                self.popup_pressed = false;
                LeaveDecision::LeftPopup(popup_id)
            }
            SurfaceKind::Widget(widget_id) => LeaveDecision::LeftWidget(widget_id),
            SurfaceKind::Unknown => LeaveDecision::None,
        }
    }

    /// Forget a popup: it does not own the pointer anymore.
    fn forget_popup(&mut self, popup_id: PopupId) {
        if self.pointer_in_popup == Some(popup_id) {
            self.pointer_in_popup = None;
        }
    }

    /// Where a pointer event has to be delivered.
    ///
    /// A popup that owns the pointer takes every event: the widget
    /// underneath must not see the click that belongs to the popup.
    fn target(&self, widget_focus: Option<WidgetId>) -> PointerTarget {
        if let Some(popup_id) = self.pointer_in_popup {
            return PointerTarget::Popup(popup_id);
        }
        match widget_focus {
            Some(widget_id) => PointerTarget::Widget(widget_id),
            None => PointerTarget::None,
        }
    }

    /// The pointer position inside the surface of the target.
    ///
    /// The widget and the popup have their own coordinates: the position of
    /// the widget surface underneath must not leak into a popup event.
    fn position(&self, target: PointerTarget) -> (f64, f64) {
        match target {
            PointerTarget::Popup(_) => (self.popup_x, self.popup_y),
            PointerTarget::Widget(_) => (self.widget_x, self.widget_y),
            PointerTarget::None => (0.0, 0.0),
        }
    }

    fn set_widget_position(&mut self, x: f64, y: f64) {
        self.widget_x = x;
        self.widget_y = y;
    }

    fn set_popup_position(&mut self, x: f64, y: f64) {
        self.popup_x = x;
        self.popup_y = y;
    }

    /// Whether the press of the widget has to be swallowed.
    fn swallows(&self, widget_id: WidgetId) -> bool {
        self.swallow_next_press == Some(widget_id)
    }

    /// The swallowed press is over: the next press is delivered again.
    fn finish_swallow(&mut self, widget_id: WidgetId) {
        if self.swallow_next_press == Some(widget_id) {
            self.swallow_next_press = None;
        }
    }

    /// Whether the left button is held down inside the popup.
    fn popup_pressed(&self) -> bool {
        self.popup_pressed
    }

    /// Remember that the left button is held down inside the popup.
    fn set_popup_pressed(&mut self, pressed: bool) {
        self.popup_pressed = pressed;
    }
}

/// The pointer kinds a button event inside a popup produces.
///
/// A popup reports the same kinds as a widget, so the script can use one
/// set of handlers for both.
fn popup_button_kinds(dom_button: u32, pressed: bool, was_pressed: bool) -> Vec<PointerKind> {
    if pressed {
        let mut kinds = vec![PointerKind::Down];
        if dom_button == 2 {
            kinds.push(PointerKind::ContextMenu);
        }
        return kinds;
    }
    let mut kinds = vec![PointerKind::Up];
    if dom_button == 0 && was_pressed {
        kinds.push(PointerKind::Click);
    }
    kinds
}

impl WaylandState {
    pub fn new(qh: QueueHandle<WaylandState>) -> Self {
        Self {
            qh,
            wl_compositor: None,
            wl_shm: None,
            wlr_layer_shell: None,
            wl_seat: None,
            wl_pointer: None,
            relative_pointer_manager: None,
            relative_pointer: None,
            movement_x: 0.0,
            movement_y: 0.0,
            outputs: Vec::new(),
            output_resources: Vec::new(),
            windows: HashMap::new(),
            pointer_focus: None,
            pointer_pressed: None,
            pointer_buttons: 0,
            events: VecDeque::new(),
            popups: HashMap::new(),
            router: PointerRouter::default(),
            commit_seq: 0,
        }
    }

    /// Show a popup surface for a widget.
    ///
    /// The popup is a layer surface of its own, so it can be larger than the
    /// widget it belongs to. It is anchored like the widget and offset by the
    /// position of the click.
    ///
    /// The popup carries no pixels: the script draws it into a canvas and
    /// presents it to the popup surface.
    pub fn show_popup(
        &mut self,
        widget_id: WidgetId,
        popup_id: PopupId,
        spec: &PopupSpec,
    ) -> Result<(), PlatformError> {
        if popup_id < POPUP_ID_BASE {
            warn!(
                "the popup id {popup_id} is below the popup id base, it may collide with a widget id"
            );
        }
        // A popup that is opened again under the same id is replaced.
        self.close_popup_surface(popup_id, false);

        let Some(parent) = self.windows.get(&widget_id) else {
            return Err(PlatformError::new("the widget has no surface"));
        };

        let mut widget_spec = WidgetSpec {
            width: spec.width,
            height: spec.height,
            anchor: parent.anchor,
            // A popup reserves no space: it is a menu that is gone as soon
            // as it is closed. A negative exclusive zone also keeps it at
            // the place of the click: a zone of zero would let the
            // compositor move it away from the exclusive zone of the
            // surfaces around it.
            exclusive_zone: -1,
            margin_top: parent.margin_top,
            margin_right: parent.margin_right,
            margin_bottom: parent.margin_bottom,
            margin_left: parent.margin_left,
        };

        // Offset the popup by the click position on the anchored edges.
        if widget_spec.anchor & ANCHOR_LEFT != 0 {
            widget_spec.margin_left += spec.x;
        }
        if widget_spec.anchor & ANCHOR_RIGHT != 0 {
            widget_spec.margin_right -= spec.x;
        }
        if widget_spec.anchor & ANCHOR_TOP != 0 {
            widget_spec.margin_top += spec.y;
        }
        if widget_spec.anchor & ANCHOR_BOTTOM != 0 {
            widget_spec.margin_bottom -= spec.y;
        }

        debug!("opening the popup {popup_id} for widget {widget_id}");

        self.create_widget(popup_id, &widget_spec);
        self.popups.insert(popup_id, widget_id);
        Ok(())
    }

    /// Close a popup surface.
    pub fn close_popup(&mut self, popup_id: PopupId) {
        self.close_popup_surface(popup_id, false);
    }

    /// Close every popup of a widget.
    fn close_popups_of(&mut self, widget_id: WidgetId) {
        let popups: Vec<PopupId> = self
            .popups
            .iter()
            .filter(|(_, owner)| **owner == widget_id)
            .map(|(popup_id, _)| *popup_id)
            .collect();
        for popup_id in popups {
            self.close_popup_surface(popup_id, true);
        }
    }

    /// Close a popup surface.
    ///
    /// The notify flag tells the script thread that the popup went away on
    /// its own, so it can close the canvas that belongs to it.
    fn close_popup_surface(&mut self, popup_id: PopupId, notify: bool) {
        self.popups.remove(&popup_id);
        // The popup does not own the pointer anymore.
        self.router.forget_popup(popup_id);
        if let Some(mut window) = self.windows.remove(&popup_id) {
            // The buffers that the compositor still holds have to be
            // destroyed: dropping the pool only releases the mapping.
            if let Some(pool) = window.pool.as_mut() {
                for buffer in pool.in_flight.drain(..) {
                    buffer.destroy();
                }
            }
            window.layer_surface.destroy();
            window.surface.destroy();
        }
        if notify {
            self.events
                .push_back(PlatformEvent::PopupClosed { popup_id });
        }
    }

    /// Whether the id belongs to a popup surface.
    fn is_popup(&self, widget_id: WidgetId) -> bool {
        self.popups.contains_key(&widget_id)
    }

    fn take_events(&mut self) -> Vec<PlatformEvent> {
        self.flush_movement();
        self.events.drain(..).collect()
    }

    /// The movement the relative pointer reported since the last event.
    ///
    /// The movement is consumed here: every pointer event carries the
    /// movement that happened before it, exactly once.
    fn take_movement(&mut self) -> (f64, f64) {
        let movement = (self.movement_x, self.movement_y);
        self.movement_x = 0.0;
        self.movement_y = 0.0;
        movement
    }

    /// Report the movement that no pointer event carried yet.
    ///
    /// A relative pointer keeps reporting while a button is held, even when
    /// the pointer is no longer over the surface that was grabbed, so a drag
    /// must not lose the movement that arrived without a `wl_pointer` event.
    fn flush_movement(&mut self) {
        if self.movement_x == 0.0 && self.movement_y == 0.0 {
            return;
        }
        let target = self.router.target(self.pointer_focus);
        match target {
            PointerTarget::Popup(popup_id) if self.router.popup_pressed() => {
                let (x, y) = self.router.position(target);
                self.push_popup_pointer(popup_id, PointerKind::Move, x, y, 0, self.pointer_buttons);
            }
            PointerTarget::Widget(widget_id) if self.pointer_pressed == Some(widget_id) => {
                let (x, y) = self.router.position(target);
                self.push_pointer(widget_id, PointerKind::Move, x, y, 0, self.pointer_buttons);
            }
            _ => {
                // Nobody is dragging, so the movement is not interesting.
                self.take_movement();
            }
        }
    }

    /// The place of a surface inside one output.
    ///
    /// The geometry that was sent decides the place, and the size the
    /// compositor configured decides how much room the surface takes there.
    fn origin_in(&self, window: &WlWindow, output: &OutputInfo) -> (f64, f64) {
        origin_in_output(
            window.anchor,
            window.margin_left,
            window.margin_right,
            window.margin_top,
            window.margin_bottom,
            window.width as f64,
            window.height as f64,
            output.width as f64,
            output.height as f64,
        )
    }

    /// The output a surface lives on.
    ///
    /// The compositor assigns a layer surface to an output, but it does not
    /// tell the client which one. The surface is placed inside the output it
    /// was assigned to, so the output that holds the surface is the one it
    /// belongs to: the one with the largest overlap.
    fn output_for(&self, window: &WlWindow) -> Option<&OutputInfo> {
        let mut best: Option<(i64, &OutputInfo)> = None;
        for output in self.outputs.iter().filter(|output| output.known) {
            let (x, y) = self.origin_in(window, output);
            let left = x.max(0.0);
            let top = y.max(0.0);
            let right = (x + window.width as f64).min(output.width as f64);
            let bottom = (y + window.height as f64).min(output.height as f64);
            let area = ((right - left).max(0.0) * (bottom - top).max(0.0)) as i64;
            if best.is_none_or(|(best_area, _)| area > best_area) {
                best = Some((area, output));
            }
        }
        best.map(|(_, output)| output)
    }

    /// The place of a surface inside its output.
    ///
    /// The margins of the layer shell are counted from the edges of the
    /// output, so the place of the surface is what a script needs to know
    /// where the surface really is.
    fn surface_origin(&self, window: &WlWindow) -> (f64, f64) {
        let (output_width, output_height) = match self.output_for(window) {
            Some(output) => (output.width as f64, output.height as f64),
            None => (0.0, 0.0),
        };
        origin_in_output(
            window.anchor,
            window.margin_left,
            window.margin_right,
            window.margin_top,
            window.margin_bottom,
            window.width as f64,
            window.height as f64,
            output_width,
            output_height,
        )
    }

    /// The position of the pointer in the frame of the output.
    ///
    /// The coordinates of a pointer event are local to the surface, so they
    /// change whenever the surface moves. A script that moves a surface
    /// needs the position of the pointer in a frame that stays put, so the
    /// runtime adds the place of the surface to the local coordinates.
    ///
    /// The place is the geometry that was sent, so it can be one commit
    /// ahead of the surface on screen. A script that drags a surface must
    /// not build the place of the surface from this pair: the movement of
    /// the pointer (`movementX` / `movementY`) does not depend on where the
    /// surface is, so a drag is built from that instead.
    fn absolute_position(&self, window: &WlWindow, x: f64, y: f64) -> (f64, f64) {
        let (origin_x, origin_y) = self.surface_origin(window);
        (origin_x + x, origin_y + y)
    }

    fn push_pointer(
        &mut self,
        widget_id: WidgetId,
        kind: PointerKind,
        x: f64,
        y: f64,
        button: u32,
        buttons: u32,
    ) {
        let (absolute_x, absolute_y) = match self.windows.get(&widget_id) {
            Some(window) => self.absolute_position(window, x, y),
            None => (x, y),
        };
        let (movement_x, movement_y) = self.take_movement();
        debug!(
            "pointer {kind:?} widget {widget_id} local {x},{y} absolute {absolute_x},{absolute_y} movement {movement_x},{movement_y}"
        );
        self.events.push_back(PlatformEvent::Pointer {
            widget_id,
            kind,
            x,
            y,
            absolute_x,
            absolute_y,
            movement_x,
            movement_y,
            button,
            buttons,
        });
    }

    /// Report a pointer event of a popup to the script thread.
    fn push_popup_pointer(
        &mut self,
        popup_id: PopupId,
        kind: PointerKind,
        x: f64,
        y: f64,
        button: u32,
        buttons: u32,
    ) {
        let (absolute_x, absolute_y) = match self.windows.get(&popup_id) {
            Some(window) => self.absolute_position(window, x, y),
            None => (x, y),
        };
        let (movement_x, movement_y) = self.take_movement();
        self.events.push_back(PlatformEvent::PopupPointer {
            popup_id,
            kind,
            x,
            y,
            absolute_x,
            absolute_y,
            movement_x,
            movement_y,
            button,
            buttons,
        });
    }

    /// The next number of the commit timeline.
    fn next_commit_seq(&mut self) -> u64 {
        self.commit_seq = self.commit_seq.wrapping_add(1);
        self.commit_seq
    }

    fn handle_configure(&mut self, widget_id: WidgetId, serial: u32, width: u32, height: u32) {
        debug!("the compositor configured widget {widget_id} as {width}x{height}");
        if let Some(window) = self.windows.get(&widget_id) {
            trace!(
                "configure widget {widget_id} serial {serial}: compositor says {width}x{height}, requested {}x{} anchor {:#x}, mapped {}",
                window.sent.width,
                window.sent.height,
                window.sent.anchor,
                window.has_buffer,
            );
        }
        self.ack_configure(widget_id, serial);
        if let Some(window) = self.windows.get_mut(&widget_id) {
            window.configured = true;
            window.width = width;
            window.height = height;
        }

        self.events.push_back(PlatformEvent::Resized {
            widget_id,
            width,
            height,
        });
    }

    fn widget_for_surface(&self, surface: &wl_surface::WlSurface) -> Option<WidgetId> {
        self.windows
            .iter()
            // A popup surface is not a widget: its events belong to the
            // popup, not to the widget that opened it.
            .filter(|(widget_id, _)| !self.popups.contains_key(widget_id))
            .find(|(_, window)| window.surface.id() == surface.id())
            .map(|(widget_id, _)| *widget_id)
    }

    /// The popup whose surface this is.
    fn popup_for_surface(&self, surface: &wl_surface::WlSurface) -> Option<PopupId> {
        self.popups.keys().copied().find(|popup_id| {
            self.windows
                .get(popup_id)
                .is_some_and(|window| window.surface.id() == surface.id())
        })
    }

    /// The kind of the surface a pointer event belongs to.
    fn surface_kind(&self, surface: &wl_surface::WlSurface) -> SurfaceKind {
        if let Some(popup_id) = self.popup_for_surface(surface) {
            return SurfaceKind::Popup(popup_id);
        }
        match self.widget_for_surface(surface) {
            Some(widget_id) => SurfaceKind::Widget(widget_id),
            None => SurfaceKind::Unknown,
        }
    }

    pub fn create_widget(&mut self, id: WidgetId, spec: &WidgetSpec) {
        let (Some(compositor), Some(shell)) = (&self.wl_compositor, &self.wlr_layer_shell) else {
            warn!("widget {id} cannot be created, the layer shell is unavailable");
            return;
        };
        debug!("creating the layer surface of widget {id} ({}x{})", spec.width, spec.height);

        let surface = compositor.create_surface(&self.qh, id);
        let layer_surface = shell.get_layer_surface(
            &surface,
            None,
            Layer::Top,
            "widjet".to_string(),
            &self.qh,
            id,
        );

        layer_surface.set_anchor(resolve_anchor(spec.anchor, spec.width, spec.height));
        if spec.width != 0 || spec.height != 0 {
            layer_surface.set_size(spec.width, spec.height);
        }
        layer_surface.set_exclusive_zone(spec.exclusive_zone);
        layer_surface.set_margin(
            spec.margin_top,
            spec.margin_right,
            spec.margin_bottom,
            spec.margin_left,
        );
        let seq = self.next_commit_seq();
        surface.commit();
        trace!(
            "commit #{seq} widget {id} [create] requested {}x{} anchor {:#x} | configured none | buffer none | ack none | mapped false",
            spec.width, spec.height, spec.anchor
        );

        self.windows.insert(
            id,
            WlWindow {
                surface,
                layer_surface,
                width: spec.width,
                height: spec.height,
                sent: *spec,
                pending_spec: None,
                frame_callback_done: false,
                anchor: spec.anchor,
                margin_top: spec.margin_top,
                margin_right: spec.margin_right,
                margin_bottom: spec.margin_bottom,
                margin_left: spec.margin_left,
                configured: false,
                has_buffer: false,
                frame_callback: None,
                pool: None,
            },
        );
    }

    pub fn destroy_widget(&mut self, id: WidgetId) {
        debug!("destroying the layer surface of widget {id}");
        // A popup belongs to the widget that opened it: it must not stay
        // behind when the widget goes away.
        self.close_popups_of(id);
        // A popup surface that the compositor closed is a popup that is gone.
        if self.popups.remove(&id).is_some() {
            self.router.forget_popup(id);
            self.events
                .push_back(PlatformEvent::PopupClosed { popup_id: id });
        }
        if self.pointer_focus == Some(id) {
            self.pointer_focus = None;
        }
        if self.pointer_pressed == Some(id) {
            self.pointer_pressed = None;
        }
        if let Some(window) = self.windows.remove(&id) {
            window.layer_surface.destroy();
            window.surface.destroy();
        }
    }

    pub fn is_widget_configured(&self, widget_id: WidgetId) -> bool {
        self.windows
            .get(&widget_id)
            .is_some_and(|window| window.configured)
    }

    pub fn has_pending_frame_callback(&self, widget_id: WidgetId) -> bool {
        self.windows
            .get(&widget_id)
            .is_some_and(|window| window.frame_callback.is_some())
    }

    /// Request a frame callback for exactly one surface. Each surface has its
    /// own compositor clock; callbacks from other surfaces must not release
    /// this surface's requestAnimationFrame queue.
    pub fn request_frame_callback(&mut self, widget_id: WidgetId) {
        let qh = self.qh.clone();
        let seq = self.next_commit_seq();
        let Some(window) = self.windows.get_mut(&widget_id) else {
            return;
        };
        trace!("requesting a frame callback for widget {widget_id}");
        // A frame request only takes effect at the next commit. The request
        // is allowed before the first buffer, because a compositor may never
        // answer a frame request for a surface that showed nothing yet.
        // The pending geometry is not applied here: it travels with the next
        // buffer, so the bare commit stays empty.
        if window.configured && window.frame_callback.is_none() {
            window.frame_callback = Some(
                window
                    .surface
                    .frame(&qh, FrameRequest { widget: widget_id }),
            );
            window.surface.commit();
            trace_commit(window, widget_id, seq, "frame", None, None, false);
        }
    }

    pub fn reset_frame_callback(&mut self, widget_id: WidgetId) {
        if let Some(window) = self.windows.get_mut(&widget_id) {
            window.frame_callback = None;
        }
    }

    fn frame_done(&mut self, widget: WidgetId, callback: &wl_callback::WlCallback) -> bool {
        let Some(window) = self.windows.get_mut(&widget) else {
            return false;
        };
        let matches = window
            .frame_callback
            .as_ref()
            .is_some_and(|in_flight| in_flight.id() == callback.id());
        if matches {
            window.frame_callback = None;
            window.frame_callback_done = true;
            trace!("the frame callback of widget {widget} finished");
        }
        matches
    }

    /// Apply a complete desired widget configuration. ScriptThread calls this
    /// only when the corresponding CanvasStore revision changes.
    ///
    /// The requests are not sent here. The geometry travels with the next
    /// buffer, so the compositor learns about the new size and the new pixels
    /// in one commit, and the surface never shows a buffer at the geometry of
    /// the frame before.
    pub fn update_widget(&mut self, id: WidgetId, spec: &WidgetSpec) {
        let Some(window) = self.windows.get_mut(&id) else {
            warn!("widget {id} cannot be updated, it has no surface");
            return;
        };
        let current = window.pending_spec.unwrap_or(window.sent);
        if !needs_geometry_request(&current, spec) {
            return;
        }
        debug!("updating the layer surface of widget {id} ({}x{})", spec.width, spec.height);
        window.pending_spec = Some(*spec);
        // A popup is anchored to its widget: a new geometry would leave the
        // popup behind at the old place.
        self.close_popups_of(id);
    }

    pub fn ack_configure(&mut self, id: WidgetId, serial: u32) {
        let seq = self.next_commit_seq();
        let Some(window) = self.windows.get_mut(&id) else {
            return;
        };
        window.layer_surface.ack_configure(serial);
        window.surface.commit();
        trace_commit(window, id, seq, "ack", None, Some(serial), false);
    }

    /// Returns whether the snapshot was committed to the compositor.
    pub fn present(&mut self, id: WidgetId, snapshot: &Snapshot, wants_frame: bool) -> bool {
        let seq = self.next_commit_seq();
        let Some(shm) = &self.wl_shm else {
            warn!("widget {id} cannot be presented, wl_shm is unavailable");
            return false;
        };
        let qh = self.qh.clone();
        let Some(window) = self.windows.get_mut(&id) else {
            return false;
        };
        if !window.configured {
            trace!("widget {id} is not ready for a frame, the snapshot is kept");
            return false;
        }
        if snapshot.size.is_empty() {
            // There is no buffer to attach, but the geometry still has to
            // reach the compositor: a size or an anchor that never travels
            // would leave the surface where the previous frame put it.
            let Some(spec) = window.pending_spec else {
                trace!("widget {id} is not ready for a frame, the snapshot is kept");
                return false;
            };
            window.apply_geometry(&spec);
            window.sent = spec;
            window.pending_spec = None;
            window.surface.commit();
            trace_commit(window, id, seq, "geometry", None, None, false);
            return true;
        }
        let width = snapshot.size.width;
        let height = snapshot.size.height;
        let stride = width as i32 * 4;
        let byte_len = stride as usize * height as usize;

        if !window.prepare_pool(shm, &self.qh, byte_len) {
            return false;
        }
        let Some(pool) = window.pool.as_mut() else {
            return false;
        };
        let Some(offset) = pool.alloc_offset() else {
            return false;
        };
        pool.write_snapshot(offset, snapshot);
        let slot = BufferSlot { widget: id, offset };
        let buffer = pool.create_buffer(&qh, slot, width, height, stride);

        if wants_frame && window.frame_callback.is_none() {
            window.frame_callback = Some(window.surface.frame(&qh, FrameRequest { widget: id }));
        }

        // The geometry goes out with the buffer, so one commit carries the
        // new size and the new pixels.
        if let Some(spec) = window.pending_spec {
            window.apply_geometry(&spec);
            window.sent = spec;
            window.pending_spec = None;
        }

        window.surface.attach(Some(&buffer), 0, 0);
        window.surface.damage(0, 0, width as i32, height as i32);
        window.surface.commit();
        window.has_buffer = true;
        // The compositor answered a frame callback, so this commit is the one
        // the script thread waited for.
        let frame_driven = window.frame_callback_done;
        window.frame_callback_done = false;
        trace_commit(window, id, seq, "present", Some((width, height)), None, frame_driven);
        if let Some(pool) = window.pool.as_mut() {
            pool.in_flight.push(buffer);
        }
        debug!(
            "presented {}x{} to widget {id} (frame requested: {wants_frame})",
            width, height
        );
        true
    }

    fn release_buffer(&mut self, slot: BufferSlot, buffer: &wl_buffer::WlBuffer) {
        let Some(window) = self.windows.get_mut(&slot.widget) else {
            return;
        };
        if let Some(pool) = window.pool.as_mut() {
            pool.release(buffer, slot.offset);
        }
        buffer.destroy();
    }
}

/// Wayland implementation of the platform event source and surface host.
pub struct WaylandPlatform {
    event_loop: EventLoop<'static, WaylandState>,
    state: WaylandState,
}

impl WaylandPlatform {
    pub fn new() -> Result<Self, PlatformError> {
        let connection = Connection::connect_to_env().map_err(|error| {
            PlatformError::new(format!("failed to connect to Wayland: {error}"))
        })?;
        let mut event_queue = connection.new_event_queue::<WaylandState>();
        let qh = event_queue.handle();
        let mut state = WaylandState::new(qh);

        connection.display().get_registry(&state.qh, ());
        event_queue.roundtrip(&mut state).map_err(|error| {
            PlatformError::new(format!("Wayland registry roundtrip failed: {error:?}"))
        })?;

        if state.wl_compositor.is_none()
            || state.wl_shm.is_none()
            || state.wlr_layer_shell.is_none()
        {
            return Err(PlatformError::new(
                "Wayland compositor, wl_shm, or zwlr_layer_shell_v1 is unavailable",
            ));
        }

        let event_loop: EventLoop<'static, WaylandState> =
            EventLoop::try_new().map_err(|error| {
                PlatformError::new(format!("failed to create event loop: {error:?}"))
            })?;
        WaylandSource::new(connection, event_queue)
            .insert(event_loop.handle())
            .map_err(|error| {
                PlatformError::new(format!("failed to register Wayland source: {error:?}"))
            })?;

        Ok(Self { event_loop, state })
    }
}

impl PlatformEventSource for WaylandPlatform {
    fn dispatch(&mut self, timeout: Option<Duration>) -> Result<Vec<PlatformEvent>, PlatformError> {
        self.event_loop
            .dispatch(timeout, &mut self.state)
            .map_err(|error| PlatformError::new(format!("Wayland dispatch failed: {error:?}")))?;
        Ok(self.state.take_events())
    }
}

impl PlatformHost for WaylandPlatform {
    fn create_widget(&mut self, widget_id: WidgetId, spec: &WidgetSpec) {
        self.state.create_widget(widget_id, spec);
    }

    fn destroy_widget(&mut self, widget_id: WidgetId) {
        self.state.destroy_widget(widget_id);
    }

    fn update_widget(&mut self, widget_id: WidgetId, spec: &WidgetSpec) {
        self.state.update_widget(widget_id, spec);
    }

    fn present(&mut self, widget_id: WidgetId, snapshot: &Snapshot, wants_frame: bool) -> bool {
        self.state.present(widget_id, snapshot, wants_frame)
    }

    fn is_widget_configured(&self, widget_id: WidgetId) -> bool {
        self.state.is_widget_configured(widget_id)
    }

    fn has_pending_frame_callback(&self, widget_id: WidgetId) -> bool {
        self.state.has_pending_frame_callback(widget_id)
    }

    fn request_frame_callback(&mut self, widget_id: WidgetId) {
        self.state.request_frame_callback(widget_id);
    }

    fn reset_frame_callback(&mut self, widget_id: WidgetId) {
        self.state.reset_frame_callback(widget_id);
    }

    fn show_popup(
        &mut self,
        widget_id: WidgetId,
        popup_id: PopupId,
        spec: &PopupSpec,
    ) -> Result<(), PlatformError> {
        self.state.show_popup(widget_id, popup_id, spec)
    }

    fn close_popup(&mut self, popup_id: PopupId) {
        self.state.close_popup(popup_id);
    }
}

impl Dispatch<wl_registry::WlRegistry, ()> for WaylandState {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        else {
            return;
        };

        match interface.as_str() {
            "wl_compositor" => {
                state.wl_compositor = Some(registry.bind(name, version.min(6), qh, ()))
            }
            "wl_shm" => state.wl_shm = Some(registry.bind(name, version.min(1), qh, ())),
            "zwlr_layer_shell_v1" => {
                state.wlr_layer_shell = Some(registry.bind(name, version.min(5), qh, ()))
            }
            "wl_seat" => state.wl_seat = Some(registry.bind(name, version.min(7), qh, ())),
            "zwp_relative_pointer_manager_v1" => {
                debug!("the compositor offers relative pointer motion");
                state.relative_pointer_manager = Some(registry.bind(name, version.min(1), qh, ()))
            }
            "wl_output" => {
                // The index of the output is the data of the resource, so
                // the events of an output find their place in the list.
                let index = state.outputs.len() as u32;
                state.outputs.push(OutputInfo::default());
                let output = registry.bind(name, version.min(2), qh, index);
                state.output_resources.push(output);
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_output::WlOutput, u32> for WaylandState {
    fn event(
        state: &mut Self,
        _: &wl_output::WlOutput,
        event: wl_output::Event,
        index: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(output) = state.outputs.get_mut(*index as usize) else {
            return;
        };
        match event {
            wl_output::Event::Geometry { x, y, .. } => {
                // The position of the output in the global compositor space.
                output.x = x;
                output.y = y;
            }
            wl_output::Event::Mode {
                flags,
                width,
                height,
                ..
            } => {
                // Only the current mode describes the size of the output.
                if let WEnum::Value(flags) = flags
                    && flags.contains(wl_output::Mode::Current)
                {
                    output.mode_width = width;
                    output.mode_height = height;
                    output.update_size();
                }
            }
            wl_output::Event::Scale { factor } => {
                output.scale = factor;
                output.update_size();
            }
            _ => {}
        }
    }
}

impl Dispatch<zwlr_layer_surface_v1::ZwlrLayerSurfaceV1, WidgetId> for WaylandState {
    fn event(
        state: &mut Self,
        _: &zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
        event: zwlr_layer_surface_v1::Event,
        widget_id: &WidgetId,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_layer_surface_v1::Event::Configure {
                serial,
                width,
                height,
            } => state.handle_configure(*widget_id, serial, width, height),
            zwlr_layer_surface_v1::Event::Closed => {
                // A popup that the compositor closed is reported as a closed
                // popup, not as a closed widget.
                let is_popup = state.is_popup(*widget_id);
                state.destroy_widget(*widget_id);
                if !is_popup {
                    state.events.push_back(PlatformEvent::Closed {
                        widget_id: *widget_id,
                    });
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_callback::WlCallback, FrameRequest> for WaylandState {
    fn event(
        state: &mut Self,
        callback: &wl_callback::WlCallback,
        event: wl_callback::Event,
        data: &FrameRequest,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_callback::Event::Done { .. } = event
            && state.frame_done(data.widget, callback)
        {
            state.events.push_back(PlatformEvent::FrameReady {
                widget_id: data.widget,
            });
        }
    }
}

impl Dispatch<wl_shm::WlShm, ()> for WaylandState {
    fn event(
        _: &mut Self,
        _: &wl_shm::WlShm,
        _: <wl_shm::WlShm as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        // TODO: record supported formats.
    }
}

impl Dispatch<wl_shm_pool::WlShmPool, ()> for WaylandState {
    fn event(
        _: &mut Self,
        _: &wl_shm_pool::WlShmPool,
        _: <wl_shm_pool::WlShmPool as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_buffer::WlBuffer, BufferSlot> for WaylandState {
    fn event(
        state: &mut Self,
        buffer: &wl_buffer::WlBuffer,
        event: <wl_buffer::WlBuffer as Proxy>::Event,
        slot: &BufferSlot,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_buffer::Event::Release = event {
            state.release_buffer(*slot, buffer);
        }
    }
}

impl Dispatch<wl_surface::WlSurface, WidgetId> for WaylandState {
    fn event(
        _: &mut Self,
        _: &wl_surface::WlSurface,
        _: <wl_surface::WlSurface as Proxy>::Event,
        _: &WidgetId,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

delegate_noop!(WaylandState: ignore wl_compositor::WlCompositor);
delegate_noop!(WaylandState: ignore zwlr_layer_shell_v1::ZwlrLayerShellV1);
delegate_noop!(WaylandState: ignore ZwpRelativePointerManagerV1);

impl Dispatch<wl_seat::WlSeat, ()> for WaylandState {
    fn event(
        state: &mut Self,
        seat: &wl_seat::WlSeat,
        event: wl_seat::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        let wl_seat::Event::Capabilities {
            capabilities: WEnum::Value(capabilities),
        } = event
        else {
            return;
        };

        if capabilities.contains(wl_seat::Capability::Pointer) {
            if state.wl_pointer.is_none() {
                let pointer = seat.get_pointer(qh, ());
                // The relative pointer belongs to the pointer of the seat.
                if let Some(manager) = &state.relative_pointer_manager {
                    state.relative_pointer = Some(manager.get_relative_pointer(&pointer, qh, ()));
                    debug!("the relative pointer of the seat is ready");
                }
                state.wl_pointer = Some(pointer);
            }
        } else if let Some(pointer) = state.wl_pointer.take() {
            if let Some(relative_pointer) = state.relative_pointer.take() {
                relative_pointer.destroy();
            }
            pointer.release();
        }
    }
}

impl Dispatch<ZwpRelativePointerV1, ()> for WaylandState {
    fn event(
        state: &mut Self,
        _: &ZwpRelativePointerV1,
        event: zwp_relative_pointer_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zwp_relative_pointer_v1::Event::RelativeMotion { dx, dy, .. } = event {
            // The movement is accumulated, so a frame that carries several
            // relative motions still reports the whole movement once.
            state.movement_x += dx;
            state.movement_y += dy;
        }
    }
}

impl Dispatch<wl_pointer::WlPointer, ()> for WaylandState {
    fn event(
        state: &mut Self,
        _: &wl_pointer::WlPointer,
        event: wl_pointer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_pointer::Event::Enter {
                surface,
                surface_x,
                surface_y,
                ..
            } => {
                let surface_kind = state.surface_kind(&surface);
                let open_popups: Vec<PopupId> = state.popups.keys().copied().collect();
                let decision = state.router.enter(surface_kind, &open_popups);
                match decision {
                    EnterDecision::EnterPopup(popup_id) => {
                        // The pointer is over a popup: its events belong to
                        // the popup, not to the widget underneath.
                        state.router.set_popup_position(surface_x, surface_y);
                        state.push_popup_pointer(
                            popup_id,
                            PointerKind::Enter,
                            surface_x,
                            surface_y,
                            0,
                            state.pointer_buttons,
                        );
                    }
                    EnterDecision::OutsideClick { widget_id, close } => {
                        state.router.set_widget_position(surface_x, surface_y);
                        state.pointer_focus = Some(widget_id);
                        // The click outside closes the open popups.
                        for popup_id in close {
                            state.close_popup_surface(popup_id, true);
                        }
                        state.push_pointer(
                            widget_id,
                            PointerKind::Enter,
                            surface_x,
                            surface_y,
                            0,
                            state.pointer_buttons,
                        );
                    }
                    EnterDecision::EnterWidget(widget_id) => {
                        state.router.set_widget_position(surface_x, surface_y);
                        state.pointer_focus = Some(widget_id);
                        state.push_pointer(
                            widget_id,
                            PointerKind::Enter,
                            surface_x,
                            surface_y,
                            0,
                            state.pointer_buttons,
                        );
                    }
                    EnterDecision::None => {}
                }
            }
            wl_pointer::Event::Leave { surface, .. } => {
                let surface_kind = state.surface_kind(&surface);
                let decision = state.router.leave(surface_kind);
                match decision {
                    LeaveDecision::LeftPopup(popup_id) => {
                        let (x, y) = state.router.position(PointerTarget::Popup(popup_id));
                        state.push_popup_pointer(
                            popup_id,
                            PointerKind::Leave,
                            x,
                            y,
                            0,
                            state.pointer_buttons,
                        );
                    }
                    LeaveDecision::LeftWidget(widget_id) => {
                        let (x, y) = state.router.position(PointerTarget::Widget(widget_id));
                        if state.pointer_focus.take() == Some(widget_id) {
                            state.push_pointer(
                                widget_id,
                                PointerKind::Leave,
                                x,
                                y,
                                0,
                                state.pointer_buttons,
                            );
                        }
                        // The swallowed press belonged to the click that
                        // closed the popup: it must not swallow a later
                        // press on the same widget.
                        state.router.finish_swallow(widget_id);
                    }
                    LeaveDecision::None => {}
                }
                state.pointer_pressed = None;
            }
            wl_pointer::Event::Motion {
                surface_x,
                surface_y,
                ..
            } => {
                let target = state.router.target(state.pointer_focus);
                match target {
                    PointerTarget::Popup(popup_id) => {
                        state.router.set_popup_position(surface_x, surface_y);
                        state.push_popup_pointer(
                            popup_id,
                            PointerKind::Move,
                            surface_x,
                            surface_y,
                            0,
                            state.pointer_buttons,
                        );
                    }
                    PointerTarget::Widget(widget_id) => {
                        state.router.set_widget_position(surface_x, surface_y);
                        state.push_pointer(
                            widget_id,
                            PointerKind::Move,
                            surface_x,
                            surface_y,
                            0,
                            state.pointer_buttons,
                        );
                    }
                    PointerTarget::None => {}
                }
            }
            wl_pointer::Event::Button {
                button,
                state: button_state,
                ..
            } => {
                let (mask, dom_button) = match button {
                    BTN_LEFT => (1, 0),
                    BTN_RIGHT => (2, 2),
                    BTN_MIDDLE => (4, 1),
                    _ => return,
                };
                let pressed = match button_state {
                    WEnum::Value(wl_pointer::ButtonState::Pressed) => true,
                    WEnum::Value(wl_pointer::ButtonState::Released) => false,
                    _ => return,
                };
                if pressed {
                    state.pointer_buttons |= mask;
                } else {
                    state.pointer_buttons &= !mask;
                }

                let target = state.router.target(state.pointer_focus);
                match target {
                    // A click inside a popup belongs to the popup.
                    PointerTarget::Popup(popup_id) => {
                        let (x, y) = state.router.position(PointerTarget::Popup(popup_id));
                        let was_pressed = state.router.popup_pressed();
                        for kind in popup_button_kinds(dom_button, pressed, was_pressed) {
                            state.push_popup_pointer(
                                popup_id,
                                kind,
                                x,
                                y,
                                dom_button,
                                state.pointer_buttons,
                            );
                        }
                        if dom_button == 0 {
                            state.router.set_popup_pressed(pressed);
                        }
                    }
                    PointerTarget::Widget(widget_id) => {
                        let (x, y) = state.router.position(PointerTarget::Widget(widget_id));
                        if state.router.swallows(widget_id) {
                            // The press closed the popup: it belongs to the
                            // outside click and not to the widget.
                            if !pressed {
                                state.router.finish_swallow(widget_id);
                            }
                            return;
                        }

                        if pressed {
                            state.push_pointer(
                                widget_id,
                                PointerKind::Down,
                                x,
                                y,
                                dom_button,
                                state.pointer_buttons,
                            );

                            if dom_button == 0 {
                                state.pointer_pressed = Some(widget_id);
                            } else if dom_button == 2 {
                                state.push_pointer(
                                    widget_id,
                                    PointerKind::ContextMenu,
                                    x,
                                    y,
                                    dom_button,
                                    state.pointer_buttons,
                                );
                            }
                        } else {
                            state.push_pointer(
                                widget_id,
                                PointerKind::Up,
                                x,
                                y,
                                dom_button,
                                state.pointer_buttons,
                            );

                            if dom_button == 0 && state.pointer_pressed == Some(widget_id) {
                                state.push_pointer(
                                    widget_id,
                                    PointerKind::Click,
                                    x,
                                    y,
                                    dom_button,
                                    state.pointer_buttons,
                                );
                            }
                            if dom_button == 0 {
                                state.pointer_pressed = None;
                            }
                        }
                    }
                    PointerTarget::None => {}
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(width: u32, height: u32, anchor: u32) -> WidgetSpec {
        WidgetSpec {
            width,
            height,
            anchor,
            ..WidgetSpec::default()
        }
    }

    #[test]
    fn a_new_size_is_requested_from_the_compositor() {        let sent = spec(100, 100, ANCHOR_TOP);
        assert!(needs_geometry_request(&sent, &spec(200, 100, ANCHOR_TOP)));
    }

    #[test]
    fn a_moved_surface_is_requested_as_well() {
        let sent = spec(100, 100, ANCHOR_TOP);
        assert!(needs_geometry_request(&sent, &spec(100, 100, ANCHOR_BOTTOM)));
    }

    #[test]
    fn an_unchanged_configuration_is_not_requested_again() {
        let sent = spec(100, 100, ANCHOR_TOP);
        assert!(!needs_geometry_request(&sent, &spec(100, 100, ANCHOR_TOP)));
    }

    #[test]
    fn an_anchored_surface_sits_at_its_margin() {
        let (x, y) = origin_in_output(
            ANCHOR_TOP | ANCHOR_LEFT,
            30,
            0,
            40,
            0,
            100.0,
            50.0,
            1920.0,
            1080.0,
        );
        assert_eq!((x, y), (30.0, 40.0));
    }

    #[test]
    fn an_opposite_anchor_counts_from_the_other_edge() {
        let (x, y) = origin_in_output(
            ANCHOR_BOTTOM | ANCHOR_RIGHT,
            0,
            30,
            0,
            40,
            100.0,
            50.0,
            1920.0,
            1080.0,
        );
        assert_eq!((x, y), (1920.0 - 30.0 - 100.0, 1080.0 - 40.0 - 50.0));
    }

    #[test]
    fn a_surface_without_an_anchor_is_centered() {
        let (x, y) = origin_in_output(0, 0, 0, 0, 0, 100.0, 50.0, 1920.0, 1080.0);
        assert_eq!((x, y), ((1920.0 - 100.0) / 2.0, (1080.0 - 50.0) / 2.0));
    }

    #[test]
    fn a_stretched_surface_starts_at_its_margin() {
        // A surface with a zero dimension is stretched between both
        // opposite edges, so it starts at the margin of the first edge.
        let (x, y) = origin_in_output(
            ANCHOR_TOP | ANCHOR_LEFT | ANCHOR_RIGHT,
            10,
            20,
            5,
            0,
            1890.0,
            50.0,
            1920.0,
            1080.0,
        );
        assert_eq!((x, y), (10.0, 5.0));
    }

    #[test]
    fn a_leave_of_a_popup_surface_clears_the_pointer() {
        let mut router = PointerRouter::default();
        let decision = router.enter(SurfaceKind::Popup(42), &[]);
        assert_eq!(decision, EnterDecision::EnterPopup(42));
        assert_eq!(router.pointer_in_popup, Some(42));

        let decision = router.leave(SurfaceKind::Popup(42));
        assert_eq!(decision, LeaveDecision::LeftPopup(42));
        assert_eq!(router.pointer_in_popup, None);
    }

    #[test]
    fn a_leave_of_a_widget_surface_keeps_the_pointer_in_the_popup() {
        let mut router = PointerRouter::default();
        router.enter(SurfaceKind::Popup(42), &[]);

        let decision = router.leave(SurfaceKind::Widget(7));
        assert_eq!(decision, LeaveDecision::LeftWidget(7));
        assert_eq!(router.pointer_in_popup, Some(42));
    }

    #[test]
    fn the_position_of_a_widget_does_not_leak_into_a_popup() {
        let mut router = PointerRouter::default();
        router.set_widget_position(10.0, 20.0);
        router.set_popup_position(3.0, 4.0);

        let target = router.target(Some(7));
        assert_eq!(target, PointerTarget::Widget(7));
        assert_eq!(router.position(target), (10.0, 20.0));

        router.enter(SurfaceKind::Popup(42), &[]);
        let target = router.target(Some(7));
        assert_eq!(target, PointerTarget::Popup(42));
        assert_eq!(router.position(target), (3.0, 4.0));
    }

    #[test]
    fn a_click_outside_a_popup_closes_it_and_swallows_the_press() {
        let mut router = PointerRouter::default();
        router.enter(SurfaceKind::Popup(42), &[]);

        let decision = router.enter(SurfaceKind::Widget(7), &[42]);
        assert_eq!(
            decision,
            EnterDecision::OutsideClick {
                widget_id: 7,
                close: vec![42],
            }
        );
        assert!(router.swallows(7));

        // The press is swallowed, the release ends the swallowing.
        router.finish_swallow(7);
        assert!(!router.swallows(7));
    }

    #[test]
    fn an_enter_without_an_open_popup_does_not_swallow_the_press() {
        let mut router = PointerRouter::default();
        let decision = router.enter(SurfaceKind::Widget(7), &[]);
        assert_eq!(decision, EnterDecision::EnterWidget(7));
        assert!(!router.swallows(7));
    }

    #[test]
    fn a_closed_popup_does_not_take_the_pointer_of_another_popup() {
        let mut router = PointerRouter::default();
        router.enter(SurfaceKind::Popup(42), &[]);

        router.forget_popup(43);
        assert_eq!(router.pointer_in_popup, Some(42));

        router.forget_popup(42);
        assert_eq!(router.pointer_in_popup, None);
    }

    #[test]
    fn a_popup_reports_the_same_kinds_as_a_widget() {
        assert_eq!(popup_button_kinds(0, true, false), vec![PointerKind::Down]);
        assert_eq!(
            popup_button_kinds(2, true, false),
            vec![PointerKind::Down, PointerKind::ContextMenu]
        );
        assert_eq!(
            popup_button_kinds(0, false, true),
            vec![PointerKind::Up, PointerKind::Click]
        );
        assert_eq!(popup_button_kinds(0, false, false), vec![PointerKind::Up]);
    }
}
