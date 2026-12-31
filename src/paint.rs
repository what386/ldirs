use std::{collections::HashMap, path::Path};

use cairo::Context;
use gtk::{gdk::prelude::GdkContextExt, gdk_pixbuf::Pixbuf, gio, pango, prelude::*};
use unicode_segmentation::UnicodeSegmentation;

use crate::{
    config::{Color, Config, ICON_PADDING},
    desktop::{Icon, Point, Rect, add},
    rename::{Entry, Rename},
};

pub fn fill(cr: &Context, at: Point, size: Point, rgba: Color) -> Result<(), cairo::Error> {
    cr.set_source_rgba(rgba[0], rgba[1], rgba[2], rgba[3]);
    cr.rectangle(at[0].into(), at[1].into(), size[0].into(), size[1].into());
    cr.fill()
}

pub fn drop_target(cr: &Context, rect: Rect, accent: Color) -> Result<(), cairo::Error> {
    let [x, y] = rect.at;
    let [width, height] = rect.size;
    cr.rectangle(
        f64::from(x + 1),
        f64::from(y + 1),
        f64::from(width - 2),
        f64::from(height - 2),
    );
    cr.set_source_rgb(accent[0], accent[1], accent[2]);
    cr.set_line_width(2.0);
    cr.stroke()
}

pub fn keyboard_focus(cr: &Context, rect: Rect) -> Result<(), cairo::Error> {
    cr.save()?;
    cr.set_dash(&[3.0, 3.0], 0.0);
    let result = drop_target(cr, rect, [1.0; 4]);
    cr.restore()?;
    result
}

pub fn drag_count(cr: &Context, count: usize, config: &Config) -> Result<(), cairo::Error> {
    let caption = layout(cr, &count.to_string(), config, 12.0);
    let (width, height) = caption.pixel_size();
    let [x, y] = config.icon_offset();
    let [badge_width, badge_height] = [width + 8, height + 4];
    let at = [x + config.icon_size - badge_width, y];
    fill(
        cr,
        at,
        [badge_width, badge_height],
        [0.08, 0.13, 0.20, 0.95],
    )?;
    text(
        cr,
        &caption,
        f64::from(at[0] + 4),
        f64::from(at[1] + 2),
        [1.0; 4],
    );
    Ok(())
}

fn font(config: &Config, size: f64) -> pango::FontDescription {
    let mut font = pango::FontDescription::from_string(
        config.label_font.as_deref().unwrap_or(&config.ui_font),
    );

    font.set_absolute_size(size * f64::from(pango::SCALE));
    font
}

pub(crate) fn layout(cr: &Context, text: &str, config: &Config, size: f64) -> pango::Layout {
    let layout = pangocairo::functions::create_layout(cr);
    let mut font = pango::FontDescription::from_string(&config.ui_font);
    font.set_absolute_size(size * f64::from(pango::SCALE));
    layout.set_font_description(Some(&font));
    // Pango takes a C string internally.
    layout.set_text(&text.replace('\0', "�"));
    layout
}

pub(crate) fn text(cr: &Context, layout: &pango::Layout, x: f64, y: f64, color: Color) {
    cr.set_source_rgba(color[0], color[1], color[2], color[3]);
    cr.move_to(x, y);
    pangocairo::functions::show_layout(cr, layout);
}

struct LabelLine {
    name: String,
    at: Point,
}

pub struct IconLabel {
    lines: Vec<LabelLine>,
    background: Rect,
    highlight: Rect,
}

#[derive(Clone, Copy)]
pub struct EditArea {
    pub bounds: Rect,
    center_x: f64,
    multiline: bool,
}

impl IconLabel {
    pub fn hit(&self, icon_at: Point) -> Rect {
        Rect {
            at: add(icon_at, self.highlight.at),
            size: self.highlight.size,
        }
    }

    pub fn edit_area(&self, icon_at: Point, tile_width: i32) -> EditArea {
        let first_line = self.lines[0].at[1];
        let left = self.highlight.at[0] + 2;
        EditArea {
            bounds: Rect {
                at: add(icon_at, [left, first_line]),
                size: [
                    self.highlight.size[0] - 4,
                    self.highlight.size[1] - first_line - 2,
                ],
            },
            center_x: f64::from(tile_width) / 2.0 - f64::from(left),
            multiline: self.lines.len() > 1,
        }
    }
}

fn filename_layout(context: &pango::Context, font: &pango::FontDescription) -> pango::Layout {
    // Measure in logical pixels so hit regions and wrapping agree across output scales.
    let mut options = cairo::FontOptions::new().expect("Cairo font options");
    options.set_hint_metrics(cairo::HintMetrics::Off);
    pangocairo::functions::context_set_font_options(context, Some(&options));
    let layout = pango::Layout::new(context);
    layout.set_font_description(Some(font));
    layout.set_wrap(pango::WrapMode::WordChar);
    layout.set_single_paragraph_mode(true);
    layout
}

pub fn measure_labels<'a>(
    icons: impl Iterator<Item = &'a Icon>,
    config: &Config,
) -> impl Iterator<Item = (u64, IconLabel)> {
    let context = pangocairo::FontMap::default().create_context();
    let layout = filename_layout(&context, &font(config, config.label_size));
    icons.map(move |icon| {
        let preserve_extension =
            icon.kind != "inode/directory" && icon.launcher.is_none() && !icon.drive;

        (
            icon.id,
            measure_label(&layout, &icon.name, preserve_extension, config),
        )
    })
}

pub fn extension(name: &str) -> &str {
    Path::new(name)
        .extension()
        .and_then(|ext| ext.to_str())
        .filter(|ext| !ext.is_empty())
        .map_or("", |ext| &name[name.len() - ext.len() - 1..])
}

fn middle_ellipsis(layout: &pango::Layout, name: &str, extension: &str, width: i32) -> String {
    let fits = |candidate: &str| {
        layout.set_text(candidate);
        layout.size().0 <= width
    };

    // Reserve the extension before fitting the basename. Very long extensions keep their tail.
    let extension_fits = fits(&format!("…{extension}"));
    let suffix = if extension_fits { extension } else { "" };
    let stem = name.strip_suffix(suffix).unwrap_or(name);
    let boundaries: Vec<_> = stem
        .grapheme_indices(true)
        .map(|(index, _)| index)
        .chain(std::iter::once(stem.len()))
        .collect();

    let len = boundaries.len() - 1;
    let candidate = |keep: usize| {
        let prefix = if extension_fits { keep.div_ceil(2) } else { 0 };
        let head = boundaries[prefix];
        let tail = boundaries[len - (keep - prefix)];
        format!(
            "{}…{}{suffix}",
            stem[..head].trim_end(),
            stem[tail..].trim_start()
        )
    };

    let mut low = 0;
    let mut high = len;
    while low < high {
        let mid = (low + high).div_ceil(2);
        if fits(&candidate(mid)) {
            low = mid;
        } else {
            high = mid - 1;
        }
    }

    candidate(low)
}

fn wrap_filename(layout: &pango::Layout, name: &str, suffix: &str, width: i32) -> Vec<String> {
    let width = width * pango::SCALE;
    layout.set_width(width);
    layout.set_text(name);
    let next = layout
        .line_readonly(1)
        .map(|line| line.start_index() as usize);

    layout.set_width(-1);
    let Some(next) = next else {
        let shown = if layout.size().0 <= width {
            name.to_owned()
        } else {
            middle_ellipsis(layout, name, suffix, width)
        };

        return vec![shown];
    };

    let (first, rest) = name.split_at(next.min(name.len() - suffix.len()));
    let rest = rest.trim_start();
    layout.set_text(rest);
    let second = if layout.size().0 <= width {
        rest.to_owned()
    } else {
        middle_ellipsis(layout, rest, suffix, width)
    };

    vec![first.trim_end().to_owned(), second]
}

fn measure_label(
    layout: &pango::Layout,
    name: &str,
    preserve_extension: bool,
    config: &Config,
) -> IconLabel {
    let [width, height] = config.tile_size();
    let name = name
        .replace(['\n', '\r', '\t', '\u{2028}', '\u{2029}'], " ")
        .replace('\0', "�");

    let suffix = if preserve_extension {
        extension(&name)
    } else {
        ""
    };

    let wrapped = wrap_filename(layout, &name, suffix, width - 2 * ICON_PADDING);
    let [icon_x, icon_y] = config.icon_offset();
    let label_y = icon_y + config.icon_size + 5;
    let mut y = label_y;
    let mut left = width;
    let mut right = 0;
    let lines = wrapped
        .into_iter()
        .map(|name| {
            layout.set_text(&name);
            let (ink, logical) = layout.pixel_extents();
            let x = (width - logical.width()) / 2 - logical.x();
            left = left.min(x + ink.x().min(logical.x()));
            right = right.max(x + (ink.x() + ink.width()).max(logical.x() + logical.width()) + 1);
            let at = [x, y];
            y += logical.height();
            LabelLine { name, at }
        })
        .collect();

    let left = (left - ICON_PADDING).max(0);
    let right = (right + ICON_PADDING).min(width);
    let bottom = (y + 3).min(height);
    let background = Rect {
        at: [left, label_y - 2],
        size: [right - left, bottom - label_y + 2],
    };

    let left = left.min(icon_x - ICON_PADDING);
    let right = right.max(icon_x + config.icon_size + ICON_PADDING);
    let highlight = Rect {
        at: [left, 0],
        size: [right - left, bottom],
    };

    IconLabel {
        lines,
        background,
        highlight,
    }
}

pub(crate) fn pixbuf(
    cr: &Context,
    image: &Pixbuf,
    position: Point,
    size: i32,
    alpha: f64,
) -> Result<(), cairo::Error> {
    let fit = f64::from(size) / f64::from(image.width().max(image.height()));
    let x = f64::from(position[0]) + (f64::from(size) - f64::from(image.width()) * fit) / 2.0;
    let y = f64::from(position[1]) + (f64::from(size) - f64::from(image.height()) * fit) / 2.0;
    cr.save()?;
    cr.translate(x, y);
    cr.scale(fit, fit);
    cr.set_source_pixbuf(image, 0.0, 0.0);
    cr.paint_with_alpha(alpha)?;
    cr.restore()
}

fn themed(icon: &gio::Icon, size: i32, scale: i32) -> Option<Pixbuf> {
    gtk::IconTheme::default()?
        .lookup_by_gicon_for_scale(icon, size, scale, gtk::IconLookupFlags::FORCE_SIZE)?
        .load_icon()
        .ok()
}

pub fn set_icon_theme(name: Option<&str>) {
    if let Some(settings) = gtk::Settings::default() {
        if let Some(name) = name {
            settings.set_gtk_icon_theme_name(Some(name));
        } else {
            settings.reset_property("gtk-icon-theme-name");
        }
    }
}

fn file_icon(path: &Path, kind: &str) -> gio::Icon {
    gio::File::for_path(path)
        .query_info(
            "standard::icon,standard::content-type",
            gio::FileQueryInfoFlags::NONE,
            gio::Cancellable::NONE,
        )
        .ok()
        // Keep the filename-based type when GIO reports a generic icon for an empty file.
        .filter(|info| info.content_type().as_deref() == Some(kind))
        .and_then(|info| info.icon())
        .unwrap_or_else(|| gio::content_type_get_icon(kind))
}

pub fn load_icon(icon: &Icon, size: i32, scale: i32) -> Option<Pixbuf> {
    if icon.kind.starts_with("image/")
        && let Ok(image) = Pixbuf::from_file_at_scale(&icon.path, size * scale, size * scale, true)
    {
        return Some(image);
    }

    let system_icon = if icon.drive {
        gio::ThemedIcon::from_names(&["drive-removable-media", "drive-harddisk"]).upcast()
    } else if let Some(app_icon) = icon.launcher.as_ref().and_then(AppInfoExt::icon) {
        app_icon
    } else {
        file_icon(&icon.path, &icon.kind)
    };

    themed(&system_icon, size, scale)
        .or_else(|| {
            (!icon.drive)
                .then(|| themed(&gio::content_type_get_icon(&icon.kind), size, scale))
                .flatten()
        })
        .or_else(|| {
            let name = if icon.kind == "inode/directory" {
                "folder"
            } else {
                "text-x-generic"
            };

            themed(&gio::ThemedIcon::new(name).upcast(), size, scale)
        })
}

pub fn load_emblem(icon: &Icon, config: &Config, scale: i32) -> Option<Pixbuf> {
    let names: &[&str] = if icon.readonly {
        &[
            "emblem-readonly",
            "changes-prevent",
            "object-locked",
            "emblem-locked",
            "readonly",
            "lock",
        ]
    } else if icon.symlink {
        &[
            "emblem-symbolic-link",
            "emblem-symlink",
            "emblem-symlink-symbolic",
            "insert-link",
            "symlink",
            "link",
        ]
    } else {
        return None;
    };

    let size = (config.icon_size / 3).max(12);
    if let Some(dir) = &config.emblems {
        for name in names {
            for extension in ["svg", "png", "xpm", ""] {
                let path = if extension.is_empty() {
                    dir.join(name)
                } else {
                    dir.join(name).with_extension(extension)
                };

                if path.is_file()
                    && let Ok(image) =
                        Pixbuf::from_file_at_scale(path, size * scale, size * scale, true)
                {
                    return Some(image);
                }
            }
        }
    }

    themed(&gio::ThemedIcon::from_names(names).upcast(), size, scale)
}

pub fn icon_tint(image: Option<Pixbuf>, cut: bool) -> Option<Pixbuf> {
    let image = image?;
    if cut && let Some(gray) = image.copy() {
        image.saturate_and_pixelate(&gray, 0.0, false);
        return Some(gray);
    }

    Some(image)
}

type IconImages = (Option<Pixbuf>, Option<Pixbuf>);

struct CachedIcon {
    revision: u64,
    normal: IconImages,
    cut: Option<IconImages>,
}

#[derive(Default)]
pub struct IconCache(HashMap<(u64, i32), CachedIcon>);

impl IconCache {
    pub fn retain(&mut self, visible: &HashMap<u64, IconLabel>) {
        self.0.retain(|(id, _), _| visible.contains_key(id));
    }

    pub fn clear(&mut self) {
        self.0.clear();
    }

    pub fn images(&mut self, icon: &Icon, config: &Config, scale: i32, cut: bool) -> IconImages {
        let cached = self.0.entry((icon.id, scale));
        let load = || CachedIcon {
            revision: icon.revision,
            normal: (
                load_icon(icon, config.icon_size, scale),
                load_emblem(icon, config, scale),
            ),
            cut: None,
        };

        let cached = cached.or_insert_with(load);
        if cached.revision != icon.revision {
            *cached = load();
        }

        if cut {
            cached
                .cut
                .get_or_insert_with(|| {
                    (
                        icon_tint(cached.normal.0.clone(), true),
                        icon_tint(cached.normal.1.clone(), true),
                    )
                })
                .clone()
        } else {
            cached.normal.clone()
        }
    }
}

pub struct IconAppearance<'a> {
    pub state: usize,
    pub cut: bool,
    pub editor: Option<&'a Entry>,
}

pub fn icon(
    cr: &Context,
    icon: &Icon,
    label: &IconLabel,
    config: &Config,
    appearance: IconAppearance<'_>,
    images: (&Option<Pixbuf>, &Option<Pixbuf>),
) -> Result<(), cairo::Error> {
    let IconAppearance { state, cut, editor } = appearance;
    let alpha = if cut { 0.55 } else { 1.0 };
    let shade = |[r, g, b, a]: Color| {
        if cut {
            let gray = (r * 0.2126 + g * 0.7152 + b * 0.0722).min(1.0);
            [gray, gray, gray, a * 0.8]
        } else {
            [r, g, b, a]
        }
    };

    let size = config.icon_size;
    let [x, y] = config.icon_offset();
    if state != 0 {
        fill(
            cr,
            label.highlight.at,
            label.highlight.size,
            shade(if state == 1 {
                config.hover_bg
            } else {
                config.selection_bg
            }),
        )?;
    } else if config.label_bg[3] != 0.0 {
        fill(
            cr,
            label.background.at,
            label.background.size,
            shade(config.label_bg),
        )?;
    }

    if let Some(image) = images.0 {
        pixbuf(cr, image, [x, y], size, alpha)?;
    } else {
        fill(
            cr,
            [x + size / 5, y + size / 12],
            [size * 3 / 5, size * 5 / 6],
            shade([0.73, 0.79, 0.87, alpha]),
        )?;
        for line in 1..=3 {
            fill(
                cr,
                [x + size / 3, y + size * line / 6 + size / 5],
                [size / 3, 2],
                shade([0.19, 0.27, 0.39, alpha]),
            )?;
        }
    }

    if icon.readonly || icon.symlink {
        let badge = (size / 3).max(12);
        let at = [x + size - badge, y + size - badge];
        if let Some(image) = images.1 {
            pixbuf(cr, image, at, badge, alpha)?;
        } else {
            fill(cr, at, [badge; 2], shade([0.08, 0.13, 0.20, 0.95]))?;
            let mark = layout(
                cr,
                if icon.readonly { "🔒" } else { "↗" },
                config,
                f64::from(badge - 3),
            );

            text(cr, &mark, f64::from(at[0] + 1), at[1].into(), [1.0; 4]);
        }
    }

    let layout = filename_layout(
        &pangocairo::functions::create_context(cr),
        &font(config, config.label_size),
    );

    if let Some(entry) = editor {
        let area = label.edit_area([0; 2], config.tile_size()[0]);
        return edit_text(cr, &layout, entry, area, shade(config.text));
    }

    for line in &label.lines {
        let [x, y] = line.at;
        layout.set_text(&line.name);
        text(
            cr,
            &layout,
            f64::from(x + 1),
            f64::from(y + 1),
            [0.0, 0.0, 0.0, 0.9],
        );
        text(cr, &layout, x.into(), y.into(), shade(config.text));
    }

    Ok(())
}

fn position_edit(
    layout: &pango::Layout,
    entry: &Entry,
    area: EditArea,
) -> (Point, pango::Rectangle) {
    let [width, height] = area.bounds.size;
    layout.set_text(&entry.name);
    if area.multiline {
        // Use the caption's original center while keeping every line inside its highlight.
        let half = area.center_x.min(f64::from(width) - area.center_x);
        let line_width = (2.0 * half).floor().max(1.0) as i32;
        layout.set_width(line_width * pango::SCALE);
        layout.set_alignment(pango::Alignment::Center);
        let (caret, _) = layout.cursor_pos(entry.cursor as i32);
        let bottom = (caret.y() + caret.height()).div_euclid(pango::SCALE);
        let scroll = (bottom - height)
            .max(0)
            .min((layout.pixel_size().1 - height).max(0));

        return (
            [
                (area.center_x - f64::from(line_width) / 2.0).floor() as i32,
                -scroll,
            ],
            caret,
        );
    }

    let (_, logical) = layout.pixel_extents();
    let (caret, _) = layout.cursor_pos(entry.cursor as i32);
    let x = if logical.width() < width {
        (area.center_x - f64::from(logical.width()) / 2.0).floor() as i32 - logical.x()
    } else {
        let cursor = caret.x().div_euclid(pango::SCALE);
        -(cursor - width + 1).clamp(0, logical.width() - width + 1)
    };

    ([x, 0], caret)
}

pub fn entry_index(rename: &Rename, config: &Config, point: Point) -> usize {
    let layout = filename_layout(
        &pangocairo::FontMap::default().create_context(),
        &font(config, config.label_size),
    );

    let (at, _) = position_edit(&layout, &rename.entry, rename.area);
    let x = (point[0] - at[0]) * pango::SCALE;
    let y = (point[1] - at[1]).max(0) * pango::SCALE;
    let (_, index, trailing) = layout.xy_to_index(x, y);
    let index = index.max(0) as usize;
    rename.entry.name[index..]
        .char_indices()
        .nth(trailing as usize)
        .map_or(rename.entry.name.len(), |(offset, _)| index + offset)
}

fn edit_text(
    cr: &Context,
    layout: &pango::Layout,
    entry: &Entry,
    area: EditArea,
    color: Color,
) -> Result<(), cairo::Error> {
    let (at, caret) = position_edit(layout, entry, area);
    let [left, top] = area.bounds.at;
    let [width, height] = area.bounds.size;
    let [x, y] = add(area.bounds.at, at);
    cr.save()?;
    cr.rectangle(left.into(), top.into(), width.into(), height.into());
    cr.clip();
    text(
        cr,
        layout,
        f64::from(x + 1),
        f64::from(y + 1),
        [0.0, 0.0, 0.0, 0.9],
    );
    let selected = entry.selection();
    if !selected.is_empty() {
        let mut underline = pango::AttrInt::new_underline(pango::Underline::Single);
        underline.set_start_index(selected.start as u32);
        underline.set_end_index(selected.end as u32);
        let attributes = pango::AttrList::new();
        attributes.insert(underline);
        layout.set_attributes(Some(&attributes));
    }

    text(cr, layout, x.into(), y.into(), color);
    if selected.is_empty() {
        fill(
            cr,
            [
                x + caret.x().div_euclid(pango::SCALE),
                y + caret.y().div_euclid(pango::SCALE),
            ],
            [1, (caret.height() / pango::SCALE).max(1)],
            color,
        )?;
    }

    cr.restore()
}

pub fn rename_error(
    cr: &Context,
    error: &str,
    config: &Config,
    size: Point,
) -> Result<(), cairo::Error> {
    let padding = 6;
    fill(cr, [0; 2], size, [0.30, 0.10, 0.14, 1.0])?;
    let error = layout(cr, error, config, config.ui_size);
    error.set_width((size[0] - 2 * padding).max(1) * pango::SCALE);
    error.set_ellipsize(pango::EllipsizeMode::End);
    error.set_height(-2);
    text(cr, &error, padding.into(), 3.0, [1.0; 4]);
    Ok(())
}

pub fn tooltip(
    cr: &Context,
    path: &Path,
    config: &Config,
    size: Point,
) -> Result<(), cairo::Error> {
    fill(cr, [0, 0], size, config.tooltip_bg)?;
    let label = layout(cr, &format!("{}", path.display()), config, config.ui_size);
    label.set_width((size[0] - 16) * pango::SCALE);
    label.set_ellipsize(pango::EllipsizeMode::Middle);
    label.set_height(size[1].saturating_sub(12) * pango::SCALE);
    text(cr, &label, 8.0, 5.0, [0.07, 0.08, 0.10, 1.0]);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup() -> (Config, pango::Layout) {
        let dir = tempfile::tempdir().unwrap();
        let mut config = Config::load(Some(dir.path().join("config.toml")), None, None);
        config.icon_size = 64;
        config.grid.spacing[0] = 140;
        config.label_font = Some("Sans".into());
        config.label_size = 14.0;
        let layout = filename_layout(
            &pangocairo::FontMap::default().create_context(),
            &font(&config, config.label_size),
        );

        (config, layout)
    }

    #[test]
    fn highlights_the_icon_and_its_measured_caption() {
        let (config, layout) = setup();
        let label = measure_label(&layout, "test.txt", true, &config);
        assert_eq!(label.lines.len(), 1);
        assert_eq!(label.highlight.size[0], config.icon_size + 2 * ICON_PADDING);
        assert!(label.highlight.contains(config.icon_offset()));
        assert!(label.highlight.contains(label.background.at));
        assert_eq!(
            label.highlight.size[1],
            label.background.at[1] + label.background.size[1]
        );

        assert!(label.highlight.size[0] < config.tile_size()[0]);
    }

    #[test]
    fn empty_text_file_uses_the_text_mime_icon() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("hello.txt");
        std::fs::write(&path, []).unwrap();

        let icon = file_icon(&path, "text/plain")
            .downcast::<gio::ThemedIcon>()
            .unwrap();

        let names = icon.names();
        assert_eq!(names.first().map(|name| name.as_str()), Some("text-plain"));
        assert!(names.iter().all(|name| name != "application-x-zerosize"));
    }

    #[test]
    fn drop_target_outline_respects_the_icon_local_offset() {
        let mut surface = cairo::ImageSurface::create(cairo::Format::ARgb32, 24, 24).unwrap();
        let context = Context::new(&surface).unwrap();
        drop_target(
            &context,
            Rect {
                at: [5, 3],
                size: [12, 12],
            },
            [0.0, 0.4, 0.8, 1.0],
        )
        .unwrap();
        drop(context);

        let stride = surface.stride() as usize;
        let data = surface.data().unwrap();
        let alpha = |x: usize, y: usize| {
            let offset = y * stride + x * 4;
            u32::from_ne_bytes(data[offset..offset + 4].try_into().unwrap()) >> 24
        };

        assert_eq!(alpha(10, 3), 255);
        assert_eq!(alpha(5, 8), 255);
        assert_eq!(alpha(10, 8), 0);
        assert_eq!(alpha(0, 3), 0);
    }

    #[test]
    fn wraps_before_truncating_and_keeps_the_extension() {
        let (config, layout) = setup();
        let two_lines = measure_label(&layout, "Meeting notes for Tuesday.txt", true, &config);
        assert_eq!(two_lines.lines.len(), 2);
        assert_eq!(
            two_lines
                .lines
                .iter()
                .map(|line| line.name.as_str())
                .collect::<Vec<_>>()
                .join(" "),
            "Meeting notes for Tuesday.txt"
        );

        let long = measure_label(
            &layout,
            "Meeting notes for the upcoming quarterly planning session in December.tar.gz",
            true,
            &config,
        );

        assert_eq!(long.lines.len(), 2);
        assert!(!long.lines[0].name.contains('…'));
        assert!(long.lines[1].name.contains('…'));
        assert!(long.lines[1].name.ends_with(".gz"));
    }
}
