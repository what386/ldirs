use std::{
    collections::HashSet,
    os::fd::BorrowedFd,
    path::PathBuf,
    sync::{Arc, Mutex},
};

use cairo::Context;
use wayland_client::{
    Proxy, QueueHandle,
    protocol::{
        wl_data_device,
        wl_data_device_manager::{self, DndAction},
        wl_data_offer, wl_data_source, wl_surface,
    },
};

use crate::{
    app::App,
    clipboard::FileSelection,
    desktop::{DropLocation, Point},
    surface::{Buffer, Failure, Globals},
};

pub const URI_LIST: &str = "text/uri-list";

#[derive(Default)]
pub struct OfferData {
    pub mimes: Mutex<HashSet<String>>,
    pub action: Mutex<Option<DndAction>>,
}

pub struct DropOffer {
    proxy: wl_data_offer::WlDataOffer,
    pub location: DropLocation,
}

impl DropOffer {
    pub fn accept(
        proxy: wl_data_offer::WlDataOffer,
        serial: u32,
        location: Option<DropLocation>,
    ) -> Option<Self> {
        let location = location.filter(|_| {
            proxy
                .data::<OfferData>()
                .is_some_and(|data| data.mimes.lock().unwrap().contains(URI_LIST))
        });

        let Some(location) = location else {
            proxy.accept(serial, None);
            proxy.destroy();
            return None;
        };

        proxy.accept(serial, Some(URI_LIST.into()));
        if proxy.version() >= 3 {
            proxy.set_actions(DndAction::Copy | DndAction::Move, DndAction::Move);
        }

        Some(Self { proxy, location })
    }

    pub fn action(&self) -> Option<DndAction> {
        if self.proxy.version() < 3 {
            return Some(DndAction::Copy);
        }

        self.proxy
            .data::<OfferData>()
            .and_then(|data| *data.action.lock().unwrap())
            .filter(|action| matches!(*action, DndAction::Copy | DndAction::Move))
    }

    pub fn receive(&self, fd: BorrowedFd<'_>) {
        self.proxy.receive(URI_LIST.into(), fd);
    }

    pub fn finish(self) {
        // A move source may remove files when it receives confirmation of the drop.
        if self.proxy.version() >= 3 {
            self.proxy.finish();
        }
    }
}

impl Drop for DropOffer {
    fn drop(&mut self) {
        self.proxy.destroy();
    }
}

pub fn start(
    manager: &wl_data_device_manager::WlDataDeviceManager,
    device: &wl_data_device::WlDataDevice,
    queue: &QueueHandle<App>,
    paths: Vec<PathBuf>,
    origin: &wl_surface::WlSurface,
    icon: Option<&wl_surface::WlSurface>,
    serial: u32,
) -> Option<wl_data_source::WlDataSource> {
    if manager.version() < 3 {
        return None;
    }

    let data = Arc::new(FileSelection { paths, cut: false });
    let source = manager.create_data_source(queue, data);
    source.offer(URI_LIST.into());
    source.set_actions(DndAction::Copy | DndAction::Move);
    device.start_drag(Some(&source), origin, icon, serial);
    Some(source)
}

pub struct DragPreview {
    pub surface: wl_surface::WlSurface,
    transparent: Buffer,
    buffer: Buffer,
}

impl DragPreview {
    pub fn new(
        globals: &Globals,
        queue: &QueueHandle<App>,
        size: Point,
        scale: i32,
        draw: impl FnOnce(&Context) -> Result<(), cairo::Error>,
    ) -> Result<Self, Failure> {
        let buffer = Buffer::new(&globals.shm, queue, size.map(|dimension| dimension * scale))?;
        buffer.render(size, draw)?;
        // Keep the drag surface geometry stable when the desktop draws its own preview.
        let transparent = Buffer::new(&globals.shm, queue, buffer.size)?;
        let surface = globals.compositor.create_surface(queue, ());
        surface.set_buffer_scale(scale);
        Ok(Self {
            surface,
            transparent,
            buffer,
        })
    }

    pub fn start(&self, offset: Point) {
        self.buffer.attach_drag_icon(&self.surface, offset);
        self.surface.commit();
    }

    pub fn show(&self, visible: bool) {
        let buffer = if visible {
            &self.buffer
        } else {
            &self.transparent
        };

        buffer.attach_drag_icon(&self.surface, [0; 2]);
        self.surface.commit();
    }
}

impl Drop for DragPreview {
    fn drop(&mut self) {
        self.surface.destroy();
    }
}
