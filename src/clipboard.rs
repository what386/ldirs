use std::{
    collections::HashSet,
    ffi::OsString,
    fs::{self, File},
    io::{self, Read, Write},
    os::{
        fd::{AsFd, BorrowedFd},
        unix::net::UnixStream,
    },
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use gtk::{gio, prelude::*};
use wayland_client::{
    Connection, Dispatch, Proxy, QueueHandle, delegate_noop, event_created_child,
    globals::GlobalList,
    protocol::{
        wl_data_device,
        wl_data_device_manager::{self, DndAction},
        wl_data_offer, wl_data_source, wl_seat, wl_surface,
    },
};
use wayland_protocols_wlr::data_control::v1::client::{
    zwlr_data_control_device_v1 as control_device, zwlr_data_control_manager_v1 as control_manager,
    zwlr_data_control_offer_v1 as control_offer, zwlr_data_control_source_v1 as control_source,
};

use crate::{
    app::App,
    desktop::{DropLocation, DroppedItems},
    drag::{self, DropOffer, OfferData, URI_LIST},
};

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

    fn from_drop(data: &[u8], action: DndAction) -> Result<Self, String> {
        let text = std::str::from_utf8(data).map_err(|error| error.to_string())?;
        let mut seen = HashSet::new();
        let mut paths = Vec::new();
        for uri in text.lines().map(str::trim) {
            if uri.is_empty() || uri.starts_with('#') {
                continue;
            }

            let (path, _) = (!uri.contains('\0'))
                .then(|| gtk::glib::filename_from_uri(uri).ok())
                .flatten()
                .filter(|(path, host)| {
                    path.is_absolute()
                        && host
                            .as_deref()
                            .is_none_or(|host| host.eq_ignore_ascii_case("localhost"))
                })
                .ok_or_else(|| "Only local files can be dropped on the desktop".to_owned())?;

            if seen.insert(path.clone()) {
                paths.push(path);
            }
        }

        if paths.is_empty() {
            return Err("The drop contains no files".into());
        }

        Ok(Self {
            cut: action == DndAction::Move,
            paths,
        })
    }
}

enum Source {
    DataControl(control_source::ZwlrDataControlSourceV1),
    Core(wl_data_source::WlDataSource),
}

enum Offer {
    DataControl(control_offer::ZwlrDataControlOfferV1),
    Core(wl_data_offer::WlDataOffer),
}

impl Offer {
    fn has(&self, mime: &str) -> bool {
        let types = match self {
            Self::DataControl(offer) => offer.data::<OfferData>(),
            Self::Core(offer) => offer.data::<OfferData>(),
        };

        types.is_some_and(|types| types.mimes.lock().unwrap().contains(mime))
    }

    fn read(&self, mime: &str) -> io::Result<ClipboardRead> {
        ClipboardRead::request(|fd| match self {
            Self::DataControl(offer) => offer.receive(mime.into(), fd),
            Self::Core(offer) => offer.receive(mime.into(), fd),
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
    fn request(receive: impl FnOnce(BorrowedFd<'_>)) -> io::Result<Self> {
        let (reader, writer) = UnixStream::pair()?;
        reader.set_nonblocking(true)?;
        receive(writer.as_fd());
        Ok(Self {
            reader,
            bytes: Vec::new(),
            done: false,
        })
    }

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
                        return Err(io::Error::other("File transfer data is too large"));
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
    deadline: Instant,
    source: PendingSource,
}

enum PendingSource {
    Clipboard {
        kde_cut: Option<ClipboardRead>,
        mime: &'static str,
        generation: u64,
    },
    Drop {
        offer: DropOffer,
        action: DndAction,
    },
}

#[derive(Clone, Copy)]
enum PasteOrigin {
    Clipboard(u64),
    Internal,
    Drop(DropLocation),
}

pub struct Paste {
    folder: PathBuf,
    selection: FileSelection,
    origin: PasteOrigin,
}

#[derive(Default)]
pub struct PasteResult {
    pub moved: Vec<PathBuf>,
    pub dropped: Option<DroppedItems>,
    pub remaining: Vec<PathBuf>,
    pub errors: Vec<String>,
    cut: bool,
    generation: Option<u64>,
}

pub struct Clipboard {
    queue: QueueHandle<App>,
    control_manager: Option<control_manager::ZwlrDataControlManagerV1>,
    core_manager: Option<wl_data_device_manager::WlDataDeviceManager>,
    seat: Option<wl_seat::WlSeat>,
    control_device: Option<control_device::ZwlrDataControlDeviceV1>,
    core_device: Option<wl_data_device::WlDataDevice>,
    source: Option<Source>,
    offer: Option<Offer>,
    owned: Option<FileSelection>,
    pending: Option<PendingPaste>,
    drag_offer: Option<DropOffer>,
    finishing_drop: Option<DropOffer>,
    cut_paths: HashSet<PathBuf>,
    generation: u64,
}

impl Clipboard {
    pub fn new(registry: &GlobalList, queue: &QueueHandle<App>) -> Self {
        Self {
            queue: queue.clone(),
            control_manager: registry.bind(queue, 1..=1, ()).ok(),
            core_manager: registry.bind(queue, 1..=3, ()).ok(),
            seat: None,
            control_device: None,
            core_device: None,
            source: None,
            offer: None,
            owned: None,
            pending: None,
            drag_offer: None,
            finishing_drop: None,
            cut_paths: HashSet::new(),
            generation: 0,
        }
    }

    pub fn set_seat(&mut self, seat: Option<&wl_seat::WlSeat>) -> bool {
        if self.seat.as_ref() == seat {
            return false;
        }

        self.offer = None;
        self.drag_offer = None;
        if let Some(device) = self.control_device.take() {
            device.destroy();
        }

        if let Some(device) = self.core_device.take()
            && device.version() >= 2
        {
            device.release();
        }

        self.control_device = self
            .control_manager
            .as_ref()
            .zip(seat)
            .map(|(manager, seat)| manager.get_data_device(seat, &self.queue, ()));
        self.core_device = self
            .core_manager
            .as_ref()
            .zip(seat)
            .map(|(manager, seat)| manager.get_data_device(seat, &self.queue, ()));
        self.seat = seat.cloned();
        true
    }

    pub fn accepts_drops(&self) -> bool {
        self.core_device.is_some()
    }

    pub fn start_file_drag(
        &self,
        paths: Vec<PathBuf>,
        origin: &wl_surface::WlSurface,
        icon: Option<&wl_surface::WlSurface>,
        serial: u32,
    ) -> Option<wl_data_source::WlDataSource> {
        drag::start(
            self.core_manager.as_ref()?,
            self.core_device.as_ref()?,
            &self.queue,
            paths,
            origin,
            icon,
            serial,
        )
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
        self.source = match (
            &self.control_manager,
            &self.control_device,
            &self.core_manager,
            &self.core_device,
        ) {
            (Some(manager), Some(device), _, _) => {
                let source = manager.create_data_source(&self.queue, data);
                for mime in FILE_TYPES {
                    source.offer(mime.into());
                }

                device.set_selection(Some(&source));
                Some(Source::DataControl(source))
            }
            (_, _, Some(manager), Some(device)) if serial != 0 => {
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
        if let Some(device) = &self.control_device {
            device.set_selection(None);
        } else if let Some(device) = &self.core_device
            && serial != 0
        {
            device.set_selection(None, serial);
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
                origin: PasteOrigin::Clipboard(self.generation),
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
            deadline: Instant::now() + Duration::from_secs(5),
            source: PendingSource::Clipboard {
                kde_cut,
                mime,
                generation: self.generation,
            },
        });
        Ok(None)
    }

    fn drag_enter(
        &mut self,
        offer: Option<wl_data_offer::WlDataOffer>,
        serial: u32,
        location: Option<DropLocation>,
    ) {
        self.drag_offer = offer.and_then(|offer| DropOffer::accept(offer, serial, location));
    }

    fn drag_location(&self) -> Option<DropLocation> {
        self.drag_offer.as_ref().map(|offer| offer.location)
    }

    pub fn take_local_drop(&mut self) -> Option<(DropLocation, DndAction)> {
        let offer = self.drag_offer.take()?;
        let drop = (offer.location, offer.action()?);
        self.finishing_drop = Some(offer);
        Some(drop)
    }

    pub fn drop_files(&mut self, folder: Option<PathBuf>) -> io::Result<()> {
        let (Some(offer), Some(folder)) = (self.drag_offer.take(), folder) else {
            return Ok(());
        };

        let Some(action) = offer.action() else {
            return Ok(());
        };

        let files = ClipboardRead::request(|fd| offer.receive(fd))?;
        self.pending = Some(PendingPaste {
            folder,
            files,
            deadline: Instant::now() + Duration::from_secs(5),
            source: PendingSource::Drop { offer, action },
        });
        Ok(())
    }

    pub fn is_receiving(&self) -> bool {
        self.pending.is_some()
    }

    pub fn is_dropping(&self) -> bool {
        self.finishing_drop.is_some()
            || self
                .pending
                .as_ref()
                .is_some_and(|pending| matches!(pending.source, PendingSource::Drop { .. }))
    }

    pub fn poll(&mut self) -> Option<(&'static str, Result<Paste, String>)> {
        let pending = self.pending.as_mut()?;
        let title = match &pending.source {
            PendingSource::Clipboard { .. } => "Paste",
            PendingSource::Drop { .. } => "Drop Files",
        };

        let ready = pending.files.poll().and_then(|files| {
            let flag = match &mut pending.source {
                PendingSource::Clipboard { kde_cut, .. } => {
                    kde_cut.as_mut().map_or(Ok(true), ClipboardRead::poll)?
                }
                PendingSource::Drop { .. } => true,
            };

            Ok(files && flag)
        });

        let error = match ready {
            Ok(false) if Instant::now() < pending.deadline => return None,
            Ok(false) => Some("Reading the file transfer timed out".into()),
            Err(error) => Some(error.to_string()),
            Ok(true) => None,
        };

        let pending = self.pending.take().unwrap();
        if let Some(error) = error {
            return Some((title, Err(error)));
        }

        let paste = match pending.source {
            PendingSource::Clipboard {
                kde_cut,
                mime,
                generation,
            } => {
                let kde_cut = kde_cut.is_some_and(|value| value.bytes.first() == Some(&b'1'));
                FileSelection::parse(&pending.files.bytes, mime, kde_cut).map(|selection| Paste {
                    selection,
                    folder: pending.folder,
                    origin: PasteOrigin::Clipboard(generation),
                })
            }
            PendingSource::Drop { offer, action } => {
                FileSelection::from_drop(&pending.files.bytes, action).map(|selection| {
                    let location = offer.location;
                    self.finishing_drop = Some(offer);
                    Paste {
                        selection,
                        folder: pending.folder,
                        origin: PasteOrigin::Drop(location),
                    }
                })
            }
        };

        Some((title, paste))
    }

    pub fn finish_drop(&mut self, success: bool) {
        if let Some(offer) = self.finishing_drop.take()
            && success
        {
            offer.finish();
        }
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
    pub fn into_folder(paths: Vec<PathBuf>, folder: PathBuf, action: DndAction) -> Self {
        Self {
            folder,
            selection: FileSelection {
                cut: action == DndAction::Move,
                paths,
            },
            origin: PasteOrigin::Internal,
        }
    }

    pub fn run(self) -> PasteResult {
        let mut result = PasteResult {
            moved: Vec::new(),
            dropped: match self.origin {
                PasteOrigin::Drop(location) => Some(DroppedItems {
                    location,
                    paths: Vec::new(),
                }),
                _ => None,
            },
            remaining: Vec::new(),
            errors: Vec::new(),
            cut: self.selection.cut,
            generation: match self.origin {
                PasteOrigin::Clipboard(generation) => Some(generation),
                _ => None,
            },
        };

        let mode = match (self.selection.cut, self.origin) {
            (false, _) => TransferMode::Copy,
            (true, PasteOrigin::Drop(_)) => TransferMode::DropMove,
            (true, _) => TransferMode::Move,
        };

        for path in self.selection.paths {
            match transfer(&path, &self.folder, mode) {
                Ok(destination) => {
                    if self.selection.cut {
                        result.moved.push(path);
                    }

                    if let Some(drop) = &mut result.dropped {
                        drop.paths.push(destination);
                    }
                }
                Err(error) => {
                    result.errors.push(format!("{}: {error}", path.display()));
                    result.remaining.push(path);
                }
            }
        }

        result
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TransferMode {
    Copy,
    Move,
    DropMove,
}

fn transfer(
    source: &Path,
    folder: &Path,
    mode: TransferMode,
) -> Result<PathBuf, Box<dyn std::error::Error>> {
    let filename = source
        .file_name()
        .ok_or_else(|| io::Error::other("Missing filename"))?;

    let resolved_folder = folder.canonicalize()?;
    let metadata = source.symlink_metadata()?;
    if metadata.is_dir() && resolved_folder.starts_with(source.canonicalize()?) {
        return Err(io::Error::other("A folder cannot be pasted into itself").into());
    }

    let original_folder = source
        .parent()
        .ok_or_else(|| io::Error::other("Missing source folder"))?
        .canonicalize()?;

    if mode != TransferMode::Copy {
        if resolved_folder != original_folder {
            move_file(source, &resolved_folder.join(filename))?;
        } else if mode == TransferMode::DropMove {
            return Err(io::Error::other("The file is already in the drop destination").into());
        }

        return Ok(folder.join(filename));
    }

    // Stage the copy beside its destination before publishing it, so a failed copy leaves no partial item.
    let staging = tempfile::tempdir_in(&resolved_folder)?;
    let staged = staging.path().join("item");
    copy_item(source, &staged)?;
    let mut destination_name = filename.to_os_string();
    for number in 1..1000 {
        match move_file(&staged, &resolved_folder.join(&destination_name)) {
            Ok(()) => return Ok(folder.join(destination_name)),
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

                destination_name = name;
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
        control_device::EVT_DATA_OFFER_OPCODE => (control_offer::ZwlrDataControlOfferV1, OfferData::default())
    ]);

    fn event(
        state: &mut Self,
        device: &control_device::ZwlrDataControlDeviceV1,
        event: control_device::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            control_device::Event::Selection { id } => {
                let offer = id.map(Offer::DataControl);
                if state.clipboard.control_device.as_ref() == Some(device) {
                    state.clipboard.selection(offer);
                    state.dirty = true;
                }
            }
            control_device::Event::Finished
                if state.clipboard.control_device.as_ref() == Some(device) =>
            {
                device.destroy();
                state.clipboard.control_device = None;
                state.clipboard.offer = None;
                state.dirty = true;
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_data_device::WlDataDevice, ()> for App {
    event_created_child!(App, wl_data_device::WlDataDevice, [
        wl_data_device::EVT_DATA_OFFER_OPCODE => (wl_data_offer::WlDataOffer, OfferData::default())
    ]);

    fn event(
        state: &mut Self,
        device: &wl_data_device::WlDataDevice,
        event: wl_data_device::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let current = state.clipboard.core_device.as_ref() == Some(device);
        match event {
            wl_data_device::Event::Selection { id } => {
                let offer = id.map(Offer::Core);
                if current && state.clipboard.control_device.is_none() {
                    state.clipboard.selection(offer);
                    state.dirty = true;
                }
            }
            wl_data_device::Event::Enter {
                id,
                surface,
                serial,
                x,
                y,
            } if current => {
                let location = state.file_drop_screen(&surface).map(|screen| DropLocation {
                    screen,
                    local: [x.floor() as i32, y.floor() as i32],
                });

                state.clipboard.drag_enter(id, serial, location);
                state.update_file_drag_target(state.clipboard.drag_location());
            }
            wl_data_device::Event::Enter {
                id: Some(offer), ..
            } => offer.destroy(),
            wl_data_device::Event::Motion { x, y, .. } if current => {
                if let Some(offer) = &mut state.clipboard.drag_offer {
                    offer.location.local = [x.floor() as i32, y.floor() as i32];
                }

                state.update_file_drag_target(state.clipboard.drag_location());
            }
            wl_data_device::Event::Leave if current => {
                state.clipboard.drag_offer = None;
                state.update_file_drag_target(None);
            }
            wl_data_device::Event::Drop if current => {
                if !state.receive_local_file_drop() {
                    state.receive_file_drop();
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<control_offer::ZwlrDataControlOfferV1, OfferData> for App {
    fn event(
        _: &mut Self,
        _: &control_offer::ZwlrDataControlOfferV1,
        event: control_offer::Event,
        types: &OfferData,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let control_offer::Event::Offer { mime_type } = event {
            types.mimes.lock().unwrap().insert(mime_type);
        }
    }
}

impl Dispatch<wl_data_offer::WlDataOffer, OfferData> for App {
    fn event(
        _: &mut Self,
        _: &wl_data_offer::WlDataOffer,
        event: wl_data_offer::Event,
        types: &OfferData,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_data_offer::Event::Offer { mime_type } => {
                types.mimes.lock().unwrap().insert(mime_type);
            }
            wl_data_offer::Event::Action { dnd_action } => {
                *types.action.lock().unwrap() = dnd_action.into_result().ok();
            }
            _ => {}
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
                state.finish_file_drag(source);
                if matches!(&state.clipboard.source, Some(Source::Core(current)) if current == source)
                {
                    state.clipboard.source = None;
                    state.clipboard.selection_lost();
                    state.dirty = true;
                }

                source.destroy();
            }
            wl_data_source::Event::DndFinished => {
                state.finish_file_drag(source);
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
    fn drop_requires_local_file_uris_and_uses_the_negotiated_action() {
        let uris = b"# Files\r\nfile:///tmp/Example%20file.txt\r\nfile://localhost/tmp/Example%20file.txt\r\n";
        let moved = FileSelection::from_drop(uris, DndAction::Move).unwrap();
        assert!(moved.cut);
        assert_eq!(moved.paths, [PathBuf::from("/tmp/Example file.txt")]);
        let copied = FileSelection::from_drop(uris, DndAction::Copy).unwrap();
        assert!(!copied.cut);

        for invalid in [
            b"file:///tmp/ok\r\nsmb://server/share/file\r\n".as_slice(),
            b"file://server/share/file\r\n",
            b"file:///tmp/unfinished\0name\r\n",
        ] {
            assert!(FileSelection::from_drop(invalid, DndAction::Move).is_err());
        }
    }

    #[test]
    fn dropping_a_move_into_the_source_directory_does_not_confirm_it() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("item.txt");
        fs::write(&source, "contents").unwrap();
        let result = Paste {
            folder: directory.path().to_path_buf(),
            selection: FileSelection {
                cut: true,
                paths: vec![source.clone()],
            },
            origin: PasteOrigin::Drop(DropLocation {
                screen: 0,
                local: [30, 40],
            }),
        }
        .run();

        assert!(result.moved.is_empty());
        assert_eq!(result.remaining, std::slice::from_ref(&source));
        assert_eq!(result.errors.len(), 1);
        assert_eq!(fs::read_to_string(source).unwrap(), "contents");
    }

    #[test]
    fn copying_a_folder_beside_itself_keeps_both_and_preserves_links() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("Folder");
        fs::create_dir(&source).unwrap();
        fs::write(source.join("contents"), "example").unwrap();
        symlink("contents", source.join("link")).unwrap();
        transfer(&source, root.path(), TransferMode::Copy).unwrap();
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

        assert!(transfer(&source, &source, TransferMode::Copy).is_err());
    }

    #[test]
    fn drop_reports_the_actual_filename_after_a_copy_collision() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("item.txt");
        fs::write(&source, "contents").unwrap();
        let result = Paste {
            folder: directory.path().to_path_buf(),
            selection: FileSelection {
                cut: false,
                paths: vec![source],
            },
            origin: PasteOrigin::Drop(DropLocation {
                screen: 7,
                local: [300, 400],
            }),
        }
        .run();

        assert!(result.errors.is_empty());
        let dropped = result.dropped.unwrap();
        assert_eq!(dropped.location.screen, 7);
        assert_eq!(dropped.location.local, [300, 400]);
        assert_eq!(dropped.paths, [directory.path().join("item (copy).txt")]);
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
        assert!(transfer(&source, &folder, TransferMode::Move).is_err());
        assert_eq!(fs::read_to_string(&source).unwrap(), "source");
        assert_eq!(fs::read_to_string(&target).unwrap(), "target");
    }
}
