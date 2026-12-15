//! `git add -A` of the paths pathspecs read from a file select, into an
//! index file, as `builtin/add.c` adds them. The entries whose files
//! changed, by the stat data the index keeps or because they may have
//! changed in the second the index was written, are hashed again through
//! the filters, or go where their files went; an unresolved path becomes
//! the file of the work tree, or goes with it. Then the files of the work
//! tree that no entry holds and no rule hides are added. A path a pathspec
//! names that a rule hides makes the command fail once all else is added
//! and written, as it makes `git add` fail. An index that did not change
//! is not written; one that did is written with the entries smudged that
//! may look clean to `git` but are not.
//!
//! The attribute files are read as `git add` reads them while it changes
//! the index: an attribute file the work tree lost is taken out of the
//! index, and the directories that read it from the index after that do
//! not find it. Under `core.ignoreCase` a new file takes the case of the
//! directories the index already has, and the case of an entry whose name
//! differs from it only in case.
//!
//! The paths of the work tree are matched with each pathspec as it is
//! written. `git` cuts what the pathspecs that do not exclude share from
//! each path and from every exclusion too, so that an exclusion outside
//! that part can drop a path it does not name, or read past its own end;
//! this is not done here.
//!
//! What `git add` would record as a submodule, a repository of its own in
//! the work tree whose `HEAD` it reads, is refused, as is a sparse
//! checkout, whose paths it passes over, and a choice `git` leaves to the
//! order of its threads or of its hash table: which of several entries
//! that differ only in case stands for a file, and how a directory the
//! index spells in several ways is spelled in an index of
//! [`THREADED_NAMES`] entries or more. So are pathspecs whose answer
//! depends on the version of Git: newer Git passes over a pathspec for
//! the entries after one it named exactly, so that an exclusion naming
//! an unresolved path drops only its first stage and the others resolve
//! it, where Git 2.39 leaves the path as it is.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;

use super::super::facts::boolean_of;
use super::filters::{Converter, Unindexed};
use super::index_writes::{Entry, Index};
use super::pathspec::{Asked, Pathspec};
use super::status::{
    DATA_CHANGED, Examination, Found, Kept, created_mode, last_boolean, munged_size, stat_of,
};
use super::walk::{Flags, Tracked, Walk};
use super::{Repo, failed, in_tree, unsupported};
use crate::error::{Error, Result};

const S_IFMT: u32 = 0o170000;
const S_IFREG: u32 = 0o100000;
const S_IFLNK: u32 = 0o120000;
const S_IFDIR: u32 = 0o040000;
const MODE_GITLINK: u32 = 0o160000;

/// From this many entries on, `git` builds its table of directories in
/// several threads (`lazy_init_name_hash`, twice `LAZY_THREAD_COST`).
const THREADED_NAMES: usize = 4000;

/// `has_symlink_leading_path`: whether a directory that leads to `path` is
/// a symbolic link, up to the first that is missing or no directory.
fn beyond_link(root: &Path, path: &[u8]) -> Result<bool> {
    for (at, byte) in path.iter().enumerate() {
        if *byte != b'/' || at == 0 {
            continue;
        }
        match in_tree(root, &path[..at])?.symlink_metadata() {
            Ok(found) if found.file_type().is_symlink() => return Ok(true),
            Ok(found) if found.is_dir() => {}
            _ => return Ok(false),
        }
    }
    Ok(false)
}

/// What the index keeps of a file: the seconds and nanoseconds of the
/// change and of the modification, the device, the inode, the owner, the
/// group and the size, each cut to 32 bits.
#[cfg(unix)]
fn kept_stat(found: &std::fs::Metadata) -> [u32; 9] {
    use std::os::unix::fs::MetadataExt;
    [
        found.ctime() as u32,
        found.ctime_nsec() as u32,
        found.mtime() as u32,
        found.mtime_nsec() as u32,
        found.dev() as u32,
        found.ino() as u32,
        found.uid(),
        found.gid(),
        munged_size(found.size()),
    ]
}

#[cfg(not(unix))]
fn kept_stat(found: &std::fs::Metadata) -> [u32; 9] {
    let since = found
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .unwrap_or_default();
    let (seconds, nanoseconds) = (since.as_secs() as u32, since.subsec_nanos());
    let size = munged_size(found.len());
    [seconds, nanoseconds, seconds, nanoseconds, 0, 0, 0, 0, size]
}

/// An entry as the comparison with the work tree reads it.
pub(super) fn kept(entry: &Entry) -> Kept<'_> {
    use gix::index::entry::stat::Time;
    let [
        ctime,
        ctime_nsec,
        mtime,
        mtime_nsec,
        dev,
        ino,
        uid,
        gid,
        size,
    ] = entry.stat;
    Kept {
        path: &entry.path,
        mode: entry.mode,
        id: entry.id,
        stat: gix::index::entry::Stat {
            mtime: Time {
                secs: mtime,
                nsecs: mtime_nsec,
            },
            ctime: Time {
                secs: ctime,
                nsecs: ctime_nsec,
            },
            dev,
            ino,
            uid,
            gid,
            size,
        },
    }
}

fn is_attributes_file(path: &[u8]) -> bool {
    path == b".gitattributes" || path.ends_with(b"/.gitattributes")
}

fn shown(path: &[u8]) -> String {
    String::from_utf8_lossy(path).into_owned()
}

fn parent(key: &[u8]) -> Option<Vec<u8>> {
    key.iter()
        .rposition(|byte| *byte == b'/')
        .map(|at| key[..at].to_vec())
}

/// The directories of the index as `git`'s table of names keeps them under
/// `core.ignoreCase`: by their names folded to lower case, each with the
/// name of the entry that brought it in and how many entries and
/// directories are directly below it.
#[derive(Default)]
struct Directories {
    known: HashMap<Vec<u8>, (Vec<u8>, usize)>,
    /// Directories the index spells in more than one way where `git`
    /// builds the table in threads: which spelling it keeps is not known.
    unsettled: std::collections::HashSet<Vec<u8>>,
}

impl Directories {
    /// The table `git` builds from the entries of an index.
    fn of<'a>(names: impl ExactSizeIterator<Item = &'a [u8]>) -> Self {
        let threaded = names.len() >= THREADED_NAMES;
        let mut directories = Directories::default();
        for name in names {
            if threaded {
                for (at, byte) in name.iter().enumerate() {
                    if *byte != b'/' {
                        continue;
                    }
                    let key = name[..at].to_ascii_lowercase();
                    if let Some((spelled, _)) = directories.known.get(&key)
                        && spelled[..] != name[..at]
                    {
                        directories.unsettled.insert(key);
                    }
                }
            }
            directories.add(name);
        }
        directories
    }

    /// `hash_dir_entry`: the key of the directory of `name`, made with
    /// those that lead to it where they are missing.
    fn directory_of(&mut self, name: &[u8]) -> Option<Vec<u8>> {
        let end = name.iter().rposition(|byte| *byte == b'/')?;
        let key = name[..end].to_ascii_lowercase();
        if !self.known.contains_key(&key) {
            self.known.insert(key.clone(), (name[..end].to_vec(), 0));
            self.directory_of(&name[..end]);
        }
        Some(key)
    }

    /// `add_dir_entry` for an entry at `name`.
    fn add(&mut self, name: &[u8]) {
        let mut key = self.directory_of(name);
        while let Some(at) = key {
            let found = self.known.get_mut(&at).expect("made above");
            found.1 += 1;
            if found.1 > 1 {
                break;
            }
            key = parent(&at);
        }
    }

    /// `remove_dir_entry` for an entry at `name`.
    fn remove(&mut self, name: &[u8]) {
        let mut key = self.directory_of(name);
        while let Some(at) = key {
            let found = self.known.get_mut(&at).expect("made above");
            found.1 = found.1.saturating_sub(1);
            if found.1 > 0 {
                break;
            }
            self.known.remove(&at);
            self.unsettled.remove(&at);
            key = parent(&at);
        }
    }

    /// `adjust_dirname_case`: `name` with each directory the index knows
    /// spelled as the index spells it.
    fn adjusted(&self, name: &[u8]) -> Result<Vec<u8>> {
        let mut name = name.to_vec();
        let mut start = 0;
        for at in 0..name.len() {
            if name[at] != b'/' {
                continue;
            }
            let key = name[..at].to_ascii_lowercase();
            let Some((spelled, _)) = self.known.get(&key) else {
                continue;
            };
            if self.unsettled.contains(&key) {
                return unsupported(format!(
                    "a directory spelled in more than one way by the entries of an index of \
                     {THREADED_NAMES} entries or more under core.ignoreCase ({}), whose \
                     spelling `git add` gives a new file in it by the order of its threads",
                    shown(spelled)
                ));
            }
            let segment = spelled[start..at].to_vec();
            name[start..at].copy_from_slice(&segment);
            start = at + 1;
        }
        Ok(name)
    }
}

/// An entry as `git add` holds it while it works.
struct Held {
    entry: Entry,
    /// `CE_UPTODATE`: found as its file is, and not looked at again when
    /// the index is written.
    uptodate: bool,
    /// `CE_ADDED`: added by this command, or found as its file is.
    added: bool,
}

/// The entries by name and stage, the order of the index.
type Key = (Vec<u8>, u8);

fn key(name: &[u8], stage: u8) -> Key {
    (name.to_vec(), stage)
}

/// One `git add -A`.
struct Adding<'r> {
    repo: &'r Repo,
    exported: &'r Path,
    /// The index read, its entries in `held` while the command works.
    index: Index,
    held: BTreeMap<Key, Held>,
    examination: Examination<'r>,
    /// `core.ignoreStat`: what is added is marked as not to be looked at.
    ignore_stat: bool,
    fold: bool,
    directories: Directories,
    /// Under `core.ignoreCase`, the names of the entries by their names
    /// folded to lower case, with how many entries have each.
    folded: HashMap<Vec<u8>, BTreeMap<Vec<u8>, usize>>,
    /// The attribute files taken out of the index.
    forgotten: Vec<Vec<u8>>,
    changed: bool,
}

impl<'r> Adding<'r> {
    /// The filters, made when a file is first converted, as `git` reads
    /// the attributes when it first looks one up.
    fn converter(&mut self) -> Result<&mut Converter<'r>> {
        if self.examination.converter.is_none() {
            let mut converter = self
                .repo
                .converter(Some(&self.index.path), Some(self.exported))?;
            converter.stack_attributes();
            for name in &self.forgotten {
                converter.forget_attributes_file(name);
            }
            self.examination.converter = Some(converter);
        }
        Ok(self.examination.converter.as_mut().expect("made above"))
    }

    /// The stages held for `name`.
    fn stages(&self, name: &[u8]) -> Vec<Key> {
        self.held
            .range(key(name, 0)..=key(name, 3))
            .map(|(at, _)| at.clone())
            .collect()
    }

    /// `set_index_entry`: `held` in the index, and in the tables of names.
    fn put(&mut self, held: Held) {
        let name = held.entry.path.clone();
        if self.fold {
            self.directories.add(&name);
            let names = self.folded.entry(name.to_ascii_lowercase()).or_default();
            *names.entry(name.clone()).or_default() += 1;
        }
        self.held.insert((name, held.entry.stage), held);
        self.changed = true;
    }

    /// `remove_index_entry_at`: the entry at `at` out of the index and the
    /// tables of names, and recorded where it is a side of an unresolved
    /// path.
    fn take(&mut self, at: &Key) -> Option<Held> {
        let held = self.held.remove(at)?;
        let name = &held.entry.path;
        if self.fold {
            self.directories.remove(name);
            let folded = name.to_ascii_lowercase();
            if let Some(names) = self.folded.get_mut(&folded) {
                if let Some(count) = names.get_mut(name) {
                    *count -= 1;
                    if *count == 0 {
                        names.remove(name);
                    }
                }
                if names.is_empty() {
                    self.folded.remove(&folded);
                }
            }
        }
        self.index.leaving(&held.entry);
        self.changed = true;
        Some(held)
    }

    /// `cache_tree_invalidate_path`.
    fn invalidate(&mut self, name: &[u8]) {
        if let Some(tree) = &mut self.index.tree {
            tree.invalidate(name);
            self.changed = true;
        }
    }

    /// The mode of the entry `index_name_pos_also_unmerged` finds for
    /// `name`: of stage 0, else of stage 2 after a stage 1, else the first.
    fn mode_also_unmerged(&self, name: &[u8]) -> Option<u32> {
        let mut stages = self.held.range(key(name, 0)..=key(name, 3));
        let (_, first) = stages.next()?;
        if first.entry.stage == 1
            && let Some((_, next)) = stages.next()
            && next.entry.stage == 2
        {
            return Some(next.entry.mode);
        }
        Some(first.entry.mode)
    }

    /// `index_file_exists`: the name of the entries that stand for `name`,
    /// under `core.ignoreCase` whatever its case.
    fn alias(&self, name: &[u8]) -> Result<Option<Vec<u8>>> {
        if !self.fold {
            return Ok((!self.stages(name).is_empty()).then(|| name.to_vec()));
        }
        let Some(names) = self.folded.get(&name.to_ascii_lowercase()) else {
            return Ok(None);
        };
        if names.len() > 1 {
            let names: Vec<String> = names.keys().map(|name| shown(name)).collect();
            return unsupported(format!(
                "entries of the index whose names differ only in case under core.ignoreCase \
                 ({}), of which `git add` takes the one its hash table gives first for the \
                 file {}",
                names.join(", "),
                shown(name)
            ));
        }
        Ok(names.keys().next().cloned())
    }

    /// `run_diff_files` as `git add` runs it: the paths of the entries
    /// that pathspecs select whose files are to be added again (`true`)
    /// or whose entries are to go (`false`), in the order of the index.
    fn compared(&mut self, pathspec: &Pathspec) -> Result<Vec<(Vec<u8>, bool)>> {
        let mut queue = Vec::new();
        let keys: Vec<Key> = self.held.keys().cloned().collect();
        // Newer `git add` keeps one record of the pathspecs this pass
        // matched, and a pathspec that matched a name exactly is passed
        // over for the entries after it: an exclusion that names an
        // unresolved path drops only its first stage there, and the
        // other stages resolve the path. Git 2.39 matches every entry
        // afresh and keeps the path as it is.
        let mut recorded = vec![0; pathspec.len()];
        // The paths compared below, looked at ahead.
        let asked: Vec<Vec<u8>> = keys
            .iter()
            .map(|key| &self.held[key].entry)
            .filter(|entry| entry.stage != 0 || !(entry.skip_worktree || entry.assume_valid))
            .filter(|entry| {
                let asked = Asked {
                    directory: entry.mode == MODE_GITLINK,
                    leading: false,
                };
                pathspec.matches_with(&entry.path, asked, None) != 0
            })
            .map(|entry| entry.path.clone())
            .collect();
        let mut asked: Vec<&[u8]> = asked.iter().map(Vec::as_slice).collect();
        asked.dedup();
        self.examination.look_ahead(keys.len(), &asked)?;
        let mut at = 0;
        while at < keys.len() {
            let entry = &self.held[&keys[at]].entry;
            let path = entry.path.clone();
            let asked = Asked {
                directory: entry.mode == MODE_GITLINK,
                leading: false,
            };
            let matched = pathspec.matches_with(&path, asked, None);
            let newer = pathspec.matches_with(&path, asked, Some(&mut recorded));
            if (matched == 0) != (newer == 0) {
                return unsupported(format!(
                    "pathspecs that named an entry before {} exactly, which newer Git \
                     passes over for it and Git 2.39 does not",
                    shown(&path)
                ));
            }
            if matched == 0 {
                at += 1;
                continue;
            }
            if entry.stage != 0 {
                let mode = entry.mode;
                at += keys[at..]
                    .iter()
                    .take_while(|(name, _)| *name == path)
                    .count();
                match self.examination.found(&path, mode)? {
                    Found::Unreadable => {}
                    Found::Removed => queue.push((path, false)),
                    Found::Present(_) => queue.push((path, true)),
                }
                continue;
            }
            let current = keys[at].clone();
            at += 1;
            if entry.skip_worktree {
                continue;
            }
            if entry.assume_valid {
                self.held.get_mut(&current).expect("held").uptodate = true;
                continue;
            }
            let mode = entry.mode;
            let found = match self.examination.found(&path, mode)? {
                Found::Unreadable => continue,
                Found::Removed => {
                    queue.push((path, false));
                    continue;
                }
                Found::Present(found) => found,
            };
            let entry = &self.held[&current].entry;
            if entry.intent_to_add {
                queue.push((path, true));
                continue;
            }
            let kept = kept(entry);
            let mut changed = self.examination.basic_changes(&kept, &found)?;
            if changed == 0 && self.examination.is_racy(&kept) {
                changed = DATA_CHANGED;
            }
            match changed {
                0 => self.held.get_mut(&current).expect("held").uptodate = true,
                _ => queue.push((path, true)),
            }
        }
        Ok(queue)
    }

    /// `remove_file_from_index`.
    fn remove(&mut self, name: &[u8]) {
        self.invalidate(name);
        for at in self.stages(name) {
            self.take(&at);
        }
        if is_attributes_file(name) {
            self.forgotten.push(name.to_vec());
            if let Some(converter) = &mut self.examination.converter {
                converter.forget_attributes_file(name);
            }
        }
    }

    /// `add_index_entry` with `ADD_CACHE_OK_TO_ADD` and
    /// `ADD_CACHE_OK_TO_REPLACE`: `Ok(Err(..))` for a path `git` does not
    /// store.
    fn insert(&mut self, entry: Entry) -> Result<std::result::Result<(), String>> {
        let name = entry.path.clone();
        self.invalidate(&name);
        let held = Held {
            uptodate: false,
            added: true,
            entry,
        };
        let here = key(&name, 0);
        if self.held.contains_key(&here) {
            self.take(&here);
            self.put(held);
            return Ok(Ok(()));
        }
        // The sides of an unresolved path go.
        for at in self.stages(&name) {
            self.take(&at);
        }
        if let Err(error) = self.repo.checked_path(&name, held.entry.mode) {
            let text = error.to_string();
            if !text.starts_with("invalid path") {
                return Err(error);
            }
            return Ok(Err(format!(
                "{text}\nunable to add '{}' to index",
                shown(&name)
            )));
        }
        // What stands in the way of the file goes: entries below it, then
        // an entry at a directory that leads to it.
        let mut below = name.clone();
        below.push(b'/');
        let in_way: Vec<Key> = self
            .held
            .range(key(&below, 0)..)
            .take_while(|((path, _), _)| path.starts_with(&below))
            .filter(|((_, stage), _)| *stage == 0)
            .map(|(at, _)| at.clone())
            .collect();
        for at in in_way {
            self.take(&at);
        }
        for (end, byte) in name.iter().enumerate() {
            if *byte == b'/' {
                self.take(&key(&name[..end], 0));
            }
        }
        self.put(held);
        Ok(Ok(()))
    }

    /// `add_file_to_index` of the file at `path`: `Ok(Err(..))` for what
    /// `git` reports as an error and, under `add.ignoreErrors`, goes on
    /// after.
    fn add(&mut self, path: &[u8]) -> Result<std::result::Result<(), String>> {
        let file = in_tree(&self.repo.root, path)?;
        let metadata = match file.symlink_metadata() {
            Ok(metadata) => metadata,
            Err(error) => return failed(format!("unable to stat '{}': {error}", shown(path))),
        };
        let found = stat_of(&metadata);
        let kind = found.mode & S_IFMT;
        if kind != S_IFREG && kind != S_IFLNK && kind != S_IFDIR {
            return Ok(Err(format!(
                "{}: can only add regular files, symbolic links or git-directories",
                shown(path)
            )));
        }
        if kind == S_IFDIR {
            self.examination.refuse_repository(path)?;
            return Ok(Err(format!(
                "'{}' does not have a commit checked out",
                shown(path)
            )));
        }
        let comparison = self.examination.comparison;
        let mode = match comparison.executable && comparison.symlinks {
            true => created_mode(found.mode),
            false => comparison.mode_beside(self.mode_also_unmerged(path), found.mode),
        };
        let mut name = match self.fold {
            true => self.directories.adjusted(path)?,
            false => path.to_vec(),
        };
        // An entry the file still matches stays as it is.
        let alias = self.alias(&name)?;
        if let Some(alias) = &alias
            && let Some(held) = self.held.get(&key(alias, 0))
        {
            let kept = kept(&held.entry);
            let mut changed = match held.entry.intent_to_add {
                true => DATA_CHANGED,
                false => self.examination.basic_changes(&kept, &found)?,
            };
            if changed == 0 && self.examination.is_racy(&kept) {
                changed = DATA_CHANGED;
            }
            if changed == 0 {
                let held = self.held.get_mut(&key(alias, 0)).expect("held");
                held.uptodate |= held.entry.mode != MODE_GITLINK;
                held.added = true;
                return Ok(Ok(()));
            }
        }
        let id = match kind {
            S_IFLNK => match std::fs::read_link(&file) {
                Ok(target) => {
                    let target = target.as_os_str().as_encoded_bytes();
                    let id = self.repo.write_object("blob", target)?;
                    self.repo.id(&id).expect("an ID the library wrote")
                }
                Err(error) => {
                    return Ok(Err(format!(
                        "readlink(\"{0}\"): {error}\nunable to index file '{0}'",
                        shown(path)
                    )));
                }
            },
            // `index_path`, with the size the file was found with.
            _ => match self
                .converter()?
                .indexed(path, Some(metadata.len()), true, true)?
            {
                Ok(id) => id,
                Err(Unindexed::Open(error)) => {
                    return Ok(Err(format!(
                        "open(\"{0}\"): {error}\nunable to index file '{0}'",
                        shown(path)
                    )));
                }
                Err(Unindexed::Read(error)) => {
                    return Ok(Err(format!(
                        "read error while indexing {0}: {error}\n{0}: failed to insert into \
                         database\nunable to index file '{0}'",
                        shown(path)
                    )));
                }
                Err(Unindexed::Short) => {
                    return Ok(Err(format!(
                        "short read while indexing {0}\n{0}: failed to insert into \
                         database\nunable to index file '{0}'",
                        shown(path)
                    )));
                }
            },
        };
        // A file that is the entry of another case takes its name.
        if let Some(alias) = alias
            && alias != name
        {
            let range = key(&alias, 0)..=key(&alias, 3);
            if self.held.range(range).any(|(_, held)| held.added) {
                return failed(format!(
                    "will not add file alias '{}' ('{}' already exists in index)",
                    shown(&name),
                    shown(&alias)
                ));
            }
            name = alias;
        }
        let entry = Entry {
            stat: kept_stat(&metadata),
            mode,
            id,
            stage: 0,
            assume_valid: self.ignore_stat,
            skip_worktree: false,
            intent_to_add: false,
            path: name.clone(),
        };
        if let Err(problem) = self.insert(entry)? {
            return Ok(Err(problem));
        }
        // `git` takes a regular file it read as up to date, and looks at
        // a link again.
        if kind == S_IFREG {
            self.held.get_mut(&key(&name, 0)).expect("put").uptodate = true;
        }
        Ok(Ok(()))
    }

    /// `write_locked_index`: an entry not found up to date that may have
    /// changed in the second the index was read in is looked at once more,
    /// and smudged where its file differs from it.
    fn write(mut self) -> Result<()> {
        let racy: Vec<Key> = self
            .held
            .iter()
            .filter(|(_, held)| {
                !held.uptodate
                    && held.entry.mode != MODE_GITLINK
                    && self.examination.is_racy(&kept(&held.entry))
            })
            .map(|(at, _)| at.clone())
            .collect();
        for at in racy {
            let Ok(metadata) = in_tree(&self.repo.root, &at.0)?.symlink_metadata() else {
                continue;
            };
            let found = stat_of(&metadata);
            if self
                .examination
                .basic_changes(&kept(&self.held[&at].entry), &found)?
                != 0
            {
                continue;
            }
            if found.mode & S_IFMT == S_IFREG {
                self.converter()?;
            }
            if self
                .examination
                .content_changes(&kept(&self.held[&at].entry), &found)?
                != 0
            {
                self.held.get_mut(&at).expect("held").entry.stat[8] = 0;
            }
        }
        self.index.entries = std::mem::take(&mut self.held)
            .into_values()
            .map(|held| held.entry)
            .collect();
        // Smudged here as `git` smudges, not again on the way out.
        self.index.written = None;
        self.repo.write_index(&self.index)
    }
}

impl Repo {
    /// `git add -A --pathspec-from-file=- --pathspec-file-nul` with the
    /// index file at `index_path`, which the filters are told of as
    /// `exported`, of the paths `pathspecs` select: every path where there
    /// is none.
    pub(in crate::git) fn add_all<'r>(
        &'r self,
        index_path: &Path,
        exported: &'r Path,
        pathspecs: &[String],
    ) -> Result<()> {
        // Made again from a new read where another process wrote the
        // index meanwhile; the objects written stay, as `git` leaves them.
        self.retried(|| self.add_all_once(index_path, exported, pathspecs))
    }

    fn add_all_once<'r>(
        &'r self,
        index_path: &Path,
        exported: &'r Path,
        pathspecs: &[String],
    ) -> Result<()> {
        self.own_work_tree()?;
        self.refuse_sparse_checkout()?;
        let keys = ["add.ignoreerrors", "add.ignore-errors"];
        let mut ignore_errors = false;
        for (key, value) in self.facts().interleaved(&keys) {
            ignore_errors = boolean_of(value).ok_or_else(|| {
                Error::message(format!(
                    "bad boolean config value '{}' for '{}'",
                    String::from_utf8_lossy(value.unwrap_or_default()),
                    keys[key]
                ))
            })?;
        }
        let ignore_stat = last_boolean(self, "core.ignoreStat", false)?;
        // Read from a file, the pathspecs are not composed as those of the
        // command line are.
        let pathspec = Pathspec::parse(pathspecs, &self.root)?;
        for at in 0..pathspec.len() {
            if beyond_link(&self.root, pathspec.path(at))? {
                return failed(format!(
                    "pathspec '{}' is beyond a symbolic link",
                    shown(pathspec.original(at))
                ));
            }
        }
        let mut index = self.index_for_write(index_path)?;
        for entry in index
            .entries
            .iter()
            .filter(|entry| entry.mode == MODE_GITLINK)
        {
            let length = entry.path.len();
            for at in 0..pathspec.len() {
                let path = pathspec.path(at);
                if path.len() > length + 1 && path[length] == b'/' && path.starts_with(&entry.path)
                {
                    return failed(format!(
                        "Pathspec '{}' is in submodule '{}'",
                        shown(pathspec.original(at)),
                        shown(&entry.path)
                    ));
                }
            }
        }
        // The files no entry holds, and the hidden ones a pathspec names.
        let mut excludes = self.excludes()?;
        let fold = excludes.fold;
        let listed = index
            .entries
            .iter()
            .map(|entry| (entry.path.clone(), entry.mode, entry.stage))
            .collect();
        let tracked = Tracked::new(listed, fold);
        let flags = Flags {
            collect_ignored: true,
            ..Flags::default()
        };
        let mut walk = Walk::new(self, &tracked, &mut excludes, &pathspec, flags)?;
        walk.fill()?;
        let mut found = std::mem::take(&mut walk.entries);
        let mut ignored = std::mem::take(&mut walk.ignored);
        drop(walk);
        found.sort();
        ignored.sort();
        // `prune_directory`, and which pathspecs matched anything.
        let mut seen = vec![0u8; pathspec.len()];
        let mut untracked = Vec::new();
        for name in found {
            let (path, directory) = match name.strip_suffix(b"/") {
                Some(path) => (path, true),
                None => (name.as_slice(), false),
            };
            let asked = Asked {
                directory,
                leading: false,
            };
            if pathspec.matches_with(path, asked, Some(&mut seen)) > 0 {
                untracked.push(name);
            }
        }
        let mut problems = Vec::new();
        if !pathspec.is_empty() {
            // `add_pathspec_matches_against_index`, past the entries
            // marked to skip, or with them.
            let matched = |seen: &mut [u8], skipped_too: bool| {
                for entry in &index.entries {
                    if entry.skip_worktree && !skipped_too {
                        continue;
                    }
                    let asked = Asked {
                        directory: entry.mode == MODE_GITLINK,
                        leading: false,
                    };
                    pathspec.matches_with(&entry.path, asked, Some(seen));
                }
            };
            if seen.contains(&0) {
                matched(&mut seen, false);
            }
            let mut skipped: Option<Vec<u8>> = None;
            let mut only_skipped = Vec::new();
            for at in 0..pathspec.len() {
                if pathspec.excludes(at) || seen[at] != 0 {
                    continue;
                }
                let skipped = skipped.get_or_insert_with(|| {
                    let mut seen = vec![0u8; pathspec.len()];
                    matched(&mut seen, true);
                    seen
                });
                if skipped[at] != 0 {
                    only_skipped.push(shown(pathspec.original(at)));
                    continue;
                }
                let path = pathspec.path(at);
                if path.is_empty() {
                    continue;
                }
                let exists = in_tree(&self.root, path)?.symlink_metadata().is_ok();
                if pathspec.is_pattern(at) || !exists {
                    return failed(format!(
                        "pathspec '{}' did not match any files",
                        shown(pathspec.original(at))
                    ));
                }
            }
            if !only_skipped.is_empty() {
                problems.push(format!(
                    "The following paths and/or pathspecs matched paths that exist outside of \
                     your sparse-checkout definition, so will not be updated in the index:\n{}",
                    only_skipped.join("\n")
                ));
            }
        }
        if let Some(nested) = untracked.iter().find(|name| name.ends_with(b"/")) {
            return unsupported(format!(
                "a repository of its own at {} in the work tree, which `git add` records as a \
                 submodule at the commit of its HEAD",
                shown(&nested[..nested.len() - 1])
            ));
        }
        let written = index.written.map_or(0, |(seconds, _)| seconds as u32);
        let examination = Examination::new(self, index.path.clone(), Some(exported), written)?;
        let entries = std::mem::take(&mut index.entries);
        let directories = match fold {
            true => Directories::of(entries.iter().map(|entry| entry.path.as_slice())),
            false => Directories::default(),
        };
        let mut folded: HashMap<Vec<u8>, BTreeMap<Vec<u8>, usize>> = HashMap::new();
        if fold {
            for entry in &entries {
                let names = folded.entry(entry.path.to_ascii_lowercase()).or_default();
                *names.entry(entry.path.clone()).or_default() += 1;
            }
        }
        let held = entries
            .into_iter()
            .map(|entry| {
                let at = key(&entry.path, entry.stage);
                let held = Held {
                    entry,
                    uptodate: false,
                    added: false,
                };
                (at, held)
            })
            .collect();
        let mut adding = Adding {
            repo: self,
            exported,
            index,
            held,
            examination,
            ignore_stat,
            fold,
            directories,
            folded,
            forgotten: Vec::new(),
            changed: false,
        };
        for (path, present) in adding.compared(&pathspec)? {
            if !present {
                adding.remove(&path);
                continue;
            }
            match adding.add(&path)? {
                Ok(()) => {}
                Err(problem) if ignore_errors => problems.push(problem),
                Err(problem) => return failed(format!("{problem}\nupdating files failed")),
            }
        }
        if !ignored.is_empty() {
            let mut text =
                "The following paths are ignored by one of your .gitignore files:".to_owned();
            for path in &ignored {
                text.push('\n');
                text.push_str(&shown(path));
            }
            text.push_str("\nhint: Use -f if you really want to add them.");
            problems.push(text);
        }
        for path in &untracked {
            match adding.add(path)? {
                Ok(()) => {}
                Err(problem) if ignore_errors => problems.push(problem),
                Err(problem) => return failed(format!("{problem}\nadding files failed")),
            }
        }
        if adding.changed {
            adding.write()?;
        }
        if !problems.is_empty() {
            return failed(problems.join("\n"));
        }
        Ok(())
    }
}
