use std::{
    cell::RefCell,
    collections::HashSet,
    env, fs, io,
    path::{Path, PathBuf},
    time::Duration,
};

use gtk::{pango, prelude::*};
use toml::{Table, Value};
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
    pub icon_theme: Option<String>,
    pub label_size: f64,
    pub label_font: Option<String>,
    pub ui_font: String,
    pub ui_size: f64,
    pub label_bg: Color,
    pub hover_bg: Color,
    pub selection_bg: Color,
    pub text: Color,
    pub tooltip_bg: Color,
    pub emblems: Option<PathBuf>,
    pub grid: Grid,
    pub placement: Placement,
    pub hidden: bool,
    pub double_click_ms: u32,
    pub double_click_distance: u32,
    pub tooltip_delay: Option<Duration>,
    pub band_button: u32,
    pub band_modifier: Option<&'static str>,
    pub selection_grace: Duration,
    pub layer: Layer,
    pub show_drives: bool,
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

fn numeric_value(value: &Value) -> Option<f64> {
    let number = match value {
        Value::Integer(number) => *number as f64,
        Value::Float(number) => *number,
        _ => return None,
    };

    number.is_finite().then_some(number)
}

fn color(rgba: [u8; 4]) -> Color {
    rgba.map(|channel| f64::from(channel) / 255.0)
}

struct Settings {
    data: Table,
    used: RefCell<HashSet<(&'static str, &'static str)>>,
}

impl Settings {
    fn get(&self, section: &'static str, key: &'static str) -> Option<&Value> {
        self.used.borrow_mut().insert((section, key));
        self.data.get(section)?.as_table()?.get(key)
    }

    fn warn_unused(&self, path: &Path) {
        let used = self.used.borrow();
        for (section, value) in &self.data {
            if let Some(table) = value.as_table() {
                for key in table.keys() {
                    if !used.contains(&(section.as_str(), key.as_str())) {
                        eprintln!(
                            "{}: ignoring unknown setting [{section}] {key}",
                            path.display()
                        );
                    }
                }
            } else {
                eprintln!(
                    "{}: expected a configuration table for {section}",
                    path.display()
                );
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
        let config_dir = config_home().join("ldirs");
        let path = path.unwrap_or_else(|| config_dir.join("config.toml"));
        let parent = path.parent().unwrap_or_else(|| Path::new("."));
        let data = fs::read_to_string(&path).and_then(|contents| {
            toml::from_str(&contents)
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
        });

        let settings = Settings {
            data: match data {
                Ok(table) => table,
                Err(error) if error.kind() == io::ErrorKind::NotFound => Table::new(),
                Err(error) => {
                    eprintln!("{}: {error}. Using defaults.", path.display());
                    Table::new()
                }
            },
            used: RefCell::new(HashSet::new()),
        };

        let get = |section, key| settings.get(section, key);
        let string = |section, key| {
            get(section, key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
        };

        let integer = |section, key| i32::try_from(get(section, key)?.as_integer()?).ok();
        let number = |section, key| get(section, key).and_then(numeric_value);
        let boolean = |section, key| get(section, key).and_then(Value::as_bool);
        let pair = |section, key| get(section, key)?.clone().try_into::<Point>().ok();
        let rgba = |key| Some(color(get("appearance", key)?.clone().try_into().ok()?));

        let appearance = "appearance";
        let layout = "layout";
        let behavior = "behavior";
        let grid = Grid {
            spacing: pair(layout, "spacing")
                .unwrap_or([140, 128])
                .map(|value| value.clamp(1, 4096)),
            origin: pair(layout, "origin")
                .unwrap_or([50, 50])
                .map(|value| value.clamp(0, 16384)),
            horizontal: string(layout, "direction")
                .is_some_and(|value| value.eq_ignore_ascii_case("horizontal")),
            wrap: integer(layout, "wrap_count").unwrap_or(0).max(0),
        };

        let selection_button = string(behavior, "selection_button");
        if selection_button == Some("right") {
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

        let tooltip_delay = match get(behavior, "tooltip_delay_ms") {
            Some(Value::String(value)) if value == "off" => None,
            value => Some(Duration::from_secs_f64(
                value
                    .and_then(numeric_value)
                    .unwrap_or(1200.0)
                    .clamp(0.0, 30000.0)
                    / 1000.0,
            )),
        };

        let selection_bg = rgba("accent_color").unwrap_or(color([0, 102, 204, 255]));
        let hover_bg = rgba("hover_bg_color").unwrap_or_else(|| {
            let [red, green, blue, alpha] = selection_bg;
            let lighten = |channel: f64| channel + (1.0 - channel) * 0.2;
            [
                lighten(red),
                lighten(green),
                lighten(blue),
                alpha * (220.0 / 255.0),
            ]
        });

        let show_drives = boolean("drives", "enabled").unwrap_or(true);
        let mount_opener = string("drives", "file_manager").map(str::to_owned);
        let positions_file =
            string("desktop", "positions_file").map(|value| config_path(parent, value));

        let directory = string("desktop", "directory").map(|value| config_path(parent, value));
        let config = Self {
            desktop: {
                let path = desktop.or(directory).unwrap_or_else(desktop_dir);
                std::path::absolute(&path).unwrap_or(path)
            },
            positions: positions
                .or(positions_file)
                .unwrap_or_else(|| config_dir.join("icon_positions.json")),
            icon_size: integer(appearance, "icon_size")
                .unwrap_or(64)
                .clamp(16, 256),
            icon_theme: string(appearance, "icon_theme").map(str::to_owned),
            label_size: number(appearance, "label_font_size")
                .unwrap_or(14.0)
                .clamp(8.0, 48.0),
            label_font: string(appearance, "label_font").map(str::to_owned),
            ui_font,
            ui_size: if ui_size > 0.0 {
                ui_size.clamp(8.0, 48.0)
            } else {
                14.0
            },
            label_bg: rgba("label_bg_color").unwrap_or([0.0; 4]),
            hover_bg,
            selection_bg,
            text: rgba("text_color").unwrap_or([1.0; 4]),
            tooltip_bg: rgba("tooltip_bg_color").unwrap_or(color([255, 255, 200, 255])),
            emblems: string(appearance, "status_emblems_path").map(expand),
            grid,
            placement: match string(layout, "placement") {
                Some("free") => Placement::Free,
                _ => Placement::Grid,
            },
            hidden: boolean(behavior, "show_hidden_files").unwrap_or(false),
            double_click_ms: number(behavior, "double_click_ms")
                .unwrap_or(f64::from(double_click))
                .clamp(50.0, 5000.0) as u32,
            double_click_distance: gtk_settings
                .as_ref()
                .map_or(5, |settings| settings.gtk_double_click_distance())
                .max(0) as u32,
            tooltip_delay,
            band_button: if selection_button == Some("middle") {
                0x112
            } else {
                0x110
            },
            band_modifier: match string(behavior, "selection_modifier") {
                Some("shift") => Some("Shift"),
                Some("alt") => Some("Mod1"),
                Some("ctrl") => Some("Control"),
                Some("super") => Some("Mod4"),
                _ => None,
            },
            selection_grace: Duration::from_millis(
                integer(behavior, "rubber_band_grace_ms")
                    .unwrap_or(700)
                    .clamp(0, 5000) as u64,
            ),
            layer: match string("wayland", "layer") {
                Some("background") => Layer::Background,
                Some("top") => Layer::Top,
                Some("overlay") => Layer::Overlay,
                _ => Layer::Bottom,
            },
            show_drives,
            mount_opener,
            path: path.clone(),
        };

        settings.warn_unused(&path);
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
    fn malformed_toml_discards_partial_data_and_preserves_cli_paths() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let desktop = dir.path().join("desktop");
        let positions = dir.path().join("positions.json");
        fs::write(&path, "[appearance]\nicon_size = 96\n[broken\n").unwrap();

        let config = Config::load(Some(path), Some(desktop.clone()), Some(positions.clone()));
        assert_eq!(config.icon_size, 64);
        assert_eq!(config.desktop, desktop);
        assert_eq!(config.positions, positions);
        assert!(config.show_drives);
    }

    #[test]
    fn loads_layout_and_drive_settings_from_the_ldirs_config() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(
            &path,
            r#"
[desktop]
directory = "files"
positions_file = "layout.json"
[appearance]
icon_size = "96"
icon_theme = "breeze-dark"
label_font_size = 15.5
accent_color = [12, 34, 56, 78]
hover_bg_color = [90, 110, 130, 140]
[layout]
spacing = [180, 200]
origin = [75, 80]
placement = "free"
[behavior]
selection_button = "right"
selection_modifier = "shift"
double_click_ms = 275
tooltip_delay_ms = "off"
[drives]
enabled = false
file_manager = "thunar --new-window"
"#,
        )
        .unwrap();

        let config = Config::load(Some(path), None, None);
        assert_eq!(config.grid.spacing, [180, 200]);
        assert_eq!(config.grid.origin, [75, 80]);
        assert!(config.placement == Placement::Free);
        assert_eq!(config.icon_size, 64);
        assert_eq!(config.icon_theme.as_deref(), Some("breeze-dark"));
        assert_eq!(config.label_size, 15.5);
        assert_eq!(config.selection_bg, color([12, 34, 56, 78]));
        assert_eq!(config.hover_bg, color([90, 110, 130, 140]));
        assert_eq!(config.band_button, 0x110);
        assert_eq!(config.band_modifier, Some("Shift"));
        assert_eq!(config.double_click_ms, 275);
        assert!(config.tooltip_delay.is_none());
        assert_eq!(config.desktop, dir.path().join("files"));
        assert_eq!(config.positions, dir.path().join("layout.json"));
        assert!(!config.show_drives);
        assert_eq!(config.mount_opener.as_deref(), Some("thunar --new-window"));
    }

    #[test]
    fn example_toml_loads_with_default_values() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let defaults = Config::load(Some(path.clone()), None, None);
        assert_eq!(
            defaults
                .hover_bg
                .map(|channel| (channel * 255.0).round() as u8),
            [51, 133, 214, 220]
        );

        let example = include_str!("../example.toml");
        assert!(toml::from_str::<Table>(example).is_ok());
        fs::write(&path, example).unwrap();

        assert!(Config::load(Some(path), None, None) == defaults);
    }
}
