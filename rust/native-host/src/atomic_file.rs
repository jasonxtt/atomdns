//! Replacing a file so that after a crash it holds either the old or the new
//! bytes. (The updater has its own, stricter variant in `update/fsio.rs`: it
//! sets the file mode and reports a directory that cannot be flushed.)
use std::io::Write as _;
use std::path::Path;

/// Replaces `path`. The renamed file is the commit point: everything that can
/// fail happens before it (the temporary file is flushed, a directory created
/// for the first save is made durable in its parent), and flushing the
/// directory entry afterwards is best effort, because a failure there cannot
/// be undone and the running generation must agree with the file that now
/// holds the new bytes.
pub(crate) fn write(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    Staged::new(path, bytes)?.commit()
}

/// The new bytes, flushed to a new file next to `path`; dropping it removes
/// that file.
pub(crate) struct Staged<'a> {
    file: tempfile::NamedTempFile,
    parent: &'a Path,
    path: &'a Path,
}

impl<'a> Staged<'a> {
    pub(crate) fn new(path: &'a Path, bytes: &[u8]) -> std::io::Result<Self> {
        #[cfg(test)]
        if blocked().lock().unwrap().contains(path) {
            return Err(std::io::Error::other("injected write failure"));
        }
        let parent = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        if !parent.exists() {
            std::fs::create_dir_all(parent)?;
            if let Some(grandparent) = parent
                .parent()
                .filter(|grandparent| !grandparent.as_os_str().is_empty())
            {
                sync_directory(grandparent)?;
            }
        }
        let mut prefix = std::ffi::OsString::from(".");
        prefix.push(
            path.file_name()
                .ok_or_else(|| std::io::Error::other("path has no file name"))?,
        );
        prefix.push(".tmp-");
        let mut builder = tempfile::Builder::new();
        builder.prefix(&prefix);
        // Less the umask, like any new file (tempfile's default is 0600).
        #[cfg(unix)]
        let permissions =
            <std::fs::Permissions as std::os::unix::fs::PermissionsExt>::from_mode(0o666);
        #[cfg(unix)]
        builder.permissions(permissions);
        let mut file = builder.tempfile_in(parent)?;
        file.write_all(bytes)?;
        file.as_file().sync_all()?;
        Ok(Self { file, parent, path })
    }

    pub(crate) fn commit(self) -> std::io::Result<()> {
        self.file.persist(self.path).map_err(|error| error.error)?;
        let _ = sync_directory(self.parent);
        Ok(())
    }
}

/// Makes a rename or removal in `directory` survive a crash.
fn sync_directory(directory: &Path) -> std::io::Result<()> {
    std::fs::File::open(directory)?.sync_all()
}

/// Targets whose writes fail (tests).
#[cfg(test)]
pub(crate) fn blocked() -> &'static std::sync::Mutex<std::collections::HashSet<std::path::PathBuf>>
{
    static BLOCKED: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashSet<std::path::PathBuf>>,
    > = std::sync::OnceLock::new();
    BLOCKED.get_or_init(Default::default)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_replace_or_leave_the_target() {
        let root = std::env::temp_dir().join(format!("atomic-file-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let target = root.join("deep/dir/file.json");
        write(&target, b"one").unwrap();
        write(&target, b"two").unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"two");
        // A directory in the way of the rename fails without touching it.
        let in_the_way = root.join("blocked");
        std::fs::create_dir_all(in_the_way.join("child")).unwrap();
        assert!(write(&in_the_way, b"x").is_err());
        assert!(in_the_way.join("child").is_dir());
        // Dropped before the commit: nothing changes.
        drop(Staged::new(&target, b"three").unwrap());
        assert_eq!(std::fs::read(&target).unwrap(), b"two");
        for directory in [root.as_path(), target.parent().unwrap()] {
            assert!(
                !std::fs::read_dir(directory)
                    .unwrap()
                    .filter_map(Result::ok)
                    .any(|e| e.file_name().to_string_lossy().contains(".tmp-"))
            );
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn a_new_file_gets_the_mode_of_any_new_file_and_a_link_is_replaced() {
        use std::os::unix::fs::PermissionsExt as _;
        let root = std::env::temp_dir().join(format!("atomic-mode-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let other = root.join("other");
        std::fs::write(&other, b"keep").unwrap();
        let target = root.join("file.json");
        std::os::unix::fs::symlink(&other, &target).unwrap();
        write(&target, b"new").unwrap();
        assert_eq!(std::fs::read(&other).unwrap(), b"keep");
        let written = std::fs::symlink_metadata(&target).unwrap();
        assert!(written.is_file());
        assert_eq!(
            written.permissions().mode(),
            std::fs::metadata(&other).unwrap().permissions().mode()
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
