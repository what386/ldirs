use std::{
    cmp::Reverse,
    collections::{BTreeMap, BinaryHeap, HashMap, HashSet},
    fs, io,
    os::unix::{
        ffi::OsStrExt,
        fs::{MetadataExt, PermissionsExt},
    },
    path::{Path, PathBuf},
    process::Command,
    time::SystemTime,
};

use gio_unix::DesktopAppInfo;
use gtk::{gio, prelude::*};
use serde::{Deserialize, Serialize};

use crate::{
    config::{Config, Placement, atomic_write},
    drives::Drive,
};

pub type Point = [i32; 2];

pub fn add(a: Point, b: Point) -> Point {
    [a[0] + b[0], a[1] + b[1]]
}

pub fn sub(a: Point, b: Point) -> Point {
    [a[0] - b[0], a[1] - b[1]]
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
    pub at: Point,
    pub size: Point,
}

impl Rect {
    pub fn contains(self, point: Point) -> bool {
        let end = add(self.at, self.size);
        (self.at[0]..end[0]).contains(&point[0]) && (self.at[1]..end[1]).contains(&point[1])
    }

    pub fn intersects(self, other: Self) -> bool {
        (0..2).all(|i| {
            self.at[i] < other.at[i] + other.size[i] && other.at[i] < self.at[i] + self.size[i]
        })
    }

    pub fn clamp(self, point: Point, size: Point) -> Point {
        std::array::from_fn(|i| {
            point[i].clamp(self.at[i], self.at[i] + (self.size[i] - size[i]).max(0))
        })
    }

    pub fn between(a: Point, b: Point) -> Self {
        Self {
            at: [a[0].min(b[0]), a[1].min(b[1])],
            size: [(a[0] - b[0]).abs().max(1), (a[1] - b[1]).abs().max(1)],
        }
    }
}

#[derive(Clone)]
pub struct Screen {
    pub id: u32,
    pub name: String,
    pub rect: Rect,
}

#[derive(Clone, Copy)]
pub struct DropLocation {
    pub screen: u32,
    pub local: Point,
}

pub struct DroppedItems {
    pub location: DropLocation,
    pub paths: Vec<PathBuf>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct Position {
    x: f64,
    y: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    monitor: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    local: Option<Point>,
}

impl Position {
    fn resolve(&self, screens: &[Screen], config: &Config) -> Point {
        if let Some(screen) = screens
            .iter()
            .find(|s| Some(&s.name) == self.monitor.as_ref())
            && let Some(local) = self
                .local
                .filter(|p| p.iter().all(|v| v.abs_diff(0) <= 100_000))
        {
            return sub(add(screen.rect.at, local), config.icon_offset());
        }

        sub(
            [
                self.x.clamp(-100_000.0, 100_000.0) as i32,
                self.y.clamp(-100_000.0, 100_000.0) as i32,
            ],
            config.icon_offset(),
        )
    }
}

#[derive(Clone)]
pub struct Icon {
    pub id: u64,
    pub path: PathBuf,
    pub name: String,
    pub kind: String,
    pub at: Point,
    pub modified: Option<SystemTime>,
    pub length: u64,
    pub symlink: bool,
    pub readonly: bool,
    pub launcher: Option<DesktopAppInfo>,
    pub drive: bool,
    pub revision: u64,
}

impl Icon {
    fn file(path: PathBuf) -> Option<Self> {
        let link = path.symlink_metadata().ok()?;
        let symlink = link.is_symlink();
        let meta = path.metadata().unwrap_or(link);
        let directory = meta.is_dir();
        let launcher = (path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("desktop"))
            && !directory)
            .then(|| DesktopAppInfo::from_filename(&path))
            .flatten();

        let name = launcher.as_ref().map_or_else(
            || {
                path.file_name()
                    .unwrap_or(path.as_os_str())
                    .to_string_lossy()
                    .into_owned()
            },
            |app| app.display_name().to_string(),
        );

        let kind = if directory {
            "inode/directory".into()
        } else if meta.is_file() {
            let mut kind = gio::File::for_path(&path)
                .query_info(
                    "standard::content-type",
                    gio::FileQueryInfoFlags::NONE,
                    gio::Cancellable::NONE,
                )
                .ok()
                .and_then(|info| info.content_type())
                .unwrap_or_else(|| "application/octet-stream".into());

            if meta.len() == 0 || gio::content_type_is_unknown(&kind) {
                let (guessed, _) = gio::content_type_guess(path.file_name().map(Path::new), None);
                if !gio::content_type_is_unknown(&guessed) {
                    kind = guessed;
                }
            }

            kind.to_string()
        } else {
            "application/octet-stream".into()
        };

        Some(Self {
            id: 0,
            path,
            name,
            kind,
            at: [0, 0],
            modified: meta.modified().ok(),
            length: meta.len(),
            symlink,
            readonly: meta.permissions().mode() & 0o222 == 0,
            launcher,
            drive: false,
            revision: 0,
        })
    }

    fn mounted(drive: &Drive) -> Self {
        let name = drive
            .mount_point
            .file_name()
            .unwrap_or(drive.mount_point.as_os_str())
            .to_string_lossy()
            .into_owned();

        Self {
            id: 0,
            path: drive.mount_point.clone(),
            name,
            kind: "drive".into(),
            at: [0, 0],
            modified: None,
            length: 0,
            symlink: false,
            readonly: drive.readonly,
            launcher: None,
            drive: true,
            revision: 0,
        }
    }

    pub fn rect(&self, config: &Config) -> Rect {
        Rect {
            at: self.at,
            size: config.tile_size(),
        }
    }

    pub fn open(&self, config: &Config) -> Result<(), Box<dyn std::error::Error>> {
        if self.drive
            && let Some(opener) = &config.mount_opener
        {
            let mut args = gtk::glib::shell_parse_argv(opener)?.into_iter();
            let command = args
                .next()
                .ok_or_else(|| io::Error::other("No file manager configured"))?;

            spawn_command(Command::new(command).args(args).arg(&self.path))?;
        } else {
            open_path(&self.path)?;
        }

        Ok(())
    }
}

pub fn open_path(path: &Path) -> Result<(), gtk::glib::Error> {
    gio::AppInfo::launch_default_for_uri(
        &gio::File::for_path(path).uri(),
        gio::AppLaunchContext::NONE,
    )
}

pub struct Executable {
    path: PathBuf,
    original: fs::Metadata,
}

impl Executable {
    pub fn for_path(path: &Path) -> Option<Self> {
        let path = std::path::absolute(path).ok()?;
        let original = path.metadata().ok()?;
        (original.is_file() && original.mode() & 0o111 != 0).then_some(Self { path, original })
    }

    pub fn run(self) -> io::Result<()> {
        let current = self.path.metadata()?;
        let fingerprint =
            |meta: &fs::Metadata| (meta.dev(), meta.ino(), meta.ctime(), meta.ctime_nsec());

        if fingerprint(&current) != fingerprint(&self.original) {
            return Err(io::Error::other(
                "The program changed before it could be run",
            ));
        }

        let folder = self
            .path
            .parent()
            .ok_or_else(|| io::Error::other("Missing program folder"))?;

        spawn_command(Command::new(&self.path).current_dir(folder))
    }
}

fn spawn_command(command: &mut Command) -> io::Result<()> {
    let mut child = command.spawn()?;

    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Sort {
    Name,
    Type,
    Date,
    Grid,
}

pub struct Desktop {
    pub icons: Vec<Icon>,
    overflow: Vec<Icon>,
    pub drives: Vec<Drive>,
    positions: BTreeMap<String, Position>,
    hidden: Option<bool>,
    next_id: u64,
}

fn path_key(path: &Path) -> String {
    if let Some(text) = path.to_str() {
        return text.into();
    }

    let mut key = String::from("\0");
    use std::fmt::Write;
    for byte in path.as_os_str().as_bytes() {
        let _ = write!(key, "{byte:02x}");
    }

    key
}

fn view_state(config: &Config) -> PathBuf {
    config.positions.with_extension("state.json")
}

fn read_view_state(path: &Path) -> io::Result<BTreeMap<String, bool>> {
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(io::Error::other),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(error) => Err(error),
    }
}

impl Desktop {
    pub fn new(config: &Config) -> Self {
        let positions = match fs::read(&config.positions) {
            Ok(bytes) => {
                match serde_json::from_slice::<BTreeMap<String, serde_json::Value>>(&bytes) {
                    Ok(entries) => entries
                        .into_iter()
                        .filter_map(|(key, value)| Some((key, serde_json::from_value(value).ok()?)))
                        .collect(),
                    Err(error) => {
                        eprintln!("{}: {error}", config.positions.display());
                        BTreeMap::new()
                    }
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => BTreeMap::new(),
            Err(error) => {
                eprintln!("{}: {error}", config.positions.display());
                BTreeMap::new()
            }
        };

        let state_path = view_state(config);
        let hidden = match read_view_state(&state_path) {
            Ok(state) => state.get(&path_key(&config.desktop)).copied(),
            Err(error) => {
                eprintln!("{}: {error}", state_path.display());
                None
            }
        };

        Self {
            icons: Vec::new(),
            overflow: Vec::new(),
            drives: Vec::new(),
            positions,
            hidden,
            next_id: 0,
        }
    }

    pub fn show_hidden(&self, config: &Config) -> bool {
        self.hidden.unwrap_or(config.hidden)
    }

    pub fn toggle_hidden(&mut self, config: &Config) -> io::Result<()> {
        let value = !self.show_hidden(config);
        let path = view_state(config);
        let mut state = read_view_state(&path)?;
        state.insert(path_key(&config.desktop), value);
        let bytes = serde_json::to_vec_pretty(&state).map_err(io::Error::other)?;
        atomic_write(&path, &bytes)?;
        self.hidden = Some(value);
        Ok(())
    }

    pub fn reload(&mut self, config: &Config, screens: &[Screen], reflow: bool) {
        if screens.is_empty() {
            return;
        }

        let mut old: HashMap<_, _> = self
            .icons
            .drain(..)
            .map(|icon| (icon.path.clone(), (icon, true)))
            .chain(
                self.overflow
                    .drain(..)
                    .map(|icon| (icon.path.clone(), (icon, false))),
            )
            .collect();

        let mut paths: Vec<_> = fs::read_dir(&config.desktop)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|entry| {
                self.show_hidden(config) || !entry.file_name().as_bytes().starts_with(b".")
            })
            .map(|entry| entry.path())
            .collect();

        paths.sort();
        let mounted: HashSet<_> = self.drives.iter().map(|drive| &drive.mount_point).collect();
        self.icons = paths
            .into_iter()
            .filter(|path| !mounted.contains(path))
            .filter_map(Icon::file)
            .collect();
        self.icons.extend(self.drives.iter().map(Icon::mounted));
        if !reflow {
            self.icons.sort_by_key(|icon| {
                !old.get(&icon.path)
                    .is_some_and(|(_, was_visible)| *was_visible)
            });
        }

        let mut ordered = Vec::new();
        let mut pending = Vec::new();
        let size = config.tile_size();
        for mut icon in self.icons.drain(..) {
            let previous = old.remove(&icon.path);
            if let Some((previous, _)) = &previous {
                icon.id = previous.id;
                let new = (
                    &icon.name,
                    &icon.kind,
                    icon.modified,
                    icon.length,
                    icon.symlink,
                    icon.readonly,
                    icon.drive,
                );

                let old = (
                    &previous.name,
                    &previous.kind,
                    previous.modified,
                    previous.length,
                    previous.symlink,
                    previous.readonly,
                    previous.drive,
                );

                icon.revision = previous.revision + u64::from(new != old);
            } else {
                self.next_id += 1;
                icon.id = self.next_id;
            }

            let saved = self
                .positions
                .get(&path_key(&icon.path))
                .map(|pos| pos.resolve(screens, config));

            let candidate = previous
                .filter(|(_, was_visible)| !reflow && *was_visible)
                .map(|(icon, _)| icon.at)
                .or(saved);

            if let Some(at) = candidate
                && screens.iter().any(|s| s.rect.clamp(at, size) == at)
                && (config.placement == Placement::Free
                    || !ordered
                        .iter()
                        .any(|other: &Icon| other.rect(config).intersects(Rect { at, size })))
            {
                icon.at = at;
                ordered.push(icon);
            } else {
                pending.push(icon);
            }
        }

        let slots = slots(screens, config);
        self.overflow = place_pending(&mut ordered, pending, &slots, config);
        self.icons = ordered;
    }

    pub fn sort(&mut self, order: Sort, config: &Config, screens: &[Screen]) {
        if order != Sort::Grid {
            self.icons.append(&mut self.overflow);
        }

        self.icons.sort_by(|a, b| {
            match order {
                Sort::Name => std::cmp::Ordering::Equal,
                Sort::Type => type_order(&a.kind).cmp(&type_order(&b.kind)),
                Sort::Date => b.modified.cmp(&a.modified),
                Sort::Grid => grid_order(a.at, config.grid.horizontal)
                    .cmp(&grid_order(b.at, config.grid.horizontal)),
            }
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            .then_with(|| a.path.cmp(&b.path))
        });
        let mut pending = std::mem::take(&mut self.icons);
        pending.append(&mut self.overflow);
        self.overflow = place_pending(&mut self.icons, pending, &slots(screens, config), config);
    }

    pub fn get(&self, id: u64) -> Option<&Icon> {
        self.icons.iter().find(|icon| icon.id == id)
    }

    pub fn neighbor(&self, from: &Icon, axis: usize, direction: i64) -> Option<u64> {
        self.icons
            .iter()
            .filter_map(|icon| {
                let along = (i64::from(icon.at[axis]) - i64::from(from.at[axis])) * direction;
                if along <= 0 {
                    return None;
                }

                let across = i64::from(icon.at[1 - axis].abs_diff(from.at[1 - axis]));
                // Prefer the intended row or column on staggered layouts.
                Some((along + 2 * across, across, icon.id))
            })
            .min()
            .map(|(_, _, id)| id)
    }

    pub fn selection_range(
        &self,
        anchor: u64,
        target: u64,
        config: &Config,
        screens: &[Screen],
    ) -> Vec<u64> {
        let mut icons: Vec<_> = self.icons.iter().collect();
        let center_offset = config.tile_size().map(|dimension| dimension / 2);
        icons.sort_by_cached_key(|icon| {
            let screen = screen_for(add(icon.at, center_offset), screens)
                .map(|screen| (screen.rect.at, screen.id));

            (screen, grid_order(icon.at, config.grid.horizontal), icon.id)
        });
        let anchor_index = icons.iter().position(|icon| icon.id == anchor);
        let target_index = icons.iter().position(|icon| icon.id == target);
        if let (Some(a), Some(b)) = (anchor_index, target_index) {
            icons[a.min(b)..=a.max(b)]
                .iter()
                .map(|icon| icon.id)
                .collect()
        } else {
            vec![target]
        }
    }

    pub fn rename_position(
        &mut self,
        source: &Path,
        dest: &Path,
        config: &Config,
        screens: &[Screen],
    ) {
        let saved = self.positions.remove(&path_key(source));
        let current = self
            .icons
            .iter()
            .find(|icon| icon.path == source)
            .map(|icon| Self::position(icon, config, screens));

        if let Some(position) = current.or(saved) {
            self.positions.insert(path_key(dest), position);
        }
    }

    pub fn forget_position(&mut self, path: &Path) {
        self.positions.remove(&path_key(path));
    }

    pub fn drop_group(
        &mut self,
        origins: &HashMap<u64, Point>,
        anchor: u64,
        config: &Config,
        screens: &[Screen],
    ) {
        let Some(icon) = self.get(anchor) else {
            return;
        };

        let size = config.tile_size();
        let Some(screen) = screen_for(add(icon.at, size.map(|v| v / 2)), screens) else {
            return;
        };

        let base = icon.at;
        let offsets: Vec<_> = self
            .icons
            .iter()
            .filter(|icon| origins.contains_key(&icon.id))
            .map(|icon| sub(icon.at, base))
            .collect();

        let on_screen = |at| screens.iter().any(|s| s.rect.clamp(at, size) == at);
        let fits = |anchor| offsets.iter().all(|offset| on_screen(add(anchor, *offset)));
        let destination = match config.placement {
            Placement::Grid => {
                let grid = CellGrid::new(screen, config);
                let target = grid.point(grid.nearest(base));
                let occupied: Vec<_> = self
                    .icons
                    .iter()
                    .filter(|icon| !origins.contains_key(&icon.id))
                    .map(|icon| icon.rect(config))
                    .collect();

                nearest_slot(screens, config, target, |anchor| {
                    fits(anchor)
                        && offsets.iter().all(|offset| {
                            let rect = Rect {
                                at: add(anchor, *offset),
                                size,
                            };

                            !occupied.iter().any(|other| rect.intersects(*other))
                        })
                })
            }
            Placement::Free => {
                let mut target = screen.rect.clamp(base, size);
                if !fits(target) {
                    let min = |axis| offsets.iter().map(|offset| offset[axis]).min().unwrap_or(0);
                    let max = |axis| offsets.iter().map(|offset| offset[axis]).max().unwrap_or(0);
                    let start = [min(0), min(1)];
                    let footprint = add(sub([max(0), max(1)], start), size);
                    target = sub(screen.rect.clamp(add(base, start), footprint), start);
                }

                fits(target).then_some(target)
            }
        };

        if let Some(at) = destination {
            let delta = sub(at, base);
            for icon in self
                .icons
                .iter_mut()
                .filter(|i| origins.contains_key(&i.id))
            {
                icon.at = add(icon.at, delta);
            }
        } else {
            self.move_group(origins, [0, 0]);
        }
    }

    pub fn move_group(&mut self, origins: &HashMap<u64, Point>, delta: Point) {
        for icon in &mut self.icons {
            if let Some(at) = origins.get(&icon.id) {
                icon.at = add(*at, delta);
            }
        }
    }

    pub fn place_drop(&mut self, drop: &DroppedItems, config: &Config, screens: &[Screen]) -> bool {
        let Some(screen) = screens
            .iter()
            .find(|screen| screen.id == drop.location.screen)
        else {
            return false;
        };

        let indices: HashMap<_, _> = self
            .icons
            .iter()
            .enumerate()
            .filter(|(_, icon)| !icon.drive)
            .map(|(index, icon)| (&icon.path, index))
            .collect();

        let incoming: Vec<_> = drop
            .paths
            .iter()
            .filter_map(|path| indices.get(path).copied())
            .collect();

        let incoming_set: HashSet<_> = incoming.iter().copied().collect();
        let mut occupied: Vec<_> = self
            .icons
            .iter()
            .enumerate()
            .filter(|(index, _)| !incoming_set.contains(index))
            .map(|(_, icon)| icon.rect(config))
            .collect();

        let size = config.tile_size();
        let icon_center = add(config.icon_offset(), [config.icon_size / 2; 2]);
        let target = screen.rect.clamp(
            sub(add(screen.rect.at, drop.location.local), icon_center),
            size,
        );

        for &index in &incoming {
            let available = |at| {
                !occupied
                    .iter()
                    .any(|other| other.intersects(Rect { at, size }))
            };

            let at = if config.placement == Placement::Free && available(target) {
                Some(target)
            } else {
                nearest_slot(std::slice::from_ref(screen), config, target, available)
                    .or_else(|| nearest_slot(screens, config, target, available))
            };

            let icon = &mut self.icons[index];
            if let Some(at) = at {
                icon.at = at;
            }

            occupied.push(icon.rect(config));
        }

        !incoming.is_empty()
    }

    fn position(icon: &Icon, config: &Config, screens: &[Screen]) -> Position {
        let screen = screen_for(add(icon.at, config.tile_size().map(|v| v / 2)), screens);
        let graphic = add(icon.at, config.icon_offset());
        Position {
            x: f64::from(graphic[0]),
            y: f64::from(graphic[1]),
            monitor: screen.map(|s| s.name.clone()),
            local: screen.map(|s| sub(graphic, s.rect.at)),
        }
    }

    pub fn save(&mut self, config: &Config, screens: &[Screen]) {
        for icon in self.icons.iter().filter(|icon| !icon.drive) {
            self.positions
                .insert(path_key(&icon.path), Self::position(icon, config, screens));
        }

        if let Err(error) = serde_json::to_vec_pretty(&self.positions)
            .map_err(io::Error::other)
            .and_then(|data| atomic_write(&config.positions, &data))
        {
            eprintln!("{}: {error}", config.positions.display());
        }
    }
}

pub fn screen_for(point: Point, screens: &[Screen]) -> Option<&Screen> {
    screens.iter().find(|s| s.rect.contains(point)).or_else(|| {
        screens
            .iter()
            .min_by_key(|s| distance(point, s.rect.clamp(point, [1, 1])))
    })
}

fn distance(a: Point, b: Point) -> u32 {
    a[0].abs_diff(b[0]).saturating_add(a[1].abs_diff(b[1]))
}

fn grid_order([x, y]: Point, horizontal: bool) -> Point {
    if horizontal { [y, x] } else { [x, y] }
}

fn type_order(kind: &str) -> u8 {
    match kind.split_once('/').map(|(group, _)| group) {
        Some("inode") => 0,
        Some("image") => 1,
        Some("video") => 2,
        Some("audio") => 3,
        Some("text") => 4,
        Some("application")
            if kind.contains("zip") || kind.contains("tar") || kind.contains("compressed") =>
        {
            5
        }
        _ => 6,
    }
}

struct CellGrid {
    origin: Point,
    step: Point,
    last: Point,
}

impl CellGrid {
    fn new(screen: &Screen, config: &Config) -> Self {
        let size = config.tile_size();
        let raw_origin = sub(config.grid.origin, config.icon_offset());
        let end: Point = std::array::from_fn(|i| (screen.rect.size[i] - size[i]).max(0));
        let start: Point = std::array::from_fn(|i| raw_origin[i].clamp(0, end[i]));
        let step: Point = std::array::from_fn(|i| config.grid.spacing[i].max(size[i]));
        Self {
            origin: add(screen.rect.at, start),
            step,
            last: std::array::from_fn(|i| (end[i] - start[i]) / step[i]),
        }
    }

    fn point(&self, cell: Point) -> Point {
        std::array::from_fn(|i| self.origin[i] + cell[i] * self.step[i])
    }

    fn nearest(&self, point: Point) -> Point {
        std::array::from_fn(|i| {
            let value =
                (f64::from(point[i] - self.origin[i]) / f64::from(self.step[i])).round() as i32;

            value.clamp(0, self.last[i])
        })
    }
}

fn nearest_slot(
    screens: &[Screen],
    config: &Config,
    target: Point,
    valid: impl Fn(Point) -> bool,
) -> Option<Point> {
    // Visit cells in distance order with a fixed work limit for interactive drops.
    const MAX_CELLS: usize = 4096;
    let grids: Vec<_> = screens
        .iter()
        .map(|screen| CellGrid::new(screen, config))
        .collect();

    let mut queue = BinaryHeap::new();
    let mut visited = HashSet::new();
    for (index, grid) in grids.iter().enumerate() {
        let cell = grid.nearest(target);
        visited.insert((index, cell));
        queue.push(Reverse((distance(grid.point(cell), target), index, cell)));
    }

    for _ in 0..MAX_CELLS {
        let Reverse((_, index, cell)) = queue.pop()?;
        let grid = &grids[index];
        let point = grid.point(cell);
        if valid(point) {
            return Some(point);
        }

        for step in [[-1, 0], [1, 0], [0, -1], [0, 1]] {
            let next = add(cell, step);
            if (0..2).all(|i| (0..=grid.last[i]).contains(&next[i]))
                && visited.insert((index, next))
            {
                queue.push(Reverse((distance(grid.point(next), target), index, next)));
            }
        }
    }

    None
}

fn slots(screens: &[Screen], config: &Config) -> Vec<Point> {
    let mut points = Vec::new();
    let mut overflow = Vec::new();
    let (outer, inner) = if config.grid.horizontal {
        (1, 0)
    } else {
        (0, 1)
    };

    for screen in screens {
        let grid = CellGrid::new(screen, config);
        for row in 0..=grid.last[outer] {
            for col in 0..=grid.last[inner] {
                let mut cell = [0; 2];
                cell[outer] = row;
                cell[inner] = col;
                if config.grid.wrap > 0 && col >= config.grid.wrap {
                    overflow.push(grid.point(cell));
                } else {
                    points.push(grid.point(cell));
                }
            }
        }
    }

    points.extend(overflow);
    let mut seen = HashSet::new();
    points.retain(|point| seen.insert(*point));
    points
}

fn place_pending(
    ordered: &mut Vec<Icon>,
    pending: Vec<Icon>,
    slots: &[Point],
    config: &Config,
) -> Vec<Icon> {
    let size = config.tile_size();
    let mut free = slots
        .iter()
        .copied()
        .filter(|&at| {
            !ordered
                .iter()
                .any(|icon| icon.rect(config).intersects(Rect { at, size }))
        })
        .collect::<Vec<_>>()
        .into_iter();

    let mut pending = pending.into_iter();
    for (at, mut icon) in free.by_ref().zip(pending.by_ref()) {
        icon.at = at;
        ordered.push(icon);
    }

    pending.collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn running_requires_an_executable_regular_file() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("program");
        fs::write(&path, "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(Executable::for_path(&path).is_none());
        assert!(Executable::for_path(directory.path()).is_none());

        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        let program = Executable::for_path(&path).unwrap();
        fs::rename(&path, directory.path().join("original")).unwrap();
        fs::write(&path, "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();

        assert_eq!(
            program.run().unwrap_err().to_string(),
            "The program changed before it could be run"
        );
    }

    fn screen() -> Screen {
        Screen {
            id: 0,
            name: "test".into(),
            rect: Rect {
                at: [0, 0],
                size: [3840, 2160],
            },
        }
    }

    #[test]
    fn png_contents_are_recognized_for_thumbnail_selection() {
        // Two RGB pixels in a valid PNG, with a filename that gives GIO no extension hint.
        let png = [
            0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48,
            0x44, 0x52, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00,
            0x00, 0x7b, 0x40, 0xe8, 0xdd, 0x00, 0x00, 0x00, 0x0f, 0x49, 0x44, 0x41, 0x54, 0x78,
            0x9c, 0x63, 0x38, 0xe0, 0xa0, 0x70, 0xc0, 0x41, 0x01, 0x00, 0x09, 0x27, 0x02, 0x41,
            0xc7, 0xbc, 0x1b, 0xdd, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4e, 0x44, 0xae, 0x42,
            0x60, 0x82,
        ];

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("photo");
        fs::write(&path, png).unwrap();

        assert_eq!(Icon::file(path).unwrap().kind, "image/png");
    }

    #[test]
    fn empty_files_with_known_extensions_keep_their_file_type() {
        let directory = tempfile::tempdir().unwrap();
        for (name, expected) in [
            ("hello.txt", "text/plain"),
            ("image.png", "image/png"),
            ("no-extension", "application/x-zerosize"),
        ] {
            let path = directory.path().join(name);
            fs::write(&path, []).unwrap();
            assert_eq!(Icon::file(path).unwrap().kind, expected);
        }
    }

    #[test]
    fn automatic_and_drag_placement_share_the_same_grid() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = Config::load(Some(dir.path().join("missing.toml")), None, None);
        config.grid.spacing = [1, 1];
        config.grid.wrap = 1;
        let screens = [screen()];
        let points = slots(&screens, &config);
        assert!(points.len() < 1000);
        assert!(points.iter().any(|point| point[1] > points[0][1]));

        let first = points[0];
        let next = nearest_slot(&screens, &config, first, |at| at != first).unwrap();
        assert!(points.contains(&next));
        assert_eq!(
            distance(first, next),
            config.tile_size()[0].min(config.tile_size()[1]) as u32
        );
    }

    #[test]
    fn range_selection_follows_grid_direction_and_current_icon_positions() {
        let directory = tempfile::tempdir().unwrap();
        let workspace = directory.path().join("desktop");
        fs::create_dir(&workspace).unwrap();
        for name in ["a", "b", "c", "d"] {
            fs::write(workspace.join(name), "file").unwrap();
        }

        let mut config = Config::load(
            Some(directory.path().join("missing.toml")),
            Some(workspace),
            Some(directory.path().join("positions.json")),
        );

        let screens = [screen()];
        let mut desktop = Desktop::new(&config);
        desktop.reload(&config, &screens, false);
        let positions = [[50, 50], [190, 50], [50, 178], [190, 178]];
        for (icon, at) in desktop.icons.iter_mut().zip(positions) {
            icon.at = at;
        }

        let ids: Vec<_> = desktop.icons.iter().map(|icon| icon.id).collect();
        assert_eq!(desktop.neighbor(&desktop.icons[0], 0, 1), Some(ids[1]));
        assert_eq!(desktop.neighbor(&desktop.icons[0], 1, 1), Some(ids[2]));
        assert_eq!(desktop.neighbor(&desktop.icons[3], 0, -1), Some(ids[2]));
        assert_eq!(desktop.neighbor(&desktop.icons[3], 1, -1), Some(ids[1]));
        assert_eq!(desktop.neighbor(&desktop.icons[0], 1, -1), None);

        assert_eq!(
            desktop.selection_range(ids[1], ids[0], &config, &screens),
            [ids[0], ids[2], ids[1]]
        );

        config.grid.horizontal = true;
        assert_eq!(
            desktop.selection_range(ids[0], ids[2], &config, &screens),
            [ids[0], ids[1], ids[2]]
        );
    }

    #[test]
    fn external_drop_snaps_to_nearby_free_cells_and_saves_positions() {
        let directory = tempfile::tempdir().unwrap();
        let desktop_path = directory.path().join("desktop");
        fs::create_dir(&desktop_path).unwrap();
        let existing = desktop_path.join("existing.txt");
        let first = desktop_path.join("first.txt");
        let second = desktop_path.join("second.txt");
        for path in [&existing, &first, &second] {
            fs::write(path, "text").unwrap();
        }

        let config = Config::load(
            Some(directory.path().join("missing.toml")),
            Some(desktop_path),
            Some(directory.path().join("positions.json")),
        );

        let screens = [screen()];
        let grid = CellGrid::new(&screens[0], &config);
        let mut desktop = Desktop::new(&config);
        desktop.reload(&config, &screens, false);
        let existing_at = grid.point([2, 1]);
        desktop
            .icons
            .iter_mut()
            .find(|icon| icon.path == existing)
            .unwrap()
            .at = existing_at;
        let target = grid.point([2, 2]);
        let drop = DroppedItems {
            location: DropLocation {
                screen: screens[0].id,
                local: add(add(target, config.icon_offset()), [config.icon_size / 2; 2]),
            },
            paths: vec![first.clone(), second.clone()],
        };

        assert!(desktop.place_drop(&drop, &config, &screens));
        desktop.save(&config, &screens);

        let mut reloaded = Desktop::new(&config);
        reloaded.reload(&config, &screens, false);
        let at = |path| {
            reloaded
                .icons
                .iter()
                .find(|icon| &icon.path == path)
                .unwrap()
                .at
        };

        assert_eq!(at(&first), target);
        assert_eq!(at(&second), grid.point([2, 3]));
        assert_eq!(at(&existing), existing_at);
    }

    #[test]
    fn crowded_drop_search_stops_after_a_fixed_number_of_cells() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = Config::load(Some(dir.path().join("missing.toml")), None, None);
        config.grid.spacing = [1, 1];
        let mut large = screen();
        large.rect.size = [65_535, 65_535];
        let visited = std::cell::Cell::new(0);
        assert!(
            nearest_slot(&[large], &config, [50, 50], |_| {
                visited.set(visited.get() + 1);
                false
            })
            .is_none()
        );

        assert_eq!(visited.get(), 4096);
    }

    #[test]
    fn a_full_grid_keeps_overflow_out_of_selection_until_a_slot_opens() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("desktop");
        fs::create_dir(&folder).unwrap();
        let config = Config::load(
            Some(dir.path().join("missing.toml")),
            Some(folder.clone()),
            Some(dir.path().join("positions.json")),
        );

        let mut small = screen();
        small.rect.size = config.tile_size();
        let mut desktop = Desktop::new(&config);

        for name in ["first", "second", "third"] {
            fs::write(folder.join(name), name).unwrap();
        }

        desktop.reload(&config, std::slice::from_ref(&small), false);
        assert_eq!(desktop.icons.len(), 1);
        assert_eq!(desktop.icons[0].path, folder.join("first"));
        let hidden = desktop.overflow[0].id;
        assert!(desktop.get(hidden).is_none());

        fs::remove_file(folder.join("first")).unwrap();
        desktop.reload(&config, std::slice::from_ref(&small), false);
        assert_eq!(desktop.icons.len(), 1);
        assert_eq!(desktop.get(hidden).unwrap().path, folder.join("second"));
        assert_eq!(desktop.overflow.len(), 1);
    }

    #[test]
    fn hidden_state_is_per_directory_and_leaves_the_config_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        let positions = dir.path().join("positions.json");
        fs::write(&config_path, "[behavior]\nshow_hidden_files=false\n").unwrap();
        let config = |name| {
            Config::load(
                Some(config_path.clone()),
                Some(dir.path().join(name)),
                Some(positions.clone()),
            )
        };

        let first = config("first");
        let second = config("second");
        let mut desktop = Desktop::new(&first);
        desktop.toggle_hidden(&first).unwrap();

        assert!(Desktop::new(&first).show_hidden(&first));
        assert!(!Desktop::new(&second).show_hidden(&second));
        assert_eq!(
            fs::read_to_string(&config_path).unwrap(),
            "[behavior]\nshow_hidden_files=false\n"
        );
    }

    #[test]
    fn mounted_drive_replaces_its_directory_icon_until_unmounted() {
        let dir = tempfile::tempdir().unwrap();
        let mount_point = dir.path().join("External drive");
        fs::create_dir(&mount_point).unwrap();
        let config = Config::load(
            Some(dir.path().join("missing.toml")),
            Some(dir.path().to_path_buf()),
            Some(dir.path().join("positions.json")),
        );

        let mut desktop = Desktop::new(&config);
        let screens = [screen()];
        desktop.drives.push(Drive {
            mount_point: mount_point.clone(),
            readonly: true,
        });
        desktop.reload(&config, &screens, false);
        let [icon] = desktop.icons.as_slice() else {
            panic!("expected a single drive icon");
        };

        assert_eq!(icon.name, "External drive");
        assert_eq!(icon.path, mount_point);
        assert!(icon.drive && icon.readonly);
        let id = icon.id;

        desktop.drives.clear();
        desktop.reload(&config, &screens, false);
        let [icon] = desktop.icons.as_slice() else {
            panic!("expected a single directory icon");
        };

        assert_eq!(icon.id, id);
        assert_eq!(icon.kind, "inode/directory");
        assert!(!icon.drive);
    }
}
