use std::sync::LazyLock;

use gettext::Catalog;

static CATALOG: LazyLock<Option<Catalog>> = LazyLock::new(|| {
    for locale in gtk::glib::language_names() {
        match locale.split(['_', '-', '.', '@']).next() {
            Some("de") => {
                return Catalog::parse(&include_bytes!("../locale/de/LC_MESSAGES/ldirs.mo")[..])
                    .ok();
            }
            Some("C" | "en" | "POSIX") => return None,
            _ => {}
        }
    }

    None
});

pub fn tr(message: &'static str) -> &'static str {
    CATALOG
        .as_ref()
        .map_or(message, |catalog| catalog.gettext(message))
}
