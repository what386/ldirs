use std::{
    collections::HashSet,
    ffi::OsString,
    fs::{self, File},
    io::{self, Read, Write},
    os::{fd::AsFd, unix::net::UnixStream},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use gtk::{gio, prelude::*};
use wayland_client::{
    Connection, Dispatch, Proxy, QueueHandle, delegate_noop, event_created_child,
    globals::GlobalList,
    protocol::{wl_data_device, wl_data_device_manager, wl_data_offer, wl_data_source, wl_seat},
};
use wayland_protocols_wlr::data_control::v1::client::{
    zwlr_data_control_device_v1 as control_device, zwlr_data_control_manager_v1 as control_manager,
    zwlr_data_control_offer_v1 as control_offer, zwlr_data_control_source_v1 as control_source,
};

use crate::app::App;

const URI_LIST: &str = "text/uri-list";
const GNOME_FILES: &str = "x-special/gnome-copied-files";
const KDE_CUT: &str = "application/x-kde-cutselection";
const FILE_TYPES: [&str; 3] = [GNOME_FILES, URI_LIST, KDE_CUT];
const MAX_CLIPBOARD_BYTES: usize = 4 * 1024 * 1024;

#[derive(Clone)]
pub struct FileSelection {
    pub cut: bool,
    pub paths: Vec<PathBuf>,
}

impl FileSelection {
    fn data(&self, mime: &str) -> Option<String> {
        match mime {
            KDE_CUT => Some(if self.cut { "1" } else { "0" }.into()),
            GNOME_FILES | URI_LIST => {
                let uris = self
                    .paths
                    .iter()
                    .map(|path| gio::File::for_path(path).uri());

                let mut data = String::new();
                if mime == GNOME_FILES {
                    data.push_str(if self.cut { "cut\n" } else { "copy\n" });
                }

                for uri in uris {
                    data.push_str(&uri);
                    data.push_str(if mime == URI_LIST { "\r\n" } else { "\n" });
                }

                Some(data)
            }
            _ => None,
        }
    }

    fn parse(data: &[u8], mime: &str, kde_cut: bool) -> Result<Self, String> {
        let text = std::str::from_utf8(data).map_err(|error| error.to_string())?;
        let mut lines = text.lines();
        let cut = if mime == GNOME_FILES {
            match lines.next() {
                Some("cut") => true,
                Some("copy") => false,
                _ => return Err("Invalid file clipboard data".into()),
            }
        } else {
            kde_cut
        };

        let mut seen = HashSet::new();
        let paths: Vec<_> = lines
            .map(str::trim)
            .filter(|uri| uri.starts_with("file:") && !uri.contains('\0'))
            .filter_map(|uri| gio::File::for_uri(uri).path())
            .filter(|path| path.is_absolute() && seen.insert(path.clone()))
            .collect();

        if paths.is_empty() {
            return Err("The clipboard contains no local files".into());
        }

        Ok(Self { cut, paths })
    }
}

enum Manager {
    DataControl(control_manager::ZwlrDataControlManagerV1),
    Core(wl_data_device_manager::WlDataDeviceManager),
}

enum Device {
    DataControl(control_device::ZwlrDataControlDeviceV1),
    Core(wl_data_device::WlDataDevice),
}

impl Drop for Device {
    fn drop(&mut self) {
        match self {
            Self::DataControl(device) => device.destroy(),
            Self::Core(device) if device.version() >= 2 => device.release(),
            Self::Core(_) => {}
        }
    }
}

enum Source {
    DataControl(control_source::ZwlrDataControlSourceV1),
    Core(wl_data_source::WlDataSource),
}

#[derive(Default)]
struct MimeTypes(Mutex<HashSet<String>>);

enum Offer {
    DataControl(control_offer::ZwlrDataControlOfferV1),
    Core(wl_data_offer::WlDataOffer),
}

impl Offer {
    fn has(&self, mime: &str) -> bool {
        let types = match self {
            Self::DataControl(offer) => offer.data::<MimeTypes>(),
            Self::Core(offer) => offer.data::<MimeTypes>(),
        };

        types.is_some_and(|types| types.0.lock().unwrap().contains(mime))
    }

    fn read(&self, mime: &str) -> io::Result<ClipboardRead> {
        let (reader, writer) = UnixStream::pair()?;
        reader.set_nonblocking(true)?;
        match self {
            Self::DataControl(offer) => offer.receive(mime.into(), writer.as_fd()),
            Self::Core(offer) => offer.receive(mime.into(), writer.as_fd()),
        }

        Ok(ClipboardRead {
            reader,
            bytes: Vec::new(),
            done: false,
        })
    }
}

impl Drop for Offer {
    fn drop(&mut self) {
        match self {
            Self::DataControl(offer) => offer.destroy(),
            Self::Core(offer) => offer.destroy(),
        }
    }
}

struct ClipboardRead {
    reader: UnixStream,
    bytes: Vec<u8>,
    done: bool,
}

impl ClipboardRead {
    fn poll(&mut self) -> io::Result<bool> {
        let mut buffer = [0; 8192];
        for _ in 0..8 {
            if self.done {
                break;
            }

            match self.reader.read(&mut buffer) {
                Ok(0) => self.done = true,
                Ok(size) => {
                    self.bytes.extend_from_slice(&buffer[..size]);
                    if self.bytes.len() > MAX_CLIPBOARD_BYTES {
                        return Err(io::Error::other("File clipboard data is too large"));
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            }
        }

        Ok(self.done)
    }
}

struct PendingPaste {
    folder: PathBuf,
    files: ClipboardRead,
    kde_cut: Option<ClipboardRead>,
    mime: &'static str,
    deadline: Instant,
    generation: u64,
}

pub struct Paste {
    folder: PathBuf,
    selection: FileSelection,
    generation: Option<u64>,
}

#[derive(Default)]
pub struct PasteResult {
    pub moved: Vec<PathBuf>,
    pub remaining: Vec<PathBuf>,
    pub errors: Vec<String>,
    cut: bool,
    generation: Option<u64>,
}

pub struct Clipboard {
    queue: QueueHandle<App>,
    manager: Option<Manager>,
    seat: Option<wl_seat::WlSeat>,
    device: Option<Device>,
    source: Option<Source>,
    offer: Option<Offer>,
    owned: Option<FileSelection>,
    pending: Option<PendingPaste>,
    cut_paths: HashSet<PathBuf>,
    generation: u64,
}

impl Clipboard {
    pub fn new(registry: &GlobalList, queue: &QueueHandle<App>) -> Self {
        let manager = registry
            .bind(queue, 1..=1, ())
            .ok()
            .map(Manager::DataControl)
            .or_else(|| registry.bind(queue, 1..=3, ()).ok().map(Manager::Core));

        Self {
            queue: queue.clone(),
            manager,
            seat: None,
            device: None,
            source: None,
            offer: None,
            owned: None,
            pending: None,
            cut_paths: HashSet::new(),
            generation: 0,
        }
    }

    pub fn set_seat(&mut self, seat: Option<&wl_seat::WlSeat>) {
        if self.seat.as_ref() == seat {
            return;
        }

        self.offer = None;
        self.device = match (&self.manager, seat) {
            (Some(Manager::DataControl(manager)), Some(seat)) => Some(Device::DataControl(
                manager.get_data_device(seat, &self.queue, ()),
            )),
            (Some(Manager::Core(manager)), Some(seat)) => {
                Some(Device::Core(manager.get_data_device(seat, &self.queue, ())))
            }
            _ => None,
        };
        self.seat = seat.cloned();
    }

    pub fn has_files(&self) -> bool {
        self.owned.is_some()
            || self
                .offer
                .as_ref()
                .is_some_and(|offer| offer.has(GNOME_FILES) || offer.has(URI_LIST))
    }

    pub fn has_cut(&self) -> bool {
        !self.cut_paths.is_empty()
    }

    pub fn is_cut(&self, path: &Path) -> bool {
        self.cut_paths.contains(path)
    }

    pub fn set(&mut self, selection: FileSelection, serial: u32) {
        self.generation = self.generation.wrapping_add(1);
        self.cut_paths.clear();
        if selection.cut {
            self.cut_paths.extend(selection.paths.iter().cloned());
        }

        let data = Arc::new(selection.clone());
        self.source = match (&self.manager, &self.device) {
            (Some(Manager::DataControl(manager)), Some(Device::DataControl(device))) => {
                let source = manager.create_data_source(&self.queue, data);
                for mime in FILE_TYPES {
                    source.offer(mime.into());
                }

                device.set_selection(Some(&source));
                Some(Source::DataControl(source))
            }
            (Some(Manager::Core(manager)), Some(Device::Core(device))) if serial != 0 => {
                let source = manager.create_data_source(&self.queue, data);
                for mime in FILE_TYPES {
                    source.offer(mime.into());
                }

                device.set_selection(Some(&source), serial);
                Some(Source::Core(source))
            }
            _ => None,
        };
        self.owned = Some(selection);
    }

    pub fn cancel_cut(&mut self, serial: u32) -> bool {
        if !self.has_cut() {
            return false;
        }

        if self.source.is_some() {
            self.clear(serial);
        } else {
            // A cut kept locally never took ownership of the Wayland clipboard.
            self.selection_lost();
        }

        true
    }

    fn clear(&mut self, serial: u32) {
        match &self.device {
            Some(Device::DataControl(device)) => device.set_selection(None),
            Some(Device::Core(device)) if serial != 0 => device.set_selection(None, serial),
            _ => {}
        }

        self.source = None;
        self.selection_lost();
        self.offer = None;
    }

    fn selection_lost(&mut self) {
        self.owned = None;
        self.cut_paths.clear();
        self.generation = self.generation.wrapping_add(1);
    }

    fn selection(&mut self, offer: Option<Offer>) {
        if self.source.is_none() {
            self.generation = self.generation.wrapping_add(1);
        }

        self.offer = offer;
    }

    pub fn request(&mut self, folder: PathBuf) -> Result<Option<Paste>, String> {
        if let Some(selection) = &self.owned {
            return Ok(Some(Paste {
                folder,
                selection: selection.clone(),
                generation: Some(self.generation),
            }));
        }

        let Some(offer) = &self.offer else {
            return Ok(None);
        };

        let mime = if offer.has(GNOME_FILES) {
            GNOME_FILES
        } else if offer.has(URI_LIST) {
            URI_LIST
        } else {
            return Ok(None);
        };

        let files = offer.read(mime).map_err(|error| error.to_string())?;
        let kde_cut = (mime == URI_LIST && offer.has(KDE_CUT))
            .then(|| offer.read(KDE_CUT))
            .transpose()
            .map_err(|error| error.to_string())?;

        self.pending = Some(PendingPaste {
            folder,
            files,
            kde_cut,
            mime,
            deadline: Instant::now() + Duration::from_secs(5),
            generation: self.generation,
        });
        Ok(None)
    }

    pub fn is_receiving(&self) -> bool {
        self.pending.is_some()
    }

    pub fn poll(&mut self) -> Option<Result<Paste, String>> {
        let pending = self.pending.as_mut()?;
        let ready = pending.files.poll().and_then(|files| {
            let flag = pending
                .kde_cut
                .as_mut()
                .map_or(Ok(true), ClipboardRead::poll)?;

            Ok(files && flag)
        });

        match ready {
            Ok(false) if Instant::now() < pending.deadline => return None,
            Ok(false) => {
                self.pending = None;
                return Some(Err("Reading the file clipboard timed out".into()));
            }
            Err(error) => {
                self.pending = None;
                return Some(Err(error.to_string()));
            }
            Ok(true) => {}
        }

        let pending = self.pending.take().unwrap();
        let kde_cut = pending
            .kde_cut
            .is_some_and(|value| value.bytes.first() == Some(&b'1'));

        Some(
            FileSelection::parse(&pending.files.bytes, pending.mime, kde_cut).map(|selection| {
                Paste {
                    selection,
                    folder: pending.folder,
                    generation: Some(pending.generation),
                }
            }),
        )
    }

    pub fn finish(&mut self, result: &PasteResult, serial: u32) {
        if result.moved.is_empty() {
            return;
        }

        if result.generation.is_none() {
            // A direct drag or removal only consumes the moved paths from an outstanding cut.
            if let Some(owned) = &self.owned
                && owned.cut
                && owned.paths.iter().any(|path| result.moved.contains(path))
            {
                let paths: Vec<_> = owned
                    .paths
                    .iter()
                    .filter(|path| !result.moved.contains(path))
                    .cloned()
                    .collect();

                if paths.is_empty() {
                    self.cancel_cut(serial);
                } else {
                    self.set(FileSelection { cut: true, paths }, serial);
                }
            }

            return;
        }

        if !result.cut || result.generation != Some(self.generation) {
            return;
        }

        if result.remaining.is_empty() {
            self.clear(serial);
        } else {
            self.set(
                FileSelection {
                    cut: true,
                    paths: result.remaining.clone(),
                },
                serial,
            );
        }
    }
}

impl Paste {
    pub fn move_into(paths: Vec<PathBuf>, folder: PathBuf) -> Self {
        Self {
            folder,
            selection: FileSelection { cut: true, paths },
            generation: None,
        }
    }

    pub fn run(self) -> PasteResult {
        let mut result = PasteResult {
            moved: Vec::new(),
            remaining: Vec::new(),
            errors: Vec::new(),
            cut: self.selection.cut,
            generation: self.generation,
        };

        for path in self.selection.paths {
            match transfer(&path, &self.folder, self.selection.cut) {
                Ok(()) if self.selection.cut => result.moved.push(path),
                Ok(()) => {}
                Err(error) => {
                    result.errors.push(format!("{}: {error}", path.display()));
                    result.remaining.push(path);
                }
            }
        }

        result
    }
}

fn transfer(source: &Path, folder: &Path, cut: bool) -> Result<(), Box<dyn std::error::Error>> {
    let filename = source
        .file_name()
        .ok_or_else(|| io::Error::other("Missing filename"))?;

    let folder = folder.canonicalize()?;
    let destination = folder.join(filename);
    let metadata = source.symlink_metadata()?;
    if metadata.is_dir() && folder.starts_with(source.canonicalize()?) {
        return Err(io::Error::other("A folder cannot be pasted into itself").into());
    }

    let original_folder = source
        .parent()
        .ok_or_else(|| io::Error::other("Missing source folder"))?
        .canonicalize()?;

    if cut {
        if folder != original_folder {
            move_file(source, &destination)?;
        }

        return Ok(());
    }

    // Stage the copy beside its destination before publishing it, so a failed copy leaves no partial item.
    let staging = tempfile::tempdir_in(&folder)?;
    let staged = staging.path().join("item");
    copy_item(source, &staged)?;
    let mut destination = destination;
    for number in 1..1000 {
        match move_file(&staged, &destination) {
            Ok(()) => return Ok(()),
            Err(error)
                if error.matches(gio::IOErrorEnum::Exists)
                    || error.matches(gio::IOErrorEnum::WouldMerge) =>
            {
                let mut name = OsString::from(source.file_stem().unwrap_or(filename));
                if number == 1 {
                    name.push(" (copy)");
                } else {
                    name.push(format!(" (copy {number})"));
                }

                if let Some(extension) = source.extension() {
                    name.push(".");
                    name.push(extension);
                }

                destination = folder.join(name);
            }
            Err(error) => return Err(error.into()),
        }
    }

    Err(io::Error::other("Could not find a free filename").into())
}

fn move_file(source: &Path, destination: &Path) -> Result<(), gtk::glib::Error> {
    gio::File::for_path(source).move_(
        &gio::File::for_path(destination),
        gio::FileCopyFlags::NOFOLLOW_SYMLINKS,
        gio::Cancellable::NONE,
        None,
    )
}

fn copy_item(source: &Path, target: &Path) -> Result<(), Box<dyn std::error::Error>> {
    let kind = source.symlink_metadata()?.file_type();
    if kind.is_dir() {
        fs::create_dir(target)?;
        for child in fs::read_dir(source)? {
            let child = child?;
            copy_item(&child.path(), &target.join(child.file_name()))?;
        }
    } else if kind.is_file() || kind.is_symlink() {
        gio::File::for_path(source).copy(
            &gio::File::for_path(target),
            gio::FileCopyFlags::NOFOLLOW_SYMLINKS,
            gio::Cancellable::NONE,
            None,
        )?;
    } else {
        return Err(io::Error::other("Unsupported file type").into());
    }

    Ok(())
}

fn send(selection: &FileSelection, mime: &str, fd: std::os::fd::OwnedFd) {
    if let Some(data) = selection.data(mime) {
        std::thread::spawn(move || {
            let _ = File::from(fd).write_all(data.as_bytes());
        });
    }
}

delegate_noop!(App: ignore control_manager::ZwlrDataControlManagerV1);
delegate_noop!(App: ignore wl_data_device_manager::WlDataDeviceManager);

impl Dispatch<control_device::ZwlrDataControlDeviceV1, ()> for App {
    event_created_child!(App, control_device::ZwlrDataControlDeviceV1, [
        control_device::EVT_DATA_OFFER_OPCODE => (control_offer::ZwlrDataControlOfferV1, MimeTypes::default())
    ]);

    fn event(
        state: &mut Self,
        _: &control_device::ZwlrDataControlDeviceV1,
        event: control_device::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            control_device::Event::Selection { id } => {
                state.clipboard.selection(id.map(Offer::DataControl));
                state.dirty = true;
            }
            control_device::Event::Finished => {
                state.clipboard.device = None;
                state.clipboard.offer = None;
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_data_device::WlDataDevice, ()> for App {
    event_created_child!(App, wl_data_device::WlDataDevice, [
        wl_data_device::EVT_DATA_OFFER_OPCODE => (wl_data_offer::WlDataOffer, MimeTypes::default())
    ]);

    fn event(
        state: &mut Self,
        _: &wl_data_device::WlDataDevice,
        event: wl_data_device::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_data_device::Event::Selection { id } => {
                state.clipboard.selection(id.map(Offer::Core));
                state.dirty = true;
            }
            wl_data_device::Event::Enter { id: Some(id), .. } => id.destroy(),
            _ => {}
        }
    }
}

impl Dispatch<control_offer::ZwlrDataControlOfferV1, MimeTypes> for App {
    fn event(
        _: &mut Self,
        _: &control_offer::ZwlrDataControlOfferV1,
        event: control_offer::Event,
        types: &MimeTypes,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let control_offer::Event::Offer { mime_type } = event {
            types.0.lock().unwrap().insert(mime_type);
        }
    }
}

impl Dispatch<wl_data_offer::WlDataOffer, MimeTypes> for App {
    fn event(
        _: &mut Self,
        _: &wl_data_offer::WlDataOffer,
        event: wl_data_offer::Event,
        types: &MimeTypes,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_data_offer::Event::Offer { mime_type } = event {
            types.0.lock().unwrap().insert(mime_type);
        }
    }
}

impl Dispatch<control_source::ZwlrDataControlSourceV1, Arc<FileSelection>> for App {
    fn event(
        state: &mut Self,
        source: &control_source::ZwlrDataControlSourceV1,
        event: control_source::Event,
        selection: &Arc<FileSelection>,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            control_source::Event::Send { mime_type, fd } => send(selection, &mime_type, fd),
            control_source::Event::Cancelled => {
                if matches!(&state.clipboard.source, Some(Source::DataControl(current)) if current == source)
                {
                    state.clipboard.source = None;
                    state.clipboard.selection_lost();
                    state.dirty = true;
                }

                source.destroy();
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_data_source::WlDataSource, Arc<FileSelection>> for App {
    fn event(
        state: &mut Self,
        source: &wl_data_source::WlDataSource,
        event: wl_data_source::Event,
        selection: &Arc<FileSelection>,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_data_source::Event::Send { mime_type, fd } => send(selection, &mime_type, fd),
            wl_data_source::Event::Cancelled => {
                if matches!(&state.clipboard.source, Some(Source::Core(current)) if current == source)
                {
                    state.clipboard.source = None;
                    state.clipboard.selection_lost();
                    state.dirty = true;
                }

                source.destroy();
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn clipboard_round_trips_escaped_file_uris_and_cut_flags() {
        let path = PathBuf::from("/tmp/A file #1.txt");
        let original = FileSelection {
            cut: true,
            paths: vec![path.clone()],
        };

        for mime in [GNOME_FILES, URI_LIST] {
            let data = original.data(mime).unwrap();
            assert!(data.contains("A%20file%20%231.txt"));
            let parsed = FileSelection::parse(data.as_bytes(), mime, true).unwrap();
            assert_eq!(parsed.paths, std::slice::from_ref(&path));
            assert!(parsed.cut);
        }
    }

    #[test]
    fn copying_a_folder_beside_itself_keeps_both_and_preserves_links() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("Folder");
        fs::create_dir(&source).unwrap();
        fs::write(source.join("contents"), "example").unwrap();
        symlink("contents", source.join("link")).unwrap();
        transfer(&source, root.path(), false).unwrap();
        assert_eq!(
            fs::read_to_string(source.join("contents")).unwrap(),
            "example"
        );

        let copy = root.path().join("Folder (copy)");
        assert_eq!(
            fs::read_to_string(copy.join("contents")).unwrap(),
            "example"
        );

        assert_eq!(
            fs::read_link(copy.join("link")).unwrap(),
            Path::new("contents")
        );

        assert!(transfer(&source, &source, false).is_err());
    }

    #[test]
    fn cutting_into_an_occupied_destination_preserves_both_files() {
        let root = tempfile::tempdir().unwrap();
        let folder = root.path().join("Destination");
        fs::create_dir(&folder).unwrap();
        let source = root.path().join("file.txt");
        let target = folder.join("file.txt");
        fs::write(&source, "source").unwrap();
        fs::write(&target, "target").unwrap();
        assert!(transfer(&source, &folder, true).is_err());
        assert_eq!(fs::read_to_string(&source).unwrap(), "source");
        assert_eq!(fs::read_to_string(&target).unwrap(), "target");
    }
}
