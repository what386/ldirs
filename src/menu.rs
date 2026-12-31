use std::f64::consts::{FRAC_PI_2, PI};

use cairo::Context;
use gtk::{gdk, gdk_pixbuf::Pixbuf, pango, prelude::*};

use crate::{
    config::Config,
    desktop::{Point, Rect, Screen, Sort},
    drives::{DriveAction, DriveActions},
    paint::{fill, layout, pixbuf, text},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Submenu {
    Sort,
    More,
}

#[derive(Clone, Copy)]
pub enum Action {
    Open,
    OpenWith,
    NewFile,
    NewFolder,
    Cut,
    Copy,
    Paste,
    PasteInto,
    CancelCut,
    Rename,
    Trash,
    Delete,
    Properties,
    Folder,
    Drive(DriveAction),
    Submenu(Submenu),
    Sort(Sort),
    Hidden,
}

impl Action {
    fn icon(self) -> Option<&'static str> {
        Some(match self {
            Self::Open => "document-open-symbolic",
            Self::OpenWith => "system-run-symbolic",
            Self::NewFile => "document-new-symbolic",
            Self::NewFolder => "folder-new-symbolic",
            Self::Cut => "edit-cut-symbolic",
            Self::Copy => "edit-copy-symbolic",
            Self::Paste | Self::PasteInto => "edit-paste-symbolic",
            Self::CancelCut => "edit-clear-symbolic",
            Self::Rename => "document-edit-symbolic",
            Self::Trash => "user-trash-symbolic",
            Self::Delete => "edit-delete-symbolic",
            Self::Properties => "document-properties-symbolic",
            Self::Folder => "folder-open-symbolic",
            Self::Drive(_) => "media-eject-symbolic",
            Self::Submenu(Submenu::Sort) => "view-sort-ascending-symbolic",
            Self::Submenu(Submenu::More) => "view-more-symbolic",
            Self::Sort(_) | Self::Hidden => return None,
        })
    }

    fn shortcut(self) -> Option<&'static str> {
        Some(match self {
            Self::Cut => "Ctrl+X",
            Self::Copy => "Ctrl+C",
            Self::Paste => "Ctrl+V",
            Self::Rename => "F2",
            Self::NewFolder => "Ctrl+Shift+N",
            Self::Trash => "Del",
            Self::Delete => "Shift+Del",
            _ => return None,
        })
    }
}

const PADDING: i32 = 5;
const GAP: i32 = 7;

struct Item {
    label: &'static str,
    action: Action,
    separate: bool,
    checked: bool,
}

impl Item {
    fn new(label: &'static str, action: Action) -> Self {
        Self {
            label,
            action,
            separate: false,
            checked: false,
        }
    }

    fn separate(mut self) -> Self {
        self.separate = true;
        self
    }
}

pub struct Options {
    pub clicked_item: bool,
    pub can_open_with: bool,
    pub selected: usize,
    pub local: bool,
    pub clipboard_has_files: bool,
    pub can_cancel_cut: bool,
    pub folder_selected: bool,
    pub drive_actions: DriveActions,
    pub show_hidden: bool,
    pub keyboard_shortcuts: bool,
    pub scale: u32,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Hit {
    Main(usize),
    Child(usize),
}

pub struct Menu {
    pub screen: u32,
    screen_rect: Rect,
    main: Panel,
    submenu: Option<(Submenu, Panel)>,
    show_hidden: bool,
    item_menu: bool,
    can_delete: bool,
    scale: u32,
}

struct Row {
    item: Item,
    icon: Option<Pixbuf>,
    top: i32,
}

pub struct Panel {
    pub rect: Rect,
    pub focused: Option<usize>,
    row_height: i32,
    rows: Vec<Row>,
    shortcut_column: bool,
}

impl Panel {
    fn new(
        screen: Rect,
        at: Point,
        width: i32,
        row_height: i32,
        items: Vec<Item>,
        shortcut_column: bool,
        scale: u32,
    ) -> Self {
        let mut height = PADDING;
        let rows = items
            .into_iter()
            .enumerate()
            .map(|(index, item)| {
                if index > 0 && item.separate {
                    height += GAP;
                }

                let top = height;
                height += row_height;
                let icon = item
                    .action
                    .icon()
                    .and_then(|name| symbolic_icon(name, scale));

                Row { item, icon, top }
            })
            .collect();

        let size = [width, height + PADDING];
        Self {
            rect: Rect {
                at: screen.clamp(at, size),
                size,
            },
            focused: None,
            row_height,
            rows,
            shortcut_column,
        }
    }

    fn hit(&self, at: Point) -> Option<usize> {
        if !self.rect.contains(at) {
            return None;
        }

        let y = at[1] - self.rect.at[1];
        self.rows
            .iter()
            .position(|row| (row.top..row.top + self.row_height).contains(&y))
    }
}

impl Menu {
    pub fn new(screen: &Screen, at: Point, options: Options, config: &Config) -> Self {
        let mut items = Vec::new();
        if options.clicked_item {
            items.push(Item::new("Open", Action::Open));
            if options.can_open_with {
                items.push(Item::new("Open With…", Action::OpenWith));
            }
        }

        if options.selected > 0 && options.local {
            items.extend([
                Item::new("Cut", Action::Cut).separate(),
                Item::new("Copy", Action::Copy),
            ]);
        }

        if options.clipboard_has_files {
            if !options.clicked_item {
                items.push(Item::new("Paste", Action::Paste));
            } else if options.folder_selected {
                items.push(Item::new("Paste Into", Action::PasteInto));
            }
        }

        if !options.clicked_item && options.can_cancel_cut {
            items.push(Item::new("Cancel", Action::CancelCut));
        }

        if !options.clicked_item {
            items.extend([
                Item::new("New File", Action::NewFile).separate(),
                Item::new("New Folder", Action::NewFolder),
            ]);
        }

        if options.clicked_item && options.local {
            if options.selected == 1 {
                items.push(Item::new("Rename…", Action::Rename));
            }

            items.push(Item::new("Move to Trash", Action::Trash).separate());
        }

        if options.drive_actions.unmount {
            items.push(Item::new("Unmount", Action::Drive(DriveAction::Unmount)).separate());
        }

        if options.drive_actions.eject {
            items.push(Item::new("Eject", Action::Drive(DriveAction::Eject)));
        }

        items.extend([
            Item::new("Sort", Action::Submenu(Submenu::Sort)).separate(),
            Item::new("More", Action::Submenu(Submenu::More)),
        ]);
        if options.clicked_item {
            items.push(Item::new("Properties", Action::Properties).separate());
        }

        let separators = items.iter().skip(1).filter(|item| item.separate).count() as i32;
        let room = screen.rect.size[1] - 2 * PADDING - GAP * separators;
        let row =
            ((config.ui_size * 1.6).ceil() as i32 + 6).min((room / items.len() as i32).max(1));

        let width = ((config.ui_size * 18.0).ceil() as i32).min(screen.rect.size[0]);
        let main = Panel::new(
            screen.rect,
            at,
            width,
            row,
            items,
            options.keyboard_shortcuts,
            options.scale,
        );

        Self {
            screen: screen.id,
            screen_rect: screen.rect,
            main,
            submenu: None,
            show_hidden: options.show_hidden,
            item_menu: options.clicked_item,
            can_delete: options.clicked_item && options.local,
            scale: options.scale,
        }
    }

    fn hit(&self, at: Point) -> Option<Hit> {
        self.submenu
            .as_ref()
            .and_then(|(_, panel)| panel.hit(at))
            .map(Hit::Child)
            .or_else(|| self.main.hit(at).map(Hit::Main))
    }

    pub fn action(&self, at: Point) -> Option<Action> {
        match self.hit(at)? {
            Hit::Main(index) => Some(self.main.rows[index].item.action),
            Hit::Child(index) => self
                .submenu
                .as_ref()
                .map(|(_, panel)| panel.rows[index].item.action),
        }
    }

    pub fn motion(&mut self, at: Point) -> bool {
        let hit = self.hit(at);
        let previous = (
            self.main.focused,
            self.submenu
                .as_ref()
                .map(|(kind, panel)| (*kind, panel.focused)),
        );

        match hit {
            Some(Hit::Child(index)) => {
                if let Some((_, panel)) = &mut self.submenu {
                    panel.focused = Some(index);
                }
            }
            Some(Hit::Main(index)) => {
                self.main.focused = Some(index);
                if let Action::Submenu(kind) = self.main.rows[index].item.action {
                    self.show_submenu(kind);
                    if let Some((_, panel)) = &mut self.submenu {
                        panel.focused = None;
                    }
                } else {
                    self.submenu = None;
                }
            }
            None => {
                // Keep the submenu open while the pointer passes through its frame or edge padding.
                if let Some((_, panel)) = &mut self.submenu
                    && panel.rect.contains(at)
                {
                    panel.focused = None;
                } else {
                    self.main.focused = None;
                    self.submenu = None;
                }
            }
        }

        previous
            != (
                self.main.focused,
                self.submenu
                    .as_ref()
                    .map(|(kind, panel)| (*kind, panel.focused)),
            )
    }

    pub fn show_submenu(&mut self, kind: Submenu) {
        if self
            .submenu
            .as_ref()
            .is_some_and(|(current, _)| *current == kind)
        {
            return;
        }

        let Some(index) = self
            .main
            .rows
            .iter()
            .position(|row| matches!(row.item.action, Action::Submenu(item) if item == kind))
        else {
            return;
        };

        let items = match kind {
            Submenu::Sort => vec![
                Item::new("Sort by Name", Action::Sort(Sort::Name)),
                Item::new("Sort by Type", Action::Sort(Sort::Type)),
                Item::new("Sort by Date", Action::Sort(Sort::Date)),
                Item::new("Clean up Grid", Action::Sort(Sort::Grid)).separate(),
            ],
            Submenu::More => {
                let mut hidden = Item::new("Show Hidden Files", Action::Hidden);
                hidden.checked = self.show_hidden;
                let mut items = vec![hidden, Item::new("Open Desktop Folder", Action::Folder)];
                if self.item_menu {
                    items.push(Item::new("New Folder", Action::NewFolder).separate());
                }

                if self.can_delete {
                    items.push(Item::new("Delete Permanently…", Action::Delete).separate());
                }

                items
            }
        };

        let width = self.main.rect.size[0];
        let right = self.main.rect.at[0] + width;
        let x = if right + width > self.screen_rect.at[0] + self.screen_rect.size[0] {
            self.main.rect.at[0] - width + 1
        } else {
            right - 1
        };

        let y = self.main.rect.at[1] + self.main.rows[index].top - PADDING;
        let panel = Panel::new(
            self.screen_rect,
            [x, y],
            width,
            self.main.row_height,
            items,
            false,
            self.scale,
        );

        self.main.focused = Some(index);
        self.submenu = Some((kind, panel));
    }

    pub fn panels(&self) -> (&Panel, Option<(Submenu, &Panel)>) {
        (
            &self.main,
            self.submenu.as_ref().map(|(kind, panel)| (*kind, panel)),
        )
    }
}

fn symbolic_icon(name: &str, scale: u32) -> Option<Pixbuf> {
    if !gtk::is_initialized_main_thread() {
        return None;
    }

    gtk::IconTheme::default()?
        .lookup_icon_for_scale(
            name,
            16,
            scale.div_ceil(120) as i32,
            gtk::IconLookupFlags::FORCE_SIZE,
        )?
        .load_symbolic(&gdk::RGBA::new(0.83, 0.86, 0.91, 1.0), None, None, None)
        .ok()
        .map(|(image, _)| image)
}

fn rounded(cr: &Context, x: f64, y: f64, width: f64, height: f64, radius: f64) {
    let radius = radius.min(width / 2.0).min(height / 2.0).max(0.0);
    cr.new_sub_path();
    cr.arc(x + width - radius, y + radius, radius, -FRAC_PI_2, 0.0);
    cr.arc(
        x + width - radius,
        y + height - radius,
        radius,
        0.0,
        FRAC_PI_2,
    );
    cr.arc(x + radius, y + height - radius, radius, FRAC_PI_2, PI);
    cr.arc(x + radius, y + radius, radius, PI, 3.0 * FRAC_PI_2);
    cr.close_path();
}

fn draw_indicator(cr: &Context, at: Point, mark: &[[i32; 2]; 3]) -> Result<(), cairo::Error> {
    cr.set_source_rgb(0.76, 0.80, 0.88);
    cr.set_line_width(1.4);
    cr.set_line_cap(cairo::LineCap::Round);
    cr.set_line_join(cairo::LineJoin::Round);
    let [first, second, third] = mark.map(|[x, y]| [f64::from(at[0] + x), f64::from(at[1] + y)]);
    cr.move_to(first[0], first[1]);
    cr.line_to(second[0], second[1]);
    cr.line_to(third[0], third[1]);
    cr.stroke()
}

pub fn paint(cr: &Context, config: &Config, panel: &Panel) -> Result<(), cairo::Error> {
    let [width, height] = panel.rect.size;
    rounded(
        cr,
        0.5,
        0.5,
        f64::from(width - 1),
        f64::from(height - 1),
        8.0,
    );
    cr.set_source_rgba(0.11, 0.12, 0.15, 0.99);
    cr.fill_preserve()?;
    cr.set_source_rgb(0.30, 0.32, 0.36);
    cr.set_line_width(1.0);
    cr.stroke()?;

    for (index, row) in panel.rows.iter().enumerate() {
        let y = row.top;
        let center = y + panel.row_height / 2;
        if index > 0 && row.item.separate {
            fill(
                cr,
                [PADDING + 3, y - (GAP + 1) / 2],
                [(width - 2 * (PADDING + 3)).max(0), 1],
                [0.29, 0.31, 0.36, 1.0],
            )?;
        }

        if panel.focused == Some(index) {
            rounded(
                cr,
                PADDING.into(),
                y.into(),
                f64::from(width - 2 * PADDING),
                panel.row_height.into(),
                4.0,
            );
            cr.set_source_rgb(0.21, 0.27, 0.39);
            cr.fill()?;
        }

        if let Some(icon) = &row.icon {
            pixbuf(cr, icon, [12, center - 8], 16, 1.0)?;
        } else if row.item.checked {
            draw_indicator(cr, [20, center], &[[-5, 0], [-2, 3], [5, -4]])?;
        }

        let shortcut = panel
            .shortcut_column
            .then(|| row.item.action.shortcut())
            .flatten()
            .map(|key| layout(cr, key, config, config.ui_size * 0.92));

        let shortcut_width = shortcut.as_ref().map_or(0, |key| key.pixel_size().0 + 16);
        let submenu = matches!(row.item.action, Action::Submenu(_));
        let label = layout(cr, row.item.label, config, config.ui_size);
        let inset = 36;
        let trailing = (if submenu { 29 } else { 13 }) + shortcut_width;
        label.set_width((width - inset - trailing).max(1) * pango::SCALE);
        label.set_ellipsize(pango::EllipsizeMode::End);
        let (_, height) = label.pixel_size();
        text(
            cr,
            &label,
            inset.into(),
            f64::from(center - height / 2),
            [0.94, 0.95, 0.98, 1.0],
        );
        if submenu {
            draw_indicator(cr, [width - 16, center], &[[-2, -4], [2, 0], [-2, 4]])?;
        }

        if let Some(shortcut) = shortcut {
            let (size, height) = shortcut.pixel_size();
            text(
                cr,
                &shortcut,
                f64::from(width - 13 - size),
                f64::from(center - height / 2),
                [0.68, 0.72, 0.79, 1.0],
            );
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clipboard_actions_match_the_clicked_target_and_selection() {
        let directory = tempfile::tempdir().unwrap();
        let config = Config::load(Some(directory.path().join("config.toml")), None, None);
        let screen = Screen {
            id: 0,
            name: "test".into(),
            rect: Rect {
                at: [0, 0],
                size: [1024, 720],
            },
        };

        for (clicked_item, selected, folder_selected) in [
            (false, 0, false),
            (false, 2, false),
            (true, 1, false),
            (true, 1, true),
        ] {
            for can_cancel_cut in [false, true] {
                let menu = Menu::new(
                    &screen,
                    [10, 10],
                    Options {
                        clicked_item,
                        can_open_with: clicked_item && !folder_selected,
                        selected,
                        folder_selected,
                        drive_actions: DriveActions::default(),
                        can_cancel_cut,
                        local: true,
                        clipboard_has_files: true,
                        show_hidden: false,
                        keyboard_shortcuts: false,
                        scale: 120,
                    },
                    &config,
                );

                let rows = &menu.main.rows;
                assert_eq!(
                    rows.iter()
                        .any(|row| matches!(row.item.action, Action::NewFile)),
                    !clicked_item
                );

                assert_eq!(
                    rows.iter()
                        .any(|row| matches!(row.item.action, Action::Paste)),
                    !clicked_item
                );

                assert_eq!(
                    rows.iter()
                        .any(|row| matches!(row.item.action, Action::PasteInto)),
                    folder_selected
                );

                assert_eq!(
                    rows.iter()
                        .any(|row| matches!(row.item.action, Action::Cut)),
                    selected > 0
                );

                assert_eq!(
                    rows.iter()
                        .any(|row| matches!(row.item.action, Action::Copy)),
                    selected > 0
                );

                let cancel = rows
                    .iter()
                    .find(|row| matches!(row.item.action, Action::CancelCut));

                assert_eq!(cancel.is_some(), !clicked_item && can_cancel_cut);
                if let Some(row) = cancel {
                    assert_eq!(row.item.label, "Cancel");
                    let point = [
                        menu.main.rect.at[0] + 40,
                        menu.main.rect.at[1] + row.top + 2,
                    ];

                    assert!(matches!(menu.action(point), Some(Action::CancelCut)));
                }
            }
        }
    }

    #[test]
    fn drive_menu_offers_only_supported_drive_actions() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config::load(Some(dir.path().join("config.toml")), None, None);
        let screen = Screen {
            id: 0,
            name: "test".into(),
            rect: Rect {
                at: [0, 0],
                size: [1000, 800],
            },
        };

        for (unmount, eject) in [(false, false), (true, false), (false, true), (true, true)] {
            let mut menu = Menu::new(
                &screen,
                [10, 10],
                Options {
                    clicked_item: true,
                    can_open_with: false,
                    selected: 1,
                    local: false,
                    clipboard_has_files: false,
                    can_cancel_cut: false,
                    folder_selected: false,
                    drive_actions: DriveActions { unmount, eject },
                    show_hidden: false,
                    keyboard_shortcuts: false,
                    scale: 120,
                },
                &config,
            );

            let actions = || menu.main.rows.iter().map(|row| row.item.action);
            assert_eq!(
                actions().any(|action| matches!(action, Action::Drive(DriveAction::Unmount))),
                unmount
            );

            assert_eq!(
                actions().any(|action| matches!(action, Action::Drive(DriveAction::Eject))),
                eject
            );

            assert!(!actions().any(|action| matches!(action, Action::Trash | Action::Delete)));
            let more = menu
                .main
                .rows
                .iter()
                .find(|row| matches!(row.item.action, Action::Submenu(Submenu::More)))
                .unwrap();

            let [x, y] = menu.main.rect.at;
            assert!(menu.motion([x + 40, y + more.top + 2]));
            let (_, Some((Submenu::More, more))) = menu.panels() else {
                panic!("Missing More submenu");
            };

            assert!(
                !more
                    .rows
                    .iter()
                    .any(|row| matches!(row.item.action, Action::Trash | Action::Delete))
            );
        }
    }

    #[test]
    fn hidden_files_is_in_more_and_switches_cleanly_to_sort() {
        let directory = tempfile::tempdir().unwrap();
        let mut config = Config::load(Some(directory.path().join("config.toml")), None, None);
        config.ui_size = 14.0;
        let screen = Screen {
            id: 0,
            name: "test".into(),
            rect: Rect {
                at: [0, 0],
                size: [1024, 720],
            },
        };

        let mut menu = Menu::new(
            &screen,
            [1010, 690],
            Options {
                clicked_item: true,
                can_open_with: true,
                selected: 1,
                local: true,
                clipboard_has_files: true,
                can_cancel_cut: false,
                folder_selected: false,
                drive_actions: DriveActions::default(),
                show_hidden: true,
                keyboard_shortcuts: true,
                scale: 120,
            },
            &config,
        );

        assert!(
            !menu
                .main
                .rows
                .iter()
                .any(|row| matches!(row.item.action, Action::Hidden | Action::Folder))
        );

        let main_point =
            |menu: &Menu, kind| {
                let entry = menu.main.rows.iter().find(|row| {
                matches!(row.item.action, Action::Submenu(submenu) if submenu == kind)
            }).unwrap();

                [
                    menu.main.rect.at[0] + 40,
                    menu.main.rect.at[1] + entry.top + 2,
                ]
            };

        assert!(menu.motion(main_point(&menu, Submenu::More)));
        let (_, Some((Submenu::More, more))) = menu.panels() else {
            panic!("Missing More submenu");
        };

        let hidden = more
            .rows
            .iter()
            .find(|row| matches!(row.item.action, Action::Hidden))
            .unwrap();

        assert!(hidden.item.checked);
        assert!(more.rect.at[0] < menu.main.rect.at[0]);
        let folder = more
            .rows
            .iter()
            .find(|row| matches!(row.item.action, Action::Folder))
            .unwrap();

        let folder_point = [more.rect.at[0] + 40, more.rect.at[1] + folder.top + 2];
        let point = [more.rect.at[0] + 40, more.rect.at[1] + hidden.top + 2];
        assert!(menu.motion(point));
        assert!(matches!(menu.action(point), Some(Action::Hidden)));
        assert!(matches!(menu.action(folder_point), Some(Action::Folder)));

        assert!(menu.motion(main_point(&menu, Submenu::Sort)));
        let (_, Some((Submenu::Sort, sort))) = menu.panels() else {
            panic!("Missing Sort submenu");
        };

        let point = [sort.rect.at[0] + 40, sort.rect.at[1] + PADDING + 2];
        assert!(matches!(menu.action(point), Some(Action::Sort(Sort::Name))));
    }
}
