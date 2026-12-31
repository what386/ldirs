use std::{
    collections::HashSet,
    ffi::{CString, OsString},
    fs,
    io::{self, Read},
    os::{
        fd::AsRawFd,
        unix::{
            ffi::OsStrExt,
            fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
        },
    },
    path::{Path, PathBuf},
    sync::{Arc, Mutex, mpsc},
    time::{Duration, Instant},
};

use gtk::{gio, glib, pango, prelude::*};
use wayland_client::protocol::wl_data_device_manager::DndAction;

use crate::{
    clipboard::FileSelection,
    desktop::{DropLocation, DroppedItems},
    drives::contains_mount,
};

#[derive(Clone, Copy)]
pub enum PasteOrigin {
    Clipboard(u64),
    Internal,
    Drop(DropLocation),
}

pub struct Paste {
    pub folder: PathBuf,
    pub selection: FileSelection,
    pub origin: PasteOrigin,
}

#[derive(Default)]
pub struct PasteResult {
    pub moved: Vec<PathBuf>,
    pub dropped: Option<DroppedItems>,
    pub remaining: Vec<PathBuf>,
    pub errors: Vec<String>,
    pub cut: bool,
    pub generation: Option<u64>,
    pub cancelled: bool,
    pub skipped: usize,
}

#[derive(Clone, Default)]
struct Progress {
    name: String,
    index: usize,
    total: usize,
    bytes: Option<(i64, i64)>,
}

#[derive(Clone, Copy)]
enum CollisionChoice {
    KeepBoth,
    Skip,
    Replace,
}

struct Conflict {
    target: PathBuf,
    replace: bool,
    reply: mpsc::Sender<CollisionChoice>,
}

pub struct TransferContext {
    progress: Arc<Mutex<Progress>>,
    cancellable: gio::Cancellable,
    conflicts: mpsc::Sender<Conflict>,
}

impl TransferContext {
    fn item(&self, path: &Path, index: usize, total: usize) {
        *self.progress.lock().unwrap() = Progress {
            name: path
                .file_name()
                .unwrap_or(path.as_os_str())
                .to_string_lossy()
                .into_owned(),
            index,
            total,
            bytes: None,
        };
    }

    fn bytes(&self, done: i64, total: i64) {
        self.progress.lock().unwrap().bytes = (total > 0).then_some((done, total));
    }

    fn conflict(
        &self,
        target: PathBuf,
        replace: bool,
    ) -> Result<CollisionChoice, Box<dyn std::error::Error>> {
        let (reply, choice) = mpsc::channel();
        self.conflicts
            .send(Conflict {
                target,
                replace,
                reply,
            })
            .map_err(|_| io::Error::other("The file transfer window closed"))?;
        loop {
            self.check_cancelled()?;
            match choice.recv_timeout(Duration::from_millis(100)) {
                Ok(choice) => {
                    self.check_cancelled()?;
                    return Ok(choice);
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(CollisionChoice::Skip),
            }
        }
    }

    fn check_cancelled(&self) -> Result<(), glib::Error> {
        self.cancellable.set_error_if_cancelled()
    }
}

struct TransferDialog {
    dialog: gtk::Dialog,
    filename: gtk::Label,
    bar: gtk::ProgressBar,
}

impl TransferDialog {
    fn new(title: &str, cancellable: &gio::Cancellable) -> Self {
        let dialog = gtk::Dialog::with_buttons(
            title.into(),
            gtk::Window::NONE,
            gtk::DialogFlags::empty(),
            &[("Cancel", gtk::ResponseType::Cancel)],
        );

        dialog.set_default_size(360, -1);
        dialog.set_type_hint(gtk::gdk::WindowTypeHint::Dialog);
        dialog.set_resizable(false);
        dialog.set_accept_focus(false);
        dialog.set_focus_on_map(false);
        if let Some(cancel) = dialog.widget_for_response(gtk::ResponseType::Cancel) {
            cancel.set_can_focus(false);
            cancel.set_can_default(false);
        }

        let area = dialog.content_area();
        area.set_border_width(16);
        area.set_spacing(8);
        let filename = gtk::Label::new(None);
        filename.set_xalign(0.0);
        filename.set_single_line_mode(true);
        filename.set_ellipsize(pango::EllipsizeMode::Middle);
        filename.set_max_width_chars(36);
        let bar = gtk::ProgressBar::new();
        bar.set_show_text(true);
        area.add(&filename);
        area.add(&bar);
        let cancel = cancellable.clone();
        dialog.connect_response(move |_, _| cancel.cancel());
        let cancel = cancellable.clone();
        dialog.connect_delete_event(move |_, _| {
            cancel.cancel();
            glib::Propagation::Stop
        });
        dialog.show_all();
        Self {
            dialog,
            filename,
            bar,
        }
    }

    fn update(&self, progress: &Progress, cancelled: bool) {
        self.dialog
            .set_response_sensitive(gtk::ResponseType::Cancel, !cancelled);
        self.filename.set_text(if cancelled {
            "Cancelling…"
        } else {
            &progress.name
        });
        if let Some((done, total)) = progress.bytes {
            self.bar
                .set_fraction((done as f64 / total as f64).clamp(0.0, 1.0));
        } else {
            self.bar.pulse();
        }

        self.bar
            .set_text(Some(&format!("{} / {}", progress.index, progress.total)));
    }

    fn ask(&self, conflict: Conflict, cancellable: &gio::Cancellable) -> gtk::MessageDialog {
        let dialog = gtk::MessageDialog::new(
            Some(&self.dialog),
            gtk::DialogFlags::MODAL | gtk::DialogFlags::DESTROY_WITH_PARENT,
            gtk::MessageType::Question,
            gtk::ButtonsType::None,
            "An item with this name already exists.",
        );

        dialog.set_secondary_text(Some(&conflict.target.to_string_lossy()));
        dialog.add_button("Cancel Transfer", gtk::ResponseType::Cancel);
        dialog.add_button("Skip", gtk::ResponseType::Reject);
        if conflict.replace {
            dialog.add_button("Replace", gtk::ResponseType::Accept);
        }

        let keep_both = dialog.add_button("Keep Both", gtk::ResponseType::Apply);
        dialog.set_default_response(gtk::ResponseType::Apply);
        let reply = std::cell::Cell::new(Some(conflict.reply));
        let cancellable = cancellable.clone();
        dialog.connect_response(move |dialog, response| {
            if response == gtk::ResponseType::Cancel {
                cancellable.cancel();
            }

            let choice = match response {
                gtk::ResponseType::Accept if conflict.replace => CollisionChoice::Replace,
                gtk::ResponseType::Apply => CollisionChoice::KeepBoth,
                _ => CollisionChoice::Skip,
            };

            if let Some(reply) = reply.take() {
                let _ = reply.send(choice);
            }

            dialog.hide();
        });
        dialog.show_all();
        keep_both.grab_focus();
        dialog.present();
        dialog
    }
}

pub struct FileOperation {
    pub title: &'static str,
    result: mpsc::Receiver<PasteResult>,
    progress: Arc<Mutex<Progress>>,
    conflicts: mpsc::Receiver<Conflict>,
    cancellable: gio::Cancellable,
    started: Instant,
    last_update: Instant,
    dialog: Option<TransferDialog>,
    question: Option<gtk::MessageDialog>,
}

impl FileOperation {
    pub fn start(
        title: &'static str,
        run: impl FnOnce(&TransferContext) -> PasteResult + Send + 'static,
    ) -> Self {
        let (sender, result) = mpsc::channel();
        let (conflict_sender, conflicts) = mpsc::channel();
        let progress = Arc::new(Mutex::new(Progress::default()));
        let cancellable = gio::Cancellable::new();
        let control = TransferContext {
            progress: progress.clone(),
            cancellable: cancellable.clone(),
            conflicts: conflict_sender,
        };

        std::thread::spawn(move || {
            let _ = sender.send(run(&control));
        });
        let started = Instant::now();
        Self {
            title,
            result,
            progress,
            conflicts,
            cancellable,
            started,
            last_update: started,
            dialog: None,
            question: None,
        }
    }

    pub fn poll(&mut self) -> Result<PasteResult, mpsc::TryRecvError> {
        let result = self.result.try_recv();
        if !matches!(result, Err(mpsc::TryRecvError::Empty)) {
            return result;
        }

        let conflict = self.conflicts.try_recv().ok();
        if conflict.is_some() || self.started.elapsed() >= Duration::from_millis(350) {
            let dialog = self
                .dialog
                .get_or_insert_with(|| TransferDialog::new(self.title, &self.cancellable));

            if let Some(conflict) = conflict {
                if let Some(question) = self.question.take() {
                    // The question is owned by this operation and is discarded on the GTK thread.
                    unsafe { question.destroy() };
                }

                self.question = Some(dialog.ask(conflict, &self.cancellable));
            }

            if self.last_update.elapsed() >= Duration::from_millis(80) {
                self.last_update = Instant::now();
                let progress = self.progress.lock().unwrap().clone();
                dialog.update(&progress, self.cancellable.is_cancelled());
            }
        }

        result
    }
}

impl Drop for FileOperation {
    fn drop(&mut self) {
        self.cancellable.cancel();
        if let Some(question) = self.question.take() {
            // GTK top-level windows must be destroyed explicitly. These are no longer used.
            unsafe { question.destroy() };
        }

        if let Some(dialog) = self.dialog.take() {
            unsafe { dialog.dialog.destroy() };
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

    pub fn run(self, control: &TransferContext) -> PasteResult {
        let mut result = PasteResult {
            dropped: match self.origin {
                PasteOrigin::Drop(location) => Some(DroppedItems {
                    location,
                    paths: Vec::new(),
                }),
                _ => None,
            },
            cut: self.selection.cut,
            generation: match self.origin {
                PasteOrigin::Clipboard(generation) => Some(generation),
                _ => None,
            },
            ..PasteResult::default()
        };

        let mode = match (self.selection.cut, self.origin) {
            (false, _) => TransferMode::Copy,
            (true, PasteOrigin::Drop(_)) => TransferMode::DropMove,
            (true, _) => TransferMode::Move,
        };

        let total = self.selection.paths.len();
        let mut paths = self.selection.paths.into_iter().enumerate();
        while let Some((index, path)) = paths.next() {
            control.item(&path, index + 1, total);
            match transfer(&path, &self.folder, mode, control) {
                Ok(Some(destination)) => {
                    if self.selection.cut {
                        result.moved.push(path);
                    }

                    if let Some(drop) = &mut result.dropped {
                        drop.paths.push(destination);
                    }
                }
                Ok(None) => {
                    result.skipped += 1;
                    result.remaining.push(path);
                }
                Err(_) if control.cancellable.is_cancelled() => {
                    result.cancelled = true;
                    result.remaining.push(path);
                    result.remaining.extend(paths.map(|(_, path)| path));
                    break;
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
    control: &TransferContext,
) -> Result<Option<PathBuf>, Box<dyn std::error::Error>> {
    control.check_cancelled()?;
    let filename = source
        .file_name()
        .ok_or_else(|| io::Error::other("Missing filename"))?;

    let resolved_folder = folder.canonicalize()?;
    let metadata = source.symlink_metadata()?;
    if metadata.is_dir() && resolved_folder.starts_with(source.canonicalize()?) {
        return Err(io::Error::other("A folder cannot be pasted into itself").into());
    }

    let original = source
        .parent()
        .ok_or_else(|| io::Error::other("Missing source folder"))?;

    let same_folder = resolved_folder == original.canonicalize()?;
    if same_folder && mode != TransferMode::Copy {
        return if mode == TransferMode::Move {
            Ok(Some(folder.join(filename)))
        } else {
            Err(io::Error::other("The file is already in the drop destination").into())
        };
    }

    let target = resolved_folder.join(filename);
    let existing = target.symlink_metadata().ok();
    let replace = if let Some(entry) = &existing
        && !same_folder
    {
        let can_replace = metadata.is_file()
            && entry.is_file()
            && (mode == TransferMode::Copy || entry.dev() == metadata.dev())
            && (entry.dev(), entry.ino()) != (metadata.dev(), metadata.ino());

        match control.conflict(target.clone(), can_replace)? {
            CollisionChoice::Skip => return Ok(None),
            CollisionChoice::KeepBoth => None,
            CollisionChoice::Replace if can_replace => Some(entry),
            CollisionChoice::Replace => {
                return Err(io::Error::other("Replacing this item is unavailable").into());
            }
        }
    } else {
        None
    };

    let mut staging = if mode == TransferMode::Copy {
        Some(stage_copy(source, &resolved_folder, control, false)?)
    } else {
        None
    };

    if let Some(original) = replace {
        control.check_cancelled()?;
        if let Some(staged) = &staging {
            replace_file(&staged.item, &target, original)?;
        } else {
            replace_file(source, &target, original)?;
        }

        return Ok(Some(folder.join(filename)));
    }

    let start = usize::from(existing.is_some());
    for number in start..1000 {
        control.check_cancelled()?;
        let name = if number == 0 {
            filename.to_os_string()
        } else {
            copy_name(Path::new(filename), number, metadata.is_dir())
        };

        let target = resolved_folder.join(&name);
        if let Some(staged) = &staging {
            staged.check_sources(control)?;
        }

        let item = staging
            .as_ref()
            .map_or(source, |staged| staged.item.as_path());

        let mut published = rename_without_replacing(item, &target);
        if published
            .as_ref()
            .is_err_and(|error| error.kind() == io::ErrorKind::CrossesDevices)
            && staging.is_none()
        {
            check_unchanged(source, &metadata)?;
            let staged = stage_copy(source, &resolved_folder, control, true)?;
            staged.check_sources(control)?;
            published = rename_without_replacing(&staged.item, &target);
            staging = Some(staged);
        }

        match published {
            Ok(()) => {
                if let Some(staged) = staging {
                    staged.remove_sources()?;
                }

                return Ok(Some(folder.join(name)));
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                if number == 0 && matches!(control.conflict(target, false)?, CollisionChoice::Skip)
                {
                    return Ok(None);
                }
            }
            Err(error) => return Err(error.into()),
        }
    }

    Err(io::Error::other("Could not find a free filename").into())
}

struct StagedCopy {
    _directory: tempfile::TempDir,
    item: PathBuf,
    sources: Vec<(PathBuf, fs::Metadata)>,
}

impl StagedCopy {
    fn check_sources(&self, control: &TransferContext) -> Result<(), Box<dyn std::error::Error>> {
        for (path, original) in &self.sources {
            control.check_cancelled()?;
            check_unchanged(path, original)?;
        }

        control.check_cancelled()?;
        Ok(())
    }

    fn remove_sources(self) -> io::Result<()> {
        // The complete copy is now visible. Remove only entries included in it.
        let mut unlinked = HashSet::new();
        for (path, original) in &self.sources {
            let current = path.symlink_metadata()?;
            if !same_entry(original, &current)
                || (!original.is_dir()
                    && (current.len(), current.modified()?)
                        != (original.len(), original.modified()?))
            {
                return Err(io::Error::other(
                    "The item changed before it could be removed",
                ));
            }

            if original.is_dir() {
                fs::remove_dir(path)?;
            } else {
                // Unlinking one name updates ctime for other hard links to the same file.
                if unlinked.insert((original.dev(), original.ino())) {
                    check_unchanged(path, original)?;
                }

                fs::remove_file(path)?;
            }
        }

        Ok(())
    }
}

impl Drop for StagedCopy {
    fn drop(&mut self) {
        fn allow_cleanup(path: &Path) {
            if let Ok(metadata) = path.symlink_metadata()
                && metadata.is_dir()
            {
                let _ =
                    fs::set_permissions(path, fs::Permissions::from_mode(metadata.mode() | 0o700));

                if let Ok(entries) = fs::read_dir(path) {
                    for entry in entries.flatten() {
                        allow_cleanup(&entry.path());
                    }
                }
            }
        }
        // Directory attributes are applied to the staged tree before it is published.
        allow_cleanup(&self.item);
    }
}

fn stage_copy(
    source: &Path,
    folder: &Path,
    control: &TransferContext,
    moving: bool,
) -> Result<StagedCopy, Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir_in(folder)?;
    let mut staging = StagedCopy {
        item: directory.path().join("item"),
        _directory: directory,
        sources: Vec::new(),
    };

    let mut flags = gio::FileCopyFlags::NOFOLLOW_SYMLINKS;
    let device = if moving {
        let metadata = source.symlink_metadata()?;
        if metadata.is_dir() && contains_mount(&source.canonicalize()?)? {
            return Err(
                io::Error::other("A folder containing a mount point cannot be moved").into(),
            );
        }

        flags |= gio::FileCopyFlags::ALL_METADATA;
        Some(metadata.dev())
    } else {
        None
    };

    copy_item(
        source,
        &staging.item,
        control,
        flags,
        device,
        &mut staging.sources,
    )?;
    Ok(staging)
}

fn rename_without_replacing(source: &Path, target: &Path) -> io::Result<()> {
    let source = CString::new(source.as_os_str().as_bytes())?;
    let target = CString::new(target.as_os_str().as_bytes())?;
    // Both names are null-terminated and stay live for the syscall.
    let result = unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            source.as_ptr(),
            libc::AT_FDCWD,
            target.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };

    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

fn replace_file(source: &Path, target: &Path, original: &fs::Metadata) -> io::Result<()> {
    let current = target.symlink_metadata()?;
    if !current.is_file()
        || (
            current.dev(),
            current.ino(),
            current.len(),
            current.modified()?,
        ) != (
            original.dev(),
            original.ino(),
            original.len(),
            original.modified()?,
        )
    {
        return Err(io::Error::other(
            "The destination changed during the transfer",
        ));
    }

    fs::rename(source, target)
}

fn copy_name(filename: &Path, number: usize, directory: bool) -> OsString {
    let (stem, extension) = if directory {
        (filename.as_os_str(), None)
    } else {
        (
            filename.file_stem().unwrap_or(filename.as_os_str()),
            filename.extension(),
        )
    };

    let mut name = stem.to_os_string();

    if number == 1 {
        name.push(" (copy)");
    } else {
        name.push(format!(" (copy {number})"));
    }

    if let Some(extension) = extension {
        name.push(".");
        name.push(extension);
    }

    name
}

fn copy_item(
    source: &Path,
    target: &Path,
    control: &TransferContext,
    flags: gio::FileCopyFlags,
    device: Option<u64>,
    sources: &mut Vec<(PathBuf, fs::Metadata)>,
) -> Result<(), Box<dyn std::error::Error>> {
    control.check_cancelled()?;
    let metadata = source.symlink_metadata()?;
    let kind = metadata.file_type();
    if device.is_some_and(|device| device != metadata.dev()) {
        return Err(io::Error::other(
            "A folder containing another mounted filesystem cannot be moved",
        )
        .into());
    }

    if kind.is_dir() {
        fs::create_dir(target)?;
        for child in fs::read_dir(source)? {
            let child = child?;
            copy_item(
                &child.path(),
                &target.join(child.file_name()),
                control,
                flags,
                device,
                sources,
            )?;
        }

        if device.is_some() {
            copy_attributes(source, target, flags, control)?;
        }
    } else if kind.is_file() {
        let mut input = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(source)?;

        if !same_entry(&metadata, &input.metadata()?) {
            return Err(io::Error::other("The source changed during the transfer").into());
        }

        let mut output = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(target)?;

        let total = metadata.len() as i64;
        copy_contents(&mut input, &mut output, &control.cancellable, |done| {
            control.bytes(done, total);
        })?;
        check_unchanged(source, &metadata)?;
        copy_attributes(source, target, flags, control)?;
    } else if kind.is_symlink() {
        gio::File::for_path(source).copy(
            &gio::File::for_path(target),
            flags,
            Some(&control.cancellable),
            None,
        )?;
    } else {
        return Err(io::Error::other("Unsupported file type").into());
    }

    if device.is_some() {
        check_unchanged(source, &metadata)?;
        sources.push((source.to_owned(), metadata));
    }

    Ok(())
}

fn copy_attributes(
    source: &Path,
    target: &Path,
    flags: gio::FileCopyFlags,
    control: &TransferContext,
) -> Result<(), glib::Error> {
    let source = gio::File::for_path(source);
    let target = gio::File::for_path(target);
    let cancellable = Some(&control.cancellable);
    let mut copy_flags = gio::FileAttributeInfoFlags::COPY_WITH_FILE;
    if flags.contains(gio::FileCopyFlags::ALL_METADATA) {
        copy_flags |= gio::FileAttributeInfoFlags::COPY_WHEN_MOVED;
    }

    let settable = target.query_settable_attributes(cancellable)?;
    let namespaces = target.query_writable_namespaces(cancellable)?;
    let attributes = settable
        .attributes()
        .into_iter()
        .filter(|info| info.flags().intersects(copy_flags) && info.name() != "standard::size")
        .map(|info| info.name().to_owned())
        .chain(
            namespaces
                .attributes()
                .into_iter()
                .filter(|info| info.flags().intersects(copy_flags))
                .map(|info| format!("{}::*", info.name())),
        )
        .collect::<Vec<_>>()
        .join(",");

    let info = source.query_info(
        &attributes,
        gio::FileQueryInfoFlags::NOFOLLOW_SYMLINKS,
        cancellable,
    )?;

    target.set_attributes_from_info(
        &info,
        gio::FileQueryInfoFlags::NOFOLLOW_SYMLINKS,
        cancellable,
    )
}

fn copy_contents(
    input: &mut fs::File,
    output: &mut fs::File,
    cancellable: &gio::Cancellable,
    mut progress: impl FnMut(i64),
) -> Result<(), Box<dyn std::error::Error>> {
    let mut done = 0;
    progress(done);
    loop {
        cancellable.set_error_if_cancelled()?;
        // Bound each copy while allowing the kernel to use a fast copy on supported filesystems.
        let copied = io::copy(&mut (&mut *input).take(1024 * 1024), output)?;
        if copied == 0 {
            return Ok(());
        }

        done += copied as i64;
        progress(done);
    }
}

pub struct DeleteTarget {
    path: PathBuf,
    original: fs::File,
}

impl DeleteTarget {
    pub fn capture(path: PathBuf) -> io::Result<Self> {
        // Hold the selected inode open so its identity stays unique while queued.
        let original = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_PATH | libc::O_NOFOLLOW)
            .open(&path)
            .map_err(|error| io::Error::other(format!("{}: {error}", path.display())))?;

        Ok(Self { path, original })
    }
}

fn same_entry(first: &fs::Metadata, second: &fs::Metadata) -> bool {
    (first.dev(), first.ino()) == (second.dev(), second.ino())
}

fn check_unchanged(path: &Path, original: &fs::Metadata) -> io::Result<()> {
    let current = path.symlink_metadata()?;
    if !same_entry(original, &current)
        || (current.ctime(), current.ctime_nsec()) != (original.ctime(), original.ctime_nsec())
    {
        return Err(io::Error::other(
            "The item changed before it could be removed",
        ));
    }

    Ok(())
}

fn delete_item(
    path: &Path,
    original: &fs::Metadata,
    control: &TransferContext,
) -> Result<(), Box<dyn std::error::Error>> {
    control.check_cancelled()?;
    if !same_entry(original, &path.symlink_metadata()?) {
        return Err(io::Error::other("The item changed before it could be removed").into());
    }

    if original.is_dir() {
        let directory = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(path)?;

        if !same_entry(original, &directory.metadata()?) {
            return Err(
                io::Error::other("The directory changed before it could be removed").into(),
            );
        }

        // Anchor child lookups to the open directory, even if its name is replaced.
        let children = PathBuf::from(format!("/proc/self/fd/{}", directory.as_raw_fd()));
        for child in fs::read_dir(children)? {
            control.check_cancelled()?;
            let child = child?.path();
            delete_item(&child, &child.symlink_metadata()?, control)?;
        }

        control.check_cancelled()?;
        if !same_entry(original, &path.symlink_metadata()?) {
            return Err(
                io::Error::other("The directory changed before it could be removed").into(),
            );
        }

        fs::remove_dir(path)?;
    } else {
        fs::remove_file(path)?;
    }

    Ok(())
}

pub fn delete_paths(targets: Vec<DeleteTarget>, control: &TransferContext) -> PasteResult {
    remove_paths(
        targets
            .into_iter()
            .map(|target| (target.path, Some(target.original))),
        control,
    )
}

pub fn trash_paths(paths: Vec<PathBuf>, control: &TransferContext) -> PasteResult {
    remove_paths(paths.into_iter().map(|path| (path, None)), control)
}

fn remove_paths(
    paths: impl ExactSizeIterator<Item = (PathBuf, Option<fs::File>)>,
    control: &TransferContext,
) -> PasteResult {
    let mut result = PasteResult::default();
    let total = paths.len();
    for (index, (path, original)) in paths.enumerate() {
        if control.cancellable.is_cancelled() {
            result.cancelled = true;
            break;
        }

        control.item(&path, index + 1, total);
        let removal = if let Some(original) = original {
            original
                .metadata()
                .map_err(|error| error.to_string())
                .and_then(|metadata| {
                    delete_item(&path, &metadata, control).map_err(|error| error.to_string())
                })
        } else {
            gio::File::for_path(&path)
                .trash(Some(&control.cancellable))
                .map_err(|error| error.to_string())
        };

        match removal {
            Ok(()) => result.moved.push(path),
            Err(_) if control.cancellable.is_cancelled() => {
                result.cancelled = true;
                break;
            }
            Err(error) => result.errors.push(format!("{}: {error}", path.display())),
        }
    }

    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn other_filesystem(path: &Path) -> Option<tempfile::TempDir> {
        let device = path.metadata().unwrap().dev();
        ["/dev/shm", "."].into_iter().find_map(|path| {
            let path = Path::new(path);
            (path.metadata().is_ok_and(|meta| meta.dev() != device))
                .then(|| tempfile::tempdir_in(path).ok())
                .flatten()
        })
    }

    fn context(choice: CollisionChoice) -> TransferContext {
        let (sender, receiver) = mpsc::channel::<Conflict>();
        std::thread::spawn(move || {
            for conflict in receiver {
                conflict.reply.send(choice).unwrap();
            }
        });
        TransferContext {
            progress: Arc::default(),
            cancellable: gio::Cancellable::new(),
            conflicts: sender,
        }
    }

    #[test]
    fn a_queued_delete_leaves_a_replacement_alone() {
        let root = tempfile::tempdir().unwrap();
        let folder = root.path().join("destination");
        fs::create_dir(&folder).unwrap();
        let target = folder.join("file");
        let source = root.path().join("file");
        fs::write(&target, "original").unwrap();
        fs::write(&source, "replacement").unwrap();
        let confirmed = DeleteTarget::capture(target.clone()).unwrap();

        let control = context(CollisionChoice::Replace);
        transfer(&source, &folder, TransferMode::Copy, &control).unwrap();
        let result = delete_paths(vec![confirmed], &control);

        assert!(result.moved.is_empty());
        assert_eq!(result.errors.len(), 1);
        assert_eq!(fs::read_to_string(target).unwrap(), "replacement");
    }

    #[test]
    fn permanent_delete_walks_folders_without_following_symlinks() {
        let root = tempfile::tempdir().unwrap();
        let folder = root.path().join("folder");
        fs::create_dir_all(folder.join("child")).unwrap();
        fs::write(folder.join("child/file"), "delete").unwrap();
        let outside = root.path().join("outside");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("file"), "keep").unwrap();
        symlink(&outside, folder.join("link")).unwrap();

        let result = delete_paths(
            vec![DeleteTarget::capture(folder.clone()).unwrap()],
            &context(CollisionChoice::Skip),
        );

        assert!(result.errors.is_empty());
        assert!(!folder.exists());
        assert_eq!(fs::read_to_string(outside.join("file")).unwrap(), "keep");
    }

    #[test]
    fn cancelling_a_cross_filesystem_move_keeps_the_source_and_hides_the_partial_copy() {
        let root = tempfile::tempdir().unwrap();
        let Some(destination) = other_filesystem(root.path()) else {
            eprintln!("Skipping cross-filesystem move test without a second writable filesystem");
            return;
        };

        let source = root.path().join("file");
        let contents = vec![42; 64 * 1024];
        fs::write(&source, &contents).unwrap();
        let result = std::thread::scope(|thread| {
            let control = context(CollisionChoice::Skip);
            let progress = control.progress.clone();
            let cancellable = control.cancellable.clone();
            // Block the copy at its progress callback until cancellation is requested.
            let lock = progress.lock().unwrap();
            let source = &source;
            let destination = destination.path();
            let worker = thread.spawn(move || {
                transfer(source, destination, TransferMode::Move, &control)
                    .map_err(|error| error.to_string())
            });

            let copy_started = || {
                fs::read_dir(destination).unwrap().any(|entry| {
                    let path = entry.unwrap().path();
                    path.is_file() || path.join("item").is_file()
                })
            };

            let deadline = Instant::now() + Duration::from_secs(5);
            while !copy_started() && !worker.is_finished() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(1));
            }

            let started = copy_started();
            let published = destination.join("file").exists();
            cancellable.cancel();
            drop(lock);
            let result = worker.join().unwrap();
            assert!(started, "Copy did not start: {result:?}");
            assert!(!published);
            result
        });

        assert!(result.is_err());
        assert_eq!(fs::read(&source).unwrap(), contents);
        assert!(fs::read_dir(destination.path()).unwrap().next().is_none());

        let target = transfer(
            &source,
            destination.path(),
            TransferMode::Move,
            &context(CollisionChoice::Skip),
        )
        .unwrap()
        .unwrap();

        assert!(!source.exists());
        assert_eq!(fs::read(target).unwrap(), contents);
    }

    #[test]
    fn moving_a_folder_across_filesystems_preserves_its_contents_and_symlinks() {
        let root = tempfile::tempdir().unwrap();
        let Some(destination) = other_filesystem(root.path()) else {
            eprintln!("Skipping cross-filesystem move test without a second writable filesystem");
            return;
        };

        let source = root.path().join("Project v1.2");
        fs::create_dir_all(source.join("subfolder")).unwrap();
        fs::write(source.join("subfolder/file"), "contents").unwrap();
        symlink("subfolder/file", source.join("shortcut")).unwrap();
        fs::create_dir(destination.path().join("Project v1.2")).unwrap();

        let target = transfer(
            &source,
            destination.path(),
            TransferMode::Move,
            &context(CollisionChoice::KeepBoth),
        )
        .unwrap()
        .unwrap();

        assert!(!source.exists());
        assert_eq!(target.file_name().unwrap(), "Project v1.2 (copy)");
        assert_eq!(
            fs::read_to_string(target.join("subfolder/file")).unwrap(),
            "contents"
        );

        assert_eq!(
            fs::read_link(target.join("shortcut")).unwrap(),
            Path::new("subfolder/file")
        );
    }

    #[test]
    fn copying_reports_progress_and_can_stop_before_the_entire_file_is_copied() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source");
        fs::write(&source, vec![42; 4 * 1024 * 1024]).unwrap();
        let mut input = fs::File::open(source).unwrap();
        let mut output = fs::File::create(dir.path().join("output")).unwrap();
        let cancellable = gio::Cancellable::new();
        let mut reported = 0;
        let result = copy_contents(&mut input, &mut output, &cancellable, |done| {
            if done > 0 {
                reported = done;
                cancellable.cancel();
            }
        });

        assert!(result.is_err());
        assert!(reported > 0 && reported < 4 * 1024 * 1024);
        assert_eq!(output.metadata().unwrap().len(), reported as u64);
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
        .run(&context(CollisionChoice::KeepBoth));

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
        transfer(
            &source,
            root.path(),
            TransferMode::Copy,
            &context(CollisionChoice::Skip),
        )
        .unwrap();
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

        assert!(
            transfer(
                &source,
                &source,
                TransferMode::Copy,
                &context(CollisionChoice::KeepBoth)
            )
            .is_err()
        );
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
        .run(&context(CollisionChoice::KeepBoth));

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
        assert_eq!(
            transfer(
                &source,
                &folder,
                TransferMode::Move,
                &context(CollisionChoice::Skip)
            )
            .unwrap(),
            None
        );

        assert_eq!(fs::read_to_string(&source).unwrap(), "source");
        assert_eq!(fs::read_to_string(&target).unwrap(), "target");
    }

    #[test]
    fn replacing_a_regular_file_respects_copy_and_move() {
        let root = tempfile::tempdir().unwrap();
        let folder = root.path().join("dest");
        fs::create_dir(&folder).unwrap();
        let source = root.path().join("file");
        let target = folder.join("file");
        for mode in [TransferMode::Copy, TransferMode::Move] {
            fs::write(&source, "replacement").unwrap();
            fs::write(&target, "old content").unwrap();
            assert_eq!(
                transfer(&source, &folder, mode, &context(CollisionChoice::Replace)).unwrap(),
                Some(target.clone())
            );

            assert_eq!(fs::read_to_string(&target).unwrap(), "replacement");
            assert_eq!(source.exists(), mode == TransferMode::Copy);
        }
    }

    #[test]
    fn cancellation_at_a_conflict_preserves_the_rest_of_a_cut() {
        let root = tempfile::tempdir().unwrap();
        let folder = root.path().join("dest");
        fs::create_dir(&folder).unwrap();
        let paths: Vec<_> = ["first", "second", "third"]
            .map(|name| {
                let path = root.path().join(name);
                fs::write(&path, name).unwrap();
                path
            })
            .into();

        fs::write(folder.join("second"), "existing").unwrap();
        let operation = FileOperation::start("Paste", {
            let folder = folder.clone();
            let paths = paths.clone();
            move |control| {
                Paste {
                    folder,
                    selection: FileSelection { paths, cut: true },
                    origin: PasteOrigin::Clipboard(3),
                }
                .run(control)
            }
        });

        let conflict = operation
            .conflicts
            .recv_timeout(Duration::from_secs(2))
            .unwrap();

        assert!(conflict.replace);
        operation.cancellable.cancel();
        let result = operation
            .result
            .recv_timeout(Duration::from_secs(2))
            .unwrap();

        assert!(result.cancelled);
        assert_eq!(result.moved, paths[..1]);
        assert_eq!(result.remaining, paths[1..]);
        assert_eq!(result.generation, Some(3));
        assert_eq!(fs::read_to_string(folder.join("first")).unwrap(), "first");
        assert_eq!(
            fs::read_to_string(folder.join("second")).unwrap(),
            "existing"
        );

        assert!(paths[1..].iter().all(|path| path.is_file()));
        assert!(!folder.join("third").exists());
    }
}
