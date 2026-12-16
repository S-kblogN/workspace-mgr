//! Index files written in the process, as `git read-tree`, `git
//! update-index`, `git write-tree`, `git reset -- <paths>` and `git restore
//! --staged` write them, and the comparison of an index with a tree that
//! `git diff --cached` makes.
//!
//! An index is read by the library and written here, whole: entries in
//! format 2, 3 or 4 and the cache of trees Git keeps in the `TREE`
//! extension, under Git's lock file and with its checksum. The other
//! extensions are caches Git builds again (the untracked cache and the
//! data of a file-system monitor) or the record of a resolved merge that
//! `git read-tree` clears too, and are left out. A split index or a sparse
//! one is refused: the shared part of the one and the directories of the
//! other are not written here.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

use super::{EntryKind, Repo, TREE_DEPTH, failed, too_deep, unsupported};
use crate::error::{Error, Result};

pub(super) const MODE_FILE: u32 = 0o100644;
pub(super) const MODE_EXECUTABLE: u32 = 0o100755;
pub(super) const MODE_LINK: u32 = 0o120000;
pub(super) const MODE_GITLINK: u32 = 0o160000;
const MODE_TREE: u32 = 0o040000;

/// One entry of an index file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Entry {
    /// What Git last found in the work tree: the seconds and nanoseconds of
    /// the change and the modification, the device, the inode, the owner,
    /// the group and the size, all cut to 32 bits.
    pub(super) stat: [u32; 9],
    pub(super) mode: u32,
    pub(super) id: gix::ObjectId,
    pub(super) stage: u8,
    pub(super) assume_valid: bool,
    pub(super) skip_worktree: bool,
    pub(super) intent_to_add: bool,
    pub(super) path: Vec<u8>,
}

impl Entry {
    /// An entry of stage 0 that knows nothing about the work tree.
    fn new(mode: u32, id: gix::ObjectId, path: Vec<u8>) -> Self {
        Entry {
            stat: [0; 9],
            mode,
            id,
            stage: 0,
            assume_valid: false,
            skip_worktree: false,
            intent_to_add: false,
            path,
        }
    }

    fn extended(&self) -> bool {
        self.skip_worktree || self.intent_to_add
    }

    /// The order of an index: by path, then by stage.
    fn order(&self, other: &Self) -> Ordering {
        self.path
            .cmp(&other.path)
            .then(self.stage.cmp(&other.stage))
    }
}

/// The mode Git keeps in an index for a mode it is given, as
/// `create_ce_mode` makes it.
pub(super) fn index_mode(mode: u32) -> u32 {
    match mode & 0o170000 {
        0o120000 => MODE_LINK,
        0o040000 | 0o160000 => MODE_GITLINK,
        _ if mode & 0o111 != 0 => MODE_EXECUTABLE,
        _ => MODE_FILE,
    }
}

fn kind_mode(kind: EntryKind) -> u32 {
    match kind {
        EntryKind::Tree => MODE_TREE,
        EntryKind::Blob => MODE_FILE,
        EntryKind::BlobExecutable => MODE_EXECUTABLE,
        EntryKind::Link => MODE_LINK,
        EntryKind::Commit => MODE_GITLINK,
    }
}

/// The cache of trees of an index (its `TREE` extension), as Git keeps it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct CacheTree {
    pub(super) name: Vec<u8>,
    /// How many entries of the index the tree covers, where the node is
    /// valid.
    pub(super) count: Option<u32>,
    /// The tree, which only a valid node vouches for.
    pub(super) id: Option<gix::ObjectId>,
    /// Sorted as Git sorts them: by the length of the name, then by its
    /// bytes.
    pub(super) children: Vec<CacheTree>,
}

fn subtree_order(one: &[u8], two: &[u8]) -> Ordering {
    one.len().cmp(&two.len()).then_with(|| one.cmp(two))
}

impl CacheTree {
    fn new(name: &[u8]) -> Self {
        CacheTree {
            name: name.to_vec(),
            count: None,
            id: None,
            children: Vec::new(),
        }
    }

    fn position(&self, name: &[u8]) -> std::result::Result<usize, usize> {
        self.children
            .binary_search_by(|child| subtree_order(&child.name, name))
    }

    /// The child of this name, made where there is none.
    fn child(&mut self, name: &[u8]) -> &mut CacheTree {
        let position = match self.position(name) {
            Ok(found) => found,
            Err(free) => {
                self.children.insert(free, CacheTree::new(name));
                free
            }
        };
        &mut self.children[position]
    }

    /// What `cache_tree_invalidate_path` does for a path that changed: the
    /// nodes on its way stop being valid, and a node of the path's own name
    /// goes, as a directory that became a file does.
    pub(super) fn invalidate(&mut self, path: &[u8]) {
        self.count = None;
        match path.iter().position(|byte| *byte == b'/') {
            None => {
                if let Ok(found) = self.position(path) {
                    self.children.remove(found);
                }
            }
            Some(slash) => {
                if let Ok(found) = self.position(&path[..slash]) {
                    self.children[found].invalidate(&path[slash + 1..]);
                }
            }
        }
    }

    fn from_library(tree: &gix::index::extension::Tree) -> Self {
        let mut children: Vec<CacheTree> =
            tree.children.iter().map(CacheTree::from_library).collect();
        // Git files each child at its place as it reads them.
        children.sort_by(|one, two| subtree_order(&one.name, &two.name));
        children.dedup_by(|later, earlier| later.name == earlier.name);
        CacheTree {
            name: tree.name.to_vec(),
            count: tree.num_entries,
            id: tree.num_entries.map(|_| tree.id),
            children,
        }
    }

    fn write(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.name);
        out.push(0);
        match self.count {
            Some(count) => out.extend_from_slice(count.to_string().as_bytes()),
            None => out.extend_from_slice(b"-1"),
        }
        out.push(b' ');
        out.extend_from_slice(self.children.len().to_string().as_bytes());
        out.push(b'\n');
        if let (Some(_), Some(id)) = (self.count, self.id) {
            out.extend_from_slice(id.as_bytes());
        }
        for child in &self.children {
            child.write(out);
        }
    }
}

/// An index as it is read and written here.
#[derive(Debug, Clone)]
pub(super) struct Index {
    pub(super) path: PathBuf,
    /// 2, 3 or 4; 2 and 3 are chosen by the entries when it is written.
    pub(super) version: u32,
    pub(super) entries: Vec<Entry>,
    pub(super) tree: Option<CacheTree>,
    /// When the file was written, which tells the entries Git may have
    /// taken for clean too early; `None` for a new index.
    pub(super) written: Option<(u64, u32)>,
    /// The resolve-undo extension (`REUC`), in the order of its paths.
    pub(super) resolve_undo: Option<Vec<Resolved>>,
    /// What its file was when it was read, `None` where there was none: it
    /// is written only while the file is still that one.
    pub(super) seen: Option<Seen>,
}

/// What an index file is: its trailing checksum and what the file system
/// says of it. Git renames every index it writes into place, which gives
/// the file another inode and change time.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Seen {
    checksum: Option<gix::ObjectId>,
    file: [i64; 7],
}

/// What the index file at `path` is now; `None` where there is none.
fn seen(path: &Path, hash: gix::hash::Kind) -> Result<Option<Seen>> {
    let io = |source: std::io::Error| Error::Io {
        path: path.to_path_buf(),
        source,
    };
    let metadata = match std::fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(io(error)),
    };
    let checksum = match super::index_checksum(path, hash) {
        Ok(checksum) => checksum,
        Err(Error::Io { source, .. }) if source.kind() == std::io::ErrorKind::NotFound => {
            return Ok(None);
        }
        Err(error) => return Err(error),
    };
    Ok(Some(Seen {
        checksum,
        file: file_identity(&metadata),
    }))
}

#[cfg(unix)]
fn file_identity(metadata: &std::fs::Metadata) -> [i64; 7] {
    use std::os::unix::fs::MetadataExt;
    [
        metadata.dev() as i64,
        metadata.ino() as i64,
        metadata.size() as i64,
        metadata.mtime(),
        metadata.mtime_nsec(),
        metadata.ctime(),
        metadata.ctime_nsec(),
    ]
}

#[cfg(not(unix))]
fn file_identity(metadata: &std::fs::Metadata) -> [i64; 7] {
    let since = |time: std::io::Result<std::time::SystemTime>| {
        time.ok()
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .unwrap_or_default()
    };
    let modified = since(metadata.modified());
    let created = since(metadata.created());
    [
        0,
        0,
        metadata.len() as i64,
        modified.as_secs() as i64,
        i64::from(modified.subsec_nanos()),
        created.as_secs() as i64,
        i64::from(created.subsec_nanos()),
    ]
}

/// Git's words for a lock file of the index at `path` that is there.
fn locked(path: &Path) -> Error {
    Error::message(format!(
        "Unable to create '{}.lock': File exists.\n\nAnother git process seems to be running \
         in this repository, or the lock file may be stale",
        path.display()
    ))
}

/// Whether the index file `bytes` is the split part of a split index: it
/// has the extension `link`, which names its shared part.
fn split(bytes: &[u8], hash: usize) -> bool {
    raw_extension(bytes, hash, b"link").is_some()
}

/// What the resolve-undo extension keeps of a path whose unresolved stages
/// left the index: the mode and id of each stage.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Resolved {
    path: Vec<u8>,
    stages: [Option<(u32, gix::ObjectId)>; 3],
}

impl Index {
    /// `record_resolve_undo`: an entry that leaves the index, kept where it
    /// is a side of an unresolved merge.
    pub(super) fn leaving(&mut self, entry: &Entry) {
        if entry.stage == 0 {
            return;
        }
        let undo = self.resolve_undo.get_or_insert_with(Vec::new);
        let at = match undo.binary_search_by(|kept| kept.path.as_slice().cmp(&entry.path)) {
            Ok(at) => at,
            Err(at) => {
                let path = entry.path.clone();
                undo.insert(
                    at,
                    Resolved {
                        path,
                        stages: [None; 3],
                    },
                );
                at
            }
        };
        undo[at].stages[usize::from(entry.stage) - 1] = Some((entry.mode, entry.id));
    }

    /// Takes out the entries of `name`, every stage, as `remove_file_from_index`
    /// does.
    pub(super) fn remove_path(&mut self, name: &[u8]) {
        let (gone, kept): (Vec<Entry>, Vec<Entry>) = std::mem::take(&mut self.entries)
            .into_iter()
            .partition(|entry| entry.path == name);
        self.entries = kept;
        for entry in &gone {
            self.leaving(entry);
        }
    }
}

/// The lock file of the file at `path`.
fn lock_file(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".lock");
    PathBuf::from(name)
}

/// The data of the extension `signature` of the index file `bytes`, read
/// past its entries; `None` where it is not there.
fn raw_extension<'b>(bytes: &'b [u8], hash: usize, signature: &[u8; 4]) -> Option<&'b [u8]> {
    let number = |at: usize| -> Option<u32> {
        Some(u32::from_be_bytes(bytes.get(at..at + 4)?.try_into().ok()?))
    };
    let version = number(4)?;
    let mut at = 12usize;
    for _ in 0..number(8)? {
        let start = at;
        at += 40 + hash;
        let flags = u16::from_be_bytes(bytes.get(at..at + 2)?.try_into().ok()?);
        at += 2;
        if flags & 0x4000 != 0 && version >= 3 {
            at += 2;
        }
        if version == 4 {
            while *bytes.get(at)? & 0x80 != 0 {
                at += 1;
            }
            at += 1;
            at += bytes.get(at..)?.iter().position(|byte| *byte == 0)? + 1;
        } else {
            let end = at + bytes.get(at..)?.iter().position(|byte| *byte == 0)?;
            at = start + ((end - start + 8) & !7);
        }
    }
    let end = bytes.len().checked_sub(hash)?;
    while at + 8 <= end {
        let size = number(at + 4)? as usize;
        let data = bytes.get(at + 8..at + 8 + size)?;
        if bytes[at..at + 4] == *signature {
            return Some(data);
        }
        at += 8 + size;
    }
    None
}

/// `resolve_undo_read`: the paths in the order of their names, a path read
/// twice as it was read last; `None` for data Git takes for invalid and
/// drops.
fn resolve_undo_of(mut data: &[u8], hash: usize) -> Option<Vec<Resolved>> {
    let mut found: Vec<Resolved> = Vec::new();
    while !data.is_empty() {
        let nul = data.iter().position(|byte| *byte == 0)?;
        let path = data[..nul].to_vec();
        data = &data[nul + 1..];
        let mut modes = [0u32; 3];
        for mode in &mut modes {
            if data.is_empty() {
                return None;
            }
            let nul = data.iter().position(|byte| *byte == 0)?;
            let digits = std::str::from_utf8(&data[..nul]).ok()?;
            *mode = u32::from_str_radix(digits, 8).ok()?;
            data = &data[nul + 1..];
        }
        let mut stages = [None; 3];
        for (stage, mode) in stages.iter_mut().zip(modes) {
            if mode == 0 {
                continue;
            }
            let id = gix::ObjectId::try_from(data.get(..hash)?).ok()?;
            *stage = Some((mode, id));
            data = &data[hash..];
        }
        match found.binary_search_by(|kept| kept.path.as_slice().cmp(&path)) {
            Ok(at) => found[at].stages = stages,
            Err(at) => found.insert(at, Resolved { path, stages }),
        }
    }
    Some(found)
}

/// The format of a new index, as `get_index_format_default` chooses it.
fn default_version(facts: &super::super::facts::Facts) -> Result<u32> {
    let valid = |version: u32| (2..=4).contains(&version);
    if let Some(named) = std::env::var_os("GIT_INDEX_VERSION") {
        let named = named.to_string_lossy();
        return Ok(match named.parse::<u32>() {
            Ok(version) if valid(version) => version,
            _ => 3,
        });
    }
    if let Some(configured) = facts.integer("index.version").map_err(Error::message)? {
        return Ok(match u32::try_from(configured) {
            Ok(version) if valid(version) => version,
            _ => 3,
        });
    }
    let many = facts
        .boolean("feature.manyFiles")
        .map_err(Error::message)?
        .unwrap_or(false);
    Ok(if many { 4 } else { 3 })
}

/// Git's varint of the paths of an index of format 4.
fn put_varint(out: &mut Vec<u8>, mut value: usize) {
    let mut bytes = [0u8; 16];
    let mut position = bytes.len() - 1;
    bytes[position] = (value & 127) as u8;
    loop {
        value >>= 7;
        if value == 0 {
            break;
        }
        value -= 1;
        position -= 1;
        bytes[position] = 128 | (value & 127) as u8;
    }
    out.extend_from_slice(&bytes[position..]);
}

fn file_time(path: &Path) -> Option<(u64, u32)> {
    let modified = std::fs::metadata(path).ok()?.modified().ok()?;
    let since = modified.duration_since(std::time::UNIX_EPOCH).ok()?;
    Some((since.as_secs(), since.subsec_nanos()))
}

impl Repo {
    /// The index at `path` as this module reads it for a write, or a new
    /// one where there is no file. A split or a sparse index is refused.
    pub(super) fn index_for_write(&self, path: &Path) -> Result<Index> {
        self.whole_index(path, true)
    }

    /// The index at `path` as [`Self::index_for_write`] reads it, for a
    /// command that does not write it: a split index is read whole.
    pub(super) fn index_for_read(&self, path: &Path) -> Result<Index> {
        self.whole_index(path, false)
    }

    fn whole_index(&self, path: &Path, for_write: bool) -> Result<Index> {
        let hash = self.inner.object_hash();
        // Taken before the file is read: a file written meanwhile then
        // fails the write rather than having it pass over that change.
        let seen = seen(path, hash)?;
        let Some(file) = self.read_index(path)? else {
            return Ok(Index {
                path: path.to_path_buf(),
                version: default_version(self.facts())?,
                entries: Vec::new(),
                tree: None,
                written: None,
                resolve_undo: None,
                seen,
            });
        };
        // The library joins the parts of a split index as it reads them and
        // keeps no trace of the split: the file is asked, where a shared
        // part Git would read is there.
        if for_write && self.shared_index_beside(path) {
            let bytes = std::fs::read(path).map_err(|source| Error::Io {
                path: path.to_path_buf(),
                source,
            })?;
            if split(&bytes, hash.len_in_bytes()) {
                return unsupported(format!(
                    "a split index at {} (core.splitIndex), whose shared part an in-process \
                     write does not keep",
                    path.display()
                ));
            }
        }
        if file.is_sparse() {
            return unsupported(format!(
                "a sparse index at {} (index.sparse), whose directories an in-process write \
                 does not keep",
                path.display()
            ));
        }
        use gix::index::entry::Flags;
        let entries = file
            .entries()
            .iter()
            .map(|entry| {
                let stat = entry.stat;
                Entry {
                    stat: [
                        stat.ctime.secs,
                        stat.ctime.nsecs,
                        stat.mtime.secs,
                        stat.mtime.nsecs,
                        stat.dev,
                        stat.ino,
                        stat.uid,
                        stat.gid,
                        stat.size,
                    ],
                    mode: entry.mode.bits(),
                    id: entry.id,
                    stage: entry.stage_raw() as u8,
                    assume_valid: entry.flags.contains(Flags::ASSUME_VALID),
                    skip_worktree: entry.flags.contains(Flags::SKIP_WORKTREE),
                    intent_to_add: entry.flags.contains(Flags::INTENT_TO_ADD),
                    path: entry.path(&file).to_vec(),
                }
            })
            .collect();
        let version = match file.version() {
            gix::index::Version::V2 => 2,
            gix::index::Version::V3 => 3,
            gix::index::Version::V4 => 4,
        };
        // The library reads the resolve-undo extension without giving it
        // out: it is read here from the file.
        let mut resolve_undo = None;
        if file.resolve_undo().is_some() {
            let bytes = std::fs::read(path).map_err(|source| Error::Io {
                path: path.to_path_buf(),
                source,
            })?;
            let hash = self.inner.object_hash().len_in_bytes();
            resolve_undo =
                raw_extension(&bytes, hash, b"REUC").and_then(|data| resolve_undo_of(data, hash));
        }
        Ok(Index {
            path: path.to_path_buf(),
            version,
            entries,
            tree: file.tree().map(CacheTree::from_library),
            written: file_time(path),
            resolve_undo,
            seen,
        })
    }

    /// Whether a shared part of a split index (`sharedindex.<id>`) is in the
    /// directory of the repository or beside the index file at `path`, the
    /// places Git reads it from.
    fn shared_index_beside(&self, path: &Path) -> bool {
        let shared = |directory: &Path| {
            std::fs::read_dir(directory).is_ok_and(|entries| {
                entries.flatten().any(|entry| {
                    entry
                        .file_name()
                        .as_encoded_bytes()
                        .starts_with(b"sharedindex.")
                })
            })
        };
        shared(self.inner.git_dir()) || path.parent().is_some_and(shared)
    }

    /// `attempt`, a read of an index for a write and its write, made again
    /// where another process wrote the index between the two
    /// ([`Error::IndexChanged`]): `git` holds the lock of the index from
    /// its read on, which no other write passes; the program holds it for
    /// the write alone, so that an interrupt leaves it behind for no longer
    /// than one write. Five times at most.
    pub(super) fn retried<T>(&self, mut attempt: impl FnMut() -> Result<T>) -> Result<T> {
        let mut left = 5;
        loop {
            match attempt() {
                Err(Error::IndexChanged { .. }) if left > 1 => left -= 1,
                other => return other,
            }
        }
    }

    /// Writes `index` whole to its file, as `write_locked_index` does:
    /// through `<file>.lock`, which must not be there, renamed into place.
    pub(super) fn write_index(&self, index: &Index) -> Result<()> {
        // `git` runs this hook after every write of an index, a private one
        // as well. Nothing here runs hooks.
        let facts = self.facts();
        if let Some(hook) = facts.hook("post-index-change", &self.root, self.common_dir()) {
            return unsupported(format!(
                "a post-index-change hook ({hook}), which an in-process write of an index \
                 cannot run"
            ));
        }
        let hash = self.inner.object_hash();
        let extended = index.entries.iter().any(Entry::extended);
        let version: u32 = match index.version {
            4 => 4,
            _ if extended => 3,
            _ => 2,
        };
        let mut out = Vec::with_capacity(64 + index.entries.len() * 80);
        out.extend_from_slice(b"DIRC");
        out.extend_from_slice(&version.to_be_bytes());
        let count = u32::try_from(index.entries.len())
            .map_err(|_| Error::message("too many entries for a Git index"))?;
        out.extend_from_slice(&count.to_be_bytes());
        let mut previous: &[u8] = &[];
        for entry in &index.entries {
            let start = out.len();
            let mut stat = entry.stat;
            // An entry whose file changed in the second the index was
            // written in may look clean to Git; it reads the file again
            // where the size does not match (`ce_smudge_racily_clean_entry`).
            // Git compares the seconds alone (`is_racy_stat` without
            // `USE_NSEC`, as Git is built), and so do its later reads.
            if let Some((seconds, _)) = index.written
                && seconds != 0
                && entry.mode != MODE_GITLINK
                && u64::from(stat[2]) >= seconds
            {
                stat[8] = 0;
            }
            for value in &stat[..4] {
                out.extend_from_slice(&value.to_be_bytes());
            }
            for value in [stat[4], stat[5], entry.mode, stat[6], stat[7], stat[8]] {
                out.extend_from_slice(&value.to_be_bytes());
            }
            out.extend_from_slice(entry.id.as_bytes());
            let mut flags = (u16::from(entry.stage) & 3) << 12;
            flags |= entry.path.len().min(0xfff) as u16;
            if entry.assume_valid {
                flags |= 0x8000;
            }
            if entry.extended() {
                flags |= 0x4000;
            }
            out.extend_from_slice(&flags.to_be_bytes());
            if entry.extended() {
                let mut more: u16 = 0;
                if entry.skip_worktree {
                    more |= 0x4000;
                }
                if entry.intent_to_add {
                    more |= 0x2000;
                }
                out.extend_from_slice(&more.to_be_bytes());
            }
            if version == 4 {
                let common = previous
                    .iter()
                    .zip(&entry.path)
                    .take_while(|(one, two)| one == two)
                    .count();
                put_varint(&mut out, previous.len() - common);
                out.extend_from_slice(&entry.path[common..]);
                out.push(0);
                previous = &entry.path;
            } else {
                out.extend_from_slice(&entry.path);
                // At least one NUL, up to a multiple of eight.
                let length = out.len() - start;
                out.resize(start + ((length + 8) & !7), 0);
            }
        }
        if let Some(tree) = &index.tree {
            let mut data = Vec::new();
            tree.write(&mut data);
            out.extend_from_slice(b"TREE");
            out.extend_from_slice(&(data.len() as u32).to_be_bytes());
            out.extend_from_slice(&data);
        }
        if let Some(undo) = &index.resolve_undo {
            let mut data = Vec::new();
            for resolved in undo {
                data.extend_from_slice(&resolved.path);
                data.push(0);
                for stage in &resolved.stages {
                    let mode = stage.map_or(0, |(mode, _)| mode);
                    data.extend_from_slice(format!("{mode:o}").as_bytes());
                    data.push(0);
                }
                for (_, id) in resolved.stages.iter().flatten() {
                    data.extend_from_slice(id.as_bytes());
                }
            }
            out.extend_from_slice(b"REUC");
            out.extend_from_slice(&(data.len() as u32).to_be_bytes());
            out.extend_from_slice(&data);
        }
        // The checksum is written also where `index.skipHash` or
        // `feature.manyFiles` let Git 2.40 and later leave zeros: every
        // release reads it, and `git fsck` of an earlier one would take
        // zeros for damage.
        let mut hasher = gix::hash::hasher(hash);
        hasher.update(&out);
        let checksum = hasher
            .try_finalize()
            .map_err(|error| Error::message(format!("cannot hash the Git index: {error}")))?;
        out.extend_from_slice(checksum.as_bytes());
        let permissions = self.inner.refs.shared_repository_permissions;
        let mut lock = gix::lock::File::acquire_to_update_resource(
            &index.path,
            gix::lock::acquire::Fail::Immediately,
            None,
            permissions,
        )
        .map_err(|error| {
            if lock_file(&index.path).exists() {
                return locked(&index.path);
            }
            Error::message(format!(
                "Unable to create '{}.lock': {error}",
                index.path.display()
            ))
        })?;
        // Under the lock: a file another process wrote since it was read
        // would lose that write. The lock goes with `lock` where it fails.
        if seen(&index.path, hash)? != index.seen {
            return Err(Error::IndexChanged {
                path: index.path.clone(),
            });
        }
        use std::io::Write;
        lock.write_all(&out).map_err(|source| Error::Io {
            path: index.path.clone(),
            source,
        })?;
        lock.commit().map_err(|error| Error::Io {
            path: index.path.clone(),
            source: error.error,
        })?;
        Ok(())
    }

    /// The entries of the tree `tree` with their full paths, as an index
    /// holds them: in the order of their paths, which is the one of the
    /// trees, and without the trees themselves.
    pub(super) fn tree_files(&self, tree: gix::ObjectId) -> Result<Vec<Entry>> {
        self.tree_files_beside(tree, None, &mut Vec::new())
    }

    /// The files of `tree` as `git diff --cached` reads them beside an
    /// index whose cache of trees is `cache`: a directory for which the
    /// cache holds the same tree and a count of entries is not read but
    /// named in `same`, ending in a slash, because `git` takes every entry
    /// of the index below it for unchanged without looking at one
    /// (`cache_tree_matches_traversal`, in `unpack_callback`).
    pub(super) fn tree_files_beside(
        &self,
        tree: gix::ObjectId,
        cache: Option<&gix::index::extension::Tree>,
        same: &mut Vec<Vec<u8>>,
    ) -> Result<Vec<Entry>> {
        let mut found = Vec::new();
        self.collect_files(tree, cache, &mut Vec::new(), 0, &mut found, same)?;
        Ok(found)
    }

    fn collect_files(
        &self,
        tree: gix::ObjectId,
        cache: Option<&gix::index::extension::Tree>,
        path: &mut Vec<u8>,
        depth: usize,
        found: &mut Vec<Entry>,
        same: &mut Vec<Vec<u8>>,
    ) -> Result<()> {
        if depth > TREE_DEPTH {
            return too_deep();
        }
        let below: HashMap<&[u8], &gix::index::extension::Tree> = cache
            .map(|cache| {
                cache
                    .children
                    .iter()
                    .map(|child| (child.name.as_slice(), child))
                    .collect()
            })
            .unwrap_or_default();
        for entry in self.tree(tree)? {
            let start = path.len();
            path.extend_from_slice(&entry.name);
            if entry.kind == EntryKind::Tree {
                path.push(b'/');
                let node = below.get(entry.name.as_slice()).copied();
                match node {
                    Some(node)
                        if node.num_entries.is_some_and(|count| count > 0)
                            && node.id == entry.id =>
                    {
                        same.push(path.clone());
                    }
                    _ => self.collect_files(entry.id, node, path, depth + 1, found, same)?,
                }
            } else {
                found.push(Entry::new(kind_mode(entry.kind), entry.id, path.clone()));
            }
            path.truncate(start);
        }
        Ok(())
    }

    /// The cache of trees `prime_cache_tree` makes from a tree.
    fn primed(&self, tree: gix::ObjectId, name: &[u8], depth: usize) -> Result<CacheTree> {
        if depth > TREE_DEPTH {
            return too_deep();
        }
        let mut node = CacheTree::new(name);
        let mut count = 0u32;
        for entry in self.tree(tree)? {
            if entry.kind == EntryKind::Tree {
                let child = self.primed(entry.id, &entry.name, depth + 1)?;
                count += child.count.unwrap_or(0);
                match node.position(&entry.name) {
                    Ok(found) => node.children[found] = child,
                    Err(free) => node.children.insert(free, child),
                }
            } else {
                count += 1;
            }
        }
        node.count = Some(count);
        node.id = Some(tree);
        Ok(node)
    }

    /// Fails as `verify_path` refuses a path Git does not put in an index.
    pub(super) fn checked_path(&self, path: &[u8], mode: u32) -> Result<()> {
        let facts = self.facts();
        let options = gix::validate::path::component::Options {
            protect_windows: false,
            protect_hfs: facts
                .boolean("core.protectHFS")
                .map_err(Error::message)?
                .unwrap_or(cfg!(target_os = "macos")),
            protect_ntfs: facts
                .boolean("core.protectNTFS")
                .map_err(Error::message)?
                .unwrap_or(true),
        };
        let link = (mode == MODE_LINK).then_some(gix::validate::path::component::Mode::Symlink);
        let components: Vec<&[u8]> = path.split(|byte| *byte == b'/').collect();
        let last = components.len() - 1;
        let valid = !path.is_empty()
            && components.iter().enumerate().all(|(at, component)| {
                gix::validate::path::component(
                    (*component).into(),
                    if at == last { link } else { None },
                    options,
                )
                .is_ok()
            });
        if valid {
            Ok(())
        } else {
            failed(format!("invalid path '{}'", String::from_utf8_lossy(path)))
        }
    }

    /// `git read-tree <tree>` into the index file at `path`, which becomes
    /// the tree's entries, knowing nothing about the work tree, with its
    /// cache of trees.
    pub(in crate::git) fn read_tree_into(&self, path: &Path, tree: &str) -> Result<()> {
        self.retried(|| self.read_tree_once(path, tree))
    }

    fn read_tree_once(&self, path: &Path, tree: &str) -> Result<()> {
        let tree = self.root_tree(tree)?;
        let entries = self.tree_files(tree)?;
        for entry in &entries {
            self.checked_path(&entry.path, entry.mode)?;
        }
        // What the file held before goes; its format stays, as for `git`.
        let mut index = self.index_for_write(path)?;
        index.entries = entries;
        index.tree = Some(self.primed(tree, b"", 0)?);
        index.written = None;
        index.resolve_undo = None;
        self.write_index(&index)
    }

    /// `git read-tree --reset <tree>` on the index of the checkout: the
    /// tree's entries, those equal to the index's keeping what Git knew
    /// about their files, with the tree's cache of trees.
    pub(in crate::git) fn reset_index(&self, tree: &str) -> Result<()> {
        self.retried(|| self.reset_index_once(tree))
    }

    fn reset_index_once(&self, tree: &str) -> Result<()> {
        let tree = self.root_tree(tree)?;
        let path = self.index_path();
        let mut index = self.index_for_write(&path)?;
        self.refuse_sparse_checkout()?;
        let recurse = self
            .facts()
            .boolean("submodule.recurse")
            .map_err(Error::message)?
            .unwrap_or(false);
        // An unresolved path is replaced whole by the tree's entry.
        let mut old = std::mem::take(&mut index.entries);
        old.retain(|entry| entry.stage == 0);
        let mut old = old.into_iter().peekable();
        let mut entries = Vec::new();
        for entry in self.tree_files(tree)? {
            self.checked_path(&entry.path, entry.mode)?;
            while old
                .peek()
                .is_some_and(|kept| kept.path.as_slice() < entry.path.as_slice())
            {
                old.next();
            }
            let same = old.peek().is_some_and(|kept| kept.path == entry.path);
            match old.peek() {
                // An equal entry keeps what Git knew about its file, and
                // its marks.
                Some(kept) if same && kept.mode == entry.mode && kept.id == entry.id => {
                    entries.push(old.next().expect("peeked"));
                }
                Some(kept) if same && (kept.assume_valid || kept.skip_worktree) => {
                    return refused_flags(kept);
                }
                _ => {
                    if recurse && entry.mode == MODE_GITLINK {
                        return unsupported(format!(
                            "submodule.recurse with the submodule {} changed, which Git \
                             checks by running itself in the submodule",
                            String::from_utf8_lossy(&entry.path)
                        ));
                    }
                    entries.push(entry);
                }
            }
        }
        index.entries = entries;
        index.tree = Some(self.primed(tree, b"", 0)?);
        index.resolve_undo = None;
        self.write_index(&index)
    }

    /// Refuses a checkout whose index Git reads through sparse patterns.
    pub(super) fn refuse_sparse_checkout(&self) -> Result<()> {
        let sparse = self
            .facts()
            .boolean("core.sparseCheckout")
            .map_err(Error::message)?
            .unwrap_or(false);
        if sparse {
            return unsupported(
                "a sparse checkout (core.sparseCheckout), whose patterns decide the entries Git \
                 marks to skip",
            );
        }
        Ok(())
    }

    /// `git update-index --add --cacheinfo <mode>,<id>,<path>` on the index
    /// file at `path`.
    pub(in crate::git) fn stage_entry(
        &self,
        path: &Path,
        mode: &str,
        id: &str,
        file: &str,
    ) -> Result<()> {
        self.retried(|| self.stage_entry_once(path, mode, id, file))
    }

    fn stage_entry_once(&self, path: &Path, mode: &str, id: &str, file: &str) -> Result<()> {
        let refused = |why: &str| -> Result<()> {
            failed(format!(
                "git update-index: --cacheinfo cannot add {file}: {why}"
            ))
        };
        let Some(mode) = u32::from_str_radix(mode, 8).ok().filter(|mode| *mode != 0) else {
            return refused("invalid mode");
        };
        let Some(id) = self.id(id) else {
            return refused("invalid object ID");
        };
        let mode = index_mode(mode);
        if self.checked_path(file.as_bytes(), mode).is_err() {
            return refused("invalid path");
        }
        let mut index = self.index_for_write(path)?;
        let name = file.as_bytes();
        if let Some(tree) = &mut index.tree {
            tree.invalidate(name);
        }
        let entry = Entry::new(mode, id, name.to_vec());
        // An entry at stage 0 of the path is replaced.
        if let Some(found) = index
            .entries
            .iter_mut()
            .find(|kept| kept.path == name && kept.stage == 0)
        {
            *found = entry;
            return self.write_index(&index);
        }
        // The sides of an unresolved merge go.
        index.remove_path(name);
        // A file where the index has a directory, or below one of its
        // files, is refused without `--replace`.
        let mut directory = name.to_vec();
        directory.push(b'/');
        let below = index
            .entries
            .iter()
            .any(|kept| kept.stage == 0 && kept.path.starts_with(&directory));
        let above = (1..name.len()).any(|at| {
            name[at] == b'/'
                && index
                    .entries
                    .iter()
                    .any(|kept| kept.stage == 0 && kept.path == name[..at])
        });
        if below || above {
            return refused("it appears as both a file and as a directory");
        }
        let at = index
            .entries
            .partition_point(|kept| kept.order(&entry) == Ordering::Less);
        index.entries.insert(at, entry);
        self.write_index(&index)
    }

    /// `git update-index --force-remove -z --stdin` on the index file at
    /// `path`: each path given goes, at every stage, also one the index
    /// does not hold.
    pub(in crate::git) fn unstage(&self, path: &Path, files: &[&str]) -> Result<()> {
        // `git` passes over a path it would not store, with a line.
        let names: std::collections::HashSet<&[u8]> = files
            .iter()
            .map(|file| file.as_bytes())
            .filter(|name| self.checked_path(name, MODE_FILE).is_ok())
            .collect();
        self.retried(|| {
            let mut index = self.index_for_write(path)?;
            if let Some(tree) = &mut index.tree {
                for name in &names {
                    tree.invalidate(name);
                }
            }
            let (gone, kept): (Vec<Entry>, Vec<Entry>) = std::mem::take(&mut index.entries)
                .into_iter()
                .partition(|entry| names.contains(entry.path.as_slice()));
            index.entries = kept;
            for entry in &gone {
                index.leaving(entry);
            }
            // Git writes the index only where it changed, which a cache of
            // trees does as soon as it is there: it is invalidated.
            if gone.is_empty() && index.tree.is_none() {
                return Ok(());
            }
            self.write_index(&index)
        })
    }

    /// `git write-tree` on the index file at `path`: the tree of its
    /// entries, written with every tree below it, and the cache of trees
    /// written back where it was not valid throughout.
    pub(in crate::git) fn write_tree(&self, path: &Path) -> Result<String> {
        // `git write-tree` takes the lock of the index before it reads it,
        // and stops where it cannot.
        if lock_file(path).exists() {
            return Err(locked(path));
        }
        let mut index = self.index_for_write(path)?;
        if let Some(tree) = &index.tree
            && self.fully_valid(tree)?
            && let Some(id) = tree.id
        {
            return Ok(id.to_hex().to_string());
        }
        let mut problems = Vec::new();
        for entry in index.entries.iter().filter(|entry| entry.stage != 0) {
            problems.push(format!(
                "{}: unmerged ({})",
                String::from_utf8_lossy(&entry.path),
                entry.id
            ));
        }
        if problems.is_empty() {
            for pair in index.entries.windows(2) {
                let (this, next) = (&pair[0].path, &pair[1].path);
                if this.len() < next.len() && next[this.len()] == b'/' && next.starts_with(this) {
                    problems.push(format!(
                        "You have both {} and {}",
                        String::from_utf8_lossy(this),
                        String::from_utf8_lossy(next)
                    ));
                }
            }
        }
        if !problems.is_empty() {
            problems.truncate(10);
            return failed(format!(
                "git-write-tree: error building trees: {}",
                problems.join("; ")
            ));
        }
        let mut tree = index.tree.take().unwrap_or_else(|| CacheTree::new(b""));
        self.update_one(&mut tree, &index.entries, b"")?;
        let id = tree.id.expect("a tree updated has its ID");
        index.tree = Some(tree);
        // As for `git`, an index that cannot be written back costs only
        // the time of the next write of trees.
        let _ = self.write_index(&index);
        Ok(id.to_hex().to_string())
    }

    /// Whether the object is stored, the empty tree being built in.
    fn stored(&self, id: gix::ObjectId) -> Result<bool> {
        Ok(id.is_empty_tree() || self.header(id)?.is_some())
    }

    fn fully_valid(&self, tree: &CacheTree) -> Result<bool> {
        let (Some(_), Some(id)) = (tree.count, tree.id) else {
            return Ok(false);
        };
        if !self.stored(id)? {
            return Ok(false);
        }
        for child in &tree.children {
            if !self.fully_valid(child)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// `update_one` of Git's `cache-tree.c`: brings `node`, the tree of the
    /// directory `base`, up to date with `entries`, which begin with the
    /// entries below `base`, writing each tree that is not valid, and gives
    /// how many entries are below `base`.
    fn update_one(&self, node: &mut CacheTree, entries: &[Entry], base: &[u8]) -> Result<usize> {
        if let (Some(count), Some(id)) = (node.count, node.id)
            && self.stored(id)?
        {
            return Ok(count as usize);
        }
        let below = |entry: &Entry| entry.path.len() > base.len() && entry.path.starts_with(base);
        // The trees of the directories, each brought up to date first.
        let mut counts: std::collections::HashMap<Vec<u8>, usize> =
            std::collections::HashMap::new();
        let mut at = 0;
        while at < entries.len() && below(&entries[at]) {
            let rest = &entries[at].path[base.len()..];
            let Some(slash) = rest.iter().position(|byte| *byte == b'/') else {
                at += 1;
                continue;
            };
            let name = rest[..slash].to_vec();
            let directory = &entries[at].path[..base.len() + slash + 1];
            let child = node.child(&name);
            let count = self.update_one(child, &entries[at..], directory)?;
            if count == 0 {
                return failed("index cache-tree records empty sub-tree");
            }
            at += count;
            counts.insert(name, count);
        }
        // A directory that no entry is below any longer goes.
        node.children
            .retain(|child| counts.contains_key(&child.name));
        let mut buffer = Vec::new();
        let mut invalid = false;
        let mut at = 0;
        while at < entries.len() && below(&entries[at]) {
            let entry = &entries[at];
            let rest = &entry.path[base.len()..];
            let (mode, name, id, directory, holds_intent) =
                match rest.iter().position(|byte| *byte == b'/') {
                    Some(slash) => {
                        let name = &rest[..slash];
                        let child = &node.children[node.position(name).expect("updated above")];
                        at += counts[name];
                        let holds_intent = child.count.is_none();
                        let id = child.id.expect("a tree updated has its ID");
                        (MODE_TREE, name, id, true, holds_intent)
                    }
                    None => {
                        at += 1;
                        (entry.mode, rest, entry.id, false, false)
                    }
                };
            if holds_intent {
                invalid = true;
            }
            if id.is_null() || (mode != MODE_GITLINK && !self.stored(id)?) {
                return failed(format!(
                    "invalid object {mode:06o} {id} for '{}{}'",
                    String::from_utf8_lossy(base),
                    String::from_utf8_lossy(name)
                ));
            }
            // An entry added with intent to add is not part of a tree.
            if !directory && entry.intent_to_add {
                invalid = true;
                continue;
            }
            if holds_intent && id.is_empty_tree() {
                continue;
            }
            buffer.extend_from_slice(format!("{mode:o} ").as_bytes());
            buffer.extend_from_slice(name);
            buffer.push(0);
            buffer.extend_from_slice(id.as_bytes());
        }
        let written = self.write_object("tree", &buffer)?;
        node.id = Some(self.id(&written).expect("an ID the library wrote"));
        node.count = (!invalid).then_some(at as u32);
        Ok(at)
    }
}

fn refused_flags<T>(entry: &Entry) -> Result<T> {
    unsupported(format!(
        "the index entry of {} is marked {}, which Git checks against the work tree before \
         it replaces the entry",
        String::from_utf8_lossy(&entry.path),
        if entry.assume_valid {
            "assume-unchanged"
        } else {
            "skip-worktree"
        }
    ))
}

impl Repo {
    /// `git reset -q <tree> -- <pathspecs>` on the index file at `index` or
    /// the checkout's; with `must_match`, `git restore --source <tree>
    /// --staged -- <pathspecs>`, which also fails for a pathspec that
    /// selects nothing. The entries the pathspecs select become the
    /// tree's: an entry equal to the tree's stays as it is, the others are
    /// replaced or go, and a file of the tree replaces what stands in its
    /// way. A changed entry knows nothing about its file: Git would look at
    /// the work tree again afterwards, which only spares it that look.
    pub(in crate::git) fn reset_paths(
        &self,
        index: Option<&Path>,
        tree: &str,
        pathspecs: &[String],
        must_match: bool,
    ) -> Result<()> {
        self.retried(|| self.reset_paths_once(index, tree, pathspecs, must_match))
    }

    fn reset_paths_once(
        &self,
        index: Option<&Path>,
        tree: &str,
        pathspecs: &[String],
        must_match: bool,
    ) -> Result<()> {
        let path = match index {
            Some(index) => self.root.join(index),
            None => {
                self.refuse_sparse_checkout()?;
                self.index_path()
            }
        };
        let tree = self.root_tree(tree)?;
        let mut index = self.index_for_write(&path)?;
        let files = self.tree_files(tree)?;
        let matcher = |pathspecs: &[String]| -> Result<_> {
            let mut search = super::pathspec_search(&self.root, pathspecs, false)?;
            Ok(move |path: &[u8], mode: u32| match search.as_mut() {
                None => true,
                Some(search) => search
                    .pattern_matching_relative_path(
                        path.into(),
                        Some(mode == MODE_GITLINK),
                        &mut |_, _, _, _| false,
                    )
                    .is_some_and(|found| !found.is_excluded()),
            })
        };
        if must_match {
            for pathspec in pathspecs {
                let mut selected = matcher(std::slice::from_ref(pathspec))?;
                let matched = files
                    .iter()
                    .chain(&index.entries)
                    .any(|entry| selected(&entry.path, entry.mode));
                if !matched {
                    return failed(format!(
                        "pathspec '{pathspec}' did not match any file(s) known to git"
                    ));
                }
            }
            // `git restore` passes over an entry outside of the sparse
            // checkout, and an unresolved path the tree does not replace
            // stops it.
            let named: std::collections::BTreeSet<&[u8]> =
                files.iter().map(|file| file.path.as_slice()).collect();
            let mut selected = matcher(pathspecs)?;
            for entry in &index.entries {
                if !selected(&entry.path, entry.mode) {
                    continue;
                }
                if entry.skip_worktree {
                    return unsupported(
                        "an entry marked skip-worktree among the paths `git restore --staged` restores",
                    );
                }
                if entry.stage != 0 && !named.contains(entry.path.as_slice()) {
                    return failed(format!(
                        "path '{}' is unmerged",
                        String::from_utf8_lossy(&entry.path)
                    ));
                }
            }
        }
        let mut selected = matcher(pathspecs)?;
        let mut wanted: std::collections::BTreeMap<Vec<u8>, Entry> = files
            .into_iter()
            .filter(|entry| selected(&entry.path, entry.mode))
            .map(|entry| (entry.path.clone(), entry))
            .collect();
        let mut entries = Vec::with_capacity(index.entries.len());
        let mut changed = Vec::new();
        for old in std::mem::take(&mut index.entries) {
            if !selected(&old.path, old.mode) {
                entries.push(old);
                continue;
            }
            let same = wanted.get(&old.path).is_some_and(|new| {
                old.stage == 0
                    && old.mode == new.mode
                    && old.id == new.id
                    && !(must_match && old.intent_to_add)
            });
            if same {
                wanted.remove(&old.path);
                entries.push(old);
                continue;
            }
            if old.assume_valid || old.skip_worktree {
                return refused_flags(&old);
            }
            index.leaving(&old);
            changed.push(old.path);
        }
        for (name, entry) in wanted {
            // What stands in the way of the file goes, as with
            // `ADD_CACHE_OK_TO_REPLACE`.
            let mut directory = name.clone();
            directory.push(b'/');
            entries.retain(|kept| {
                let parent = kept.stage == 0
                    && name.len() > kept.path.len()
                    && name[kept.path.len()] == b'/'
                    && name.starts_with(&kept.path);
                !(parent || kept.stage == 0 && kept.path.starts_with(&directory))
            });
            changed.push(name);
            entries.push(entry);
        }
        entries.sort_by(Entry::order);
        changed.sort();
        changed.dedup();
        if let Some(tree) = &mut index.tree {
            for name in &changed {
                tree.invalidate(name);
            }
        }
        index.entries = entries;
        self.write_index(&index)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::GitRepo;
    use crate::git::library::Purpose;

    fn names(repo: &Repo, path: &Path) -> Vec<String> {
        let index = repo.index_for_write(path).unwrap();
        let names = index.entries.iter().map(|entry| &entry.path);
        names
            .map(|name| String::from_utf8_lossy(name).into_owned())
            .collect()
    }

    /// An index that another process writes between the read of a write
    /// and the write is not written over: the write fails under the lock,
    /// which it leaves, and the update is made again from a new read.
    #[test]
    fn an_index_written_meanwhile_is_read_again() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let git = GitRepo::init_with_ref_files(root);
        let blob = git.write_blob(b"content\n").unwrap();
        let repo = Repo::open(root, Purpose::Unreplaced).unwrap();
        let path = root.join(".git/private-index");
        repo.stage_entry(&path, "100644", &blob, "one.txt").unwrap();

        let index = repo.index_for_write(&path).unwrap();
        repo.stage_entry(&path, "100644", &blob, "two.txt").unwrap();
        let error = repo.write_index(&index).unwrap_err();
        assert!(matches!(error, Error::IndexChanged { .. }), "{error}");
        assert!(!lock_file(&path).exists());
        assert_eq!(names(&repo, &path), ["one.txt", "two.txt"]);

        let mut attempts = 0;
        repo.retried(|| {
            attempts += 1;
            let mut index = repo.index_for_write(&path)?;
            if attempts == 1 {
                repo.stage_entry(&path, "100644", &blob, "three.txt")?;
            }
            index.remove_path(b"one.txt");
            repo.write_index(&index)
        })
        .unwrap();
        assert_eq!(attempts, 2);
        assert_eq!(names(&repo, &path), ["three.txt", "two.txt"]);

        // A file that keeps changing stops the update after five reads.
        let mut attempts = 0;
        let error = repo
            .retried(|| {
                attempts += 1;
                let index = repo.index_for_write(&path)?;
                let name = format!("again-{attempts}.txt");
                repo.stage_entry(&path, "100644", &blob, &name)?;
                repo.write_index(&index)
            })
            .unwrap_err();
        assert!(matches!(error, Error::IndexChanged { .. }), "{error}");
        assert_eq!(attempts, 5);
    }

    /// A file of a split index is told from its extension `link`, whatever
    /// the library makes of it.
    #[test]
    fn a_split_index_is_told_from_its_file() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let git = GitRepo::init_with_ref_files(root);
        std::fs::write(root.join("file.txt"), "content\n").unwrap();
        git.run(["add", "file.txt"]).unwrap();
        let index = root.join(".git/index");
        let hash = gix::hash::Kind::Sha1.len_in_bytes();
        assert!(!split(&std::fs::read(&index).unwrap(), hash));
        git.run(["update-index", "--split-index"]).unwrap();
        assert!(split(&std::fs::read(&index).unwrap(), hash));
        let repo = Repo::open(root, Purpose::Unreplaced).unwrap();
        assert!(repo.shared_index_beside(&index));
        let error = repo.index_for_write(&index).unwrap_err().to_string();
        assert!(error.contains("a split index"), "{error}");
        git.run(["update-index", "--no-split-index"]).unwrap();
        assert!(!split(&std::fs::read(&index).unwrap(), hash));
        assert_eq!(names(&repo, &index), ["file.txt"]);
    }
}
