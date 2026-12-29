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
use crate::workspace::io_at;

/// Prefix of the short-lived file [`KindReader`] creates to test the executable
/// bit. A scan skips it, so a concurrent one never records it.
pub(crate) const PROBE_PREFIX: &str = ".omo-mode-probe-";

/// Whether `name` is one that [`named_probe`] makes up.
fn is_probe_name(name: &str) -> bool {
    let number = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    name.strip_prefix(PROBE_PREFIX)
        .and_then(|rest| rest.split_once('-'))
        .is_some_and(|(process, count)| number(process) && number(count))
}

/// Remove `entry` if it is a probe file that an `omo` killed at the wrong moment
/// left behind (issue #87). Any other file stays, whatever its name.
///
/// A probe still in use may go too. Its owner works on the open file and does
/// not need the name.
pub(crate) fn remove_left_probe(entry: &std::fs::DirEntry) {
    let empty = || entry.metadata().is_ok_and(|m| m.is_file() && m.len() == 0);
    if entry.file_name().to_str().is_some_and(is_probe_name) && empty() {
        // If it cannot be removed, the scan still skips it.
        let _ = std::fs::remove_file(entry.path());
    }
}

/// Whether this platform's checkouts create real symlinks. Where they do not, a
/// symlink is checked out as a text file holding its target.
const LINKS_ON_DISK: bool = cfg!(unix);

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

    /// The kind and content of the regular file or symlink at `path`, which was
    /// recorded as `previous` before.
    ///
    /// Symlinks are never followed: their content is the link target.
    pub(crate) fn read(
        &self,
        path: &Path,
        file_type: FileType,
        previous: Option<EntryKind>,
    ) -> Result<(EntryKind, Vec<u8>), WorkError> {
        if file_type.is_symlink() {
            let target = std::fs::read_link(path).map_err(io_at(path))?;
            return Ok((EntryKind::Symlink, target_bytes(&target)));
        }
        let mut file = File::open(path).map_err(io_at(path))?;
        let shown = shown_executable(&file.metadata().map_err(io_at(path))?);
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes).map_err(io_at(path))?;
        // Only a bit that would change what is recorded needs a trustworthy
        // filesystem, so an unchanged tree is scanned without a probe.
        let was_executable = previous == Some(EntryKind::Executable);
        let shown = shown.filter(|&bit| bit == was_executable || self.is_trusted());
        Ok((recorded_kind(shown, LINKS_ON_DISK, previous), bytes))
    }

    fn is_trusted(&self) -> bool {
        *self
            .trusted
            .get_or_init(|| probe_executable_bit(&self.root))
    }
}

/// Write `bytes` as a file of `kind` at `path`, where nothing may exist yet: a
/// write must never go through a symlink that is already there.
pub(crate) fn write_file(path: &Path, kind: EntryKind, bytes: &[u8]) -> std::io::Result<()> {
    if kind == EntryKind::Symlink {
        create_symlink(bytes, path)
    } else {
        create(path, kind.is_executable(), bytes)
    }
}

/// Remove a file or symlink. Windows removes a link to a directory as a
/// directory.
pub(crate) fn remove_file(path: &Path) -> std::io::Result<()> {
    std::fs::remove_file(path).or_else(|e| {
        if cfg!(windows) && path.is_symlink() {
            std::fs::remove_dir(path)
        } else {
            Err(e)
        }
    })
}

fn create(path: &Path, executable: bool, bytes: &[u8]) -> std::io::Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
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
    if let Some(file) = nameless_file(root) {
        return keeps_executable_bit(&file);
    }
    let Some((file, path)) = named_probe(root) else {
        return true;
    };
    let works = keeps_executable_bit(&file);
    let _ = std::fs::remove_file(&path);
    works
}

/// Whether `file`, created without the executable bit, shows it off, then on
/// once set.
#[cfg(unix)]
fn keeps_executable_bit(file: &File) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    let shows = |want: bool| {
        file.metadata()
            .is_ok_and(|m| shown_executable(&m) == Some(want))
    };
    shows(false)
        && file
            .set_permissions(std::fs::Permissions::from_mode(0o700))
            .is_ok()
        && shows(true)
}

/// A new file on the filesystem of `root` that never has a name, so that a
/// killed `omo` cannot leave it behind (issue #87). `None` where the filesystem
/// has no such files.
#[cfg(target_os = "linux")]
fn nameless_file(root: &Path) -> Option<File> {
    use rustix::fs::{open, Mode, OFlags};
    let flags = OFlags::TMPFILE | OFlags::WRONLY | OFlags::CLOEXEC;
    open(root, flags, Mode::RUSR | Mode::WUSR)
        .ok()
        .map(File::from)
}

#[cfg(all(unix, not(target_os = "linux")))]
fn nameless_file(_root: &Path) -> Option<File> {
    None
}

/// A new file in `root` with a name that a scan skips. If `omo` is killed before
/// it removes the file, the next scan does ([`remove_left_probe`]).
#[cfg(unix)]
fn named_probe(root: &Path) -> Option<(File, PathBuf)> {
    use std::os::unix::fs::OpenOptionsExt as _;
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);

    let path = root.join(format!(
        "{PROBE_PREFIX}{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
        .ok()?;
    Some((file, path))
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
    fn a_named_probe_gives_the_same_answer_and_can_be_swept() {
        let dir = tempfile::tempdir().unwrap();
        let (file, path) = named_probe(dir.path()).unwrap();
        assert!(keeps_executable_bit(&file));
        for entry in std::fs::read_dir(dir.path()).unwrap() {
            remove_left_probe(&entry.unwrap());
        }
        assert!(!path.exists());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_nameless_file_is_never_in_the_directory() {
        let dir = tempfile::tempdir().unwrap();
        // Not every filesystem has them.
        if let Some(file) = nameless_file(dir.path()) {
            assert!(keeps_executable_bit(&file));
            assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
        }
    }

    #[test]
    fn only_an_empty_file_with_a_probe_name_is_a_left_probe() {
        let dir = tempfile::tempdir().unwrap();
        let kept = [
            (".omo-mode-probe-7-0", "text"),
            (".omo-mode-probe-7", ""),
            (".omo-mode-probe-7-x", ""),
            (".omo-mode-probe-notes", ""),
            ("empty", ""),
        ];
        for (name, text) in kept.into_iter().chain([(".omo-mode-probe-17-3", "")]) {
            std::fs::write(dir.path().join(name), text).unwrap();
        }
        std::fs::create_dir(dir.path().join(".omo-mode-probe-8-0")).unwrap();
        for entry in std::fs::read_dir(dir.path()).unwrap() {
            remove_left_probe(&entry.unwrap());
        }
        assert!(!dir.path().join(".omo-mode-probe-17-3").exists());
        assert!(dir.path().join(".omo-mode-probe-8-0").is_dir());
        for (name, text) in kept {
            let path = dir.path().join(name);
            assert_eq!(std::fs::read_to_string(path).unwrap(), text, "{name}");
        }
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
            reader.read(&path, file_type, previous).unwrap().0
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
