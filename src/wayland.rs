use std::{
    io,
    os::fd::AsRawFd,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use wayland_client::{
    Connection, Dispatch, Proxy, QueueHandle, WEnum, delegate_noop,
    globals::{GlobalListContents, registry_queue_init},
    protocol::{
        wl_buffer, wl_callback, wl_compositor, wl_keyboard, wl_output, wl_pointer, wl_region,
        wl_registry, wl_seat, wl_shm, wl_shm_pool, wl_subcompositor, wl_subsurface, wl_surface,
    },
};
use wayland_protocols::{
    wp::{
        cursor_shape::v1::client::{wp_cursor_shape_device_v1, wp_cursor_shape_manager_v1},
        fractional_scale::v1::client::{wp_fractional_scale_manager_v1, wp_fractional_scale_v1},
        viewporter::client::{wp_viewport, wp_viewporter},
    },
    xdg::xdg_output::zv1::client::{zxdg_output_manager_v1, zxdg_output_v1},
};
use wayland_protocols_wlr::layer_shell::v1::client::{zwlr_layer_shell_v1, zwlr_layer_surface_v1};
use xkbcommon::xkb;

use crate::{
    Args,
    app::App,
    clipboard::Clipboard,
    surface::{Failure, Globals, LayerRole, Output},
};

pub fn run(args: Args) -> Result<(), Failure> {
    let connection = Connection::connect_to_env()?;
    let (registry, mut events) = registry_queue_init::<App>(&connection)?;
    let queue = events.handle();
    let globals = Globals {
        compositor: registry.bind(&queue, 4..=6, ())?,
        subcompositor: registry.bind(&queue, 1..=1, ())?,
        shm: registry.bind(&queue, 1..=1, ())?,
        shell: registry.bind(&queue, 1..=4, ()).map_err(|error| {
            io::Error::other(format!(
                "Compositor must support zwlr_layer_shell_v1 ({error})"
            ))
        })?,
        viewporter: registry.bind(&queue, 1..=1, ()).map_err(|error| {
            io::Error::other(format!("Compositor must support wp_viewporter ({error})"))
        })?,
        fractional: registry.bind(&queue, 1..=1, ()).ok(),
    };

    gtk::init()?;
    let mut app = App::new(args.config(), args, Clipboard::new(&registry, &queue));
    app.globals = Some(globals);
    app.xdg_output = registry.bind(&queue, 1..=3, ()).ok();
    app.cursor_manager = registry.bind(&queue, 1..=1, ()).ok();
    if app.cursor_manager.is_none()
        && let Some(globals) = &app.globals
        && let Ok(mut theme) =
            wayland_cursor::CursorTheme::load(&connection, globals.shm.clone(), 24)
        && let Some(cursor) = theme.get_cursor("left_ptr")
    {
        app.cursor_fallback = Some((
            globals.compositor.create_surface(&queue, ()),
            cursor[0].clone(),
        ));
    }

    for global in registry.contents().clone_list() {
        app.bind(
            registry.registry(),
            global.name,
            &global.interface,
            global.version,
            &queue,
        );
    }

    let context = gtk::glib::MainContext::default();
    let backend = connection.backend();
    loop {
        for _ in 0..32 {
            if !context.iteration(false) {
                break;
            }
        }

        events.dispatch_pending(&mut app)?;
        app.tick(&queue)?;
        let mut flags = libc::POLLIN;
        match events.flush() {
            Ok(()) => {}
            Err(wayland_client::backend::WaylandError::Io(error))
                if error.kind() == io::ErrorKind::WouldBlock =>
            {
                flags |= libc::POLLOUT;
            }
            Err(error) => return Err(error.into()),
        }

        let Some(read) = events.prepare_read() else {
            continue;
        };

        let mut fd = libc::pollfd {
            fd: backend.poll_fd().as_raw_fd(),
            events: flags,
            revents: 0,
        };

        // The backend owns the descriptor and the read guard keeps its event state synchronized.
        let ready = unsafe { libc::poll(&mut fd, 1, 16) };
        if ready < 0 {
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error.into());
            }
        }

        if fd.revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0 {
            match read.read() {
                Ok(_) => {}
                Err(wayland_client::backend::WaylandError::Io(error))
                    if matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                    ) => {}
                Err(error) => return Err(error.into()),
            }
        }
    }
}

impl App {
    fn bind(
        &mut self,
        registry: &wl_registry::WlRegistry,
        name: u32,
        interface: &str,
        version: u32,
        queue: &QueueHandle<Self>,
    ) {
        if interface == "wl_output" && !self.outputs.contains_key(&name) {
            let proxy = registry.bind(name, version.min(4), queue, name);
            self.outputs.insert(
                name,
                Output {
                    proxy,
                    ext: None,
                    name: format!("output-{name}"),
                    geometry: [0; 2],
                    logical: None,
                    logical_size: None,
                    mode: None,
                    rotated: false,
                    integer: 1,
                    fractional: None,
                    layer: None,
                    closed: false,
                },
            );
        } else if interface == "wl_seat" && self.seat.is_none() {
            self.seat = Some((name, registry.bind(name, version.min(7), queue, ())));
        }
    }

    fn remove_pointer(&mut self) {
        if let Some(cursor) = self.cursor.take() {
            cursor.destroy();
        }

        if let Some(pointer) = self.pointer.take()
            && pointer.version() >= 3
        {
            pointer.release();
        }

        self.leave();
        self.cancel_gesture();
    }

    fn remove_keyboard(&mut self) {
        if let Some(keyboard) = self.keyboard.take()
            && keyboard.version() >= 3
        {
            keyboard.release();
        }

        self.keymap = None;
        self.keyboard_focused = false;
        self.dirty = true;
    }
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for App {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        globals: &GlobalListContents,
        _: &Connection,
        queue: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } => state.bind(registry, name, &interface, version, queue),
            wl_registry::Event::GlobalRemove { name } => {
                if state.outputs.remove(&name).is_some() {
                    state.reload_layout = true;
                    if state.pointer_screen == Some(name) {
                        state.leave();
                    }
                }

                if state.seat.as_ref().is_some_and(|(id, _)| *id == name) {
                    state.remove_pointer();
                    state.remove_keyboard();
                    if let Some((_, seat)) = state.seat.take()
                        && seat.version() >= 5
                    {
                        seat.release();
                    }

                    if let Some(seat) = globals
                        .clone_list()
                        .into_iter()
                        .find(|global| global.interface == "wl_seat")
                    {
                        state.bind(registry, seat.name, &seat.interface, seat.version, queue);
                    }
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_output::WlOutput, u32> for App {
    fn event(
        state: &mut Self,
        _: &wl_output::WlOutput,
        event: wl_output::Event,
        id: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(output) = state.outputs.get_mut(id) else {
            return;
        };

        match event {
            wl_output::Event::Geometry {
                x, y, transform, ..
            } => {
                if output.geometry != [x, y] {
                    output.geometry = [x, y];
                    state.reload_layout |= output.logical.is_none();
                }

                use wl_output::Transform;
                output.rotated = matches!(
                    transform,
                    WEnum::Value(
                        Transform::_90
                            | Transform::_270
                            | Transform::Flipped90
                            | Transform::Flipped270
                    )
                );
                state.dirty = true;
            }
            wl_output::Event::Mode {
                flags: WEnum::Value(flags),
                width,
                height,
                ..
            } if flags.contains(wl_output::Mode::Current) => {
                output.mode = Some([width, height]);
                state.dirty = true;
            }
            wl_output::Event::Name { name } if name != output.name => {
                output.name = name;
                state.reload_layout = true;
            }
            wl_output::Event::Scale { factor } => {
                output.integer = factor.clamp(1, 8) as u32;
                state.dirty = true;
            }
            _ => {}
        }
    }
}

impl Dispatch<zxdg_output_v1::ZxdgOutputV1, u32> for App {
    fn event(
        state: &mut Self,
        _: &zxdg_output_v1::ZxdgOutputV1,
        event: zxdg_output_v1::Event,
        id: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(output) = state.outputs.get_mut(id) else {
            return;
        };

        match event {
            zxdg_output_v1::Event::LogicalPosition { x, y } if output.logical != Some([x, y]) => {
                output.logical = Some([x, y]);
                state.reload_layout = true;
            }
            zxdg_output_v1::Event::LogicalSize { width, height } => {
                output.logical_size = Some([width, height]);
                state.dirty = true;
            }
            zxdg_output_v1::Event::Name { name } if name != output.name => {
                output.name = name;
                state.reload_layout = true;
            }
            _ => {}
        }
    }
}

impl Dispatch<zwlr_layer_surface_v1::ZwlrLayerSurfaceV1, LayerRole> for App {
    fn event(
        state: &mut Self,
        surface: &zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
        event: zwlr_layer_surface_v1::Event,
        kind: &LayerRole,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let LayerRole::Desktop(id) = kind else {
            match event {
                zwlr_layer_surface_v1::Event::Configure {
                    serial,
                    width,
                    height,
                } => {
                    surface.ack_configure(serial);
                    if let Some(layer) = state
                        .rename
                        .as_mut()
                        .and_then(|rename| rename.layer.as_mut())
                        && layer.role == *surface
                    {
                        layer.resize([
                            width.clamp(1, 65_535) as i32,
                            height.clamp(1, 65_535) as i32,
                        ]);
                        state.dirty = true;
                    }
                }
                zwlr_layer_surface_v1::Event::Closed
                    if state
                        .rename
                        .as_ref()
                        .and_then(|rename| rename.layer.as_ref())
                        .is_some_and(|layer| layer.role == *surface) =>
                {
                    state.cancel_rename();
                }
                _ => {}
            }

            return;
        };

        let Some(output) = state.outputs.get_mut(id) else {
            return;
        };

        match event {
            zwlr_layer_surface_v1::Event::Configure {
                serial,
                width,
                height,
            } => {
                surface.ack_configure(serial);
                if let Some(layer) = &mut output.layer {
                    let size = [
                        width.clamp(1, 65_535) as i32,
                        height.clamp(1, 65_535) as i32,
                    ];

                    if layer.size != size {
                        layer.resize(size);
                        state.reload_layout = true;
                    }
                }
            }
            zwlr_layer_surface_v1::Event::Closed => {
                output.closed = true;
                output.layer.take();
                state.reload_layout = true;
                if state.pointer_screen == Some(*id) {
                    state.leave();
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<wp_fractional_scale_v1::WpFractionalScaleV1, u32> for App {
    fn event(
        state: &mut Self,
        _: &wp_fractional_scale_v1::WpFractionalScaleV1,
        event: wp_fractional_scale_v1::Event,
        id: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wp_fractional_scale_v1::Event::PreferredScale { scale } = event
            && let Some(output) = state.outputs.get_mut(id)
        {
            output.fractional = Some(scale.clamp(30, 960));
            state.dirty = true;
        }
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for App {
    fn event(
        state: &mut Self,
        seat: &wl_seat::WlSeat,
        event: wl_seat::Event,
        _: &(),
        _: &Connection,
        queue: &QueueHandle<Self>,
    ) {
        if let wl_seat::Event::Capabilities {
            capabilities: WEnum::Value(caps),
        } = event
        {
            if caps.contains(wl_seat::Capability::Pointer) {
                if state.pointer.is_none() {
                    let pointer = seat.get_pointer(queue, ());
                    state.cursor = state
                        .cursor_manager
                        .as_ref()
                        .map(|manager| manager.get_pointer(&pointer, queue, ()));
                    state.pointer = Some(pointer);
                }
            } else if state.pointer.is_some() {
                state.remove_pointer();
            }

            if caps.contains(wl_seat::Capability::Keyboard) {
                if state.keyboard.is_none() {
                    state.keyboard = Some(seat.get_keyboard(queue, ()));
                }
            } else if state.keyboard.is_some() {
                state.remove_keyboard();
            }
        }
    }
}

impl Dispatch<wl_pointer::WlPointer, ()> for App {
    fn event(
        state: &mut Self,
        pointer: &wl_pointer::WlPointer,
        event: wl_pointer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_pointer::Event::Enter {
                serial,
                surface,
                surface_x,
                surface_y,
            } => {
                state.pointer_screen = state
                    .rename
                    .as_ref()
                    .and_then(|rename| {
                        rename
                            .layer
                            .as_ref()
                            .filter(|layer| layer.surface == surface)
                            .map(|_| rename.screen)
                    })
                    .or_else(|| {
                        state.outputs.iter().find_map(|(&id, output)| {
                            output
                                .layer
                                .as_ref()
                                .filter(|layer| layer.surface == surface)
                                .map(|_| id)
                        })
                    });
                if state.pointer_screen.is_some() {
                    if let Some(cursor) = &state.cursor {
                        cursor.set_shape(serial, wp_cursor_shape_device_v1::Shape::Default);
                    } else if let Some((surface, image)) = &state.cursor_fallback {
                        let (x, y) = image.hotspot();
                        pointer.set_cursor(serial, Some(surface), x as i32, y as i32);
                        surface.attach(Some(image), 0, 0);
                        let (width, height) = image.dimensions();
                        surface.damage_buffer(0, 0, width as i32, height as i32);
                        surface.commit();
                    }

                    state.motion([surface_x.floor() as i32, surface_y.floor() as i32]);
                }
            }
            wl_pointer::Event::Motion {
                surface_x,
                surface_y,
                ..
            } => {
                state.motion([surface_x.floor() as i32, surface_y.floor() as i32]);
            }
            wl_pointer::Event::Leave { .. } => state.leave(),
            wl_pointer::Event::Button {
                serial,
                time,
                button,
                state: WEnum::Value(button_state),
                ..
            } => {
                if button_state == wl_pointer::ButtonState::Pressed {
                    state.input_serial = serial;
                }

                state.button(
                    button,
                    button_state == wl_pointer::ButtonState::Pressed,
                    time,
                );
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_keyboard::WlKeyboard, ()> for App {
    fn event(
        state: &mut Self,
        _: &wl_keyboard::WlKeyboard,
        event: wl_keyboard::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_keyboard::Event::Keymap {
                format: WEnum::Value(wl_keyboard::KeymapFormat::XkbV1),
                fd,
                size,
            } if size > 0 => {
                // The fd and length are provided by the compositor's wl_keyboard keymap event.
                let keymap = unsafe {
                    xkb::Keymap::new_from_fd(
                        &xkb::Context::new(xkb::CONTEXT_NO_FLAGS),
                        fd,
                        size as usize,
                        xkb::KEYMAP_FORMAT_TEXT_V1,
                        xkb::KEYMAP_COMPILE_NO_FLAGS,
                    )
                };

                state.keymap = keymap.ok().flatten().map(|keymap| xkb::State::new(&keymap));
            }
            wl_keyboard::Event::Modifiers {
                mods_depressed,
                mods_latched,
                mods_locked,
                group,
                ..
            } => {
                if let Some(keymap) = &mut state.keymap {
                    keymap.update_mask(mods_depressed, mods_latched, mods_locked, 0, 0, group);
                    state.dirty = true;
                }
            }
            wl_keyboard::Event::Enter { .. } => state.keyboard_focused = true,
            wl_keyboard::Event::Leave { .. } => {
                state.keyboard_focused = false;
                if let Some(keymap) = &mut state.keymap {
                    keymap.update_mask(0, 0, 0, 0, 0, 0);
                }

                state.dirty = true;
            }
            wl_keyboard::Event::Key {
                key,
                serial,
                state: WEnum::Value(wl_keyboard::KeyState::Pressed),
                ..
            } => {
                state.input_serial = serial;
                state.key_pressed(key);
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_buffer::WlBuffer, Arc<AtomicBool>> for App {
    fn event(
        state: &mut Self,
        _: &wl_buffer::WlBuffer,
        event: wl_buffer::Event,
        busy: &Arc<AtomicBool>,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_buffer::Event::Release = event {
            busy.store(false, Ordering::Relaxed);
            state.dirty |= state.waiting;
        }
    }
}

impl Dispatch<wl_callback::WlCallback, u32> for App {
    fn event(
        state: &mut Self,
        _: &wl_callback::WlCallback,
        _: wl_callback::Event,
        id: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let Some(layer) = state
            .outputs
            .get_mut(id)
            .and_then(|output| output.layer.as_mut())
        {
            layer.pending_frame = false;
            state.dirty = true;
        }
    }
}

delegate_noop!(App: ignore wl_compositor::WlCompositor);
delegate_noop!(App: ignore wl_subcompositor::WlSubcompositor);
delegate_noop!(App: ignore wl_subsurface::WlSubsurface);
delegate_noop!(App: ignore wl_shm::WlShm);
delegate_noop!(App: ignore wl_shm_pool::WlShmPool);
delegate_noop!(App: ignore wl_region::WlRegion);
delegate_noop!(App: ignore wl_surface::WlSurface);
delegate_noop!(App: ignore zwlr_layer_shell_v1::ZwlrLayerShellV1);
delegate_noop!(App: ignore wp_viewporter::WpViewporter);
delegate_noop!(App: ignore wp_viewport::WpViewport);
delegate_noop!(App: ignore wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1);
delegate_noop!(App: ignore wp_cursor_shape_manager_v1::WpCursorShapeManagerV1);
delegate_noop!(App: ignore wp_cursor_shape_device_v1::WpCursorShapeDeviceV1);
delegate_noop!(App: ignore zxdg_output_manager_v1::ZxdgOutputManagerV1);
