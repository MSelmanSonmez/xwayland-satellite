//! X cursor images: named shapes for theme cursors, and the rest at the scale of the window
//! under the pointer.
//!
//! Xwayland copies an X cursor into a wl_shm buffer of the image's pixel size and hands it to
//! `wl_pointer.set_cursor` with buffer scale 1 and the hotspot in image pixels. X pixels are the
//! output's physical pixels here (an X window of `w` pixels gets a viewport of `w / scale`), so a
//! cursor passed through unchanged is shown as `size` logical pixels: a 32 pixel image becomes 40
//! physical pixels at scale 1.25, upscaled and blurry. Like windows, the cursor surface gets a
//! viewport of `size / scale` and the hotspot is divided by the scale, so the image is drawn one
//! image pixel per screen pixel. At scale 1 nothing changes.
//!
//! The image is only as large as the size the X application loaded, though. When it is an image
//! of a configured cursor theme (`cursor_theme`), the compositor is told the shape through
//! `wp_cursor_shape_v1` instead, and draws it like the cursor of any Wayland client.
//! Xwayland sends `set_cursor` before it attaches the image, so with shapes available the
//! request waits for the cursor surface's commit. A surface which is not shown gets no frame
//! callbacks from the compositor, and Xwayland sends no further cursor until the last one is
//! answered, so the callback of a named cursor is answered here.

use crate::cursor_theme::{CursorThemes, ImageKey, MAX_SIDE};
use hecs::{Entity, World};
use std::fs::File;
use std::os::unix::fs::FileExt;
use std::sync::Arc;
use wayland_client::{QueueHandle, protocol as client};
use wayland_protocols::wp::cursor_shape::v1::client::{
    wp_cursor_shape_device_v1::{Shape, WpCursorShapeDeviceV1},
    wp_cursor_shape_manager_v1::WpCursorShapeManagerV1,
};
use wayland_protocols::wp::viewporter::client::wp_viewport::WpViewport;
use wayland_server::protocol::wl_callback::WlCallback;

use super::clientside::MyWorld;

/// Most buffers whose pool stays open until their pixels have been looked at.
const MAX_UNREAD_BUFFERS: usize = 384;

/// Pixel size of a wl_shm buffer, recorded when it is created.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(super) struct BufferSize {
    pub width: i32,
    pub height: i32,
}

/// The pixels of a wl_shm buffer small enough to be a cursor: where they are until first
/// shown as one, then what they were.
pub(super) enum CursorPixels {
    Unread {
        file: Arc<File>,
        offset: u64,
        stride: i32,
    },
    Read(Option<ImageKey>),
}

/// The buffer last attached to a surface and its size (`None`: a null or non wl_shm buffer).
pub(super) struct AttachedBuffer(pub Option<(Entity, BufferSize)>);

/// A surface Xwayland uses as pointer cursor: the scale of the window under the pointer when
/// it was set, and the viewport destination sent for it (`None`: unset).
pub(super) struct CursorSurface {
    scale: f64,
    destination: Option<(i32, i32)>,
    pending: Option<PendingCursor>,
}

/// A `set_cursor` which waits for the surface's commit.
struct PendingCursor {
    pointer: Entity,
    serial: u32,
    hotspot: (i32, i32),
    frame: Option<WlCallback>,
}

/// The host's cursor shape device of a pointer.
pub(super) struct PointerShape {
    device: WpCursorShapeDeviceV1,
    /// Serial and shape last named, while that is what the pointer shows.
    named: Option<(u32, Shape)>,
    /// The cursor surface holding this pointer's pending request.
    waiting: Option<Entity>,
}

impl PointerShape {
    pub fn new(
        manager: &WpCursorShapeManagerV1,
        pointer: &client::wl_pointer::WlPointer,
        qh: &QueueHandle<MyWorld>,
    ) -> Self {
        Self {
            device: manager.get_pointer(pointer, qh, ()),
            named: None,
            waiting: None,
        }
    }

    pub fn destroy(self) {
        self.device.destroy();
    }
}

/// `scale` when it needs the cursor to be resized (finite, positive, not 1).
fn effective_scale(scale: f64) -> Option<f64> {
    (scale.is_finite() && scale > 0.0 && (scale - 1.0).abs() > 1e-9).then_some(scale)
}

/// Viewport destination (logical size) of a cursor image of `buffer` pixels at `scale`;
/// `None` leaves the destination unset (scale 1, no buffer yet).
pub(super) fn cursor_destination(buffer: Option<BufferSize>, scale: f64) -> Option<(i32, i32)> {
    let scale = effective_scale(scale)?;
    let buffer = buffer.filter(|b| b.width > 0 && b.height > 0)?;
    let side = |pixels: i32| ((f64::from(pixels) / scale).round() as i32).max(1);
    Some((side(buffer.width), side(buffer.height)))
}

/// `set_cursor` hotspot (logical) of an X hotspot in image pixels at `scale`.
pub(super) fn cursor_hotspot(x: i32, y: i32, scale: f64) -> (i32, i32) {
    match effective_scale(scale) {
        None => (x, y),
        Some(scale) => (
            (f64::from(x) / scale).round() as i32,
            (f64::from(y) / scale).round() as i32,
        ),
    }
}

/// Marks `surface` as a cursor shown at `scale` and updates its viewport.
pub(super) fn set_cursor_surface(world: &mut World, surface: Entity, scale: f64) {
    if !world.contains(surface) {
        return;
    }
    let known = match world.get::<&mut CursorSurface>(surface) {
        Ok(mut cursor) => {
            cursor.scale = scale;
            true
        }
        Err(_) => false,
    };
    if !known {
        let _ = world.insert_one(
            surface,
            CursorSurface {
                scale,
                destination: None,
                pending: None,
            },
        );
    }
    update_cursor_viewport(world, surface);
}

/// Sends the viewport destination of cursor surface `surface` for its buffer and scale when it
/// changed. Not a cursor surface (or no viewport): nothing.
pub(super) fn update_cursor_viewport(world: &World, surface: Entity) {
    let Ok(mut query) =
        world.query_one::<(&mut CursorSurface, &WpViewport, Option<&AttachedBuffer>)>(surface)
    else {
        return;
    };
    let Some((cursor, viewport, buffer)) = query.get() else {
        return;
    };
    let next = cursor_destination(buffer.and_then(|b| b.0).map(|b| b.1), cursor.scale);
    if next != cursor.destination {
        let (width, height) = next.unwrap_or((-1, -1));
        viewport.set_destination(width, height);
        cursor.destination = next;
    }
}

/// Keeps the pool of a new wl_shm buffer which could be a cursor image (ARGB8888, small).
pub(super) fn cursor_pixels(
    world: &World,
    file: &Arc<File>,
    size: BufferSize,
    offset: i32,
    stride: i32,
    argb8888: bool,
) -> Option<CursorPixels> {
    let side = 1..=MAX_SIDE;
    if !argb8888 || !side.contains(&size.width) || !side.contains(&size.height) {
        return None;
    }
    let offset = u64::try_from(offset).ok()?;
    if stride < size.width * 4 {
        return None;
    }
    let unread = world
        .query::<&CursorPixels>()
        .iter()
        .filter(|(_, pixels)| matches!(pixels, CursorPixels::Unread { .. }))
        .count();
    (unread < MAX_UNREAD_BUFFERS).then(|| CursorPixels::Unread {
        file: file.clone(),
        offset,
        stride,
    })
}

/// What the image in `buffer` is. A cursor's image never changes, so it is read once.
fn image_key(world: &World, buffer: Entity, size: BufferSize) -> Option<ImageKey> {
    let mut pixels = world.get::<&mut CursorPixels>(buffer).ok()?;
    let key = match &*pixels {
        CursorPixels::Read(key) => return *key,
        CursorPixels::Unread {
            file,
            offset,
            stride,
        } => read_image(file, *offset, *stride, size),
    };
    *pixels = CursorPixels::Read(key);
    key
}

/// Read rather than mapped: a short or unreadable pool is then an error, not a fault.
fn read_image(file: &File, offset: u64, stride: i32, size: BufferSize) -> Option<ImageKey> {
    let row = size.width as usize * 4;
    let mut pixels = vec![0; row * size.height as usize];
    for (line, chunk) in (0u64..).zip(pixels.chunks_exact_mut(row)) {
        file.read_exact_at(chunk, offset.checked_add(line * stride as u64)?)
            .ok()?;
    }
    ImageKey::new(size.width, size.height, &pixels)
}

/// Forwards a held `set_cursor` request's frame callback, for a request which is dropped.
fn forget_pending(world: &World, surface: Entity, qh: &QueueHandle<MyWorld>) {
    let Ok(mut cursor) = world.get::<&mut CursorSurface>(surface) else {
        return;
    };
    let Some(frame) = cursor.pending.take().and_then(|pending| pending.frame) else {
        return;
    };
    if let Ok(host) = world.get::<&client::wl_surface::WlSurface>(surface) {
        host.frame(qh, frame);
    }
}

/// Xwayland's `set_cursor`, with the hotspot already logical. Sent on at once unless the
/// image might turn out to be a theme cursor, which is only known at the commit.
pub(super) fn request_cursor(
    world: &World,
    qh: &QueueHandle<MyWorld>,
    themes: &CursorThemes,
    pointer: Entity,
    serial: u32,
    surface: Option<Entity>,
    hotspot: (i32, i32),
) {
    let mut shape = world.get::<&mut PointerShape>(pointer).ok();
    let waiting = shape.as_mut().and_then(|shape| shape.waiting.take());
    if let Some(waiting) = waiting.filter(|waiting| Some(*waiting) != surface) {
        forget_pending(world, waiting, qh);
    }

    if let (Some(shape), Some(surface)) = (shape.as_mut(), surface) {
        let cursor = (!themes.is_empty())
            .then(|| world.get::<&mut CursorSurface>(surface).ok())
            .flatten();
        if let Some(mut cursor) = cursor {
            let frame = cursor.pending.take().and_then(|pending| pending.frame);
            cursor.pending = Some(PendingCursor {
                pointer,
                serial,
                hotspot,
                frame,
            });
            shape.waiting = Some(surface);
            return;
        }
    }

    if let Some(shape) = shape.as_mut() {
        shape.named = None;
    }
    let host_surface = surface.map(|surface| {
        world
            .get::<&client::wl_surface::WlSurface>(surface)
            .unwrap()
    });
    world
        .get::<&client::wl_pointer::WlPointer>(pointer)
        .unwrap()
        .set_cursor(serial, host_surface.as_deref(), hotspot.0, hotspot.1);
}

/// Takes the frame callback of a surface whose `set_cursor` is pending; otherwise gives it
/// back for the host to answer.
pub(super) fn hold_frame(
    world: &World,
    surface: Entity,
    callback: WlCallback,
) -> Option<WlCallback> {
    let Ok(mut cursor) = world.get::<&mut CursorSurface>(surface) else {
        return Some(callback);
    };
    match cursor.pending.as_mut() {
        Some(pending) => {
            pending.frame = Some(callback);
            None
        }
        None => Some(callback),
    }
}

/// Decides a pending `set_cursor`, before the commit is sent on.
pub(super) fn commit_cursor(
    world: &World,
    qh: &QueueHandle<MyWorld>,
    themes: &CursorThemes,
    surface: Entity,
) {
    let Some(pending) = world
        .get::<&mut CursorSurface>(surface)
        .ok()
        .and_then(|mut cursor| cursor.pending.take())
    else {
        return;
    };
    let Ok(mut pointer_shape) = world.get::<&mut PointerShape>(pending.pointer) else {
        return;
    };
    pointer_shape.waiting = None;

    let shape = world
        .get::<&AttachedBuffer>(surface)
        .ok()
        .and_then(|attached| attached.0)
        .and_then(|(buffer, size)| image_key(world, buffer, size))
        .and_then(|key| themes.lookup(&key));

    if let Some(shape) = shape {
        // Naming the shape again would restart its animation.
        if pointer_shape.named != Some((pending.serial, shape)) {
            pointer_shape.device.set_shape(pending.serial, shape);
            pointer_shape.named = Some((pending.serial, shape));
        }
        if let Some(frame) = pending.frame {
            frame.done(0);
        }
        return;
    }

    pointer_shape.named = None;
    let host_surface = world
        .get::<&client::wl_surface::WlSurface>(surface)
        .unwrap();
    world
        .get::<&client::wl_pointer::WlPointer>(pending.pointer)
        .unwrap()
        .set_cursor(
            pending.serial,
            Some(&host_surface),
            pending.hotspot.0,
            pending.hotspot.1,
        );
    if let Some(frame) = pending.frame {
        host_surface.frame(qh, frame);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn square(side: i32) -> Option<BufferSize> {
        Some(BufferSize {
            width: side,
            height: side,
        })
    }

    #[test]
    fn destination_is_the_logical_size_of_the_image() {
        assert_eq!(cursor_destination(square(40), 1.25), Some((32, 32)));
        assert_eq!(cursor_destination(square(30), 1.25), Some((24, 24)));
        assert_eq!(cursor_destination(square(64), 2.0), Some((32, 32)));
        assert_eq!(cursor_destination(square(48), 1.5), Some((32, 32)));
    }

    #[test]
    fn destination_rounds_to_the_nearest_logical_pixel() {
        // 32 / 1.25 = 25.6, 42 / 1.25 = 33.6, 36 / 1.25 = 28.8
        assert_eq!(cursor_destination(square(32), 1.25), Some((26, 26)));
        assert_eq!(cursor_destination(square(42), 1.25), Some((34, 34)));
        assert_eq!(
            cursor_destination(
                Some(BufferSize {
                    width: 36,
                    height: 1
                }),
                1.25
            ),
            Some((29, 1)),
            "never below one pixel"
        );
    }

    #[test]
    fn destination_is_unset_at_scale_1_and_without_a_buffer() {
        assert_eq!(cursor_destination(square(32), 1.0), None);
        assert_eq!(cursor_destination(None, 1.25), None);
        assert_eq!(cursor_destination(square(0), 1.25), None);
        for bad in [0.0, -1.25, f64::NAN, f64::INFINITY] {
            assert_eq!(cursor_destination(square(32), bad), None, "scale {bad}");
        }
    }

    #[test]
    fn hotspot_is_divided_by_the_scale() {
        assert_eq!(cursor_hotspot(5, 10, 1.25), (4, 8));
        assert_eq!(cursor_hotspot(10, 6, 2.0), (5, 3));
        // 3 / 1.25 = 2.4, 7 / 1.25 = 5.6
        assert_eq!(cursor_hotspot(3, 7, 1.25), (2, 6));
        assert_eq!(cursor_hotspot(3, 4, 1.0), (3, 4));
        assert_eq!(cursor_hotspot(3, 4, f64::NAN), (3, 4));
    }
}
