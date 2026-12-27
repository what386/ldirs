use std::{
    cell::RefCell,
    collections::HashSet,
    env, fs, io,
    path::{Path, PathBuf},
    time::Duration,
};

use gtk::{glib::KeyFile, pango, prelude::*};
use wayland_protocols_wlr::layer_shell::v1::client::zwlr_layer_shell_v1::Layer;

use crate::desktop::Point;

pub type Color = [f64; 4];
pub const ICON_PADDING: i32 = 4;

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Grid {
    pub spacing: Point,
    pub origin: Point,
    pub wrap: i32,
    pub horizontal: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Placement {
    Grid,
    Free,
}

#[derive(PartialEq)]
pub struct Config {
    pub desktop: PathBuf,
    pub positions: PathBuf,
    pub icon_size: i32,
    pub label_size: f64,
    pub label_font: Option<String>,
    pub ui_font: String,
    pub ui_size: f64,
    pub label_bg: Color,
    pub hover_bg: Color,
    pub selection_bg: Color,
    pub text: [Color; 3],
    pub tooltip_bg: Color,
    pub emblems: Option<PathBuf>,
    pub grid: Grid,
    pub legacy_grid: Grid,
    pub placement: Placement,
    pub avoid_overlap: bool,
    pub hidden: bool,
    pub double_click_ms: u32,
    pub double_click_distance: u32,
    pub tooltip_delay: Option<Duration>,
    pub band_button: u32,
    pub band_modifier: Option<&'static str>,
    pub selection_grace: Duration,
    pub layer: Layer,
    pub nsd: Option<PathBuf>,
    pub mount_opener: Option<String>,
    pub path: PathBuf,
}

fn home() -> PathBuf {
    env::var_os("HOME").map(PathBuf::from).unwrap_or_default()
}

fn expand(value: &str) -> PathBuf {
    if let Some(relative) = value
        .strip_prefix("~/")
        .or_else(|| value.strip_prefix("$HOME/"))
    {
        return home().join(relative);
    }

    if value == "$HOME" {
        return home();
    }

    PathBuf::from(value)
}

fn config_home() -> PathBuf {
    env::var_os("XDG_CONFIG_HOME")
        .filter(|path| Path::new(path).is_absolute())
        .map(PathBuf::from)
        .unwrap_or_else(|| home().join(".config"))
}

fn desktop_dir() -> PathBuf {
    let dirs = fs::read_to_string(config_home().join("user-dirs.dirs")).unwrap_or_default();
    dirs.lines()
        .find_map(|line| line.trim().strip_prefix("XDG_DESKTOP_DIR="))
        .map(|path| expand(path.trim().trim_matches('"')))
        .unwrap_or_else(|| home().join("Desktop"))
}

fn config_path(parent: &Path, value: &str) -> PathBuf {
    parent.join(expand(value))
}

fn flag(value: &str) -> Option<bool> {
    match value.to_ascii_lowercase().as_str() {
        "true" | "on" | "yes" | "1" => Some(true),
        "false" | "off" | "no" | "0" => Some(false),
        _ => None,
    }
}

fn components<T: std::str::FromStr, const N: usize>(value: &str) -> Option<[T; N]> {
    value
        .split(',')
        .map(|part| part.trim().parse())
        .collect::<Result<Vec<_>, _>>()
        .ok()?
        .try_into()
        .ok()
}

fn color(rgba: [u8; 4]) -> Color {
    rgba.map(|channel| f64::from(channel) / 255.0)
}

struct Ini {
    data: KeyFile,
    used: RefCell<HashSet<(&'static str, &'static str)>>,
}

impl Ini {
    fn get(&self, section: &'static str, key: &'static str) -> Option<String> {
        self.used.borrow_mut().insert((section, key));
        self.data.string(section, key).ok().and_then(|s| {
            let value = s.trim();
            (!value.is_empty()).then(|| value.to_owned())
        })
    }

    fn warn_unused(&self, path: &Path) {
        let used = self.used.borrow();
        for group in self.data.groups() {
            if let Ok(keys) = self.data.keys(&group) {
                for key in keys {
                    if !used.contains(&(group.as_str(), key.as_str())) {
                        eprintln!(
                            "{}: ignoring unknown setting [{group}] {key}",
                            path.display()
                        );
                    }
                }
            }
        }
    }
}

impl Config {
    pub fn load(
        path: Option<PathBuf>,
        desktop: Option<PathBuf>,
        positions: Option<PathBuf>,
    ) -> Self {
        let config_dir = config_home().join("ldicons");
        let path = path.unwrap_or_else(|| config_dir.join("ldicons.conf"));
        let parent = path.parent().unwrap_or_else(|| Path::new("."));
        let mut data = KeyFile::new();
        if path.exists()
            && let Err(error) = data.load_from_file(&path, gtk::glib::KeyFileFlags::NONE)
        {
            eprintln!("{}: {error}. Using defaults.", path.display());
            data = KeyFile::new();
        }

        let ini = Ini {
            data,
            used: RefCell::new(HashSet::new()),
        };

        let get = |section, key| ini.get(section, key);
        let integer = |section, key| get(section, key).and_then(|value| value.parse::<i32>().ok());
        let number = |section, key| {
            get(section, key)
                .and_then(|value| value.parse::<f64>().ok())
                .filter(|n| n.is_finite())
        };

        let boolean = |section, key| get(section, key).as_deref().and_then(flag);
        let rgba = |key| {
            get("Appearance", key)
                .as_deref()
                .and_then(components)
                .map(color)
        };

        let appearance = "Appearance";
        let layout = "Layout";
        let behavior = "Behavior";
        let legacy_spacing = [
            integer(layout, "grid_spacing_x")
                .unwrap_or(140)
                .clamp(1, 4096),
            integer(layout, "grid_spacing_y")
                .unwrap_or(180)
                .clamp(1, 4096),
        ];

        let legacy_origin = [
            integer(layout, "start_offset_x")
                .unwrap_or(50)
                .clamp(0, 16384),
            integer(layout, "start_offset_y")
                .unwrap_or(50)
                .clamp(0, 16384),
        ];

        let spacing = get(layout, "spacing")
            .as_deref()
            .and_then(components::<i32, 2>)
            .unwrap_or(legacy_spacing)
            .map(|value| value.clamp(1, 4096));

        let origin = get(layout, "origin")
            .as_deref()
            .and_then(components::<i32, 2>)
            .unwrap_or(legacy_origin)
            .map(|value| value.clamp(0, 16384));

        let legacy_direction = get(layout, "grid_direction");
        let legacy_wrap = integer(layout, "grid_wrap_count");
        let grid = Grid {
            spacing,
            origin,
            horizontal: get(layout, "direction")
                .or(legacy_direction)
                .is_some_and(|s| s.eq_ignore_ascii_case("horizontal")),
            wrap: integer(layout, "wrap_count")
                .or(legacy_wrap)
                .unwrap_or(0)
                .max(0),
        };

        let legacy_grid = Grid {
            spacing: [
                integer(layout, "snap_grid_x")
                    .unwrap_or(legacy_spacing[0])
                    .clamp(1, 4096),
                integer(layout, "snap_grid_y")
                    .unwrap_or(legacy_spacing[1])
                    .clamp(1, 4096),
            ],
            origin: [
                integer(layout, "snap_origin_x")
                    .unwrap_or(legacy_origin[0])
                    .clamp(0, 16384),
                integer(layout, "snap_origin_y")
                    .unwrap_or(legacy_origin[1])
                    .clamp(0, 16384),
            ],
            ..grid
        };

        let legacy_snap = boolean(behavior, "snap_to_grid").unwrap_or(true);
        let legacy_overlap = boolean(behavior, "snap_avoid_overlap").unwrap_or(true);
        let placement = get(layout, "placement");
        let legacy_button = get(behavior, "rubber_band_button");
        let legacy_modifier = get(behavior, "rubber_band_modifier");
        let selection_button = get(behavior, "selection_button").or(legacy_button);
        if selection_button.as_deref() == Some("right") {
            eprintln!(
                "{}: the right button opens the desktop menu. Using the left button for selection.",
                path.display()
            );
        }

        let gtk_settings = gtk::is_initialized_main_thread()
            .then(gtk::Settings::default)
            .flatten();

        let ui_font = gtk_settings
            .as_ref()
            .and_then(|settings| settings.gtk_font_name())
            .map(|name| name.to_string())
            .unwrap_or_else(|| "Sans 10".into());

        let description = pango::FontDescription::from_string(&ui_font);
        let ui_size = f64::from(description.size()) / f64::from(pango::SCALE)
            * if description.is_size_absolute() {
                1.0
            } else {
                96.0 / 72.0
            };

        let double_click = gtk_settings
            .as_ref()
            .map_or(300, |settings| settings.gtk_double_click_time());

        let legacy_double_click =
            number(behavior, "double_click_timeout").map(|seconds| seconds * 1000.0);

        let legacy_tooltip = number(behavior, "tooltip_delay").map(|seconds| seconds * 1000.0);
        let tooltip_delay = match get(behavior, "tooltip_delay_ms").as_deref() {
            Some("off") => None,
            value => Some(Duration::from_secs_f64(
                value
                    .and_then(|s| s.parse::<f64>().ok())
                    .filter(|ms| ms.is_finite())
                    .or(legacy_tooltip)
                    .unwrap_or(1200.0)
                    .clamp(0.0, 30000.0)
                    / 1000.0,
            )),
        };

        let accent = rgba("accent_color");
        let selection_bg = accent
            .or(rgba("selection_bg_color"))
            .unwrap_or(color([0, 102, 204, 255]));

        let mut hover = selection_bg;
        hover[3] *= 220.0 / 255.0;
        let hover_bg = rgba("hover_bg_color").unwrap_or(hover);
        let text_color = rgba("text_color");
        let legacy_normal = rgba("label_text_color_normal");
        let legacy_hover = rgba("label_text_color_hover");
        let legacy_selected = rgba("label_text_color_selected");
        let normal = text_color.or(legacy_normal).unwrap_or([1.0; 4]);

        let legacy_nsd_enabled = boolean("Daemon", "enabled");
        let legacy_socket = get("Daemon", "socket_path");
        let mount_opener = get("Daemon", "file_manager").filter(|command| command != "xdg-open");
        let nsd = get("Nsd", "socket_path")
            .map(|value| config_path(parent, &value))
            .or_else(|| {
                legacy_nsd_enabled
                    .unwrap_or(legacy_socket.is_some() || mount_opener.is_some())
                    .then(|| {
                        legacy_socket
                            .map_or_else(|| PathBuf::from("/tmp/nsd.sock"), |value| expand(&value))
                    })
            });

        let legacy_positions = get(behavior, "positions_file").map(|value| expand(&value));
        let positions_file =
            get("Desktop", "positions_file").map(|value| config_path(parent, &value));

        let directory = get("Desktop", "directory").map(|value| config_path(parent, &value));
        // Pango now supplies fallback fonts. Recognize the old key without using it.
        get(appearance, "fallback_font_path");

        let legacy_layer = get(behavior, "layer");
        let config = Self {
            desktop: {
                let path = desktop.or(directory).unwrap_or_else(desktop_dir);
                std::path::absolute(&path).unwrap_or(path)
            },
            positions: positions
                .or(positions_file)
                .or(legacy_positions)
                .unwrap_or_else(|| config_dir.join("icon_positions.json")),
            icon_size: integer(appearance, "icon_size")
                .unwrap_or(64)
                .clamp(16, 256),
            label_size: number(appearance, "label_font_size")
                .unwrap_or(14.0)
                .clamp(8.0, 48.0),
            label_font: get(appearance, "label_font"),
            ui_font,
            ui_size: if ui_size > 0.0 {
                ui_size.clamp(8.0, 48.0)
            } else {
                14.0
            },
            label_bg: rgba("label_bg_color").unwrap_or([0.0; 4]),
            hover_bg,
            selection_bg,
            text: [
                normal,
                text_color.or(legacy_hover).unwrap_or(normal),
                text_color.or(legacy_selected).unwrap_or(normal),
            ],
            tooltip_bg: rgba("tooltip_bg_color").unwrap_or(color([255, 255, 200, 255])),
            emblems: get(appearance, "status_emblems_path").map(|s| expand(&s)),
            grid,
            legacy_grid,
            placement: match placement.as_deref() {
                Some("free") => Placement::Free,
                Some("grid") => Placement::Grid,
                _ if !legacy_snap => Placement::Free,
                _ => Placement::Grid,
            },
            avoid_overlap: placement.is_some() || legacy_overlap,
            hidden: boolean(behavior, "show_hidden_files").unwrap_or(false),
            double_click_ms: number(behavior, "double_click_ms")
                .or(legacy_double_click)
                .unwrap_or(f64::from(double_click))
                .clamp(50.0, 5000.0) as u32,
            double_click_distance: gtk_settings
                .as_ref()
                .map_or(5, |settings| settings.gtk_double_click_distance())
                .max(0) as u32,
            tooltip_delay,
            band_button: if selection_button.as_deref() == Some("middle") {
                0x112
            } else {
                0x110
            },
            band_modifier: match get(behavior, "selection_modifier")
                .or(legacy_modifier)
                .as_deref()
            {
                Some("none") => None,
                Some("alt") => Some("Mod1"),
                Some("ctrl") => Some("Control"),
                Some("super") => Some("Mod4"),
                _ => Some("Shift"),
            },
            selection_grace: Duration::from_millis(
                integer(behavior, "rubber_band_grace_ms")
                    .unwrap_or(700)
                    .clamp(0, 5000) as u64,
            ),
            layer: match get("Wayland", "layer").or(legacy_layer).as_deref() {
                Some("background") => Layer::Background,
                Some("top") => Layer::Top,
                Some("overlay") => Layer::Overlay,
                _ => Layer::Bottom,
            },
            nsd,
            mount_opener,
            path: path.clone(),
        };

        ini.warn_unused(&path);
        config
    }

    pub fn icon_offset(&self) -> Point {
        [(self.tile_size()[0] - self.icon_size) / 2, ICON_PADDING]
    }

    pub fn tile_size(&self) -> [i32; 2] {
        [
            (self.grid.spacing[0] - 8).clamp(
                self.icon_size.max(self.label_size.ceil() as i32) + 2 * ICON_PADDING,
                320,
            ),
            self.icon_size + 2 * ICON_PADDING + 8 + (self.label_size * 3.0).ceil() as i32,
        ]
    }

    pub fn geometry_changed(&self, previous: &Self) -> bool {
        self.grid != previous.grid
            || self.tile_size() != previous.tile_size()
            || self.icon_offset() != previous.icon_offset()
    }
}

pub fn atomic_write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    use io::Write;
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));

    fs::create_dir_all(parent)?;
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    temp.write_all(bytes)?;
    temp.persist(path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn malformed_ini_discards_partial_data_and_preserves_cli_paths() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ldirs.conf");
        let desktop = dir.path().join("desktop");
        let positions = dir.path().join("positions.json");
        fs::write(&path, "[Appearance]\nicon_size=96\n[Broken\n").unwrap();

        let config = Config::load(Some(path), Some(desktop.clone()), Some(positions.clone()));
        assert_eq!(config.icon_size, 64);
        assert_eq!(config.desktop, desktop);
        assert_eq!(config.positions, positions);
        assert!(config.nsd.is_none());
    }

    #[test]
    fn legacy_snap_coordinates_are_separate_from_the_unified_grid() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ldirs.conf");
        fs::write(
            &path,
            "\
[Desktop]\n\
directory=files\n\
positions_file=layout.json\n\
[Layout]\n\
spacing=180, 200\n\
origin=75, 80\n\
placement=free\n\
snap_grid_x=120\n\
snap_origin_y=25\n\
[Behavior]\n\
rubber_band_button=right\n\
tooltip_delay_ms=off\n\
[Nsd]\n\
socket_path=mounts.sock\n",
        )
        .unwrap();

        let config = Config::load(Some(path), None, None);
        assert_eq!(config.grid.spacing, [180, 200]);
        assert_eq!(config.grid.origin, [75, 80]);
        assert_eq!(config.legacy_grid.spacing, [120, 180]);
        assert_eq!(config.legacy_grid.origin, [50, 25]);
        assert!(config.placement == Placement::Free);
        assert_eq!(config.band_button, 0x110);
        assert!(config.tooltip_delay.is_none());
        assert_eq!(config.desktop, dir.path().join("files"));
        assert_eq!(config.positions, dir.path().join("layout.json"));
        assert_eq!(config.nsd, Some(dir.path().join("mounts.sock")));
    }
}
