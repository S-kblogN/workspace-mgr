//! What `git status --short` and `git status --porcelain` print, with
//! `-z` or without: the changes of the index against `HEAD`, the changes
//! of the work tree against the index, and the paths the index does not
//! hold, as `wt-status.c` collects them. The work tree is compared as
//! `git status` compares it after it refreshes the index: by the stat data
//! the index keeps, to the second, and by content where they differ, where
//! the entry may have changed in the second the index was written, or
//! where the index never saw the file; a size other than the one kept is a
//! change without a look at the content.
//!
//! The branch header and the colors that settings of the user may add to
//! `--short` are never printed: the program reads the list for changes.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use super::super::facts::{boolean_of, integer_of};
use super::filters::Converter;
use super::pathspec::Pathspec;
use super::renames::{self, Pair, Spec};
use super::staged::{Blobs, basename_factor};
use super::walk::{Flags, Tracked, Walk, tracked_of};
use super::{Lib, Repo, failed, in_tree, unsupported};
use crate::error::{Error, Result};

const S_IFMT: u32 = 0o170000;
const S_IFREG: u32 = 0o100000;
const S_IFLNK: u32 = 0o120000;
const S_IFDIR: u32 = 0o040000;
const MODE_GITLINK: u32 = 0o160000;

/// What `ie_match_stat` finds changed.
const MTIME_CHANGED: u32 = 0x0001;
const CTIME_CHANGED: u32 = 0x0002;
const OWNER_CHANGED: u32 = 0x0004;
pub(super) const MODE_CHANGED: u32 = 0x0008;
const INODE_CHANGED: u32 = 0x0010;
pub(super) const DATA_CHANGED: u32 = 0x0020;
pub(super) const TYPE_CHANGED: u32 = 0x0040;

/// `--untracked-files`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UntrackedFiles {
    No,
    Normal,
    All,
}

/// `--ignored`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum IgnoredFiles {
    No,
    Traditional,
    Matching,
}

/// What `git status --short` (or `--porcelain`) is asked to list.
#[derive(Debug, Clone, Copy)]
pub(crate) struct StatusRequest {
    /// `None` for what `status.showUntrackedFiles` says.
    pub(crate) untracked: Option<UntrackedFiles>,
    pub(crate) ignored: IgnoredFiles,
    /// `false` for `--no-renames`.
    pub(crate) renames: bool,
    /// `-z`.
    pub(crate) nul: bool,
}

/// What `git` keeps of a path that changed: the letter of each side, the
/// stages of an unresolved path, the old path of a rename or copy.
#[derive(Debug, Default)]
struct Change {
    index: u8,
    worktree: u8,
    stages: u8,
    source: Option<Vec<u8>>,
}

/// The stat data of a file, cut to 32 bits as the index keeps it.
#[derive(Debug, Clone, Copy)]
pub(super) struct Stat {
    mtime: u32,
    ctime: u32,
    ino: u32,
    uid: u32,
    gid: u32,
    size: u32,
    /// The size whole, as the file is read.
    pub(super) length: u64,
    pub(super) mode: u32,
}

/// `munge_st_size`: a size cut to 32 bits, where a file of a multiple of
/// 4 GiB does not look smudged.
pub(super) fn munged_size(size: u64) -> u32 {
    match (size as u32, size) {
        (0, 1..) => 0x8000_0000,
        (cut, _) => cut,
    }
}

#[cfg(unix)]
pub(super) fn stat_of(found: &std::fs::Metadata) -> Stat {
    use std::os::unix::fs::MetadataExt;
    Stat {
        mtime: found.mtime() as u32,
        ctime: found.ctime() as u32,
        ino: found.ino() as u32,
        uid: found.uid(),
        gid: found.gid(),
        // Compared as Git compares it, with the size it keeps.
        size: munged_size(found.size()),
        length: found.size(),
        mode: found.mode(),
    }
}

#[cfg(not(unix))]
pub(super) fn stat_of(found: &std::fs::Metadata) -> Stat {
    let mtime = found
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |since| since.as_secs() as u32);
    let file_type = found.file_type();
    let mode = if file_type.is_dir() {
        S_IFDIR | 0o755
    } else if file_type.is_symlink() {
        S_IFLNK
    } else {
        S_IFREG | 0o644
    };
    Stat {
        mtime,
        ctime: 0,
        ino: 0,
        uid: 0,
        gid: 0,
        size: munged_size(found.len()),
        length: found.len(),
        mode,
    }
}

/// `create_ce_mode`.
pub(super) fn created_mode(mode: u32) -> u32 {
    match mode & S_IFMT {
        S_IFLNK => S_IFLNK,
        S_IFDIR | MODE_GITLINK => MODE_GITLINK,
        _ => S_IFREG | if mode & 0o100 != 0 { 0o755 } else { 0o644 },
    }
}

/// The settings by which `git` compares an entry with its file.
#[derive(Debug, Clone, Copy)]
pub(super) struct Comparison {
    /// `core.fileMode`.
    pub(super) executable: bool,
    /// `core.symlinks`.
    pub(super) symlinks: bool,
    /// `core.trustctime`.
    ctime: bool,
    /// `core.checkStat` other than `minimal`.
    whole: bool,
}

/// Every value of `key` read as `git` reads it, the last one in force.
pub(super) fn last_boolean(repo: &Repo, key: &str, default: bool) -> Result<bool> {
    let mut found = default;
    for value in repo.facts().every(key) {
        found = boolean_of(value).ok_or_else(|| {
            Error::message(format!(
                "fatal: bad boolean config value '{}' for '{}'",
                String::from_utf8_lossy(value.unwrap_or_default()),
                key.to_ascii_lowercase()
            ))
        })?;
    }
    Ok(found)
}

impl Comparison {
    pub(super) fn read(repo: &Repo) -> Result<Self> {
        let mut whole = true;
        for value in repo.facts().every("core.checkStat") {
            whole = match value {
                None => return failed("missing value for 'core.checkstat'"),
                Some(value) if value.eq_ignore_ascii_case(b"default") => true,
                Some(value) if value.eq_ignore_ascii_case(b"minimal") => false,
                Some(value) => {
                    return failed(format!(
                        "invalid value for 'core.checkstat': '{}'",
                        String::from_utf8_lossy(value)
                    ));
                }
            };
        }
        Ok(Comparison {
            executable: last_boolean(repo, "core.fileMode", true)?,
            symlinks: last_boolean(repo, "core.symlinks", true)?,
            ctime: last_boolean(repo, "core.trustctime", true)?,
            whole,
        })
    }

    /// `ce_mode_from_stat`: the mode `git` gives a file of the work tree
    /// that stands at an entry of mode `kept`.
    pub(super) fn mode(&self, kept: u32, mode: u32) -> u32 {
        self.mode_beside(Some(kept), mode)
    }

    /// [`Self::mode`] beside the entry of mode `kept`, or beside none.
    pub(super) fn mode_beside(&self, kept: Option<u32>, mode: u32) -> u32 {
        let regular = mode & S_IFMT == S_IFREG;
        if !self.symlinks && regular && kept.is_some_and(|kept| kept & S_IFMT == S_IFLNK) {
            return kept.expect("checked");
        }
        if !self.executable && regular {
            if let Some(kept) = kept.filter(|kept| kept & S_IFMT == S_IFREG) {
                return kept;
            }
            return S_IFREG | 0o644;
        }
        created_mode(mode)
    }

    /// `match_stat_data`, where `git` is built without nanoseconds, as
    /// the builds of macOS and Linux are.
    fn stat_changes(&self, kept: &gix::index::entry::Stat, found: &Stat) -> u32 {
        let mut changed = 0;
        if kept.mtime.secs != found.mtime {
            changed |= MTIME_CHANGED;
        }
        if self.ctime && self.whole && kept.ctime.secs != found.ctime {
            changed |= CTIME_CHANGED;
        }
        if self.whole {
            if kept.uid != found.uid || kept.gid != found.gid {
                changed |= OWNER_CHANGED;
            }
            if kept.ino != found.ino {
                changed |= INODE_CHANGED;
            }
        }
        if kept.size != found.size {
            changed |= DATA_CHANGED;
        }
        changed
    }
}

/// An entry of the index as the comparison with the work tree reads it.
pub(super) struct Kept<'a> {
    pub(super) path: &'a [u8],
    pub(super) mode: u32,
    pub(super) id: gix::ObjectId,
    pub(super) stat: gix::index::entry::Stat,
}

/// What `check_removed` finds at the path of an entry.
pub(super) enum Found {
    /// No file, or one behind a symbolic link.
    Removed,
    /// `lstat` failed otherwise: `git` names the path and passes it over.
    Unreadable,
    Present(Stat),
}

/// The comparison of the entries of an index with the work tree.
pub(super) struct Examination<'r> {
    repo: &'r Repo,
    pub(super) comparison: Comparison,
    /// The second the index file was written in; 0 where there is none.
    written: u32,
    index: PathBuf,
    /// The index file as the command read it, where it read it whole.
    read: Option<std::sync::Arc<gix::index::File>>,
    exported: Option<&'r Path>,
    /// Made where the content of a file is first looked at.
    pub(super) converter: Option<Converter<'r>>,
    /// Whether the converter reads the attribute files of directories as
    /// `git` keeps its stack of them: see [`Converter::stack_attributes`].
    stacked: bool,
    /// Leading directories, whether each is a symbolic link.
    links: HashMap<Vec<u8>, bool>,
    /// Whether the settings of submodules were found to be none.
    submodules_read: bool,
    /// What `lstat` found at paths looked at ahead, each taken once.
    looked: HashMap<Vec<u8>, Looked>,
}

/// What `lstat` finds at the path of an entry.
enum Looked {
    Found(std::fs::Metadata),
    Missing,
    Unreadable,
}

fn look(file: &Path) -> Looked {
    match file.symlink_metadata() {
        Ok(found) => Looked::Found(found),
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            Looked::Missing
        }
        Err(_) => Looked::Unreadable,
    }
}

impl<'r> Examination<'r> {
    /// The comparison with the index file at `index`, written in the second
    /// `written` (0 for none), which the filters are told of as `exported`.
    pub(super) fn new(
        repo: &'r Repo,
        index: PathBuf,
        exported: Option<&'r Path>,
        written: u32,
    ) -> Result<Self> {
        Ok(Examination {
            repo,
            comparison: Comparison::read(repo)?,
            written,
            index,
            read: None,
            exported,
            converter: None,
            stacked: false,
            links: HashMap::new(),
            submodules_read: false,
            looked: HashMap::new(),
        })
    }

    /// `preload_index`: looks at the files of `paths`, of an index of
    /// `total` entries, in threads before they are compared, as `git`
    /// does under `core.preloadIndex`: a thread for each 500 entries, 20
    /// at most, none below two. [`Self::found`] takes what they found.
    pub(super) fn look_ahead(&mut self, total: usize, paths: &[&[u8]]) -> Result<()> {
        const THREAD_COST: usize = 500;
        const MAX_PARALLEL: usize = 20;
        // `git` reads the setting with the others, and dies of a bad value
        // whatever the size of the index.
        let preload = last_boolean(self.repo, "core.preloadIndex", true)?;
        let threads = (total / THREAD_COST).min(MAX_PARALLEL);
        if !preload || threads < 2 || paths.is_empty() {
            return Ok(());
        }
        let root = self.repo.root.as_path();
        let part = paths.len().div_ceil(threads);
        let looked = std::thread::scope(|scope| {
            let looking: Vec<_> = paths
                .chunks(part)
                .map(|chunk| {
                    std::thread::Builder::new().spawn_scoped(scope, move || {
                        // A path the system cannot take is refused when
                        // it is asked about.
                        chunk
                            .iter()
                            .filter_map(|path| {
                                let file = in_tree(root, path).ok()?;
                                Some((path.to_vec(), look(&file)))
                            })
                            .collect::<Vec<_>>()
                    })
                })
                .collect();
            // The paths of a thread that did not start or ended early
            // are looked at when they are asked about.
            looking
                .into_iter()
                .filter_map(|thread| thread.ok()?.join().ok())
                .flatten()
                .collect::<Vec<_>>()
        });
        self.looked.extend(looked);
        Ok(())
    }

    /// Has the converter read the attributes of the index file `file`,
    /// which the command read, rather than read the file again.
    pub(super) fn reading(mut self, file: &std::sync::Arc<gix::index::File>) -> Self {
        self.read = Some(file.clone());
        self
    }

    /// Has the converter read the attribute files of directories as `git`
    /// keeps its stack of them, for a command that writes them.
    pub(super) fn stack_attributes(&mut self) {
        self.stacked = true;
        if let Some(converter) = &mut self.converter {
            converter.stack_attributes();
        }
    }

    /// The converter, made when the content of a file is first looked at.
    pub(super) fn converter(&mut self) -> Result<&mut Converter<'r>> {
        if self.converter.is_none() {
            let mut converter = match &self.read {
                Some(file) => self
                    .repo
                    .converter_along(Some(file.clone()), self.exported)?,
                None => self.repo.converter(Some(&self.index), self.exported)?,
            };
            if self.stacked {
                converter.stack_attributes();
            }
            self.converter = Some(converter);
        }
        Ok(self.converter.as_mut().expect("made above"))
    }

    fn file(&self, path: &[u8]) -> Result<PathBuf> {
        in_tree(&self.repo.root, path)
    }

    /// `has_symlink_leading_path`.
    fn leads_through_link(&mut self, path: &[u8]) -> Result<bool> {
        for (at, byte) in path.iter().enumerate() {
            if *byte != b'/' {
                continue;
            }
            let leading = &path[..at];
            let is_link = match self.links.get(leading) {
                Some(known) => *known,
                None => {
                    let found = self.file(leading)?.symlink_metadata();
                    let is_link = found.is_ok_and(|found| found.file_type().is_symlink());
                    self.links.insert(leading.to_vec(), is_link);
                    is_link
                }
            };
            if is_link {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Refuses a repository in the work tree at `path`, whose state `git`
    /// reads from it: by its `HEAD`, and for a submodule by running `git
    /// status` in it.
    pub(super) fn refuse_repository(&self, path: &[u8]) -> Result<()> {
        if self.file(path)?.join(".git").symlink_metadata().is_ok() {
            return unsupported(format!(
                "a repository checked out at {}, a path of the index, whose state `git` reads \
                 from its HEAD or by running `git` in it",
                String::from_utf8_lossy(path)
            ));
        }
        Ok(())
    }

    /// `check_removed` for an entry of mode `mode` at `path`.
    pub(super) fn found(&mut self, path: &[u8], mode: u32) -> Result<Found> {
        let looked = match self.looked.remove(path) {
            Some(looked) => looked,
            None => look(&self.file(path)?),
        };
        let found = match looked {
            Looked::Found(found) => found,
            Looked::Missing => return Ok(Found::Removed),
            Looked::Unreadable => return Ok(Found::Unreadable),
        };
        if self.leads_through_link(path)? {
            return Ok(Found::Removed);
        }
        if found.is_dir() && mode != MODE_GITLINK {
            // A directory stands for the file that was there unless it
            // holds a repository whose `HEAD` names a commit.
            self.refuse_repository(path)?;
            return Ok(Found::Removed);
        }
        Ok(Found::Present(stat_of(&found)))
    }

    /// `is_racy_timestamp`.
    pub(super) fn is_racy(&self, kept: &Kept<'_>) -> bool {
        kept.mode != MODE_GITLINK && self.written != 0 && self.written <= kept.stat.mtime.secs
    }

    /// `ce_compare_gitlink` for a directory at a submodule of the index.
    fn gitlink_moved(&self, kept: &Kept<'_>) -> Result<bool> {
        self.refuse_repository(kept.path)?;
        // Without a repository there is no commit to differ.
        Ok(false)
    }

    /// `ce_compare_data`: whether the content of the file of `length`
    /// bytes, as the repository would store it, is another blob; a file
    /// that cannot be read counts as another.
    fn data_differs(&mut self, kept: &Kept<'_>, length: u64) -> Result<bool> {
        Ok(
            match self
                .converter()?
                .indexed(kept.path, Some(length), false, false)?
            {
                Ok(id) => id != kept.id,
                Err(_) => true,
            },
        )
    }

    /// `ce_compare_link`.
    fn link_differs(&self, kept: &Kept<'_>) -> Result<bool> {
        let Ok(target) = std::fs::read_link(self.file(kept.path)?) else {
            return Ok(true);
        };
        let Some(_) = self.repo.header(kept.id)? else {
            return Ok(true);
        };
        let (_, stored) = self.repo.read(kept.id)?;
        Ok(stored != target.as_os_str().as_encoded_bytes())
    }

    /// `ce_modified_check_fs`.
    pub(super) fn content_changes(&mut self, kept: &Kept<'_>, found: &Stat) -> Result<u32> {
        match found.mode & S_IFMT {
            S_IFREG => Ok(if self.data_differs(kept, found.length)? {
                DATA_CHANGED
            } else {
                0
            }),
            S_IFLNK => Ok(if self.link_differs(kept)? {
                DATA_CHANGED
            } else {
                0
            }),
            S_IFDIR if kept.mode == MODE_GITLINK => Ok(if self.gitlink_moved(kept)? {
                DATA_CHANGED
            } else {
                0
            }),
            _ => Ok(TYPE_CHANGED),
        }
    }

    /// `ce_match_stat_basic`.
    pub(super) fn basic_changes(&mut self, kept: &Kept<'_>, found: &Stat) -> Result<u32> {
        let mut changed = 0;
        let kind = found.mode & S_IFMT;
        match kept.mode & S_IFMT {
            S_IFREG => {
                if kind != S_IFREG {
                    changed |= TYPE_CHANGED;
                }
                if self.comparison.executable && 0o100 & (kept.mode ^ found.mode) != 0 {
                    changed |= MODE_CHANGED;
                }
            }
            S_IFLNK => {
                if kind != S_IFLNK && (self.comparison.symlinks || kind != S_IFREG) {
                    changed |= TYPE_CHANGED;
                }
            }
            MODE_GITLINK => {
                if kind != S_IFDIR {
                    return Ok(changed | TYPE_CHANGED);
                }
                if self.gitlink_moved(kept)? {
                    changed |= DATA_CHANGED;
                }
                return Ok(changed);
            }
            _ => return failed(format!("unsupported ce_mode: {:o}", kept.mode)),
        }
        changed |= self.comparison.stat_changes(&kept.stat, found);
        // An entry `git` smudged because it was written in the second of
        // the index, or one it never saw the file of.
        if kept.stat.size == 0 && kept.id != gix::ObjectId::empty_blob(kept.id.kind()) {
            changed |= DATA_CHANGED;
        }
        Ok(changed)
    }

    /// `ie_match_stat` without options.
    fn changes(&mut self, kept: &Kept<'_>, found: &Stat) -> Result<u32> {
        let mut changed = self.basic_changes(kept, found)?;
        if changed == 0 && self.is_racy(kept) {
            changed |= self.content_changes(kept, found)?;
        }
        Ok(changed)
    }

    /// Whether the entry is still changed once `refresh_index` has looked:
    /// `ie_modified`, which looks at the content where the stat data alone
    /// say no more than that the file was touched.
    fn changed_after_refresh(&mut self, kept: &Kept<'_>, found: &Stat) -> Result<bool> {
        let changed = self.changes(kept, found)?;
        if changed == 0 {
            return Ok(false);
        }
        if changed & (MODE_CHANGED | TYPE_CHANGED) != 0 {
            return Ok(true);
        }
        if changed & DATA_CHANGED != 0 && (kept.mode == MODE_GITLINK || kept.stat.size != 0) {
            return Ok(true);
        }
        Ok(self.content_changes(kept, found)? != 0)
    }

    /// The settings of submodules that may hide a change of one, read once.
    fn read_submodule_settings(&mut self) -> Result<()> {
        if !self.submodules_read {
            self.repo.refuse_submodule_settings(&self.index)?;
            self.submodules_read = true;
        }
        Ok(())
    }

    /// What the file of an ordinary entry, or the unresolved path's entry
    /// of stage 2, is to the entry: `None` for no change.
    fn pair(&mut self, kept: &Kept<'_>, found: &Stat, refreshed: bool) -> Result<Option<Pair>> {
        if kept.mode == MODE_GITLINK && found.mode & S_IFMT != S_IFDIR {
            self.read_submodule_settings()?;
        }
        let changed = match refreshed {
            true => self.changed_after_refresh(kept, found)?,
            false => self.changes(kept, found)? != 0,
        };
        if !changed {
            return Ok(None);
        }
        let mode = self.comparison.mode(kept.mode, found.mode);
        let hash = kept.id.kind();
        Ok(Some(Pair {
            path: kept.path.to_vec(),
            one: Some(spec(kept.path, kept.mode, kept.id)),
            two: Some(spec(kept.path, mode, gix::ObjectId::null(hash))),
            unmerged: false,
        }))
    }
}

fn spec(path: &[u8], mode: u32, id: gix::ObjectId) -> Spec {
    Spec {
        path: path.to_vec(),
        mode,
        id,
    }
}

/// What the rename detection of the work tree reads: blobs, and for the
/// paths added with intent to add their files as the repository would
/// store them.
struct Worktree<'r> {
    blobs: Blobs<'r>,
    files: HashMap<Vec<u8>, Vec<u8>>,
}

impl renames::Contents for Worktree<'_> {
    fn size(&mut self, spec: &Spec) -> Result<u64> {
        match self.files.get(&spec.path) {
            Some(bytes) => Ok(bytes.len() as u64),
            None => self.blobs.size(spec),
        }
    }

    fn bytes(&mut self, spec: &Spec) -> Result<Vec<u8>> {
        match self.files.get(&spec.path) {
            Some(bytes) => Ok(bytes.clone()),
            None => self.blobs.bytes(spec),
        }
    }

    fn is_binary(&mut self, spec: &Spec, bytes: &[u8]) -> Result<bool> {
        self.blobs.is_binary(spec, bytes)
    }
}

/// The letters `diff_resolve_rename_copy` gives the changes after the
/// detection of renames, which counted how often each source was used: of
/// a source used more than once, all changes but the last are copies.
fn letters(after: &[Pair], mut uses: HashMap<Vec<u8>, usize>) -> Vec<u8> {
    after
        .iter()
        .map(|pair| match (&pair.one, &pair.two) {
            _ if pair.unmerged => b'U',
            (None, _) => b'A',
            (_, None) => b'D',
            (Some(one), Some(two)) if one.mode & S_IFMT != two.mode & S_IFMT => b'T',
            (Some(one), Some(_)) if one.path != pair.path => {
                let left = uses.entry(one.path.clone()).or_insert(1);
                *left = left.saturating_sub(1);
                if *left > 0 { b'C' } else { b'R' }
            }
            _ => b'M',
        })
        .collect()
}

/// `git_config_rename`.
fn rename_mode(key: &str, value: Option<&[u8]>) -> Result<i64> {
    match value {
        None => Ok(1),
        Some(value)
            if value.eq_ignore_ascii_case(b"copies") || value.eq_ignore_ascii_case(b"copy") =>
        {
            Ok(2)
        }
        Some(value) => match boolean_of(Some(value)) {
            Some(true) => Ok(1),
            Some(false) => Ok(0),
            None => failed(format!(
                "bad boolean config value '{}' for '{key}'",
                String::from_utf8_lossy(value)
            )),
        },
    }
}

/// `quote_path` with `QUOTE_PATH_QUOTE_SP`: `path` as it stands, or in
/// double quotes with C escapes where it holds a byte `git` escapes, which
/// above 0x7f it does under `core.quotePath`, or a space.
pub(super) fn quoted_path(path: &[u8], fully: bool, space: bool) -> Vec<u8> {
    let must = |byte: u8| match byte {
        0x00..=0x1f | b'"' | b'\\' | 0x7f => true,
        0x80..=0xff => fully,
        _ => false,
    };
    if !(space && path.contains(&b' ')) && !path.iter().any(|byte| must(*byte)) {
        return path.to_vec();
    }
    let mut out = vec![b'"'];
    for byte in path.iter().copied() {
        if !must(byte) {
            out.push(byte);
            continue;
        }
        out.push(b'\\');
        match byte {
            0x07 => out.push(b'a'),
            0x08 => out.push(b'b'),
            0x09 => out.push(b't'),
            0x0a => out.push(b'n'),
            0x0b => out.push(b'v'),
            0x0c => out.push(b'f'),
            0x0d => out.push(b'r'),
            b'"' | b'\\' => out.push(byte),
            _ => out.extend_from_slice(&[
                b'0' + ((byte >> 6) & 0o3),
                b'0' + ((byte >> 3) & 0o7),
                b'0' + (byte & 0o7),
            ]),
        }
    }
    out.push(b'"');
    out
}

impl Repo {
    /// What `status.showUntrackedFiles` says, `normal` where nothing.
    fn untracked_setting(&self) -> Result<UntrackedFiles> {
        let mut mode = UntrackedFiles::Normal;
        for value in self.facts().every("status.showUntrackedFiles") {
            let Some(value) = value else {
                return failed("missing value for 'status.showuntrackedfiles'");
            };
            mode = match value {
                b"no" => UntrackedFiles::No,
                b"normal" => UntrackedFiles::Normal,
                b"all" => UntrackedFiles::All,
                other => match boolean_of(Some(other)) {
                    Some(false) => UntrackedFiles::No,
                    Some(true) => UntrackedFiles::Normal,
                    None => {
                        return failed(format!(
                            "Invalid untracked files mode '{}'",
                            String::from_utf8_lossy(other)
                        ));
                    }
                },
            };
        }
        Ok(mode)
    }

    /// How `git status` detects renames, `None` where it does not: a
    /// `status.*` setting wins over the `diff.*` one, and of the `diff.*`
    /// ones the first `git` reads before any `status.*` one.
    fn status_rename_settings(&self, asked: bool) -> Result<Option<renames::Settings>> {
        let keys = [
            "diff.renamelimit",
            "status.renamelimit",
            "diff.renames",
            "status.renames",
        ];
        let (mut detect, mut limit) = (-1, -1);
        for (key, value) in self.facts().interleaved(&keys) {
            match key {
                0 if limit == -1 => limit = integer_of(keys[0], value).map_err(Error::message)?,
                1 => limit = integer_of(keys[1], value).map_err(Error::message)?,
                2 if detect == -1 => detect = rename_mode(keys[2], value)?,
                3 => detect = rename_mode(keys[3], value)?,
                _ => {}
            }
        }
        if !asked || detect == 0 {
            return Ok(None);
        }
        Ok(Some(renames::Settings {
            copies: detect == 2,
            limit: if limit >= 0 { limit } else { 1000 },
            minimum: renames::DEFAULT_SCORE,
            basename_factor: basename_factor()?,
        }))
    }

    /// `git status --short` (or `--porcelain`) as `request` asks, with the
    /// index file `GIT_INDEX_FILE` names as `index` (the checkout's own
    /// where there is none), among the paths `pathspecs` select: what it
    /// prints.
    pub(in crate::git) fn status(
        &self,
        index: Option<&Path>,
        request: &StatusRequest,
        pathspecs: &[String],
    ) -> Result<Vec<u8>> {
        self.own_work_tree()?;
        self.refuse_sparse_checkout()?;
        let untracked = match request.untracked {
            Some(untracked) => untracked,
            None => self.untracked_setting()?,
        };
        let renames = self.status_rename_settings(request.renames)?;
        let fully = last_boolean(self, "core.quotePath", true)?;
        Comparison::read(self)?;
        let pathspec = self.pathspec(pathspecs)?;
        let index_path = self.index_file(index);
        let file = self.read_index(&index_path)?;
        if let Some(file) = &file
            && file.is_sparse()
        {
            return unsupported(format!(
                "a sparse index at {} (index.sparse), which holds directories for files",
                index_path.display()
            ));
        }
        let mut changes: BTreeMap<Vec<u8>, Change> = BTreeMap::new();
        if let Some(file) = &file {
            let written = file.timestamp().unix_seconds() as u32;
            let mut examination =
                Examination::new(self, index_path.clone(), index, written)?.reading(file);
            self.worktree_changes(
                file,
                &pathspec,
                &mut examination,
                renames.as_ref(),
                &mut changes,
            )?;
        }
        self.index_changes(
            file.as_deref(),
            &index_path,
            &pathspec,
            renames.as_ref(),
            &mut changes,
        )?;
        let (mut others, mut ignored) = (Vec::new(), Vec::new());
        if untracked != UntrackedFiles::No {
            let flags = Flags {
                directories: untracked == UntrackedFiles::Normal,
                hide_empty: untracked == UntrackedFiles::Normal,
                ignored_too: request.ignored != IgnoredFiles::No,
                matching: request.ignored == IgnoredFiles::Matching,
                ..Flags::default()
            };
            let mut excludes = self.excludes()?;
            // The entries of the index as read above, as `git` reads it once.
            let entries = match &file {
                Some(file) => tracked_of(file, &index_path)?,
                None => Vec::new(),
            };
            let tracked = Tracked::new(entries, excludes.fold);
            let mut walk = Walk::new(self, &tracked, &mut excludes, &pathspec, flags)?;
            walk.fill()?;
            others = std::mem::take(&mut walk.entries);
            ignored = std::mem::take(&mut walk.ignored);
            others.retain(|path| tracked.is_other(path));
            ignored.retain(|path| tracked.is_other(path));
            others.dedup();
            ignored.dedup();
        }
        Ok(printed(&changes, &others, &ignored, request.nul, fully))
    }

    /// The changes of the work tree against the index `file`, as
    /// `run_diff_files` queues them after `refresh_index`, with renames
    /// to the paths added with intent to add.
    fn worktree_changes(
        &self,
        file: &gix::index::File,
        pathspec: &Pathspec,
        examination: &mut Examination<'_>,
        settings: Option<&renames::Settings>,
        changes: &mut BTreeMap<Vec<u8>, Change>,
    ) -> Result<()> {
        use gix::index::entry::Flags as EntryFlags;
        let entries = file.entries();
        // The paths compared below, looked at ahead.
        let mut asked: Vec<&[u8]> = entries
            .iter()
            .filter(|entry| {
                entry.stage_raw() != 0
                    || !(entry.flags.contains(EntryFlags::SKIP_WORKTREE)
                        || entry.flags.contains(EntryFlags::ASSUME_VALID))
            })
            .filter(|entry| {
                let gitlink = entry.mode.bits() == MODE_GITLINK;
                pathspec.matches(entry.path(file), gitlink) != 0
            })
            .map(|entry| -> &[u8] { entry.path(file) })
            .collect();
        asked.dedup();
        examination.look_ahead(entries.len(), &asked)?;
        let mut pairs = Vec::new();
        let mut at = 0;
        while at < entries.len() {
            let entry = &entries[at];
            let path: &[u8] = entry.path(file);
            let mode = entry.mode.bits();
            if pathspec.matches(path, mode == MODE_GITLINK) == 0 {
                at += 1;
                continue;
            }
            let mut compared = entry;
            let mut refreshed = true;
            if entry.stage_raw() != 0 {
                let start = at;
                let end = at
                    + entries[at..]
                        .iter()
                        .take_while(|other| other.path(file) == path)
                        .count();
                at = end;
                // The file of the work tree stands on the second side, as
                // a change the detection of renames may take a path for.
                let two = match examination.found(path, mode)? {
                    Found::Unreadable => continue,
                    Found::Removed => None,
                    Found::Present(found) => {
                        let mode = examination.comparison.mode(mode, found.mode);
                        Some(spec(path, mode, gix::ObjectId::null(entry.id.kind())))
                    }
                };
                pairs.push(Pair {
                    path: path.to_vec(),
                    one: None,
                    two,
                    unmerged: true,
                });
                // The path is compared with the side of the merge that was
                // checked out, where there is one.
                match entries[start..end]
                    .iter()
                    .find(|other| other.stage_raw() == 2)
                {
                    Some(ours) => {
                        compared = ours;
                        refreshed = false;
                    }
                    None => continue,
                }
            } else {
                at += 1;
            }
            if compared.flags.contains(EntryFlags::SKIP_WORKTREE)
                || compared.flags.contains(EntryFlags::ASSUME_VALID)
            {
                continue;
            }
            let kept = Kept {
                path,
                mode: compared.mode.bits(),
                id: compared.id,
                stat: compared.stat,
            };
            let found = match examination.found(path, kept.mode)? {
                Found::Unreadable => continue,
                Found::Removed => {
                    pairs.push(Pair {
                        path: path.to_vec(),
                        one: Some(spec(path, kept.mode, kept.id)),
                        two: None,
                        unmerged: false,
                    });
                    continue;
                }
                Found::Present(found) => found,
            };
            if compared.flags.contains(EntryFlags::INTENT_TO_ADD) {
                let mode = examination.comparison.mode(kept.mode, found.mode);
                pairs.push(Pair {
                    path: path.to_vec(),
                    one: None,
                    two: Some(spec(path, mode, gix::ObjectId::null(kept.id.kind()))),
                    unmerged: false,
                });
                continue;
            }
            if let Some(pair) = examination.pair(&kept, &found, refreshed)? {
                pairs.push(pair);
            }
        }
        let (after, uses) = match settings {
            Some(settings) => {
                let added = pairs
                    .iter()
                    .filter(|pair| pair.one.is_none() && pair.two.is_some());
                let sources = pairs.iter().any(|pair| match (&pair.one, &pair.two) {
                    (Some(_), None) => !pair.unmerged,
                    (Some(_), Some(_)) => settings.copies,
                    _ => false,
                });
                let mut files = HashMap::new();
                if sources {
                    for pair in added {
                        files.insert(
                            pair.path.clone(),
                            self.stored_form(examination, &pair.path)?,
                        );
                    }
                }
                if files.is_empty() {
                    (pairs, HashMap::new())
                } else {
                    for pair in &mut pairs {
                        if let (None, Some(two)) = (&pair.one, &mut pair.two)
                            && let Some(bytes) = files.get(&two.path)
                        {
                            two.id = gix::objs::compute_hash(
                                self.inner.object_hash(),
                                gix::objs::Kind::Blob,
                                bytes,
                            )
                            .lib()?;
                        }
                    }
                    let mut contents = Worktree {
                        blobs: Blobs::new(self, examination.index.clone()),
                        files,
                    };
                    renames::detected_with_uses(pairs, settings, &mut contents)?
                }
            }
            None => (pairs, HashMap::new()),
        };
        for (pair, letter) in after.iter().zip(letters(&after, uses)) {
            let change = changes.entry(pair.path.clone()).or_default();
            if change.worktree == 0 {
                change.worktree = letter;
            }
            if matches!(letter, b'R' | b'C') {
                change.source = pair.one.as_ref().map(|one| one.path.clone());
            }
        }
        Ok(())
    }

    /// The file of the work tree at `path` as the repository would store
    /// it, as the detection of renames reads it: the target of a link, or
    /// the content through the filters; nothing where it cannot be read.
    fn stored_form(&self, examination: &mut Examination<'_>, path: &[u8]) -> Result<Vec<u8>> {
        let file = examination.file(path)?;
        let Ok(found) = file.symlink_metadata() else {
            return Ok(Vec::new());
        };
        if found.file_type().is_symlink() {
            return Ok(std::fs::read_link(&file)
                .map(|target| target.as_os_str().as_encoded_bytes().to_vec())
                .unwrap_or_default());
        }
        match std::fs::read(&file) {
            Ok(content) if !content.is_empty() => {
                examination.converter()?.cleaned(path, content, false)
            }
            _ => Ok(Vec::new()),
        }
    }

    /// The changes of the index `file` against `HEAD`, as `git status`
    /// queues them: every entry where `HEAD` names no commit yet.
    fn index_changes(
        &self,
        file: Option<&gix::index::File>,
        index_path: &Path,
        pathspec: &Pathspec,
        settings: Option<&renames::Settings>,
        changes: &mut BTreeMap<Vec<u8>, Change>,
    ) -> Result<()> {
        use gix::index::entry::Flags as EntryFlags;
        let stages = |path: &[u8]| -> u8 {
            let Some(file) = file else { return 0 };
            file.entries()
                .iter()
                .filter(|entry| entry.path(file) == path && entry.stage_raw() != 0)
                .fold(0, |mask, entry| mask | (1 << (entry.stage_raw() - 1)))
        };
        if self.resolve("HEAD")?.is_none() {
            let Some(file) = file else { return Ok(()) };
            for entry in file.entries() {
                let path: &[u8] = entry.path(file);
                let mode = entry.mode.bits();
                if pathspec.matches(path, mode == MODE_GITLINK) == 0
                    || entry.flags.contains(EntryFlags::INTENT_TO_ADD)
                {
                    continue;
                }
                let change = changes.entry(path.to_vec()).or_default();
                match entry.stage_raw() {
                    0 => change.index = b'A',
                    stage => {
                        change.index = b'U';
                        change.stages |= 1 << (stage - 1);
                    }
                }
            }
            return Ok(());
        }
        let mut selected =
            |path: &[u8], mode: u32| pathspec.matches(path, mode == MODE_GITLINK) != 0;
        let pairs = self.compared_pairs(file, None, &mut selected)?;
        let (after, uses) = match settings {
            Some(settings) => {
                let mut blobs = Blobs::new(self, index_path.to_path_buf());
                renames::detected_with_uses(pairs, settings, &mut blobs)?
            }
            None => (pairs, HashMap::new()),
        };
        for (pair, letter) in after.iter().zip(letters(&after, uses)) {
            let change = changes.entry(pair.path.clone()).or_default();
            if change.index == 0 {
                change.index = letter;
            }
            match letter {
                b'R' | b'C' => change.source = pair.one.as_ref().map(|one| one.path.clone()),
                b'U' => change.stages = stages(&pair.path),
                _ => {}
            }
        }
        Ok(())
    }
}

/// The lines `wt_shortstatus_print` prints.
fn printed(
    changes: &BTreeMap<Vec<u8>, Change>,
    others: &[Vec<u8>],
    ignored: &[Vec<u8>],
    nul: bool,
    fully: bool,
) -> Vec<u8> {
    let mut out = Vec::new();
    let path_end = |out: &mut Vec<u8>, path: &[u8]| {
        if nul {
            out.extend_from_slice(path);
            out.push(0);
        } else {
            out.extend_from_slice(&quoted_path(path, fully, true));
            out.push(b'\n');
        }
    };
    for (path, change) in changes {
        if change.stages != 0 {
            let how: &[u8] = match change.stages {
                1 => b"DD",
                2 => b"AU",
                3 => b"UD",
                4 => b"UA",
                5 => b"DU",
                6 => b"AA",
                7 => b"UU",
                _ => b"??",
            };
            out.extend_from_slice(how);
            out.push(b' ');
            path_end(&mut out, path);
            continue;
        }
        out.push(if change.index == 0 {
            b' '
        } else {
            change.index
        });
        out.push(if change.worktree == 0 {
            b' '
        } else {
            change.worktree
        });
        out.push(b' ');
        match (&change.source, nul) {
            (Some(source), true) => {
                out.extend_from_slice(path);
                out.push(0);
                out.extend_from_slice(source);
                out.push(0);
            }
            (Some(source), false) => {
                out.extend_from_slice(&quoted_path(source, fully, true));
                out.extend_from_slice(b" -> ");
                path_end(&mut out, path);
            }
            (None, _) => path_end(&mut out, path),
        }
    }
    for (sign, paths) in [(b"??", others), (b"!!", ignored)] {
        for path in paths {
            out.extend_from_slice(sign);
            out.push(b' ');
            path_end(&mut out, path);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_are_quoted_as_git_quotes_them() {
        assert_eq!(quoted_path(b"plain/name", true, true), b"plain/name");
        assert_eq!(quoted_path(b"x y", true, true), b"\"x y\"");
        assert_eq!(quoted_path(b"x y", true, false), b"x y");
        assert_eq!(quoted_path(b"a\"b\\c", true, true), b"\"a\\\"b\\\\c\"");
        assert_eq!(
            quoted_path(b"t\tn\n\x01\x7f", true, true),
            b"\"t\\tn\\n\\001\\177\""
        );
        assert_eq!(
            quoted_path("\u{e9}".as_bytes(), true, true),
            b"\"\\303\\251\""
        );
        assert_eq!(
            quoted_path("\u{e9}".as_bytes(), false, true),
            "\u{e9}".as_bytes()
        );
        assert_eq!(
            quoted_path("\u{e9} x".as_bytes(), false, true),
            "\"\u{e9} x\"".as_bytes()
        );
    }

    #[test]
    fn sources_used_more_than_once_are_copied_but_the_last_one() {
        let id = gix::ObjectId::null(gix::hash::Kind::Sha1);
        let side = |path: &[u8]| Some(spec(path, 0o100644, id));
        let pair = |path: &[u8], one: Option<Spec>, two: Option<Spec>| Pair {
            path: path.to_vec(),
            one,
            two,
            unmerged: false,
        };
        let uses = |used: &[(&[u8], usize)]| -> HashMap<Vec<u8>, usize> {
            used.iter()
                .map(|(path, used)| (path.to_vec(), *used))
                .collect()
        };
        // A deleted file two paths were found in.
        let after = vec![
            pair(b"b", side(b"a"), side(b"b")),
            pair(b"c", side(b"a"), side(b"c")),
        ];
        assert_eq!(letters(&after, uses(&[(b"a", 2)])), b"CR");
        // A file that stays, and its copy.
        let copied = vec![
            pair(b"a", side(b"a"), side(b"a")),
            pair(b"b", side(b"a"), side(b"b")),
        ];
        assert_eq!(letters(&copied, uses(&[(b"a", 2)])), b"MC");
        // A deleted file an unresolved path took as well, which stays as
        // it was: the other path is a copy.
        let mut unresolved = pair(b"u", None, side(b"u"));
        unresolved.unmerged = true;
        let after = vec![unresolved, pair(b"c", side(b"a"), side(b"c"))];
        assert_eq!(letters(&after, uses(&[(b"a", 2)])), b"UC");
    }
}
