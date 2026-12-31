use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, HashSet},
    ffi::OsString,
    fs, io,
    os::unix::ffi::{OsStrExt, OsStringExt},
    path::{Path, PathBuf},
    rc::Rc,
};

use gio_unix::{MountMonitor, functions::is_system_fs_type};
use gtk::{gio, glib, prelude::*};

#[derive(PartialEq, Eq)]
pub struct Drive {
    pub mount_point: PathBuf,
    pub readonly: bool,
}

#[derive(Clone, Copy)]
pub enum DriveAction {
    Unmount,
    Eject,
}

#[derive(Clone, Copy, Default)]
pub struct DriveActions {
    pub unmount: bool,
    pub eject: bool,
}

pub struct DriveWatch {
    monitor: MountMonitor,
    volumes: gio::VolumeMonitor,
    pending: Rc<RefCell<HashSet<PathBuf>>>,
    handler: Option<glib::SignalHandlerId>,
    changed: Rc<Cell<bool>>,
    home: PathBuf,
    runtime_media: PathBuf,
}

impl DriveWatch {
    pub fn new() -> Self {
        let monitor = MountMonitor::get();
        let changed = Rc::new(Cell::new(true));
        let pending = changed.clone();
        let handler = monitor.connect_mounts_changed(move |_| pending.set(true));

        Self {
            monitor,
            volumes: gio::VolumeMonitor::get(),
            pending: Rc::default(),
            handler: Some(handler),
            changed,
            home: glib::home_dir(),
            runtime_media: Path::new("/run/media").join(glib::user_name()),
        }
    }

    fn mount(&self, path: &Path) -> Option<gio::Mount> {
        self.volumes
            .mounts()
            .into_iter()
            .find(|mount| mount.root().path().as_deref() == Some(path))
    }

    pub fn actions(&self, path: &Path) -> DriveActions {
        if self.pending.borrow().contains(path) {
            return DriveActions::default();
        }

        self.mount(path)
            .map_or_else(DriveActions::default, |mount| DriveActions {
                unmount: mount.can_unmount(),
                eject: mount.can_eject(),
            })
    }

    pub fn run(
        &self,
        path: &Path,
        action: DriveAction,
        done: impl FnOnce(Result<(), glib::Error>) + 'static,
    ) -> bool {
        let Some(mount) = self.mount(path) else {
            return false;
        };

        let supported = match action {
            DriveAction::Unmount => mount.can_unmount(),
            DriveAction::Eject => mount.can_eject(),
        };

        if !supported || !self.pending.borrow_mut().insert(path.to_owned()) {
            return false;
        }

        let operation = gtk::MountOperation::new(gtk::Window::NONE);
        let pending = self.pending.clone();
        let changed = self.changed.clone();
        let path = path.to_owned();
        let callback = move |result| {
            pending.borrow_mut().remove(&path);
            changed.set(true);
            done(result);
        };

        let flags = gio::MountUnmountFlags::NONE;
        match action {
            DriveAction::Unmount => mount.unmount_with_operation(
                flags,
                Some(&operation),
                gio::Cancellable::NONE,
                callback,
            ),
            DriveAction::Eject => mount.eject_with_operation(
                flags,
                Some(&operation),
                gio::Cancellable::NONE,
                callback,
            ),
        }

        true
    }

    pub fn refresh(&self) -> io::Result<Option<Vec<Drive>>> {
        if !self.changed.replace(false) {
            return Ok(None);
        }

        let table = fs::read("/proc/self/mounts")?;
        Ok(Some(mounted_drives(
            &table,
            &self.home,
            &self.runtime_media,
        )))
    }
}

impl Drop for DriveWatch {
    fn drop(&mut self) {
        if let Some(handler) = self.handler.take() {
            self.monitor.disconnect(handler);
        }
    }
}

fn mount_path(mut field: &[u8]) -> PathBuf {
    let mut path = Vec::with_capacity(field.len());
    while let [first, ..] = field {
        let (byte, len) = match field {
            [b'\\', b'0', b'4', b'0', ..] => (b' ', 4),
            [b'\\', b'0', b'1', b'1', ..] => (b'\t', 4),
            [b'\\', b'0', b'1', b'2', ..] => (b'\n', 4),
            [b'\\', b'1', b'3', b'4', ..] => (b'\\', 4),
            _ => (*first, 1),
        };

        path.push(byte);
        field = &field[len..];
    }

    OsString::from_vec(path).into()
}

pub fn contains_mount(root: &Path) -> io::Result<bool> {
    let table = fs::read("/proc/self/mounts")?;
    Ok(table
        .split(|byte| *byte == b'\n')
        .filter_map(|line| line.split(|byte| byte.is_ascii_whitespace()).nth(1))
        .any(|target| mount_path(target).starts_with(root)))
}

fn mounted_drives(table: &[u8], home: &Path, runtime_media: &Path) -> Vec<Drive> {
    let roots = [Path::new("/media"), Path::new("/mnt"), runtime_media, home];
    let mut drives = BTreeMap::new();
    for line in table.split(|byte| *byte == b'\n') {
        let mut fields = line
            .split(|byte| byte.is_ascii_whitespace())
            .filter(|field| !field.is_empty());

        let (Some(_), Some(target), Some(fs_type), Some(options)) =
            (fields.next(), fields.next(), fields.next(), fields.next())
        else {
            continue;
        };

        let target = mount_path(target);
        let visible = roots.iter().any(|root| {
            target.strip_prefix(root).is_ok_and(|relative| {
                relative.file_name().is_some()
                    && relative
                        .components()
                        .all(|part| !part.as_os_str().as_bytes().starts_with(b"."))
            })
        });

        if !visible {
            continue;
        }

        // The last entry at a path is the visible mount when filesystems are stacked.
        if std::str::from_utf8(fs_type).is_ok_and(|kind| !is_system_fs_type(kind)) {
            drives.insert(
                target,
                options
                    .split(|byte| *byte == b',')
                    .any(|option| option == b"ro"),
            );
        } else {
            drives.remove(&target);
        }
    }

    drives
        .into_iter()
        .map(|(mount_point, readonly)| Drive {
            mount_point,
            readonly,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mount_table_keeps_visible_filesystems_and_preserves_path_bytes() {
        let mut table = br#"/dev/root / ext4 rw 0 0
/dev/home /home/test ext4 rw 0 0
/dev/usb /run/media/test/My\040Drive exfat rw,nosuid 0 0
/dev/usb /media/Second\011Name\012with\134slash exfat ro 0 0
/dev/usb /run/media/other/Backup ext4 rw 0 0
/dev/disk /mnt/Stacked ext4 rw 0 0
tmpfs /mnt/Stacked tmpfs rw 0 0
nfs:/share /mnt/Share nfs ro 0 0
/dev/disk /home/test/.cache/Hidden ext4 rw 0 0
sshfs /home/test/Remote fuse.sshfs rw 0 0
"#
        .to_vec();

        table.extend_from_slice(b"/dev/disk /mnt/Backup-\xff ext4 rw 0 0\n");

        let drives = mounted_drives(
            &table,
            Path::new("/home/test"),
            Path::new("/run/media/test"),
        );

        let actual: Vec<_> = drives
            .iter()
            .map(|drive| (drive.mount_point.as_os_str().as_bytes(), drive.readonly))
            .collect();

        assert_eq!(
            actual,
            [
                (b"/home/test/Remote".as_slice(), false),
                (b"/media/Second\tName\nwith\\slash".as_slice(), true),
                (b"/mnt/Backup-\xff".as_slice(), false),
                (b"/mnt/Share".as_slice(), true),
                (b"/run/media/test/My Drive".as_slice(), false),
            ]
        );
    }
}
