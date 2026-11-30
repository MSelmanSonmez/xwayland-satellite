//! `zwp_xwayland_keyboard_grab_manager_v1`: when an X client grabs the
//! keyboard (a virtual machine, a remote desktop), Xwayland asks us to grab it
//! for the window's surface. We inhibit the compositor's shortcuts for that
//! surface until Xwayland destroys the grab or the surface.

use super::*;
use wayland_protocols::wp::keyboard_shortcuts_inhibit::zv1::client::zwp_keyboard_shortcuts_inhibitor_v1::ZwpKeyboardShortcutsInhibitorV1;
use wayland_protocols::xwayland::keyboard_grab::zv1::server::{
    zwp_xwayland_keyboard_grab_manager_v1::{self, ZwpXwaylandKeyboardGrabManagerV1},
    zwp_xwayland_keyboard_grab_v1::{self, ZwpXwaylandKeyboardGrabV1},
};
use wayland_server::{DataInit, Dispatch, GlobalDispatch, New, backend::ClientId};

/// The surface and seat entities of a grab.
type GrabKey = (Entity, Entity);
type Inhibitors = HashMap<GrabKey, (ZwpKeyboardShortcutsInhibitorV1, u32)>;

pub(super) fn end_surface_grabs(inhibitors: &mut Inhibitors, surface: Entity) {
    inhibitors.retain(|(grabbed, _), (inhibitor, _)| {
        let keep = *grabbed != surface;
        if !keep {
            inhibitor.destroy();
        }
        keep
    });
}

impl<S: X11Selection> InnerServerState<S> {
    /// The compositor allows one inhibitor per surface and seat, so further
    /// grabs of the same pair only count.
    fn begin_grab(&mut self, key @ (surface, seat): GrabKey) {
        if let Some((_, count)) = self.inhibitors.get_mut(&key) {
            *count += 1;
            return;
        }
        let Some(manager) = &self.shortcuts_inhibit else {
            return;
        };
        let (Ok(surface), Ok(seat)) = (
            self.world.get::<&client::wl_surface::WlSurface>(surface),
            self.world.get::<&client::wl_seat::WlSeat>(seat),
        ) else {
            warn!("keyboard grab of a surface or seat that is gone");
            return;
        };
        debug!("keyboard grabbed: inhibiting shortcuts for {:?}", *surface);
        let inhibitor = manager.inhibit_shortcuts(&surface, &seat, &self.qh, ());
        self.inhibitors.insert(key, (inhibitor, 1));
    }

    fn end_grab(&mut self, key: GrabKey) {
        let Some((inhibitor, count)) = self.inhibitors.get_mut(&key) else {
            // Its surface went first.
            return;
        };
        *count -= 1;
        if *count == 0 {
            debug!("keyboard grab released");
            inhibitor.destroy();
            self.inhibitors.remove(&key);
        }
    }
}

impl<S: X11Selection> GlobalDispatch<ZwpXwaylandKeyboardGrabManagerV1, ()> for InnerServerState<S> {
    fn bind(
        _: &mut Self,
        _: &DisplayHandle,
        _: &wayland_server::Client,
        resource: New<ZwpXwaylandKeyboardGrabManagerV1>,
        _: &(),
        data_init: &mut DataInit<'_, Self>,
    ) {
        data_init.init(resource, ());
    }
}

impl<S: X11Selection> Dispatch<ZwpXwaylandKeyboardGrabManagerV1, ()> for InnerServerState<S> {
    fn request(
        state: &mut Self,
        _: &wayland_server::Client,
        _: &ZwpXwaylandKeyboardGrabManagerV1,
        request: zwp_xwayland_keyboard_grab_manager_v1::Request,
        _: &(),
        _: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        use zwp_xwayland_keyboard_grab_manager_v1::Request;
        match request {
            Request::GrabKeyboard { id, surface, seat } => {
                let key: GrabKey = (
                    surface.data().copied().unwrap(),
                    seat.data().copied().unwrap(),
                );
                data_init.init(id, key);
                state.begin_grab(key);
            }
            Request::Destroy => {}
            _ => unreachable!(),
        }
    }
}

impl<S: X11Selection> Dispatch<ZwpXwaylandKeyboardGrabV1, GrabKey> for InnerServerState<S> {
    fn request(
        _: &mut Self,
        _: &wayland_server::Client,
        _: &ZwpXwaylandKeyboardGrabV1,
        request: zwp_xwayland_keyboard_grab_v1::Request,
        _: &GrabKey,
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
        match request {
            zwp_xwayland_keyboard_grab_v1::Request::Destroy => {}
            _ => unreachable!(),
        }
    }

    /// Also runs when Xwayland disconnects.
    fn destroyed(state: &mut Self, _: ClientId, _: &ZwpXwaylandKeyboardGrabV1, key: &GrabKey) {
        state.end_grab(*key);
    }
}
