//! Files the program writes beside another and renames over it, kept in the
//! library's registry of temporary files, which holds its lock files as
//! well: a termination signal removes every one of them that is there
//! before the program ends.

use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};

use gix::tempfile::handle::Closed;
use gix::tempfile::{AutoRemove, ContainingDirectory, Handle};

/// Installs the library's handler of `SIGINT`, `SIGTERM` and `SIGQUIT`: it
/// removes every registered file of this process, a lock file of the
/// library such as `index.lock` or the lock of a ref, or a
/// [`TemporaryPath`], and then lets the signal end the process as its
/// default action does. The library looks for the handler when it
/// registers its first file, so this comes before anything else.
pub(crate) fn remove_temporary_files_on_termination() {
    use gix::tempfile::signal::{self, handler::Mode};
    signal::setup(Mode::DeleteTempfilesOnTerminationAndRestoreDefaultBehaviour);
}

/// A new file in a directory, renamed over another file there or removed:
/// when it is dropped without being renamed, and by a termination signal
/// while it is there. It is not held open; what writes it opens it by its
/// path, so a download in the middle of its write stays in the registry,
/// and files that wait for their rename hold no descriptor each.
pub(crate) struct TemporaryPath {
    registered: Handle<Closed>,
    path: PathBuf,
}

/// A temporary file that could not be renamed; it is removed.
#[derive(Debug)]
pub(crate) struct PersistError {
    pub(crate) error: io::Error,
}

impl TemporaryPath {
    /// A new empty file of a name no other file has in `directory`, which
    /// is there; its owner alone may read and write it.
    pub(crate) fn new_in(directory: impl AsRef<Path>) -> io::Result<Self> {
        let mut writable =
            gix::tempfile::new(directory, ContainingDirectory::Exists, AutoRemove::Tempfile)?;
        let path = writable.with_mut(|file| file.path().to_owned())?;
        let registered = writable.close()?;
        Ok(Self { registered, path })
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// Renames the file to `path`, over a file that is there.
    pub(crate) fn persist(self, path: impl AsRef<Path>) -> Result<(), PersistError> {
        self.registered
            .persist(path)
            .map_err(|failed| PersistError {
                error: failed.error,
            })
    }

    /// Renames the file to `path` where no file is there.
    pub(crate) fn persist_noclobber(self, path: impl AsRef<Path>) -> Result<(), PersistError> {
        // The library has no rename that keeps a file of another name in
        // place, so the file leaves the registry for that one rename.
        let Some(temporary) = self.registered.take() else {
            return Err(PersistError {
                error: io::Error::new(io::ErrorKind::NotFound, "the temporary file is gone"),
            });
        };
        temporary
            .persist_noclobber(path)
            .map_err(|failed| PersistError {
                error: failed.error,
            })
    }
}

/// A [`TemporaryPath`] held open to be written, as `tempfile::NamedTempFile`
/// is. It is written through a handle of its own: the library takes a file
/// out of its registry while it writes through the library's handle, so a
/// signal in the middle of a long write would pass it over.
pub(crate) struct TemporaryFile {
    file: File,
    temporary: TemporaryPath,
}

impl TemporaryFile {
    /// A new empty file as [`TemporaryPath::new_in`] makes it, open to be
    /// read and written.
    pub(crate) fn new_in(directory: impl AsRef<Path>) -> io::Result<Self> {
        let temporary = TemporaryPath::new_in(directory)?;
        let file = File::options()
            .read(true)
            .write(true)
            .open(temporary.path())?;
        Ok(Self { file, temporary })
    }

    pub(crate) fn path(&self) -> &Path {
        self.temporary.path()
    }

    pub(crate) fn as_file(&self) -> &File {
        &self.file
    }

    /// Closes the file and renames it to `path`, over a file that is there.
    pub(crate) fn persist(self, path: impl AsRef<Path>) -> Result<(), PersistError> {
        let Self { file, temporary } = self;
        drop(file);
        temporary.persist(path)
    }

    /// Closes the file and renames it to `path` where no file is there.
    pub(crate) fn persist_noclobber(self, path: impl AsRef<Path>) -> Result<(), PersistError> {
        let Self { file, temporary } = self;
        drop(file);
        temporary.persist_noclobber(path)
    }
}

impl io::Write for TemporaryFile {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        io::Write::write(&mut self.file, bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        io::Write::flush(&mut self.file)
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::*;

    /// The names in `directory`, sorted.
    fn names(directory: &Path) -> Vec<String> {
        let mut names = std::fs::read_dir(directory)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        names.sort();
        names
    }

    #[test]
    fn a_temporary_file_is_renamed_into_place_or_removed() {
        let directory = tempfile::tempdir().unwrap();
        let target = directory.path().join("target");
        std::fs::write(&target, "before\n").unwrap();

        let mut written = TemporaryFile::new_in(directory.path()).unwrap();
        assert!(written.path().starts_with(directory.path()));
        written.write_all(b"after\n").unwrap();
        written.as_file().sync_all().unwrap();
        written.persist(&target).unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "after\n");
        assert_eq!(names(directory.path()), ["target"]);

        // Dropped without a rename, it goes.
        let dropped = TemporaryFile::new_in(directory.path()).unwrap();
        assert!(dropped.path().exists());
        drop(dropped);
        assert_eq!(names(directory.path()), ["target"]);

        // Not over a file that is there; it goes all the same.
        let mut refused = TemporaryFile::new_in(directory.path()).unwrap();
        refused.write_all(b"refused\n").unwrap();
        let error = refused.persist_noclobber(&target).unwrap_err();
        assert_eq!(error.error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "after\n");
        assert_eq!(names(directory.path()), ["target"]);

        let mut moved = TemporaryFile::new_in(directory.path()).unwrap();
        moved.write_all(b"new\n").unwrap();
        moved
            .persist_noclobber(directory.path().join("new"))
            .unwrap();
        assert_eq!(names(directory.path()), ["new", "target"]);

        // A path is written by what opens it, and holds no file open.
        let path = TemporaryPath::new_in(directory.path()).unwrap();
        std::fs::write(path.path(), "by its path\n").unwrap();
        path.persist(&target).unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "by its path\n");
        let dropped = TemporaryPath::new_in(directory.path()).unwrap();
        std::fs::write(dropped.path(), "dropped\n").unwrap();
        drop(dropped);
        assert_eq!(names(directory.path()), ["new", "target"]);

        // A directory that is not there is not made.
        let missing = directory.path().join("missing");
        assert!(TemporaryFile::new_in(&missing).is_err());
        assert!(TemporaryPath::new_in(&missing).is_err());
        assert!(!missing.exists());
    }

    /// The variable that tells the process of the test below that it is the
    /// one the signal ends, and in which directory it works.
    #[cfg(unix)]
    const ENDED: &str = "WORKSPACE_MGR_TEST_ENDED_BY_SIGNAL";

    /// In a process that installed the handler, a termination signal
    /// removes a lock file of the library, a [`TemporaryFile`] and a
    /// [`TemporaryPath`] while they are there, and the signal still ends the
    /// process. A file the registry does not hold stays.
    #[cfg(unix)]
    #[test]
    fn a_termination_signal_removes_the_registered_files_and_ends_the_process() {
        use std::os::unix::process::ExitStatusExt;

        if let Some(directory) = std::env::var_os(ENDED) {
            let directory = PathBuf::from(directory);
            remove_temporary_files_on_termination();
            let _lock = gix::lock::File::acquire_to_update_resource(
                directory.join("index"),
                gix::lock::acquire::Fail::Immediately,
                None,
                Default::default(),
            )
            .unwrap();
            let mut temporary = TemporaryFile::new_in(&directory).unwrap();
            temporary.write_all(b"half of it").unwrap();
            let path = TemporaryPath::new_in(&directory).unwrap();
            std::fs::write(path.path(), "half of it").unwrap();
            std::fs::write(directory.join("kept"), "").unwrap();
            assert_eq!(names(&directory).len(), 4, "{:?}", names(&directory));
            let signal = std::env::var("WORKSPACE_MGR_TEST_SIGNAL").unwrap();
            let sent = std::process::Command::new("sh")
                .args(["-c", "kill -s \"$1\" \"$2\"", "sh", &signal])
                .arg(std::process::id().to_string())
                .status()
                .unwrap();
            assert!(sent.success());
            // The signal ends the process before this ends.
            std::thread::sleep(std::time::Duration::from_secs(30));
            std::process::exit(3);
        }
        fn here() {}
        let test = std::any::type_name_of_val(&here)
            .strip_suffix("::here")
            .and_then(|path| path.split_once("::"))
            .map(|(_, test)| test.to_owned())
            .unwrap();
        // `SIGQUIT` is handled alike; its default action dumps a core,
        // which a test should not leave behind.
        for (signal, number) in [("INT", 2), ("TERM", 15)] {
            let directory = tempfile::tempdir().unwrap();
            let ended = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", &test, "--nocapture", "--include-ignored"])
                .env(ENDED, directory.path())
                .env("WORKSPACE_MGR_TEST_SIGNAL", signal)
                .output()
                .unwrap();
            assert_eq!(
                ended.status.signal(),
                Some(number),
                "{signal}: {:?}\n{}",
                ended.status,
                String::from_utf8_lossy(&ended.stdout)
            );
            assert_eq!(names(directory.path()), ["kept"], "{signal}");
        }
    }
}
