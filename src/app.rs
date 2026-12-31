use std::{
    cell::Cell,
    collections::{BTreeMap, HashMap, HashSet},
    fs, io,
    path::{Path, PathBuf},
    rc::Rc,
    sync::mpsc,
    time::{Duration, Instant, SystemTime},
};

use gtk::{gio, glib, prelude::*};
use wayland_client::{
    Proxy, QueueHandle,
    protocol::{
        wl_data_device_manager::DndAction, wl_data_source, wl_keyboard, wl_pointer, wl_seat,
        wl_surface,
    },
};
use wayland_protocols::{
    wp::cursor_shape::v1::client::{
        wp_cursor_shape_device_v1::{self, Shape},
        wp_cursor_shape_manager_v1,
    },
    xdg::xdg_output::zv1::client::zxdg_output_manager_v1,
};
use xkbcommon::xkb;

use crate::{
    Args,
    clipboard::{Clipboard, FileSelection},
    config::Config,
    desktop::{
        Desktop, DropLocation, DroppedItems, Executable, Icon, Point, Rect, Screen, add, open_path,
        screen_for, sub,
    },
    drag::{DragPreview, DropOffer},
    drives::{DriveAction, DriveWatch},
    menu::{self, Action, Menu},
    paint,
    rename::Rename,
    surface::{Failure, Globals, LayerSurface, Output, SceneTile, Tile, TileKey},
    transfers::{
        DeleteTarget, FileOperation, Paste, PasteResult, TransferContext, delete_paths, trash_paths,
    },
};

pub const LEFT: u32 = 0x110;
const RIGHT: u32 = 0x111;
const MIDDLE: u32 = 0x112;
const ICON_CUT_STATE: usize = 6;
const ICON_DROP_TARGET_STATE: usize = 12;
const ICON_KEYBOARD_FOCUS_STATE: usize = 24;
const DELETE_TITLE: &str = "Delete Permanently";

#[derive(Clone, Copy)]
struct SelectionModifiers {
    control: bool,
    shift: bool,
}

impl SelectionModifiers {
    fn modifies_selection(self) -> bool {
        self.control || self.shift
    }
}

enum Gesture {
    Press {
        id: u64,
        start: Point,
        serial: u32,
        modifiers: SelectionModifiers,
        awaiting_modifiers: bool,
    },
    Drag {
        id: u64,
        start: Point,
        origins: HashMap<u64, Point>,
        folder: Option<u64>,
    },
    Band {
        start: Point,
        end: Option<Point>,
        button: u32,
        additive: bool,
        awaiting_modifiers: bool,
        original: HashSet<u64>,
    },
}

struct FileDrag {
    source: wl_data_source::WlDataSource,
    preview: Option<DragPreview>,
    id: u64,
    start: Point,
    origins: HashMap<u64, Point>,
    folder: Option<u64>,
    desktop_point: Option<Point>,
}

pub struct App {
    pub config: Config,
    args: Args,
    pub globals: Option<Globals>,
    pub outputs: BTreeMap<u32, Output>,
    pub xdg_output: Option<zxdg_output_manager_v1::ZxdgOutputManagerV1>,
    pub cursor_manager: Option<wp_cursor_shape_manager_v1::WpCursorShapeManagerV1>,
    pub seat: Option<(u32, wl_seat::WlSeat)>,
    pub pointer: Option<wl_pointer::WlPointer>,
    pub cursor: Option<wp_cursor_shape_device_v1::WpCursorShapeDeviceV1>,
    pub cursor_fallback: Option<(wl_surface::WlSurface, wayland_cursor::CursorTheme)>,
    pointer_enter_serial: Option<u32>,
    cursor_shape: Option<Shape>,
    pub keyboard: Option<wl_keyboard::WlKeyboard>,
    pub keymap: Option<xkb::State>,
    repeat_timing: Option<(Duration, Duration)>,
    repeating_key: Option<(u32, Instant)>,
    pub clipboard: Clipboard,
    pub input_serial: u32,
    transfer: Option<(FileOperation, Option<DropOffer>)>,
    pending_drops: Vec<DroppedItems>,
    save_positions_after_reload: bool,
    pub keyboard_focused: bool,
    pub reload_layout: bool,
    pub dirty: bool,
    pub waiting: bool,
    pub pointer_screen: Option<u32>,
    pub pointer_local: Point,
    pub screens: Vec<Screen>,
    desktop: Desktop,
    icon_labels: HashMap<u64, paint::IconLabel>,
    icon_cache: paint::IconCache,
    pub rename: Option<Rename>,
    selected: HashSet<u64>,
    selection_anchor: Option<u64>,
    keyboard_icon: Option<u64>,
    hover: Option<u64>,
    hover_until: Option<Instant>,
    tooltip: bool,
    position: Option<Point>,
    gesture: Option<Gesture>,
    file_drag: Option<FileDrag>,
    last_click: Option<(u64, u32, Point)>,
    grace: Option<Instant>,
    menu: Option<Menu>,
    menu_revision: u64,
    artwork_revision: u64,
    icon_theme_changed: Rc<Cell<bool>>,
    drive_watch: Option<DriveWatch>,
    files_changed: Rc<Cell<bool>>,
    reload_files: bool,
    directory_watch: Option<gio::FileMonitor>,
    config_stamp: Option<SystemTime>,
    desktop_stamp: Option<SystemTime>,
    next_check: Instant,
    delete_tx: mpsc::Sender<Vec<DeleteTarget>>,
    delete_rx: mpsc::Receiver<Vec<DeleteTarget>>,
}

fn stamp(path: &Path) -> Option<SystemTime> {
    path.metadata().and_then(|meta| meta.modified()).ok()
}

fn exceeds_drag_threshold(start: Point, at: Point) -> bool {
    (0..2).any(|axis| start[axis].abs_diff(at[axis]) >= 5)
}

impl App {
    pub fn new(config: Config, args: Args, clipboard: Clipboard) -> Self {
        let desktop = Desktop::new(&config);
        let (delete_tx, delete_rx) = mpsc::channel();
        let mut app = Self {
            config_stamp: stamp(&config.path),
            desktop_stamp: stamp(&config.desktop),
            drive_watch: config.show_drives.then(DriveWatch::new),
            config,
            args,
            globals: None,
            outputs: BTreeMap::new(),
            xdg_output: None,
            cursor_manager: None,
            seat: None,
            pointer: None,
            cursor: None,
            cursor_fallback: None,
            pointer_enter_serial: None,
            cursor_shape: None,
            keyboard: None,
            keymap: None,
            repeat_timing: None,
            repeating_key: None,
            clipboard,
            input_serial: 0,
            transfer: None,
            pending_drops: Vec::new(),
            save_positions_after_reload: false,
            keyboard_focused: false,
            reload_layout: true,
            dirty: true,
            waiting: false,
            pointer_screen: None,
            pointer_local: [0; 2],
            screens: Vec::new(),
            desktop,
            icon_labels: HashMap::new(),
            icon_cache: paint::IconCache::default(),
            rename: None,
            selected: HashSet::new(),
            selection_anchor: None,
            keyboard_icon: None,
            hover: None,
            hover_until: None,
            tooltip: false,
            position: None,
            gesture: None,
            file_drag: None,
            last_click: None,
            grace: None,
            menu: None,
            menu_revision: 0,
            artwork_revision: 0,
            icon_theme_changed: Rc::new(Cell::new(false)),
            files_changed: Rc::new(Cell::new(false)),
            reload_files: true,
            directory_watch: None,
            next_check: Instant::now(),
            delete_tx,
            delete_rx,
        };

        if let Some(name) = app.config.icon_theme.as_deref() {
            paint::set_icon_theme(Some(name));
        }

        if let Some(theme) = gtk::IconTheme::default() {
            let changed = app.icon_theme_changed.clone();
            theme.connect_changed(move |_| changed.set(true));
        }

        app.watch_directory();
        app
    }

    fn watch_directory(&mut self) {
        self.directory_watch = gio::File::for_path(&self.config.desktop)
            .monitor_directory(gio::FileMonitorFlags::WATCH_MOVES, gio::Cancellable::NONE)
            .ok();
        if let Some(watch) = &self.directory_watch {
            let changed = self.files_changed.clone();
            watch.connect_changed(move |_, _, _, _| changed.set(true));
        }
    }

    pub fn sync_outputs(&mut self, queue: &QueueHandle<Self>) -> Result<(), Failure> {
        let Some(globals) = self.globals.as_ref() else {
            return Ok(());
        };

        for (&id, output) in &mut self.outputs {
            if output.ext.is_none()
                && let Some(manager) = &self.xdg_output
            {
                output.ext = Some(manager.get_xdg_output(&output.proxy, queue, id));
            }

            if !output.closed && output.layer.is_none() {
                output.layer = Some(LayerSurface::new(
                    id,
                    &output.proxy,
                    globals,
                    self.config.layer,
                    queue,
                )?);
            }
        }

        if self.cursor.is_none()
            && let (Some(manager), Some(pointer)) = (&self.cursor_manager, &self.pointer)
        {
            self.cursor = Some(manager.get_pointer(pointer, queue, ()));
        }

        Ok(())
    }

    pub fn tick(&mut self, queue: &QueueHandle<Self>) -> Result<(), Failure> {
        self.sync_outputs(queue)?;
        if self
            .clipboard
            .set_seat(self.seat.as_ref().map(|(_, seat)| seat))
        {
            if let Some(drag) = self.file_drag.take() {
                drag.source.destroy();
            }

            self.dirty = true;
        }

        self.poll_file_operations();
        let dialog_visible = keyboard_dialog_visible();

        for output in self.outputs.values_mut() {
            if let Some(layer) = &mut output.layer {
                layer.update_desktop_keyboard(self.config.layer, dialog_visible);
            }
        }

        let now = Instant::now();
        if let (Some((key, next)), Some((_, interval))) = (self.repeating_key, self.repeat_timing)
            && now >= next
        {
            self.repeating_key = Some((key, now + interval));
            self.key_pressed(key);
        }

        if now >= self.next_check && self.gesture.is_none() && self.file_drag.is_none() {
            self.next_check = now + Duration::from_secs(1);
            let config_stamp = stamp(&self.config.path);
            if config_stamp != self.config_stamp {
                self.config_stamp = config_stamp;
                self.apply_config(self.args.config());
            }

            let desktop_stamp = stamp(&self.config.desktop);
            if self.desktop_stamp != desktop_stamp {
                self.desktop_stamp = desktop_stamp;
                self.reload_files = true;
                if self.directory_watch.is_none() || desktop_stamp.is_none() {
                    self.watch_directory();
                }
            }
        }

        if let Some(watch) = &self.drive_watch {
            match watch.refresh() {
                Ok(Some(drives)) if self.desktop.drives != drives => {
                    self.desktop.drives = drives;
                    self.reload_files = true;
                }
                Ok(_) => {}
                Err(error) => eprintln!("ldirs: could not read mounted drives: {error}"),
            }
        }

        self.reload_files |= self.files_changed.replace(false);
        if self.reload_layout {
            self.cancel_gesture();
            self.cancel_rename();
            self.screens = self
                .outputs
                .iter()
                .filter_map(|(&id, output)| output.screen(id))
                .collect();
            self.screens.sort_by_key(|s| (s.rect.at, s.name.clone()));
            if !self.screens.is_empty() {
                self.reload_desktop(true);
                self.reload_files = false;
            }

            self.reload_layout = false;
            self.dirty = true;
        }

        if self.reload_files
            && self.gesture.is_none()
            && self.file_drag.is_none()
            && !self.screens.is_empty()
            && !self.clipboard.is_receiving_drop()
            && !matches!(self.transfer, Some((_, Some(_))))
        {
            self.reload_desktop(false);
            self.reload_files = false;
            self.dirty = true;
        }

        if self.dirty {
            self.selected.retain(|id| self.desktop.get(*id).is_some());
            if self
                .selection_anchor
                .is_some_and(|id| self.desktop.get(id).is_none())
            {
                self.selection_anchor = None;
            }

            if self
                .keyboard_icon
                .is_some_and(|id| self.desktop.get(id).is_none())
            {
                self.keyboard_icon = None;
            }

            if self.hover.is_some_and(|id| self.desktop.get(id).is_none()) {
                self.set_hover(None);
            }
        }

        if self.grace.is_some_and(|until| now >= until) {
            self.grace = None;
            self.dirty = true;
        }

        if self.hover_until.is_some_and(|until| now >= until) {
            self.hover_until = None;
            self.tooltip = self.hover.is_some() && self.gesture.is_none() && self.menu.is_none();
            self.dirty |= self.tooltip;
        }

        self.update_cursor();
        if self.icon_theme_changed.replace(false) {
            self.artwork_revision = self.artwork_revision.wrapping_add(1);
            self.icon_cache.clear();
            self.dirty = true;
        }

        if self.dirty {
            self.render(queue)?;
            self.render_rename(queue)?;
        }

        Ok(())
    }

    fn apply_config(&mut self, config: Config) {
        if config == self.config {
            return;
        }

        let previous = std::mem::replace(&mut self.config, config);
        let directory_changed = self.config.desktop != previous.desktop;
        let positions_changed = self.config.positions != previous.positions;
        let hidden_changed =
            self.desktop.show_hidden(&self.config) != self.desktop.show_hidden(&previous);

        let geometry_changed = self.config.geometry_changed(&previous);
        let layer_changed = self.config.layer != previous.layer;
        let label_changed = self.config.label_font != previous.label_font
            || self.config.label_size != previous.label_size
            || self.config.ui_font != previous.ui_font;

        let appearance_changed = label_changed
            || self.config.icon_size != previous.icon_size
            || self.config.icon_theme != previous.icon_theme
            || self.config.emblems != previous.emblems
            || self.config.label_bg != previous.label_bg
            || self.config.hover_bg != previous.hover_bg
            || self.config.selection_bg != previous.selection_bg
            || self.config.text != previous.text
            || self.config.tooltip_bg != previous.tooltip_bg
            || self.config.ui_size != previous.ui_size;

        if self.config.icon_theme != previous.icon_theme {
            paint::set_icon_theme(self.config.icon_theme.as_deref());
        }

        if self.config.show_drives != previous.show_drives {
            self.drive_watch = self.config.show_drives.then(DriveWatch::new);
            self.desktop.drives.clear();
            self.reload_files = true;
        }

        if directory_changed || positions_changed {
            let mut desktop = Desktop::new(&self.config);
            desktop.drives = std::mem::take(&mut self.desktop.drives);
            self.desktop = desktop;
            self.selected.clear();
            self.selection_anchor = None;
            self.keyboard_icon = None;
            self.set_hover(None);
            self.last_click = None;
            self.icon_labels.clear();
            self.icon_cache.clear();
            self.save_positions_after_reload = false;
            self.dismiss_menu();
            self.watch_directory();
            self.desktop_stamp = stamp(&self.config.desktop);
        }

        if layer_changed {
            for output in self.outputs.values_mut() {
                if let Some(layer) = &output.layer {
                    if layer.role.version() >= 2 {
                        layer.set_desktop_layer(self.config.layer);
                    } else {
                        output.layer.take();
                    }
                }
            }
        }

        self.reload_layout |= directory_changed || positions_changed || geometry_changed;
        self.reload_files |= hidden_changed;
        if label_changed && !self.reload_layout {
            self.measure_labels();
        }

        if self.config.ui_size != previous.ui_size {
            self.dismiss_menu();
        }

        if appearance_changed || directory_changed || positions_changed {
            self.artwork_revision = self.artwork_revision.wrapping_add(1);
            self.icon_cache.clear();
        }

        if self.config.tooltip_delay != previous.tooltip_delay {
            self.tooltip = false;
            self.hover_until = self.hover.and_then(|_| {
                self.config
                    .tooltip_delay
                    .map(|delay| Instant::now() + delay)
            });
        }

        if self.config.selection_grace != previous.selection_grace {
            self.grace = None;
        }

        self.dirty = true;
    }

    fn modifier(&self, name: &str) -> bool {
        self.keymap
            .as_ref()
            .is_some_and(|state| state.mod_name_is_active(name, xkb::STATE_MODS_EFFECTIVE))
    }

    fn selection_modifiers(&self) -> SelectionModifiers {
        SelectionModifiers {
            control: self.modifier("Control"),
            shift: self.modifier("Shift"),
        }
    }

    pub fn keyboard_modifiers_changed(&mut self) {
        let current = self.selection_modifiers();
        // Some compositors send the initial modifier mask after the click grants focus.
        match &mut self.gesture {
            Some(Gesture::Press {
                modifiers,
                awaiting_modifiers,
                ..
            }) if *awaiting_modifiers => {
                *modifiers = current;
                *awaiting_modifiers = false;
            }
            Some(Gesture::Band {
                end: None,
                additive,
                awaiting_modifiers,
                ..
            }) if *awaiting_modifiers => {
                *additive = current.control;
                *awaiting_modifiers = false;
            }
            _ => {}
        }

        self.dirty = true;
    }

    fn select_icon(&mut self, id: u64, modifiers: SelectionModifiers) {
        if modifiers.shift {
            let anchor = self
                .selection_anchor
                .filter(|id| self.desktop.get(*id).is_some())
                .unwrap_or(id);

            let range = self
                .desktop
                .selection_range(anchor, id, &self.config, &self.screens);

            if !modifiers.control {
                self.selected.clear();
            }

            self.selected.extend(range);
            self.selection_anchor = Some(anchor);
        } else {
            if modifiers.control {
                if !self.selected.remove(&id) {
                    self.selected.insert(id);
                }
            } else if !self.selected.contains(&id) {
                self.selected.clear();
                self.selected.insert(id);
            }

            self.selection_anchor = Some(id);
        }
    }

    fn band_modifier(&self) -> bool {
        self.config
            .band_modifier
            .is_none_or(|modifier| self.modifier(modifier))
    }

    fn start_grace(&mut self) {
        let needs_grace = !self.keyboard_focused && self.config.band_modifier.is_some();
        self.grace = (needs_grace && !self.config.selection_grace.is_zero())
            .then(|| Instant::now() + self.config.selection_grace);
        self.dirty = true;
    }

    fn set_hover(&mut self, id: Option<u64>) {
        if self.hover != id {
            self.hover = id;
            self.tooltip = false;
            self.hover_until = id.and_then(|_| {
                self.config
                    .tooltip_delay
                    .map(|delay| Instant::now() + delay)
            });
            self.dirty = true;
        }
    }

    fn reload_desktop(&mut self, reflow: bool) {
        self.desktop.reload(&self.config, &self.screens, reflow);
        if !self.screens.is_empty() {
            for drop in self.pending_drops.drain(..) {
                self.save_positions_after_reload |=
                    self.desktop.place_drop(&drop, &self.config, &self.screens);
            }
        }

        self.measure_labels();
        if self.save_positions_after_reload {
            self.desktop.save(&self.config, &self.screens);
            self.save_positions_after_reload = false;
        }
    }

    fn measure_labels(&mut self) {
        self.icon_labels = paint::measure_labels(self.desktop.icons.iter(), &self.config).collect();
        self.icon_cache.retain(&self.icon_labels);
        if let Some(rename) = &mut self.rename {
            if let Some(icon) = self.desktop.get(rename.id) {
                rename.area =
                    self.icon_labels[&icon.id].edit_area(icon.at, self.config.tile_size()[0]);
            } else {
                self.cancel_rename();
            }
        }
    }

    fn hit(&self, at: Point) -> Option<u64> {
        self.desktop
            .icons
            .iter()
            .rev()
            .find(|icon| self.icon_labels[&icon.id].hit(icon.at).contains(at))
            .map(|icon| icon.id)
    }

    pub fn motion(&mut self, local: Point, queue: &QueueHandle<Self>) {
        self.pointer_local = local;
        let Some(screen) = self
            .screens
            .iter()
            .find(|screen| Some(screen.id) == self.pointer_screen)
        else {
            return;
        };

        let at = add(screen.rect.at, local);
        if self.position == Some(at) {
            return;
        }

        self.position = Some(at);
        if self.rename.is_some() || self.file_drag.is_some() {
            return;
        }

        if let Some(menu) = &mut self.menu {
            self.dirty |= menu.motion(at);
            return;
        }

        if let Some(Gesture::Press {
            start, modifiers, ..
        }) = &self.gesture
            && !modifiers.modifies_selection()
            && exceeds_drag_threshold(*start, at)
            && let Some(Gesture::Press {
                id,
                start,
                serial,
                modifiers,
                ..
            }) = self.gesture.take()
        {
            self.select_icon(id, modifiers);
            let origins = self
                .desktop
                .icons
                .iter()
                .filter(|icon| self.selected.contains(&icon.id))
                .map(|icon| (icon.id, icon.at))
                .collect();

            self.set_hover(None);
            self.last_click = None;
            if let Some((source, preview)) =
                self.start_file_drag(id, start, &origins, serial, queue)
            {
                self.file_drag = Some(FileDrag {
                    source,
                    preview,
                    id,
                    start,
                    origins,
                    folder: None,
                    desktop_point: None,
                });
                self.dirty = true;
                return;
            }

            self.gesture = Some(Gesture::Drag {
                id,
                start,
                origins,
                folder: None,
            });
        }

        let folder_target = match &self.gesture {
            Some(Gesture::Drag { origins, .. }) => self.folder_at(at, origins),
            _ => None,
        };

        match &mut self.gesture {
            Some(Gesture::Drag {
                start,
                origins,
                folder,
                ..
            }) => {
                *folder = folder_target;
                self.desktop.move_group(origins, sub(at, *start));
                self.dirty = true;
            }
            Some(Gesture::Band {
                start,
                end,
                additive,
                original,
                ..
            }) => {
                if end.is_none() && !exceeds_drag_threshold(*start, at) {
                    return;
                }

                *end = Some(at);
                let rect = Rect::between(*start, at);
                if *additive {
                    self.selected.clone_from(original);
                } else {
                    self.selected.clear();
                }

                self.selected.extend(
                    self.desktop
                        .icons
                        .iter()
                        .filter(|icon| rect.intersects(self.icon_labels[&icon.id].hit(icon.at)))
                        .map(|icon| icon.id),
                );
                self.dirty = true;
            }
            Some(Gesture::Press { .. }) => {}
            None => {
                self.set_hover(self.hit(at));
                if self.hover.is_some() && !self.tooltip {
                    self.hover_until = self
                        .config
                        .tooltip_delay
                        .map(|delay| Instant::now() + delay);
                }
            }
        }
    }

    fn start_file_drag(
        &mut self,
        id: u64,
        start: Point,
        origins: &HashMap<u64, Point>,
        serial: u32,
        queue: &QueueHandle<Self>,
    ) -> Option<(wl_data_source::WlDataSource, Option<DragPreview>)> {
        let output = self.outputs.get(&self.pointer_screen?)?;
        let layer = output.layer.as_ref()?;
        let anchor = self.desktop.get(id)?;
        let paths = self
            .desktop
            .icons
            .iter()
            .filter(|icon| origins.contains_key(&icon.id))
            .map(|icon| (!icon.drive).then(|| icon.path.clone()))
            .collect::<Option<Vec<_>>>()?;

        let scale = output.scale().div_ceil(120) as i32;
        let count = paths.len();
        let (icon, emblem) = self.icon_cache.images(anchor, &self.config, scale, false);
        let preview = DragPreview::new(
            self.globals.as_ref()?,
            queue,
            self.config.tile_size(),
            scale,
            |cr| {
                paint::icon(
                    cr,
                    anchor,
                    &self.icon_labels[&id],
                    &self.config,
                    paint::IconAppearance {
                        state: 2,
                        cut: false,
                        editor: None,
                    },
                    (&icon, &emblem),
                )?;
                if count > 1 {
                    paint::drag_count(cr, count, &self.config)?;
                }

                Ok(())
            },
        )
        .ok();

        let source = self.clipboard.start_file_drag(
            paths,
            &layer.surface,
            preview.as_ref().map(|preview| &preview.surface),
            serial,
        )?;

        if let Some(preview) = &preview {
            // Wayland anchors the preview at the pointer. Keep the original grab point
            // within the icon tile, including when the drag starts on the filename.
            preview.start(sub(anchor.at, start));
        }

        Some((source, preview))
    }

    pub fn finish_file_drag(&mut self, source: &wl_data_source::WlDataSource) {
        if self
            .file_drag
            .as_ref()
            .is_some_and(|drag| drag.source == *source)
        {
            self.file_drag = None;
            self.dirty = true;
        }
    }

    pub fn file_drag_drop_performed(&mut self, source: &wl_data_source::WlDataSource) {
        // A drop outside the desktop can wait on its destination for completion.
        if self
            .file_drag
            .as_ref()
            .is_some_and(|drag| drag.desktop_point.is_none())
        {
            self.finish_file_drag(source);
        }
    }

    fn drop_point(&self, location: DropLocation) -> Option<Point> {
        self.screens
            .iter()
            .find(|screen| screen.id == location.screen)
            .map(|screen| add(screen.rect.at, location.local))
    }

    pub fn update_file_drag_target(&mut self, location: Option<DropLocation>) {
        let Some(drag) = &self.file_drag else {
            return;
        };

        let point = location.and_then(|location| self.drop_point(location));
        let folder = point.and_then(|at| self.folder_at(at, &drag.origins));

        if drag.folder != folder || drag.desktop_point != point {
            let drag = self.file_drag.as_mut().unwrap();
            if drag.desktop_point.is_some() != point.is_some()
                && let Some(preview) = &drag.preview
            {
                preview.show(point.is_none());
            }

            drag.desktop_point = point;
            drag.folder = folder;
            self.dirty = true;
        }
    }

    fn receive_local_file_drop(&mut self) -> bool {
        let Some(drag) = self.file_drag.take() else {
            return false;
        };

        if let Some((offer, action)) = self.clipboard.take_local_drop()
            && let Some(at) = self.drop_point(offer.location)
        {
            self.drop_icon_group(
                drag.id,
                drag.start,
                &drag.origins,
                Some(at),
                action,
                Some(offer),
            );
        }

        self.dirty = true;
        true
    }

    fn drop_icon_group(
        &mut self,
        id: u64,
        start: Point,
        origins: &HashMap<u64, Point>,
        at: Option<Point>,
        action: DndAction,
        offer: Option<DropOffer>,
    ) {
        let target = at
            .and_then(|at| self.folder_at(at, origins))
            .and_then(|folder| self.desktop.get(folder))
            .map(|icon| icon.path.clone());

        if let Some(folder) = target {
            let paths = self
                .desktop
                .icons
                .iter()
                .filter(|icon| origins.contains_key(&icon.id))
                .map(|icon| icon.path.clone())
                .collect();

            self.desktop.move_group(origins, [0; 2]);
            let paste = Paste::into_folder(paths, folder, action);
            let title = if action == DndAction::Move {
                "Move Into Folder"
            } else {
                "Copy Into Folder"
            };

            self.start_file_operation(title, offer, |control| paste.run(control));
        } else {
            if let Some(at) = at {
                self.desktop.move_group(origins, sub(at, start));
            }

            self.desktop
                .drop_group(origins, id, &self.config, &self.screens);
            self.desktop.save(&self.config, &self.screens);
            if let Some(offer) = offer {
                offer.finish();
            }
        }
    }

    fn folder_at(&self, at: Point, origins: &HashMap<u64, Point>) -> Option<u64> {
        if self.file_operation_busy()
            || self
                .desktop
                .icons
                .iter()
                .any(|icon| icon.drive && origins.contains_key(&icon.id))
        {
            return None;
        }

        self.desktop
            .icons
            .iter()
            .rev()
            .find(|icon| {
                !origins.contains_key(&icon.id)
                    && icon.kind == "inode/directory"
                    && self.icon_labels[&icon.id].hit(icon.at).contains(at)
            })
            .map(|icon| icon.id)
    }

    pub fn pointer_entered(&mut self, serial: u32) {
        self.pointer_enter_serial = Some(serial);
        self.cursor_shape = None;
    }

    fn update_cursor(&mut self) {
        let Some(serial) = self.pointer_enter_serial else {
            return;
        };

        let shape = match &self.gesture {
            Some(Gesture::Drag {
                folder: Some(_), ..
            }) => Shape::Move,
            Some(Gesture::Drag { .. }) => Shape::Grabbing,
            _ => Shape::Default,
        };

        if self.cursor_shape == Some(shape) {
            return;
        }

        if let Some(cursor) = &self.cursor {
            cursor.set_shape(serial, shape);
        } else if let (Some(pointer), Some((surface, theme))) =
            (&self.pointer, &mut self.cursor_fallback)
        {
            let names: &[&str] = match shape {
                Shape::Move => &["dnd-move", "move", "grabbing", "left_ptr"],
                Shape::Grabbing => &["grabbing", "closedhand", "left_ptr"],
                _ => &["left_ptr", "default"],
            };

            for name in names {
                if let Some(cursor) = theme.get_cursor(name) {
                    let image = &cursor[0];
                    let (x, y) = image.hotspot();
                    let (width, height) = image.dimensions();
                    pointer.set_cursor(serial, Some(surface), x as i32, y as i32);
                    surface.attach(Some(image), 0, 0);
                    surface.damage_buffer(0, 0, width as i32, height as i32);
                    surface.commit();
                    break;
                }
            }
        }

        self.cursor_shape = Some(shape);
    }

    pub fn leave(&mut self) {
        self.pointer_enter_serial = None;
        self.pointer_screen = None;
        self.position = None;
        if let Some(Gesture::Drag { folder, .. }) = &mut self.gesture
            && folder.take().is_some()
        {
            self.dirty = true;
        }

        self.set_hover(None);
    }

    pub fn cancel_gesture(&mut self) {
        match self.gesture.take() {
            Some(Gesture::Drag { origins, .. }) => self.desktop.move_group(&origins, [0; 2]),
            Some(Gesture::Band { original, .. }) => self.selected = original,
            _ => {}
        }

        self.dirty = true;
    }

    pub fn button(&mut self, button: u32, pressed: bool, timestamp: u32) {
        if self.file_drag.is_some() {
            return;
        }

        if self.args.verbose {
            eprintln!(
                "pointer {button:#x} {} {:?}",
                if pressed { "down" } else { "up" },
                self.position
            );
        }

        let shift = self.modifier("Shift");
        if let Some(rename) = &mut self.rename {
            if pressed {
                if let Some(at) = self
                    .position
                    .filter(|at| button == LEFT && rename.area.bounds.contains(*at))
                {
                    let index =
                        paint::entry_index(rename, &self.config, sub(at, rename.area.bounds.at));

                    rename.entry.place_cursor(index, shift);
                    rename.changed();
                    self.dirty = true;
                } else {
                    self.cancel_rename();
                }
            }

            return;
        }

        if !pressed {
            let matches_button = match &self.gesture {
                Some(Gesture::Band { button: start, .. }) => button == *start,
                Some(_) => button == LEFT,
                None => false,
            };

            if !matches_button {
                return;
            }

            match self.gesture.take() {
                Some(Gesture::Press {
                    id,
                    start,
                    modifiers,
                    ..
                }) => {
                    self.select_icon(id, modifiers);
                    if modifiers.modifies_selection() {
                        self.last_click = None;
                    } else if self.last_click.is_some_and(|(previous, time, at)| {
                        previous == id
                            && timestamp.wrapping_sub(time) <= self.config.double_click_ms
                            && (0..2).all(|i| {
                                at[i].abs_diff(start[i]) <= self.config.double_click_distance
                            })
                    }) {
                        self.last_click = None;
                        if let Some(icon) = self.desktop.get(id) {
                            self.open_icon(icon);
                        }
                    } else {
                        self.last_click = Some((id, timestamp, start));
                    }
                }
                Some(Gesture::Drag {
                    id, start, origins, ..
                }) => {
                    self.drop_icon_group(id, start, &origins, self.position, DndAction::Move, None);
                }
                Some(Gesture::Band {
                    end,
                    additive: false,
                    ..
                }) => {
                    if end.is_none() && button == LEFT {
                        self.selected.clear();
                    }

                    if end.is_some() || button == LEFT {
                        self.selection_anchor = None;
                    }
                }
                _ => {}
            }

            self.start_grace();
            self.set_hover(self.position.and_then(|at| self.hit(at)));
            return;
        }

        let Some(at) = self.position else {
            return;
        };

        if self.gesture.is_some() {
            return;
        }

        if let Some(menu) = &self.menu {
            if button == LEFT
                && let Some(action) = menu.action(at)
            {
                self.menu_action(action);
            } else {
                self.dismiss_menu();
            }

            return;
        }

        self.dirty |= self.keyboard_icon.take().is_some();
        let hit = self.hit(at);
        let modifiers = self.selection_modifiers();
        self.tooltip = false;
        self.hover_until = None;
        if hit.is_none()
            && button != RIGHT
            && button == self.config.band_button
            && (self.band_modifier() || (!self.keyboard_focused && self.grace.is_some()))
        {
            self.gesture = Some(Gesture::Band {
                start: at,
                end: None,
                button,
                additive: modifiers.control,
                awaiting_modifiers: !self.keyboard_focused && !modifiers.modifies_selection(),
                original: self.selected.clone(),
            });
            self.last_click = None;
        } else if button == RIGHT {
            if let Some(id) = hit
                && !self.selected.contains(&id)
            {
                self.selected.clear();
                self.selected.insert(id);
                self.selection_anchor = Some(id);
            }

            if let Some(screen) = screen_for(at, &self.screens) {
                let selected = self
                    .desktop
                    .icons
                    .iter()
                    .filter(|icon| self.selected.contains(&icon.id));

                let local = selected.clone().all(|icon| !icon.drive);
                let is_folder = selected.clone().any(|icon| icon.kind == "inode/directory");
                self.menu = Some(Menu::new(
                    screen,
                    at,
                    menu::Options {
                        clicked_item: hit.is_some(),
                        can_open_with: self.selected.len() == 1
                            && selected.clone().any(|icon| {
                                !icon.drive
                                    && icon.launcher.is_none()
                                    && icon.kind != "inode/directory"
                            }),
                        selected: self.selected.len(),
                        local,
                        clipboard_has_files: self.clipboard.has_files(),
                        can_cancel_cut: self.can_cancel_cut(),
                        folder_selected: self.selected.len() == 1 && is_folder,
                        drive_actions: hit
                            .filter(|_| self.selected.len() == 1)
                            .and_then(|id| self.desktop.get(id))
                            .filter(|icon| icon.drive)
                            .zip(self.drive_watch.as_ref())
                            .map(|(icon, watch)| watch.actions(&icon.path))
                            .unwrap_or_default(),
                        show_hidden: self.desktop.show_hidden(&self.config),
                        keyboard_shortcuts: self.keyboard_focused
                            || (self.keyboard.is_some()
                                && self
                                    .outputs
                                    .get(&screen.id)
                                    .and_then(|output| output.layer.as_ref())
                                    .is_some_and(|layer| layer.role.version() >= 4)),
                        scale: self.outputs.get(&screen.id).map_or(120, Output::scale),
                    },
                    &self.config,
                ));
                self.menu_revision = self.menu_revision.wrapping_add(1);
            }
        } else if button == LEFT {
            if let Some(id) = hit {
                self.gesture = Some(Gesture::Press {
                    id,
                    start: at,
                    serial: self.input_serial,
                    modifiers,
                    awaiting_modifiers: !self.keyboard_focused && !modifiers.modifies_selection(),
                });
            } else {
                self.selected.clear();
                self.selection_anchor = None;
                self.last_click = None;
            }
        } else if button != MIDDLE {
            return;
        }

        self.start_grace();
    }

    pub fn escape(&mut self) {
        self.cancel_gesture();
        if self.menu.is_none() {
            self.cancel_cut();
        }

        self.dismiss_menu();
        self.selected.clear();
        self.selection_anchor = None;
        self.keyboard_icon = None;
    }

    fn dismiss_menu(&mut self) {
        self.dirty |= self.menu.take().is_some();
    }

    fn open_icon(&self, icon: &Icon) {
        if let Some(app) = &icon.launcher {
            let app = app.clone();
            confirm_run(
                &icon.path,
                "Run this application launcher?",
                "Run Launcher",
                move || Ok(app.launch(&[], gio::AppLaunchContext::NONE)?),
            );
        } else if !icon.drive
            && let Some(program) = Executable::for_path(&icon.path)
        {
            confirm_run(
                &icon.path,
                "Run this executable file?",
                "Run Program",
                move || Ok(program.run()?),
            );
        } else if let Err(error) = icon.open(&self.config) {
            message("Open", &format!("{}: {error}", icon.path.display()));
        }
    }

    fn can_cancel_cut(&self) -> bool {
        self.transfer.is_none() && self.clipboard.has_cut()
    }

    fn cancel_cut(&mut self) {
        if self.can_cancel_cut() {
            self.dirty |= self.clipboard.cancel_cut(self.input_serial);
        }
    }

    fn file_operation_busy(&self) -> bool {
        self.transfer.is_some() || self.clipboard.is_receiving()
    }

    fn can_receive_file_drop(&self) -> bool {
        self.desktop_stamp.is_some() && self.rename.is_none() && !self.file_operation_busy()
    }

    pub fn file_drop_screen(&self, surface: &wl_surface::WlSurface) -> Option<u32> {
        if self.file_drag.is_none() && !self.can_receive_file_drop() {
            return None;
        }

        self.outputs.iter().find_map(|(&id, output)| {
            output
                .layer
                .as_ref()
                .filter(|layer| layer.surface == *surface)
                .map(|_| id)
        })
    }

    pub fn receive_file_drop(&mut self) {
        if self.receive_local_file_drop() {
            return;
        }

        let folder = self
            .can_receive_file_drop()
            .then(|| self.config.desktop.clone());

        if let Err(error) = self.clipboard.drop_files(folder) {
            message("Drop Files", &error.to_string());
        }
    }

    fn paste(&mut self, folder: PathBuf) {
        if self.file_operation_busy() {
            return;
        }

        match self.clipboard.request(folder) {
            Ok(Some(paste)) => {
                self.start_file_operation("Paste", None, |control| paste.run(control))
            }
            Err(error) => message("Paste", &error),
            Ok(None) => {}
        }
    }

    fn start_file_operation(
        &mut self,
        title: &'static str,
        offer: Option<DropOffer>,
        run: impl FnOnce(&TransferContext) -> PasteResult + Send + 'static,
    ) {
        debug_assert!(self.transfer.is_none());
        self.transfer = Some((FileOperation::start(title, run), offer));
    }

    fn poll_file_operations(&mut self) {
        match self.clipboard.poll() {
            Some((title, Ok(received))) => {
                let paste = received.paste;
                self.start_file_operation(title, received.offer, |control| paste.run(control));
            }
            Some((title, Err(error))) => message(title, &error),
            None => {}
        }

        if let Some((transfer, offer)) = &mut self.transfer {
            let title = transfer.title;
            match transfer.poll() {
                Ok(result) => {
                    if let Some(offer) = offer.take()
                        && result.errors.is_empty()
                        && !result.cancelled
                        && result.skipped == 0
                    {
                        offer.finish();
                    }

                    self.transfer = None;
                    for path in &result.moved {
                        if path.parent() == Some(self.config.desktop.as_path()) {
                            self.desktop.forget_position(path);
                            self.save_positions_after_reload = true;
                        }
                    }

                    self.clipboard.finish(&result, self.input_serial);
                    self.pending_drops.extend(result.dropped);
                    self.reload_files = true;
                    self.dirty = true;
                    let mut feedback = result.errors;
                    if result.cancelled {
                        feedback.insert(
                            0,
                            if title == DELETE_TITLE {
                                "Deletion cancelled. Some items may already have been permanently deleted."
                            } else {
                                "Operation cancelled. Completed items were kept."
                            }
                            .to_owned(),
                        );
                    }

                    if result.skipped > 0 {
                        feedback.push(format!("Items skipped: {}", result.skipped));
                    }

                    if !feedback.is_empty() {
                        message(title, &feedback.join("\n"));
                    }
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.transfer = None;
                    message(title, "The file operation ended unexpectedly.");
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }

        if !self.file_operation_busy()
            && let Ok(paths) = self.delete_rx.try_recv()
        {
            self.start_file_operation(DELETE_TITLE, None, |control| delete_paths(paths, control));
        }
    }

    fn new_item(&mut self, name: &'static str, create: impl Fn(&Path) -> io::Result<()>) {
        let path = match create_item(&self.config.desktop, name, create) {
            Ok(path) => path,
            Err(error) => {
                message(name, &error.to_string());
                return;
            }
        };

        self.reload_desktop(false);
        self.selected.clear();
        self.selection_anchor = None;
        if let Some(icon) = self
            .desktop
            .icons
            .iter()
            .find(|icon| icon.path == path)
            .cloned()
        {
            self.selected.insert(icon.id);
            self.selection_anchor = Some(icon.id);
            self.start_rename(&icon);
        }

        self.desktop.save(&self.config, &self.screens);
        self.dirty = true;
    }

    fn menu_action(&mut self, action: Action) {
        if let Action::Submenu(kind) = action {
            if let Some(menu) = &mut self.menu {
                menu.show_submenu(kind);
                self.dirty = true;
            }

            return;
        }

        self.dismiss_menu();
        let icons: Vec<_> = self
            .desktop
            .icons
            .iter()
            .filter(|icon| self.selected.contains(&icon.id))
            .cloned()
            .collect();

        match action {
            Action::Open => {
                for icon in icons {
                    self.open_icon(&icon);
                }
            }
            Action::OpenWith => {
                if let [icon] = icons.as_slice() {
                    open_with(&icon.path);
                }
            }
            Action::NewFile => {
                self.new_item("New File", |path| fs::File::create_new(path).map(drop))
            }
            Action::NewFolder => self.new_item("New Folder", |path| fs::create_dir(path)),
            Action::Cut | Action::Copy => {
                let paths: Vec<_> = icons
                    .into_iter()
                    .filter(|icon| !icon.drive)
                    .map(|icon| icon.path)
                    .collect();

                if !paths.is_empty() {
                    self.clipboard.set(
                        FileSelection {
                            cut: matches!(action, Action::Cut),
                            paths,
                        },
                        self.input_serial,
                    );
                    self.dirty = true;
                }
            }
            Action::Paste => self.paste(self.config.desktop.clone()),
            Action::PasteInto => {
                if let Some(folder) = icons.first().filter(|icon| icon.kind == "inode/directory") {
                    self.paste(folder.path.clone());
                }
            }
            Action::CancelCut => self.cancel_cut(),
            Action::Rename => {
                if let Some(icon) = icons.first().filter(|icon| !icon.drive) {
                    self.start_rename(icon);
                }
            }
            Action::Trash => {
                let paths: Vec<_> = icons
                    .into_iter()
                    .filter(|icon| !icon.drive)
                    .map(|icon| icon.path)
                    .collect();

                if !paths.is_empty() && !self.file_operation_busy() {
                    self.start_file_operation("Move to Trash", None, |control| {
                        trash_paths(paths, control)
                    });
                }
            }
            Action::Delete => {
                let icons: Vec<_> = icons.into_iter().filter(|icon| !icon.drive).collect();
                if icons.is_empty() {
                    return;
                }

                let prompt = if icons.len() == 1 {
                    "Delete '{name}' permanently?".replace("{name}", &icons[0].name)
                } else {
                    "Delete {count} selected items permanently?"
                        .replace("{count}", &icons.len().to_string())
                };

                let targets = match icons
                    .into_iter()
                    .map(|icon| DeleteTarget::capture(icon.path))
                    .collect::<io::Result<Vec<_>>>()
                {
                    Ok(targets) => targets,
                    Err(error) => {
                        message(DELETE_TITLE, &error.to_string());
                        return;
                    }
                };

                let dialog = gtk::MessageDialog::new(
                    gtk::Window::NONE,
                    gtk::DialogFlags::empty(),
                    gtk::MessageType::Question,
                    gtk::ButtonsType::None,
                    &prompt,
                );

                dialog.add_buttons(&[
                    ("Cancel", gtk::ResponseType::Cancel),
                    (DELETE_TITLE, gtk::ResponseType::Accept),
                ]);
                dialog.set_default_response(gtk::ResponseType::Cancel);
                let targets = Cell::new(Some(targets));
                let tx = self.delete_tx.clone();
                dialog.connect_response(move |dialog, response| {
                    if response == gtk::ResponseType::Accept
                        && let Some(targets) = targets.take()
                    {
                        let _ = tx.send(targets);
                    }

                    dialog.close();
                });
                dialog.show_all();
                dialog.present();
            }
            Action::Properties => {
                let details = icons
                    .iter()
                    .map(|icon| {
                        let modified = icon
                            .modified
                            .and_then(|time| time.duration_since(SystemTime::UNIX_EPOCH).ok())
                            .and_then(|time| {
                                glib::DateTime::from_unix_local(time.as_secs() as i64).ok()
                            })
                            .and_then(|datetime| datetime.format("%c").ok())
                            .unwrap_or_default();

                        format!(
                            "{}\n{}\n{} · {} bytes\n{}",
                            icon.name,
                            icon.path.display(),
                            icon.kind,
                            icon.length,
                            modified
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n\n");

                message("Properties", &details);
            }
            Action::Folder => {
                if let Err(error) = open_path(&self.config.desktop) {
                    message("Open Desktop Folder", &error.to_string());
                }
            }
            Action::Drive(action) => {
                if let ([icon], Some(watch)) = (icons.as_slice(), self.drive_watch.as_ref())
                    && icon.drive
                {
                    let title = match action {
                        DriveAction::Unmount => "Unmount",
                        DriveAction::Eject => "Eject",
                    };

                    let name = icon.name.clone();
                    if !watch.run(&icon.path, action, move |result| {
                        if let Err(error) = result
                            && !error.matches(gio::IOErrorEnum::Cancelled)
                            && !error.matches(gio::IOErrorEnum::FailedHandled)
                        {
                            message(title, &format!("{name}: {error}"));
                        }
                    }) {
                        message(title, "This action is no longer available for the drive.");
                    }
                }
            }
            Action::Sort(order) => {
                self.desktop.sort(order, &self.config, &self.screens);
                self.desktop.save(&self.config, &self.screens);
            }
            Action::Hidden => {
                if let Err(error) = self.desktop.toggle_hidden(&self.config) {
                    message("Show Hidden Files", &error.to_string());
                } else {
                    self.reload_files = true;
                }
            }
            Action::Submenu(_) => {}
        }
    }

    fn start_rename(&mut self, icon: &Icon) {
        let tile = icon.rect(&self.config);
        let Some(screen) = screen_for(
            add(tile.at, tile.size.map(|value| value / 2)),
            &self.screens,
        ) else {
            return;
        };

        let area = self.icon_labels[&icon.id].edit_area(icon.at, tile.size[0]);
        self.rename = Some(Rename::new(icon, screen.id, area));
        self.keyboard_icon = None;
        self.set_hover(None);
        self.last_click = None;
        self.dirty = true;
    }

    pub fn cancel_rename(&mut self) {
        self.dirty |= self.rename.take().is_some();
    }

    pub fn set_repeat_info(&mut self, rate: i32, delay: i32) {
        self.repeating_key = None;
        self.repeat_timing = (rate > 0 && delay >= 0).then(|| {
            (
                Duration::from_millis(delay as u64),
                Duration::from_secs_f64(1.0 / f64::from(rate)),
            )
        });
    }

    pub fn key_down(&mut self, key: u32) {
        let code = (key + 8).into();
        if let (Some((delay, _)), Some(map)) = (self.repeat_timing, &self.keymap)
            && map.get_keymap().key_repeats(code)
            && matches!(
                map.key_get_one_sym(code),
                xkb::Keysym::Left
                    | xkb::Keysym::Right
                    | xkb::Keysym::Up
                    | xkb::Keysym::Down
                    | xkb::Keysym::KP_Left
                    | xkb::Keysym::KP_Right
                    | xkb::Keysym::KP_Up
                    | xkb::Keysym::KP_Down
            )
        {
            self.repeating_key = Some((key, Instant::now() + delay));
        }

        self.key_pressed(key);
    }

    pub fn key_up(&mut self, key: u32) {
        if self.repeating_key.is_some_and(|(held, _)| held == key) {
            self.repeating_key = None;
        }
    }

    pub fn stop_key_repeat(&mut self) {
        self.repeating_key = None;
    }

    fn key_pressed(&mut self, key: u32) {
        let Some(map) = &self.keymap else {
            return;
        };

        let key = (key + 8).into();
        let symbol = map.key_get_one_sym(key);
        let ctrl = self.modifier("Control");
        let shift = self.modifier("Shift");
        if self.rename.is_some() {
            match symbol {
                xkb::Keysym::Escape => self.cancel_rename(),
                xkb::Keysym::Return | xkb::Keysym::KP_Enter => self.commit_rename(),
                _ => {
                    let typed = map.key_get_utf8(key);
                    let rename = self.rename.as_mut().unwrap();
                    if rename.key(symbol, typed, ctrl, shift) {
                        rename.changed();
                        self.dirty = true;
                    }
                }
            }
        } else {
            match symbol {
                xkb::Keysym::Escape => self.escape(),
                xkb::Keysym::Left | xkb::Keysym::KP_Left => self.navigate(0, -1, ctrl, shift),
                xkb::Keysym::Right | xkb::Keysym::KP_Right => self.navigate(0, 1, ctrl, shift),
                xkb::Keysym::Up | xkb::Keysym::KP_Up => self.navigate(1, -1, ctrl, shift),
                xkb::Keysym::Down | xkb::Keysym::KP_Down => self.navigate(1, 1, ctrl, shift),
                xkb::Keysym::a | xkb::Keysym::A if ctrl && self.navigation_ready() => {
                    self.selected
                        .extend(self.desktop.icons.iter().map(|icon| icon.id));
                    self.dirty = true;
                }
                xkb::Keysym::space if ctrl && self.navigation_ready() => {
                    if let Some(id) = self.keyboard_icon {
                        self.select_icon(
                            id,
                            SelectionModifiers {
                                control: true,
                                shift: false,
                            },
                        );
                        self.dirty = true;
                    }
                }
                xkb::Keysym::Return | xkb::Keysym::KP_Enter if self.navigation_ready() => {
                    if let Some(icon) = self.keyboard_icon.and_then(|id| self.desktop.get(id)) {
                        self.open_icon(icon);
                    } else if self.selected.len() == 1 {
                        self.menu_action(Action::Open);
                    }
                }
                xkb::Keysym::x | xkb::Keysym::X if ctrl => self.menu_action(Action::Cut),
                xkb::Keysym::c | xkb::Keysym::C if ctrl => self.menu_action(Action::Copy),
                xkb::Keysym::v | xkb::Keysym::V if ctrl => self.menu_action(Action::Paste),
                xkb::Keysym::n | xkb::Keysym::N if ctrl && shift => {
                    self.menu_action(Action::NewFolder)
                }
                xkb::Keysym::Delete | xkb::Keysym::KP_Delete if !self.selected.is_empty() => {
                    self.menu_action(if shift { Action::Delete } else { Action::Trash });
                }
                xkb::Keysym::F2 if self.selected.len() == 1 => {
                    self.menu_action(Action::Rename);
                }
                _ => {}
            }
        }
    }

    fn navigation_ready(&self) -> bool {
        self.gesture.is_none() && self.file_drag.is_none() && self.menu.is_none()
    }

    fn navigate(&mut self, axis: usize, direction: i64, control: bool, shift: bool) {
        if !self.navigation_ready() {
            return;
        }

        let current = self
            .keyboard_icon
            .or(self.selection_anchor)
            .and_then(|id| self.desktop.get(id))
            .or_else(|| {
                self.desktop
                    .icons
                    .iter()
                    .find(|icon| self.selected.contains(&icon.id))
            });

        let next = match current {
            Some(icon) => self.desktop.neighbor(icon, axis, direction),
            None => self
                .desktop
                .icons
                .iter()
                .min_by_key(|icon| {
                    (
                        i64::from(icon.at[axis]) * direction,
                        icon.at[1 - axis],
                        icon.id,
                    )
                })
                .map(|icon| icon.id),
        };

        let Some(id) = next else {
            return;
        };

        self.keyboard_icon = Some(id);
        if shift {
            self.selection_anchor = self.selection_anchor.or(current.map(|icon| icon.id));
            self.select_icon(id, SelectionModifiers { control, shift });
        } else if !control {
            self.selected.clear();
            self.select_icon(id, SelectionModifiers { control, shift });
        }

        self.dirty = true;
    }

    fn commit_rename(&mut self) {
        let Some(rename) = &self.rename else {
            return;
        };

        let name = &rename.entry.name;
        let source = &rename.path;
        if source
            .file_name()
            .is_some_and(|original| original.to_string_lossy() == name.as_str())
        {
            self.cancel_rename();
            return;
        }

        let valid = matches!(
            Path::new(name).components().next(),
            Some(std::path::Component::Normal(_))
        ) && !name.contains(['/', '\0']);

        let dest = source.with_file_name(name);
        let result = if valid {
            gio::File::for_path(source)
                .move_(
                    &gio::File::for_path(&dest),
                    gio::FileCopyFlags::NOFOLLOW_SYMLINKS,
                    gio::Cancellable::NONE,
                    None,
                )
                .map_err(|error| error.to_string())
        } else {
            Err("Enter a single filename.".to_owned())
        };

        match result {
            Ok(()) => {
                let source = self.rename.take().unwrap().path;
                self.desktop
                    .rename_position(&source, &dest, &self.config, &self.screens);
                self.reload_desktop(false);
                self.selected.clear();
                self.selected.extend(
                    self.desktop
                        .icons
                        .iter()
                        .filter(|icon| icon.path == dest)
                        .map(|icon| icon.id),
                );
                self.selection_anchor = self.selected.iter().next().copied();
                self.desktop.save(&self.config, &self.screens);
            }
            Err(error) => {
                let rename = self.rename.as_mut().unwrap();
                rename.changed();
                rename.error = Some(error);
            }
        }

        self.dirty = true;
    }

    fn render_rename(&mut self, queue: &QueueHandle<Self>) -> Result<(), Failure> {
        let (Some(rename), Some(globals)) = (&mut self.rename, &self.globals) else {
            return Ok(());
        };

        let Some(output) = self.outputs.get(&rename.screen) else {
            return Ok(());
        };

        let Some(screen) = self
            .screens
            .iter()
            .find(|screen| screen.id == rename.screen)
        else {
            return Ok(());
        };

        if rename.layer.is_none() {
            rename.layer = Some(LayerSurface::rename(&output.proxy, globals, queue)?);
        }

        let layer = rename.layer.as_mut().unwrap();
        if layer.size.contains(&0) {
            return Ok(());
        }

        let Some(error) = &rename.error else {
            if layer.tiles.remove(&TileKey::Rename).is_some() {
                layer.surface.commit();
            }

            return Ok(());
        };

        let field = rename.area.bounds;
        let size = [
            field.size[0].max(200).min(screen.rect.size[0]),
            (self.config.ui_size * 3.0).ceil() as i32 + 6,
        ];

        let below = field.at[1] + field.size[1] + 4;
        let top = if below + size[1] <= screen.rect.at[1] + screen.rect.size[1] {
            below
        } else {
            field.at[1] - size[1] - 4
        };

        let rect = Rect {
            at: screen.rect.clamp([field.at[0], top], size),
            size,
        };

        let tile = layer
            .tiles
            .entry(TileKey::Rename)
            .or_insert_with(|| Tile::new(globals, &layer.surface, queue));

        let item = SceneTile {
            key: TileKey::Rename,
            rect,
            revision: rename.revision,
            state: 0,
        };

        let (changed, waiting) =
            tile.update(item, screen, output.scale(), globals, queue, |cr| {
                paint::rename_error(cr, error, &self.config, rect.size)
            })?;

        self.waiting |= waiting;
        if changed {
            layer.surface.commit();
        }

        Ok(())
    }

    pub fn render(&mut self, queue: &QueueHandle<Self>) -> Result<(), Failure> {
        let Some(globals) = &self.globals else {
            return Ok(());
        };

        self.dirty = false;
        self.waiting = false;
        let capture = self.gesture.is_some()
            || self.menu.is_some()
            || self.rename.is_some()
            || !self.selected.is_empty()
            || self.clipboard.has_files()
            || (self.desktop_stamp.is_some()
                && (self.desktop.icons.is_empty()
                    || self.clipboard.accepts_drops()
                    || self.config.band_modifier.is_none()))
            || self
                .config
                .band_modifier
                .is_some_and(|modifier| self.modifier(modifier))
            || self.grace.is_some();

        let animate = matches!(
            self.gesture,
            Some(Gesture::Drag { .. } | Gesture::Band { end: Some(_), .. })
        ) || self
            .file_drag
            .as_ref()
            .is_some_and(|drag| drag.desktop_point.is_some());

        // Desktop positioning stays in our scene while the compositor handles the
        // drag protocol. Draw from the original positions until the drop is accepted.
        let desktop_drag = self.file_drag.as_ref().and_then(|drag| {
            drag.desktop_point
                .map(|point| (&drag.origins, sub(point, drag.start)))
        });

        let (drag_origins, drop_target) = match &self.gesture {
            Some(Gesture::Drag {
                origins, folder, ..
            }) => (Some(origins), *folder),
            _ => (None, self.file_drag.as_ref().and_then(|drag| drag.folder)),
        };

        let panels = self.menu.as_ref().map(|menu| (menu.screen, menu.panels()));
        let tooltip = self
            .tooltip
            .then(|| self.hover.and_then(|id| self.desktop.get(id)))
            .flatten();

        for screen in &self.screens {
            let Some(output) = self.outputs.get_mut(&screen.id) else {
                continue;
            };

            let scale = output.scale();
            let Some(layer) = output.layer.as_mut() else {
                continue;
            };

            if animate && layer.pending_frame {
                continue;
            }

            let mut scene = Vec::new();
            let mut input = Vec::new();
            let mut dragged_tiles = Vec::new();
            if capture {
                input.push(Rect {
                    at: [0; 2],
                    size: screen.rect.size,
                });
            }

            for (index, icon) in self.desktop.icons.iter().enumerate() {
                let mut rect = icon.rect(&self.config);
                let dragged_position = desktop_drag
                    .and_then(|(origins, delta)| origins.get(&icon.id).map(|&at| add(at, delta)));

                if let Some(at) = dragged_position {
                    rect.at = at;
                }

                let center = add(rect.at, rect.size.map(|v| v / 2));
                if screen_for(center, &self.screens).map(|owner| owner.id) != Some(screen.id) {
                    continue;
                }

                let is_target = drop_target == Some(icon.id);
                let is_dragged = dragged_position.is_some()
                    || drag_origins.is_some_and(|origins| origins.contains_key(&icon.id));

                let state = if is_target || self.selected.contains(&icon.id) {
                    2
                } else {
                    usize::from(self.hover == Some(icon.id))
                };

                let editing = self
                    .rename
                    .as_ref()
                    .is_some_and(|rename| rename.id == icon.id);

                let tile = (
                    SceneTile {
                        // New drag surfaces start above the existing desktop surfaces.
                        key: if is_dragged {
                            TileKey::DragIcon(icon.id)
                        } else {
                            TileKey::Icon(icon.id)
                        },
                        rect,
                        revision: icon.revision,
                        state: state
                            + 3 * usize::from(editing)
                            + ICON_CUT_STATE * usize::from(self.clipboard.is_cut(&icon.path))
                            + ICON_DROP_TARGET_STATE * usize::from(is_target)
                            + ICON_KEYBOARD_FOCUS_STATE
                                * usize::from(
                                    self.keyboard_focused && self.keyboard_icon == Some(icon.id),
                                ),
                    },
                    Some(index),
                );

                if is_dragged {
                    dragged_tiles.push(tile);
                } else {
                    scene.push(tile);
                }

                if !capture {
                    let mut hit = self.icon_labels[&icon.id].hit(icon.at);
                    hit.at = sub(hit.at, screen.rect.at);
                    input.push(hit);
                }
            }

            scene.extend(dragged_tiles);

            if let Some(Gesture::Band {
                start,
                end: Some(end),
                ..
            }) = &self.gesture
            {
                let band = Rect::between(*start, *end);
                if screen.rect.intersects(band) {
                    let at = std::array::from_fn(|i| band.at[i].max(screen.rect.at[i]));
                    let size = std::array::from_fn(|i| {
                        (band.at[i] + band.size[i]).min(screen.rect.at[i] + screen.rect.size[i])
                            - at[i]
                    });

                    scene.push((
                        SceneTile {
                            key: TileKey::Band,
                            rect: Rect { at, size },
                            revision: 0,
                            state: 0,
                        },
                        None,
                    ));
                }
            }

            if let Some(icon) = tooltip
                && screen
                    .rect
                    .contains(add(icon.at, self.config.tile_size().map(|v| v / 2)))
            {
                let size = [
                    (self.config.ui_size * 25.0).ceil() as i32,
                    (self.config.ui_size * 4.6).ceil() as i32 + 10,
                ];

                scene.push((
                    SceneTile {
                        key: TileKey::Tooltip,
                        rect: Rect {
                            at: screen
                                .rect
                                .clamp(add(icon.at, [0, self.config.tile_size()[1] + 4]), size),
                            size,
                        },
                        revision: icon.id,
                        state: 0,
                    },
                    None,
                ));
            }

            if let Some((id, (main, submenu))) = &panels
                && *id == screen.id
            {
                let child = submenu.map(|(kind, panel)| (TileKey::Submenu(kind), panel));
                for (key, panel) in std::iter::once((TileKey::Menu, *main)).chain(child) {
                    scene.push((
                        SceneTile {
                            key,
                            rect: panel.rect,
                            revision: self.menu_revision,
                            state: panel.focused.map_or(0, |row| row + 1),
                        },
                        None,
                    ));
                }
            }

            let stack: Vec<_> = scene.iter().map(|(item, _)| item.key).collect();
            let restack = layer.stack != stack;
            if restack {
                let keys: HashSet<_> = stack.iter().copied().collect();
                layer.tiles.retain(|key, _| keys.contains(key));
                layer.stack = stack;
            }

            let mut changed = restack;
            if input != layer.input {
                globals.set_input(&layer.surface, queue, &input);
                layer.input = input;
                changed = true;
            }

            let mut under = layer.surface.clone();
            for (mut item, icon_index) in scene {
                let tile = layer
                    .tiles
                    .entry(item.key)
                    .or_insert_with(|| Tile::new(globals, &layer.surface, queue));

                if restack {
                    tile.sub.place_above(&under);
                    under = tile.surface.clone();
                }

                item.revision = item
                    .revision
                    .wrapping_add(self.artwork_revision.rotate_left(32));
                let cut = item.state % ICON_DROP_TARGET_STATE >= ICON_CUT_STATE;
                let mut images = None;
                let icon = if let Some(index) = icon_index {
                    let icon = &self.desktop.icons[index];
                    images = Some(self.icon_cache.images(
                        icon,
                        &self.config,
                        scale.div_ceil(120) as i32,
                        cut,
                    ));
                    Some(icon)
                } else {
                    None
                };

                let editor = self
                    .rename
                    .as_ref()
                    .filter(|rename| icon.is_some_and(|icon| icon.id == rename.id));

                if let Some(editor) = editor {
                    item.revision = item.revision.wrapping_add(editor.revision);
                }

                let (updated, waiting) =
                    tile.update(item, screen, scale, globals, queue, |cr| match item.key {
                        TileKey::Icon(_) | TileKey::DragIcon(_) => {
                            let (image, emblem) = images.as_ref().unwrap();
                            let icon = icon.unwrap();
                            let label = &self.icon_labels[&icon.id];
                            paint::icon(
                                cr,
                                icon,
                                label,
                                &self.config,
                                paint::IconAppearance {
                                    state: item.state % 3,
                                    cut,
                                    editor: editor.map(|rename| &rename.entry),
                                },
                                (image, emblem),
                            )?;
                            if drop_target == Some(icon.id) {
                                paint::drop_target(
                                    cr,
                                    label.hit([0; 2]),
                                    self.config.selection_bg,
                                )?;
                            }

                            if item.state >= ICON_KEYBOARD_FOCUS_STATE {
                                paint::keyboard_focus(cr, label.hit([0; 2]))?;
                            }

                            Ok(())
                        }
                        TileKey::Band => paint::fill(cr, [0; 2], [1; 2], [0.15, 0.48, 0.90, 0.30]),
                        TileKey::Menu | TileKey::Submenu(_) => {
                            let (_, (main, submenu)) = panels.as_ref().unwrap();
                            let panel = if item.key == TileKey::Menu {
                                *main
                            } else {
                                submenu.unwrap().1
                            };

                            menu::paint(cr, &self.config, panel)
                        }
                        TileKey::Rename => unreachable!("Rename is on its own layer"),
                        TileKey::Tooltip => {
                            let icon = tooltip.unwrap();
                            paint::tooltip(cr, &icon.path, &self.config, item.rect.size)
                        }
                    })?;

                changed |= updated;
                self.waiting |= waiting;
            }

            if changed {
                if animate && !layer.pending_frame {
                    layer.surface.frame(queue, screen.id);
                    layer.pending_frame = true;
                }

                layer.surface.commit();
            }
        }

        Ok(())
    }
}

fn create_item(
    parent: &Path,
    name: &str,
    create: impl Fn(&Path) -> io::Result<()>,
) -> io::Result<PathBuf> {
    for suffix in 1..1000 {
        let path = if suffix == 1 {
            parent.join(name)
        } else {
            parent.join(format!("{name} ({suffix})"))
        };

        match create(&path) {
            Ok(()) => return Ok(path),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }

    Err(io::Error::other("Could not find a free name."))
}

fn keyboard_dialog_visible() -> bool {
    gtk::Window::list_toplevels()
        .iter()
        .filter_map(|widget| widget.downcast_ref::<gtk::Window>())
        .any(|window| window.is_visible() && window.accepts_focus())
}

fn confirm_run(
    path: &Path,
    prompt: &str,
    button: &str,
    run: impl FnOnce() -> Result<(), Box<dyn std::error::Error>> + 'static,
) {
    let dialog = gtk::MessageDialog::new(
        gtk::Window::NONE,
        gtk::DialogFlags::empty(),
        gtk::MessageType::Warning,
        gtk::ButtonsType::None,
        prompt,
    );

    dialog.set_secondary_text(Some(&format!(
        "{}\n\nThis file can run commands on your computer. Only run files you trust.",
        path.display()
    )));
    dialog.add_buttons(&[
        ("Cancel", gtk::ResponseType::Cancel),
        (button, gtk::ResponseType::Accept),
    ]);
    dialog.set_default_response(gtk::ResponseType::Cancel);
    let path = path.to_owned();
    let run = Cell::new(Some(run));
    dialog.connect_response(move |dialog, response| {
        if response == gtk::ResponseType::Accept
            && let Some(run) = run.take()
            && let Err(error) = run()
        {
            message("Open", &format!("{}: {error}", path.display()));
        }

        dialog.close();
    });
    dialog.show_all();
    if let Some(cancel) = dialog.widget_for_response(gtk::ResponseType::Cancel) {
        cancel.grab_focus();
    }

    dialog.present();
}

fn open_with(path: &Path) {
    let file = gio::File::for_path(path);
    let dialog = gtk::AppChooserDialog::new(gtk::Window::NONE, gtk::DialogFlags::empty(), &file);
    dialog.set_title("Open With…");
    dialog.set_heading("");
    dialog.connect_response(move |dialog, response| {
        if response == gtk::ResponseType::Ok
            && let Some(app) = dialog.app_info()
            && let Err(error) = app.launch(std::slice::from_ref(&file), gio::AppLaunchContext::NONE)
        {
            message("Open With…", &error.to_string());
        }

        dialog.close();
    });
    dialog.show_all();
    dialog.present();
}

fn message(title: &str, text: &str) {
    let dialog = gtk::MessageDialog::new(
        gtk::Window::NONE,
        gtk::DialogFlags::empty(),
        gtk::MessageType::Info,
        gtk::ButtonsType::Close,
        text,
    );

    dialog.set_title(title);
    dialog.connect_response(|dialog, _| dialog.close());
    dialog.show_all();
    dialog.present();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_folder_uses_a_free_name_without_touching_existing_items() {
        let desktop = tempfile::tempdir().unwrap();
        let existing = desktop.path().join("New Folder");
        fs::write(&existing, "existing file").unwrap();
        fs::create_dir(desktop.path().join("New Folder (2)")).unwrap();

        let created =
            create_item(desktop.path(), "New Folder", |path| fs::create_dir(path)).unwrap();

        assert_eq!(created, desktop.path().join("New Folder (3)"));
        assert!(created.is_dir());
        assert_eq!(fs::read_to_string(existing).unwrap(), "existing file");
    }

    #[test]
    fn new_file_uses_a_free_name_and_is_empty() {
        let desktop = tempfile::tempdir().unwrap();
        let existing = desktop.path().join("New File");
        fs::write(&existing, "existing file").unwrap();
        fs::create_dir(desktop.path().join("New File (2)")).unwrap();

        let created = create_item(desktop.path(), "New File", |path| {
            fs::File::create_new(path).map(drop)
        })
        .unwrap();

        assert_eq!(created, desktop.path().join("New File (3)"));
        assert_eq!(fs::read(created).unwrap(), b"");
        assert_eq!(fs::read_to_string(existing).unwrap(), "existing file");
    }
}
