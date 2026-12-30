use std::{
    io,
    os::fd::AsFd,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use cairo::{Context, Format, ImageSurface};
use gtk::gdk_pixbuf::Pixbuf;
use memmap2::MmapMut;
use wayland_client::{
    Proxy, QueueHandle,
    protocol::{
        wl_buffer, wl_compositor, wl_output, wl_shm, wl_subcompositor, wl_subsurface, wl_surface,
    },
};
use wayland_protocols::{
    wp::{
        fractional_scale::v1::client::{wp_fractional_scale_manager_v1, wp_fractional_scale_v1},
        viewporter::client::{wp_viewport, wp_viewporter},
    },
    xdg::xdg_output::zv1::client::zxdg_output_v1,
};
use wayland_protocols_wlr::layer_shell::v1::client::{
    zwlr_layer_shell_v1::{self, Layer},
    zwlr_layer_surface_v1::{self, KeyboardInteractivity},
};

use crate::{
    app::App,
    desktop::{Point, Rect, Screen},
};

pub type Failure = Box<dyn std::error::Error>;

pub struct Buffer {
    proxy: wl_buffer::WlBuffer,
    file: std::fs::File,
    pub size: Point,
    busy: Arc<AtomicBool>,
}

impl Buffer {
    pub fn new(
        shm: &wl_shm::WlShm,
        queue: &QueueHandle<App>,
        size: Point,
    ) -> Result<Self, Failure> {
        let len = Self::length(size)?;
        let file = tempfile::tempfile()?;
        file.set_len(len as u64)?;
        let pool = shm.create_pool(file.as_fd(), len, queue, ());
        let busy = Arc::new(AtomicBool::new(false));
        let proxy = pool.create_buffer(
            0,
            size[0],
            size[1],
            size[0] * 4,
            wl_shm::Format::Argb8888,
            queue,
            busy.clone(),
        );

        pool.destroy();
        Ok(Self {
            proxy,
            file,
            size,
            busy,
        })
    }

    fn length([width, height]: Point) -> io::Result<i32> {
        width
            .checked_mul(height)
            .and_then(|area| area.checked_mul(4))
            .filter(|len| width > 0 && height > 0 && *len > 0)
            .ok_or_else(|| io::Error::other("Invalid shared-memory buffer dimensions"))
    }

    pub fn available(&self) -> bool {
        !self.busy.load(Ordering::Relaxed)
    }

    pub fn render(
        &self,
        logical: Point,
        draw: impl FnOnce(&Context) -> Result<(), cairo::Error>,
    ) -> Result<(), Failure> {
        debug_assert!(self.available());
        // This private file is never resized, and the compositor has released the buffer before we write.
        let mapping = unsafe { MmapMut::map_mut(&self.file)? };
        let surface = ImageSurface::create_for_data(
            mapping,
            Format::ARgb32,
            self.size[0],
            self.size[1],
            self.size[0] * 4,
        )?;

        let cr = Context::new(&surface)?;
        cr.set_operator(cairo::Operator::Clear);
        cr.paint()?;
        cr.set_operator(cairo::Operator::Over);
        cr.scale(
            f64::from(self.size[0]) / f64::from(logical[0]),
            f64::from(self.size[1]) / f64::from(logical[1]),
        );
        draw(&cr)?;
        surface.flush();
        Ok(())
    }

    pub fn attach(&self, surface: &wl_surface::WlSurface) {
        self.attach_at(surface, [0; 2]);
    }

    pub fn attach_at(&self, surface: &wl_surface::WlSurface, [x, y]: Point) {
        self.busy.store(true, Ordering::Relaxed);
        if surface.version() >= 5 {
            surface.attach(Some(&self.proxy), 0, 0);
            if [x, y] != [0; 2] {
                surface.offset(x, y);
            }
        } else {
            surface.attach(Some(&self.proxy), x, y);
        }

        surface.damage_buffer(0, 0, self.size[0], self.size[1]);
    }
}

impl Drop for Buffer {
    fn drop(&mut self) {
        self.proxy.destroy();
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TileKey {
    Icon(u64),
    DragIcon(u64),
    Band,
    Menu,
    Submenu(crate::menu::Submenu),
    Tooltip,
    Rename,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct SceneTile {
    pub key: TileKey,
    pub rect: Rect,
    pub revision: u64,
    pub state: usize,
}

struct CachedImages {
    key: (u64, u32, bool),
    icon: Option<Pixbuf>,
    emblem: Option<Pixbuf>,
}

pub struct Tile {
    pub surface: wl_surface::WlSurface,
    pub sub: wl_subsurface::WlSubsurface,
    viewport: wp_viewport::WpViewport,
    at: Option<Point>,
    size: Point,
    painted: Option<(u64, usize, u32, Point)>,
    slots: [Option<Buffer>; 2],
    images: Option<CachedImages>,
}

pub struct Globals {
    pub compositor: wl_compositor::WlCompositor,
    pub subcompositor: wl_subcompositor::WlSubcompositor,
    pub shm: wl_shm::WlShm,
    pub shell: zwlr_layer_shell_v1::ZwlrLayerShellV1,
    pub viewporter: wp_viewporter::WpViewporter,
    pub fractional: Option<wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1>,
}

impl Globals {
    pub fn set_input(
        &self,
        surface: &wl_surface::WlSurface,
        queue: &QueueHandle<App>,
        rects: &[Rect],
    ) {
        let region = self.compositor.create_region(queue, ());
        for rect in rects {
            region.add(rect.at[0], rect.at[1], rect.size[0], rect.size[1]);
        }

        surface.set_input_region(Some(&region));
        region.destroy();
    }
}

impl Tile {
    pub fn new(
        globals: &Globals,
        parent: &wl_surface::WlSurface,
        queue: &QueueHandle<App>,
    ) -> Self {
        let surface = globals.compositor.create_surface(queue, ());
        let sub = globals
            .subcompositor
            .get_subsurface(&surface, parent, queue, ());

        let viewport = globals.viewporter.get_viewport(&surface, queue, ());
        globals.set_input(&surface, queue, &[]);
        Self {
            surface,
            sub,
            viewport,
            at: None,
            size: [0; 2],
            painted: None,
            slots: [None, None],
            images: None,
        }
    }

    pub fn images(
        &mut self,
        revision: u64,
        scale: u32,
        cut: bool,
        load: impl FnOnce(i32) -> (Option<Pixbuf>, Option<Pixbuf>),
    ) -> (Option<Pixbuf>, Option<Pixbuf>) {
        let key = (revision, scale, cut);
        if let Some(images) = &self.images
            && images.key == key
        {
            return (images.icon.clone(), images.emblem.clone());
        }

        let (icon, emblem) = load(scale.div_ceil(120) as i32);
        self.images = Some(CachedImages {
            key,
            icon: icon.clone(),
            emblem: emblem.clone(),
        });
        (icon, emblem)
    }

    pub fn update(
        &mut self,
        scene: SceneTile,
        output: &Screen,
        scale: u32,
        globals: &Globals,
        queue: &QueueHandle<App>,
        draw: impl FnOnce(&Context) -> Result<(), cairo::Error>,
    ) -> Result<(bool, bool), Failure> {
        let at = crate::desktop::sub(scene.rect.at, output.rect.at);
        let mut changed = false;
        if self.at != Some(at) {
            self.sub.set_position(at[0], at[1]);
            self.at = Some(at);
            changed = true;
        }

        let size = scene.rect.size;
        let solid = scene.key == TileKey::Band;
        let logical = if solid { [1; 2] } else { size };
        let scale = if solid { 120 } else { scale };
        let signature = (scene.revision, scene.state, scale, logical);
        let mut commit = false;
        let mut waiting = false;
        if self.painted != Some(signature) {
            let pixels = logical.map(|length| (length as u32 * scale).div_ceil(120) as i32);
            let free = self
                .slots
                .iter()
                .position(|slot| {
                    slot.as_ref()
                        .is_some_and(|buf| buf.size == pixels && buf.available())
                })
                .or_else(|| {
                    self.slots
                        .iter()
                        .position(|slot| slot.as_ref().is_none_or(Buffer::available))
                });

            if let Some(index) = free {
                let slot = &mut self.slots[index];
                if slot.as_ref().is_none_or(|buf| buf.size != pixels) {
                    *slot = Some(Buffer::new(&globals.shm, queue, pixels)?);
                }

                let buffer = slot.as_ref().unwrap();
                buffer.render(logical, draw)?;
                buffer.attach(&self.surface);
                self.painted = Some(signature);
                commit = true;
            } else {
                waiting = true;
            }
        }

        if self.size != size && !waiting {
            self.viewport.set_destination(size[0], size[1]);
            self.size = size;
            commit = true;
        }

        if commit {
            self.surface.commit();
        }

        Ok((changed || commit, waiting))
    }
}

impl Drop for Tile {
    fn drop(&mut self) {
        self.sub.destroy();
        self.viewport.destroy();
        self.surface.destroy();
    }
}

#[derive(Clone, Copy)]
pub enum LayerRole {
    Desktop(u32),
    Rename,
}

fn desktop_keyboard_mode(layer: Layer, version: u32) -> KeyboardInteractivity {
    if version >= 4 {
        KeyboardInteractivity::OnDemand
    } else if matches!(layer, Layer::Background | Layer::Bottom) {
        // Older layer-shell versions use this mode to make lower layers focusable.
        KeyboardInteractivity::Exclusive
    } else {
        KeyboardInteractivity::None
    }
}

pub struct LayerSurface {
    pub surface: wl_surface::WlSurface,
    pub role: zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
    viewport: wp_viewport::WpViewport,
    fractional: Option<wp_fractional_scale_v1::WpFractionalScaleV1>,
    _transparent: Buffer,
    keyboard_mode: KeyboardInteractivity,
    pub tiles: std::collections::HashMap<TileKey, Tile>,
    pub stack: Vec<TileKey>,
    pub input: Vec<Rect>,
    pub size: Point,
    pub pending_frame: bool,
}

impl LayerSurface {
    pub fn new(
        id: u32,
        output: &wl_output::WlOutput,
        globals: &Globals,
        layer: zwlr_layer_shell_v1::Layer,
        queue: &QueueHandle<App>,
    ) -> Result<Self, Failure> {
        Self::create(LayerRole::Desktop(id), output, globals, layer, queue)
    }

    pub fn rename(
        output: &wl_output::WlOutput,
        globals: &Globals,
        queue: &QueueHandle<App>,
    ) -> Result<Self, Failure> {
        Self::create(
            LayerRole::Rename,
            output,
            globals,
            zwlr_layer_shell_v1::Layer::Overlay,
            queue,
        )
    }

    fn create(
        kind: LayerRole,
        output: &wl_output::WlOutput,
        globals: &Globals,
        layer: zwlr_layer_shell_v1::Layer,
        queue: &QueueHandle<App>,
    ) -> Result<Self, Failure> {
        let transparent = Buffer::new(&globals.shm, queue, [1; 2])?;
        let surface = globals.compositor.create_surface(queue, ());
        let (namespace, fractional) = match kind {
            LayerRole::Desktop(id) => (
                "desktop_icons",
                globals
                    .fractional
                    .as_ref()
                    .map(|manager| manager.get_fractional_scale(&surface, queue, id)),
            ),
            LayerRole::Rename => ("desktop_icons_rename", None),
        };

        let role = globals.shell.get_layer_surface(
            &surface,
            Some(output),
            layer,
            namespace.into(),
            queue,
            kind,
        );

        let viewport = globals.viewporter.get_viewport(&surface, queue, ());
        use zwlr_layer_surface_v1::Anchor;
        role.set_anchor(Anchor::Top | Anchor::Bottom | Anchor::Left | Anchor::Right);
        role.set_size(0, 0);
        role.set_exclusive_zone(-1);
        let keyboard_mode = match kind {
            LayerRole::Rename => KeyboardInteractivity::Exclusive,
            LayerRole::Desktop(_) => {
                globals.set_input(&surface, queue, &[]);
                desktop_keyboard_mode(layer, role.version())
            }
        };

        role.set_keyboard_interactivity(keyboard_mode);

        surface.commit();
        Ok(Self {
            surface,
            role,
            viewport,
            fractional,
            _transparent: transparent,
            keyboard_mode,
            tiles: Default::default(),
            stack: Vec::new(),
            input: Vec::new(),
            size: [0; 2],
            pending_frame: false,
        })
    }

    pub fn set_desktop_layer(&self, layer: Layer) {
        self.role.set_layer(layer);
        self.surface.commit();
    }

    pub fn update_desktop_keyboard(&mut self, layer: Layer, dialog_visible: bool) {
        let preferred = desktop_keyboard_mode(layer, self.role.version());
        let mode = if dialog_visible && preferred == KeyboardInteractivity::Exclusive {
            KeyboardInteractivity::None
        } else {
            preferred
        };

        if mode != self.keyboard_mode {
            self.keyboard_mode = mode;
            self.role.set_keyboard_interactivity(mode);
            self.surface.commit();
        }
    }

    pub fn resize(&mut self, size: Point) {
        if self.size == size || size.contains(&0) {
            return;
        }

        self.viewport.set_destination(size[0], size[1]);
        if self.size.contains(&0) {
            self._transparent.attach(&self.surface);
        }

        self.size = size;
        self.surface.commit();
    }
}

impl Drop for LayerSurface {
    fn drop(&mut self) {
        self.tiles.clear();
        if let Some(fractional) = &self.fractional {
            fractional.destroy();
        }

        self.viewport.destroy();
        self.role.destroy();
        self.surface.destroy();
    }
}

pub struct Output {
    pub proxy: wl_output::WlOutput,
    pub ext: Option<zxdg_output_v1::ZxdgOutputV1>,
    pub name: String,
    pub geometry: Point,
    pub logical: Option<Point>,
    pub logical_size: Option<Point>,
    pub mode: Option<Point>,
    pub rotated: bool,
    pub integer: u32,
    pub fractional: Option<u32>,
    pub layer: Option<LayerSurface>,
    pub closed: bool,
}

impl Output {
    pub fn screen(&self, id: u32) -> Option<Screen> {
        let size = self.layer.as_ref()?.size;
        if size.contains(&0) {
            return None;
        }

        Some(Screen {
            id,
            name: self.name.clone(),
            rect: Rect {
                at: self.logical.unwrap_or(self.geometry),
                size,
            },
        })
    }

    pub fn scale(&self) -> u32 {
        let logical = self
            .logical_size
            .or_else(|| self.layer.as_ref().map(|layer| layer.size));

        let pixels = self.mode.map(|[width, height]| {
            if self.rotated {
                [height, width]
            } else {
                [width, height]
            }
        });

        output_render_scale(self.fractional, self.integer, pixels.zip(logical))
    }
}

fn output_render_scale(
    preferred: Option<u32>,
    integer: u32,
    dimensions: Option<(Point, Point)>,
) -> u32 {
    // Some compositors announce the new output size without updating the fractional-scale
    // object on a mapped layer surface. A full-output layer can also infer its scale.
    let measured = dimensions.and_then(|(pixels, logical)| {
        if logical.iter().any(|&value| value <= 0) {
            return None;
        }

        let x = f64::from(pixels[0]) * 120.0 / f64::from(logical[0]);
        let y = f64::from(pixels[1]) * 120.0 / f64::from(logical[1]);
        ((x - y).abs() <= 2.0 && (30.0..=960.0).contains(&x))
            .then_some(((x + y) / 2.0).round().clamp(30.0, 960.0) as u32)
    });

    match (preferred, measured) {
        (Some(preferred), Some(measured)) if preferred.abs_diff(measured) > 2 => measured,
        (Some(preferred), _) => preferred,
        (None, Some(measured)) => measured,
        (None, None) => integer * 120,
    }
}

impl Drop for Output {
    fn drop(&mut self) {
        self.layer.take();
        if let Some(ext) = &self.ext {
            ext.destroy();
        }

        if self.proxy.version() >= 3 {
            self.proxy.release();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{KeyboardInteractivity, Layer, desktop_keyboard_mode, output_render_scale};

    #[test]
    fn layer_shell_v3_keeps_lower_desktop_layers_focusable() {
        assert_eq!(
            desktop_keyboard_mode(Layer::Bottom, 3),
            KeyboardInteractivity::Exclusive
        );

        assert_eq!(
            desktop_keyboard_mode(Layer::Background, 3),
            KeyboardInteractivity::Exclusive
        );

        assert_eq!(
            desktop_keyboard_mode(Layer::Top, 3),
            KeyboardInteractivity::None
        );

        assert_eq!(
            desktop_keyboard_mode(Layer::Overlay, 3),
            KeyboardInteractivity::None
        );

        assert_eq!(
            desktop_keyboard_mode(Layer::Bottom, 4),
            KeyboardInteractivity::OnDemand
        );
    }

    #[test]
    fn output_resize_replaces_a_stale_fractional_scale() {
        let original = Some(([1280, 720], [1280, 720]));
        let scaled = Some(([1280, 720], [853, 480]));
        assert_eq!(output_render_scale(Some(120), 1, original), 120);
        assert_eq!(output_render_scale(Some(120), 2, scaled), 180);
        assert_eq!(output_render_scale(None, 2, scaled), 180);
        assert_eq!(output_render_scale(Some(180), 2, scaled), 180);
    }
}
