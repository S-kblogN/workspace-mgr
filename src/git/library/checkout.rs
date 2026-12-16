//! `git checkout-index --force --stdin -z` of paths of an index, with
//! `--prefix` and `--ignore-skip-worktree-bits` where asked, as
//! `builtin/checkout-index.c` and `entry.c` write them. The entry of a
//! path at stage 0 is written to the work tree, or below the prefix,
//! unless the file there is the one the entry records: by its stat data,
//! and by its content where the file may have changed in the second the
//! index was written, as `git` reads that content from the work tree
//! even for a prefix. What stands in the way is removed and the leading
//! directories are made. A path the index does not have, one with no
//! stage 0 and one marked to skip the work tree are named, and the
//! command fails once every path was tried.
//!
//! The attribute files are read as `git checkout-index` reads them: from
//! the work tree first, else from the index, each directory's file when
//! the first path below it is converted and again when a path below it
//! follows one outside it, so that an attribute file the command writes
//! decides for the paths after it only once its directory is read again.

use std::fs;
use std::path::{Component, Path, PathBuf};

use super::adding::kept;
use super::index_writes::Entry;
use super::status::{DATA_CHANGED, Examination, MODE_CHANGED, TYPE_CHANGED, stat_of};
use super::{Repo, failed, written_in_tree};
use crate::error::Result;

const S_IFMT: u32 = 0o170000;
const S_IFREG: u32 = 0o100000;
const S_IFLNK: u32 = 0o120000;
const MODE_GITLINK: u32 = 0o160000;

fn shown(path: &[u8]) -> String {
    String::from_utf8_lossy(path).into_owned()
}

/// What `git` writes one entry to: the directory the paths are below,
/// and how many of the leading components of a file's path are that
/// directory's own, which `git` follows through symbolic links.
struct Target {
    base: PathBuf,
    own: usize,
}

impl Target {
    fn file(&self, name: &[u8]) -> Result<PathBuf> {
        written_in_tree(&self.base, name)
    }

    /// `has_dirs_only_path` for the leading directories of `name`: those
    /// of the base by `stat`, the rest by `lstat`, each a directory.
    fn leads_through_directories(&self, name: &[u8]) -> Result<bool> {
        if !self.base.is_dir() {
            return Ok(false);
        }
        for (at, byte) in name.iter().enumerate() {
            if *byte != b'/' {
                continue;
            }
            let found = self.file(&name[..at])?.symlink_metadata();
            if !found.is_ok_and(|found| found.is_dir()) {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// `create_directories`: the leading directories of `name`, of the
    /// base too, made where they are not directories, and what stands
    /// in their place removed first.
    fn make_leading_directories(&self, name: &[u8]) -> Result<()> {
        let mut made = PathBuf::new();
        let mut leading = Vec::new();
        for component in self.base.components().take(self.own) {
            made.push(component);
            if matches!(component, Component::Normal(_)) {
                leading.push((made.clone(), true));
            }
        }
        for (at, byte) in name.iter().enumerate() {
            if *byte == b'/' {
                leading.push((self.file(&name[..at])?, false));
            }
        }
        for (directory, followed) in leading {
            let found = match followed {
                true => directory.metadata(),
                false => directory.symlink_metadata(),
            };
            if found.is_ok_and(|found| found.is_dir()) {
                continue;
            }
            let made = match fs::create_dir(&directory) {
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    fs::remove_file(&directory).and_then(|()| fs::create_dir(&directory))
                }
                made => made,
            };
            if let Err(error) = made {
                return failed(format!(
                    "cannot create directory at '{}': {error}",
                    directory.display()
                ));
            }
        }
        Ok(())
    }
}

impl Repo {
    /// `git checkout-index --force --stdin -z` of `paths`, as the index
    /// names them, from the index file at `index` or the checkout's,
    /// which the filters are told of as `exported`: to the work tree, or
    /// below `prefix` for `--prefix=<prefix>/`, and with the entries
    /// marked to skip the work tree for `--ignore-skip-worktree-bits`.
    pub(in crate::git) fn checkout_index(
        &self,
        index: Option<&Path>,
        exported: Option<&Path>,
        paths: &[Vec<u8>],
        prefix: Option<&Path>,
        ignore_skip_worktree: bool,
    ) -> Result<()> {
        let root = self.own_work_tree()?.to_path_buf();
        let index = match index {
            Some(index) => self.index_for_read(index)?,
            None => self.index_for_read(&self.index_path())?,
        };
        let target = match prefix {
            Some(prefix) => {
                let base = root.join(prefix);
                let own = base.components().count();
                Target { base, own }
            }
            None => Target { base: root, own: 0 },
        };
        let written = index.written.map_or(0, |(seconds, _)| seconds as u32);
        let mut examination = Examination::new(self, index.path.clone(), exported, written)?;
        examination.stack_attributes();
        let mut problems = Vec::new();
        for name in paths {
            if name.first() == Some(&b'/')
                || super::pathspec::normalized(name).as_ref() != Some(name)
            {
                return failed(format!(
                    "'{}' is not a path of the index to check out",
                    shown(name)
                ));
            }
            // `checkout_file`.
            let first = index
                .entries
                .partition_point(|entry| entry.path.as_slice() < name.as_slice());
            let (mut named, mut skipped, mut written) = (false, true, false);
            for entry in index.entries[first..]
                .iter()
                .take_while(|entry| entry.path == *name)
            {
                named = true;
                if !ignore_skip_worktree && entry.skip_worktree {
                    break;
                }
                skipped = false;
                if entry.stage != 0 {
                    continue;
                }
                written = true;
                if let Err(problem) = self.checkout_entry(&mut examination, &target, entry)? {
                    problems.push(problem);
                }
            }
            if written {
                continue;
            }
            let why = match (named, skipped) {
                (false, _) => "is not in the cache",
                (true, true) => {
                    "has skip-worktree enabled; use '--ignore-skip-worktree-bits' to checkout"
                }
                (true, false) => "is unmerged",
            };
            problems.push(format!("git checkout-index: {} {why}", shown(name)));
        }
        match problems.is_empty() {
            true => Ok(()),
            false => failed(problems.join("\n")),
        }
    }

    /// `checkout_entry` with `force`: `Ok(Err(..))` for what `git` names
    /// and goes on from.
    fn checkout_entry(
        &self,
        examination: &mut Examination<'_>,
        target: &Target,
        entry: &Entry,
    ) -> Result<std::result::Result<(), String>> {
        let file = target.file(&entry.path)?;
        let found = match target.leads_through_directories(&entry.path)? {
            true => file.symlink_metadata().ok(),
            false => None,
        };
        if let Some(found) = found {
            // A directory at a submodule is left as it is, whatever it
            // holds.
            if entry.mode == MODE_GITLINK && found.is_dir() {
                return Ok(Ok(()));
            }
            let stat = stat_of(&found);
            let changed = match entry.intent_to_add {
                true => DATA_CHANGED | TYPE_CHANGED | MODE_CHANGED,
                false => {
                    let kept = kept(entry);
                    let mut changed = examination.basic_changes(&kept, &stat)?;
                    if changed == 0 && examination.is_racy(&kept) {
                        changed |= examination.content_changes(&kept, &stat)?;
                    }
                    changed
                }
            };
            if changed == 0 {
                return Ok(Ok(()));
            }
            if found.is_dir() {
                if let Err(error) = fs::remove_dir_all(&file) {
                    return failed(format!("cannot remove '{}': {error}", file.display()));
                }
            } else if let Err(error) = fs::remove_file(&file) {
                return Ok(Err(format!(
                    "unable to unlink old '{}': {error}",
                    file.display()
                )));
            }
        }
        target.make_leading_directories(&entry.path)?;
        self.write_entry(examination, &file, entry)
    }

    /// `write_entry`: the blob of `entry` at `file`, which is not there.
    fn write_entry(
        &self,
        examination: &mut Examination<'_>,
        file: &Path,
        entry: &Entry,
    ) -> Result<std::result::Result<(), String>> {
        let shown_file = file.display();
        let kind = entry.mode & S_IFMT;
        if kind == MODE_GITLINK {
            return Ok(fs::create_dir(file).map_err(|error| {
                format!("cannot create submodule directory {shown_file}: {error}")
            }));
        }
        if kind != S_IFREG && kind != S_IFLNK {
            return Ok(Err(format!(
                "unknown file mode for {} in index",
                shown(&entry.path)
            )));
        }
        // `read_blob_entry`: an object that is no blob is not written.
        let header = self.header(entry.id)?;
        let Some(header) = header.filter(|header| header.kind() == gix::objs::Kind::Blob) else {
            return Ok(Err(format!(
                "unable to read sha1 file of {} ({})",
                shown(&entry.path),
                entry.id
            )));
        };
        // `streaming_write_entry`: a big blob that goes to the work tree as
        // it is stored is written as it is read, from its loose file or a
        // pack entry that is no delta. Where the file cannot be made, or the
        // stream breaks off, the blob is read whole, as `git` goes on, and a
        // file begun goes first.
        let size = header.size();
        if kind == S_IFREG
            && examination
                .converter()?
                .written_as_read(&entry.path, size)?
            && let Some(stream) = self.stream_of(entry.id, size)
            && let Ok(mut created) = created_file(file, entry.mode & 0o100 != 0)
        {
            if stream.write_to(size, &mut created).is_ok() {
                #[cfg(test)]
                STREAMED.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                return Ok(Ok(()));
            }
            drop(created);
            let _ = fs::remove_file(file);
        }
        let (_, blob) = self.read(entry.id)?;
        let (content, executable) = match kind {
            S_IFLNK if examination.comparison.symlinks => {
                // The target ends at its first NUL, as `symlink` reads it.
                let end = blob
                    .iter()
                    .position(|byte| *byte == 0)
                    .unwrap_or(blob.len());
                return Ok(made_link(&blob[..end], file)
                    .map_err(|error| format!("unable to create symlink {shown_file}: {error}")));
            }
            S_IFLNK => (blob, false),
            _ => {
                let converted = examination
                    .converter()?
                    .smudged(&entry.path, blob, &entry.id)?;
                (converted, entry.mode & 0o100 != 0)
            }
        };
        let mut created = match created_file(file, executable) {
            Ok(created) => created,
            Err(error) => return Ok(Err(format!("unable to create file {shown_file}: {error}"))),
        };
        use std::io::Write;
        Ok(created
            .write_all(&content)
            .map_err(|error| format!("unable to write file {shown_file}: {error}")))
    }
}

/// How many blobs were written as they were read, for the tests.
#[cfg(test)]
pub(in crate::git) static STREAMED: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// `create_file`: a new file, executable by all or by none, as the mask
/// of the process allows.
fn created_file(file: &Path, executable: bool) -> std::io::Result<fs::File> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(if executable { 0o777 } else { 0o666 });
    }
    #[cfg(not(unix))]
    let _ = executable;
    options.open(file)
}

/// A symbolic link at `file` to `target`.
fn made_link(target: &[u8], file: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        std::os::unix::fs::symlink(std::ffi::OsStr::from_bytes(target), file)
    }
    #[cfg(not(unix))]
    {
        let _ = (target, file);
        Err(std::io::Error::other("symbolic links are not made here"))
    }
}
