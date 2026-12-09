//! X cursor images at the scale of the window under the pointer.
//!
//! Xwayland copies an X cursor into a wl_shm buffer of the image's pixel size and hands it to
//! `wl_pointer.set_cursor` with buffer scale 1 and the hotspot in image pixels. X pixels are the
//! output's physical pixels here (an X window of `w` pixels gets a viewport of `w / scale`), so a
//! cursor passed through unchanged is shown as `size` logical pixels: a 32 pixel image becomes 40
//! physical pixels at scale 1.25, upscaled and blurry. Like windows, the cursor surface gets a
//! viewport of `size / scale` and the hotspot is divided by the scale, so the image is drawn one
//! image pixel per screen pixel. At scale 1 nothing changes.

use hecs::{Entity, World};
use wayland_protocols::wp::viewporter::client::wp_viewport::WpViewport;

/// Pixel size of a wl_shm buffer, recorded when it is created.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(super) struct BufferSize {
    pub width: i32,
    pub height: i32,
}

/// Size of the buffer last attached to a surface (`None`: a null or non wl_shm buffer).
pub(super) struct AttachedBuffer(pub Option<BufferSize>);

/// A surface Xwayland uses as pointer cursor: the scale of the window under the pointer when
/// it was set, and the viewport destination sent for it (`None`: unset).
pub(super) struct CursorSurface {
    scale: f64,
    destination: Option<(i32, i32)>,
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
    let next = cursor_destination(buffer.and_then(|b| b.0), cursor.scale);
    if next != cursor.destination {
        let (width, height) = next.unwrap_or((-1, -1));
        viewport.set_destination(width, height);
        cursor.destination = next;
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
