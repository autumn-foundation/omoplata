//! Reading and writing file kinds on disk: executable bits and symlinks
//! (ADR-0031).
//!
//! A tree entry says whether a file is plain, executable or a symlink
//! ([`EntryKind`]). Not every filesystem can: Windows has no executable bit and
//! usually refuses to create symlinks, and mounts such as FAT or a Windows
//! drive under WSL show every file with the same bits. Recording what such a
//! filesystem shows would silently rewrite the kind of every file, so
//! [`recorded_kind`] keeps the kind the previous tree had wherever the
//! filesystem cannot answer. This is git's `core.fileMode=false` and
//! `core.symlinks=false`, decided per scan instead of configured.
//!
//! [`recorded_kind`] is modelled in `verus/omoplata_file_kind_model.rs` (X4).

use std::cell::OnceCell;
use std::fs::{File, FileType};
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};

use omoplata_store::EntryKind;

use crate::error::WorkError;

/// Prefix of the short-lived file [`KindReader`] creates to test the executable
/// bit. A scan skips it, so a concurrent one never records it.
pub(crate) const PROBE_PREFIX: &str = ".omo-mode-probe-";

/// Whether this platform's checkouts create real symlinks. Where they do not, a
/// symlink is checked out as a text file holding its target.
const LINKS_ON_DISK: bool = cfg!(unix);

fn io_err(path: &Path) -> impl FnOnce(std::io::Error) -> WorkError + '_ {
    move |source| WorkError::Io {
        path: path.to_path_buf(),
        source,
    }
}

/// The kind to record for a regular file on disk.
///
/// `shown` is the executable bit, or `None` where the filesystem cannot
/// represent it. `links_on_disk` says whether a symlink would have been checked
/// out as one. `previous` is the kind the path had in the previous tree, less
/// any conflicts: the caller decides those from the content.
fn recorded_kind(
    shown: Option<bool>,
    links_on_disk: bool,
    previous: Option<EntryKind>,
) -> EntryKind {
    if !links_on_disk && previous == Some(EntryKind::Symlink) {
        return EntryKind::Symlink;
    }
    let executable = shown.unwrap_or(previous == Some(EntryKind::Executable));
    if executable {
        EntryKind::Executable
    } else {
        EntryKind::Blob
    }
}

/// Reads the files of one scan, deciding each one's [`EntryKind`].
pub(crate) struct KindReader {
    root: PathBuf,
    trusted: OnceCell<bool>,
}

impl KindReader {
    /// A reader for a scan of the working directory `root`.
    pub(crate) fn new(root: &Path) -> Self {
        Self {
            root: root.to_path_buf(),
            trusted: OnceCell::new(),
        }
    }

    /// The kind and content of the entry at `path`, or `None` for anything that
    /// is neither a regular file nor a symlink (a socket, a device).
    ///
    /// Symlinks are never followed: their content is the link target.
    pub(crate) fn read(
        &self,
        path: &Path,
        file_type: FileType,
        previous: Option<EntryKind>,
    ) -> Result<Option<(EntryKind, Vec<u8>)>, WorkError> {
        if file_type.is_symlink() {
            let target = std::fs::read_link(path).map_err(io_err(path))?;
            return Ok(Some((EntryKind::Symlink, target_bytes(&target))));
        }
        if !file_type.is_file() {
            return Ok(None);
        }
        let mut file = File::open(path).map_err(io_err(path))?;
        let shown = shown_executable(&file.metadata().map_err(io_err(path))?);
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes).map_err(io_err(path))?;
        // Only a bit that would change what is recorded needs a trustworthy
        // filesystem, so an unchanged tree is scanned without a probe.
        let was_executable = previous == Some(EntryKind::Executable);
        let shown = shown.filter(|&bit| bit == was_executable || self.is_trusted());
        Ok(Some((recorded_kind(shown, LINKS_ON_DISK, previous), bytes)))
    }

    fn is_trusted(&self) -> bool {
        *self
            .trusted
            .get_or_init(|| probe_executable_bit(&self.root))
    }
}

/// Write `bytes` as a file of `kind` at `path`.
///
/// # Errors
/// [`WorkError::Io`] on a filesystem failure, or [`WorkError::Content`] if a
/// symlink is already at `path` (writing would go through it) or `kind` is a
/// directory.
pub(crate) fn write_file(path: &Path, kind: EntryKind, bytes: &[u8]) -> Result<(), WorkError> {
    refuse_symlink_at(path)?;
    match kind {
        EntryKind::Blob | EntryKind::Conflict => create(path, false, bytes),
        EntryKind::Executable | EntryKind::ConflictExecutable => create(path, true, bytes),
        EntryKind::Symlink => create_symlink(bytes, path),
        EntryKind::Tree => {
            return Err(WorkError::Content(format!(
                "{} is a directory, not a file",
                path.display()
            )))
        }
    }
    .map_err(io_err(path))
}

/// Refuse to write at `path` if a symlink is there.
///
/// A checkout starts from an empty directory and a tree's names are unique, so
/// this only happens when a case-insensitive filesystem folds two names
/// together. Following the link would write outside the working directory.
pub(crate) fn refuse_symlink_at(path: &Path) -> Result<(), WorkError> {
    if std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink()) {
        return Err(WorkError::Content(format!(
            "{} is already a symlink (two names that differ only by case?)",
            path.display()
        )));
    }
    Ok(())
}

fn create(path: &Path, executable: bool, bytes: &[u8]) -> std::io::Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        // The umask removes what the user does not want to grant.
        options.mode(if executable { 0o777 } else { 0o666 });
    }
    #[cfg(not(unix))]
    let _ = executable;
    options.open(path)?.write_all(bytes)
}

#[cfg(unix)]
fn create_symlink(target: &[u8], path: &Path) -> std::io::Result<()> {
    use std::os::unix::ffi::OsStrExt as _;
    std::os::unix::fs::symlink(std::ffi::OsStr::from_bytes(target), path)
}

#[cfg(not(unix))]
fn create_symlink(target: &[u8], path: &Path) -> std::io::Result<()> {
    create(path, false, target)
}

#[cfg(unix)]
fn target_bytes(target: &Path) -> Vec<u8> {
    use std::os::unix::ffi::OsStrExt as _;
    target.as_os_str().as_bytes().to_vec()
}

#[cfg(not(unix))]
fn target_bytes(target: &Path) -> Vec<u8> {
    target.to_string_lossy().replace('\\', "/").into_bytes()
}

/// The owner's executable bit (the one git records), or `None` where the
/// platform has none.
#[cfg(unix)]
#[allow(clippy::unnecessary_wraps)] // `None` on other platforms
fn shown_executable(metadata: &std::fs::Metadata) -> Option<bool> {
    use std::os::unix::fs::PermissionsExt as _;
    Some(metadata.permissions().mode() & 0o100 != 0)
}

#[cfg(not(unix))]
fn shown_executable(_metadata: &std::fs::Metadata) -> Option<bool> {
    None
}

/// Whether the filesystem holding `root` stores the executable bit: a new file
/// must show it off, then on once set. A directory that cannot be written to is
/// trusted, since nothing suggests otherwise.
#[cfg(unix)]
fn probe_executable_bit(root: &Path) -> bool {
    use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);

    let path = root.join(format!(
        "{PROBE_PREFIX}{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let Ok(file) = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
    else {
        return true;
    };
    let shows = |want: bool| {
        file.metadata()
            .is_ok_and(|m| shown_executable(&m) == Some(want))
    };
    let works = shows(false)
        && file
            .set_permissions(std::fs::Permissions::from_mode(0o700))
            .is_ok()
        && shows(true);
    let _ = std::fs::remove_file(&path);
    works
}

#[cfg(not(unix))]
fn probe_executable_bit(_root: &Path) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    const FILES: [EntryKind; 3] = [EntryKind::Blob, EntryKind::Executable, EntryKind::Symlink];

    #[test]
    fn a_capable_filesystem_is_believed() {
        for previous in FILES.map(Some).into_iter().chain([None]) {
            assert_eq!(
                recorded_kind(Some(true), true, previous),
                EntryKind::Executable
            );
            assert_eq!(recorded_kind(Some(false), true, previous), EntryKind::Blob);
        }
    }

    #[test]
    fn a_filesystem_without_kinds_keeps_the_previous_ones() {
        for kind in FILES {
            assert_eq!(recorded_kind(None, false, Some(kind)), kind);
        }
        assert_eq!(recorded_kind(None, false, None), EntryKind::Blob);
    }

    #[cfg(unix)]
    #[test]
    fn the_probe_cleans_up_after_itself() {
        let dir = tempfile::tempdir().unwrap();
        assert!(probe_executable_bit(dir.path()));
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn an_untrusted_filesystem_does_not_change_the_bit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f");
        create(&path, true, b"x").unwrap();
        let file_type = std::fs::symlink_metadata(&path).unwrap().file_type();
        let kind = |trusted: bool, previous| {
            let reader = KindReader::new(dir.path());
            reader.trusted.set(trusted).unwrap();
            reader.read(&path, file_type, previous).unwrap().unwrap().0
        };
        assert_eq!(kind(true, Some(EntryKind::Blob)), EntryKind::Executable);
        assert_eq!(kind(false, Some(EntryKind::Blob)), EntryKind::Blob);
        assert_eq!(kind(false, None), EntryKind::Blob);
    }

    #[cfg(unix)]
    #[test]
    fn writing_never_goes_through_a_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let outside = dir.path().join("outside");
        std::fs::write(&outside, "safe").unwrap();
        let link = dir.path().join("link");
        write_file(&link, EntryKind::Symlink, b"outside").unwrap();
        assert!(write_file(&link, EntryKind::Blob, b"evil").is_err());
        assert_eq!(std::fs::read_to_string(&outside).unwrap(), "safe");
    }
}
