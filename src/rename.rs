use std::{env, ops::Range, path::PathBuf};

use unicode_segmentation::UnicodeSegmentation;
use xkbcommon::xkb::{self, Keysym, compose};

use crate::{
    desktop::Icon,
    paint::{self, EditArea},
    surface::LayerSurface,
};

pub struct Rename {
    pub id: u64,
    pub path: PathBuf,
    pub screen: u32,
    pub area: EditArea,
    pub layer: Option<LayerSurface>,
    pub entry: Entry,
    pub error: Option<String>,
    pub revision: u64,
    compose: Option<compose::State>,
}

impl Rename {
    pub fn new(icon: &Icon, screen: u32, area: EditArea) -> Self {
        let name = icon
            .path
            .file_name()
            .unwrap_or(icon.path.as_os_str())
            .to_string_lossy();

        let end = if icon.kind == "inode/directory" {
            name.len()
        } else {
            name.len() - paint::extension(&name).len()
        };

        Self {
            id: icon.id,
            path: icon.path.clone(),
            screen,
            area,
            layer: None,
            entry: Entry {
                name: name.into_owned(),
                cursor: end,
                anchor: 0,
            },
            error: None,
            revision: 0,
            compose: ["LC_ALL", "LC_CTYPE", "LANG"]
                .iter()
                .find_map(|name| env::var_os(name).filter(|locale| !locale.is_empty()))
                .and_then(|locale| {
                    compose::Table::new_from_locale(
                        &xkb::Context::new(xkb::CONTEXT_NO_FLAGS),
                        &locale,
                        compose::COMPILE_NO_FLAGS,
                    )
                    .ok()
                })
                .map(|table| compose::State::new(&table, compose::STATE_NO_FLAGS)),
        }
    }

    pub fn key(&mut self, symbol: Keysym, mut text: String, ctrl: bool, shift: bool) -> bool {
        if !ctrl && let Some(compose) = &mut self.compose {
            compose.feed(symbol);
            match compose.status() {
                compose::Status::Composing => return false,
                compose::Status::Composed => {
                    text = compose.utf8().unwrap_or_default();
                    compose.reset();
                }
                compose::Status::Cancelled => compose.reset(),
                compose::Status::Nothing => {}
            }
        }

        self.entry.key(symbol, &text, ctrl, shift)
    }

    pub fn changed(&mut self) {
        self.error = None;
        self.revision = self.revision.wrapping_add(1);
    }
}

pub struct Entry {
    pub name: String,
    pub cursor: usize,
    anchor: usize,
}

impl Entry {
    pub fn selection(&self) -> Range<usize> {
        self.cursor.min(self.anchor)..self.cursor.max(self.anchor)
    }

    pub fn place_cursor(&mut self, cursor: usize, extend: bool) {
        self.cursor = cursor;
        if !extend {
            self.anchor = cursor;
        }
    }

    fn replace(&mut self, range: Range<usize>, text: &str) {
        let end = range.start + text.len();
        self.name.replace_range(range, text);
        self.place_cursor(end, false);
    }

    pub fn key(&mut self, symbol: Keysym, text: &str, ctrl: bool, shift: bool) -> bool {
        let selection = self.selection();
        let previous = self.name[..self.cursor]
            .grapheme_indices(true)
            .next_back()
            .map_or(0, |(i, _)| i);

        let next = self.name[self.cursor..]
            .graphemes(true)
            .next()
            .map_or(self.cursor, |g| self.cursor + g.len());

        match symbol {
            Keysym::a | Keysym::A if ctrl => {
                self.anchor = 0;
                self.cursor = self.name.len();
            }
            Keysym::Home | Keysym::KP_Home => self.place_cursor(0, shift),
            Keysym::End | Keysym::KP_End => self.place_cursor(self.name.len(), shift),
            Keysym::Left | Keysym::KP_Left => {
                let cursor = if shift || selection.is_empty() {
                    previous
                } else {
                    selection.start
                };

                self.place_cursor(cursor, shift);
            }
            Keysym::Right | Keysym::KP_Right => {
                let cursor = if shift || selection.is_empty() {
                    next
                } else {
                    selection.end
                };

                self.place_cursor(cursor, shift);
            }
            Keysym::BackSpace => {
                let range = if selection.is_empty() {
                    previous..self.cursor
                } else {
                    selection
                };

                self.replace(range, "");
            }
            Keysym::Delete | Keysym::KP_Delete => {
                let range = if selection.is_empty() {
                    self.cursor..next
                } else {
                    selection
                };

                self.replace(range, "");
            }
            _ if !text.is_empty() && text.chars().all(|ch| !ch.is_control()) => {
                self.replace(selection, text)
            }
            _ => return false,
        }

        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replaces_the_selected_basename_and_deletes_whole_graphemes() {
        let mut entry = Entry {
            name: "testing.txt".into(),
            cursor: 7,
            anchor: 0,
        };

        assert!(entry.key(Keysym::a, "a👩🏽‍💻", false, false));
        assert_eq!(entry.name, "a👩🏽‍💻.txt");
        assert!(entry.key(Keysym::BackSpace, "", false, false));
        assert_eq!(entry.name, "a.txt");
        assert!(entry.key(Keysym::a, "", true, false));
        assert_eq!(entry.selection(), 0..5);
    }
}
