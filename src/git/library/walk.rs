//! Git's walk of the work tree for the paths the index does not hold, as
//! `dir.c` walks it for `git ls-files --others`, `git status` and
//! `git add`: names are read from each directory as they stand, a name the
//! index holds is passed over, an ignored directory is not entered unless
//! ignored paths are asked for, a directory that holds a repository of its
//! own stands for itself, and the pathspecs decide what is entered and
//! what is shown. The ignore files are read as `git` reads them for the
//! walk: a directory that a rule excludes excludes everything below it,
//! and no file below such a directory is read.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use super::super::facts::IgnoreSettings;
use super::pathspec::{Asked, MATCHED_LEADING, Pathspec};
use super::{IgnoreFile, Repo, byte_path, failed, in_order, in_tree, unsupported};
use crate::error::Result;

const MODE_GITLINK: u32 = 0o160000;

/// What the index holds, for the walk.
pub(super) struct Tracked {
    /// Path, mode and stage of every entry, in the index's order.
    entries: Vec<(Vec<u8>, u32, u8)>,
    fold: bool,
    /// For `core.ignoreCase`: the names folded to lower case with the mode
    /// of the last entry of each, which `git` finds first in its table of
    /// names, and every directory that leads to one.
    folded: HashMap<Vec<u8>, u32>,
    folded_directories: HashSet<Vec<u8>>,
}

/// What `directory_exists_in_index` finds for a directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Held {
    /// Entries below it.
    Directory,
    /// A submodule at it.
    Gitlink,
    Nothing,
}

impl Tracked {
    pub(super) fn new(entries: Vec<(Vec<u8>, u32, u8)>, fold: bool) -> Self {
        let mut folded = HashMap::new();
        let mut folded_directories = HashSet::new();
        if fold {
            for (path, mode, _) in &entries {
                let lower = path.to_ascii_lowercase();
                for (at, byte) in lower.iter().enumerate() {
                    if *byte == b'/' {
                        folded_directories.insert(lower[..at].to_vec());
                    }
                }
                folded.insert(lower, *mode);
            }
        }
        Tracked {
            entries,
            fold,
            folded,
            folded_directories,
        }
    }

    pub(super) fn entries(&self) -> &[(Vec<u8>, u32, u8)] {
        &self.entries
    }

    fn first_at(&self, name: &[u8]) -> usize {
        self.entries
            .partition_point(|(path, _, _)| path.as_slice() < name)
    }

    /// `index_file_exists`: the mode of an entry of any stage at `name`,
    /// whose case does not count under `core.ignoreCase`.
    pub(super) fn file(&self, name: &[u8]) -> Option<u32> {
        if self.fold {
            return self.folded.get(&name.to_ascii_lowercase()).copied();
        }
        let at = self.first_at(name);
        self.entries
            .get(at)
            .filter(|(path, _, _)| path == name)
            .map(|(_, mode, _)| *mode)
    }

    /// `directory_exists_in_index` for `directory`, without its slash.
    fn directory(&self, directory: &[u8]) -> Held {
        if self.fold {
            if self
                .folded_directories
                .contains(&directory.to_ascii_lowercase())
            {
                return Held::Directory;
            }
            return match self.file(directory) {
                Some(MODE_GITLINK) => Held::Gitlink,
                _ => Held::Nothing,
            };
        }
        for (path, mode, _) in &self.entries[self.first_at(directory)..] {
            if !path.starts_with(directory) {
                break;
            }
            match path.get(directory.len()) {
                None if *mode == MODE_GITLINK => return Held::Gitlink,
                None => {}
                Some(b'/') => return Held::Directory,
                Some(byte) if *byte > b'/' => break,
                Some(_) => {}
            }
        }
        Held::Nothing
    }

    /// `index_name_is_other`: whether no entry of any stage has exactly
    /// this name, a slash at its end left aside.
    pub(super) fn is_other(&self, name: &[u8]) -> bool {
        let name = name.strip_suffix(b"/").unwrap_or(name);
        let at = self.first_at(name);
        !self
            .entries
            .get(at)
            .is_some_and(|(path, _, _)| path == name)
    }
}

/// The ignore rules of a work tree as the walk reads them.
pub(super) struct Excludes {
    root: PathBuf,
    case: gix::glob::pattern::Case,
    pub(super) fold: bool,
    /// `info/exclude` and the file of the user, asked in that order.
    shared: [Option<Rc<IgnoreFile>>; 2],
    files: HashMap<Vec<u8>, Option<Rc<IgnoreFile>>>,
    /// Whether a directory, or one it lies in, is excluded.
    leading: HashMap<Vec<u8>, bool>,
}

/// The directory `path` lies in, empty at the root.
fn parent(path: &[u8]) -> &[u8] {
    match path.iter().rposition(|byte| *byte == b'/') {
        Some(at) => &path[..at],
        None => b"",
    }
}

/// Whether the last rule that matches `path` in the first of `files` that
/// has one excludes it: `Some(true)` for a rule that is not negated.
fn excluding(
    files: &[&IgnoreFile],
    path: &[u8],
    is_dir: bool,
    case: gix::glob::pattern::Case,
) -> Option<bool> {
    let name = path.iter().rposition(|byte| *byte == b'/').map(|at| at + 1);
    files.iter().find_map(|file| {
        gix_ignore::search::pattern_matching_relative_path(
            &file.list,
            path.into(),
            name,
            Some(is_dir),
            case,
        )
        .map(|matched| !matched.pattern.is_negative())
    })
}

impl Excludes {
    /// The rules of the work tree at `root`, with `info/exclude` and the
    /// file of the user already read.
    pub(super) fn new(root: &Path, fold: bool, shared: [Option<Rc<IgnoreFile>>; 2]) -> Self {
        Excludes {
            root: root.to_path_buf(),
            case: match fold {
                true => gix::glob::pattern::Case::Fold,
                false => gix::glob::pattern::Case::Sensitive,
            },
            fold,
            shared,
            files: HashMap::new(),
            leading: HashMap::new(),
        }
    }

    /// The `.gitignore` of `directory`, empty for the root.
    fn own(&mut self, directory: &[u8]) -> Result<Option<Rc<IgnoreFile>>> {
        if let Some(file) = self.files.get(directory) {
            return Ok(file.clone());
        }
        let mut source = directory.to_vec();
        if !source.is_empty() {
            source.push(b'/');
        }
        source.extend_from_slice(b".gitignore");
        let file = in_tree(&self.root, &source)?;
        let file = IgnoreFile::load(&file, &source, false, self.fold)?;
        self.files.insert(directory.to_vec(), file.clone());
        Ok(file)
    }

    /// The `.gitignore` files from the root down to `directory`.
    fn stack(&mut self, directory: &[u8]) -> Result<Vec<Rc<IgnoreFile>>> {
        let mut found = Vec::new();
        found.extend(self.own(b"")?);
        for (at, byte) in directory.iter().enumerate() {
            if *byte == b'/' {
                found.extend(self.own(&directory[..at])?);
            }
        }
        if !directory.is_empty() {
            found.extend(self.own(directory)?);
        }
        Ok(found)
    }

    /// Whether `directory`, or one it lies in, is excluded, as
    /// `prep_exclude` finds it on its way down.
    fn directory_excluded(&mut self, directory: &[u8]) -> Result<bool> {
        if directory.is_empty() {
            return Ok(false);
        }
        if let Some(known) = self.leading.get(directory) {
            return Ok(*known);
        }
        let above = parent(directory);
        let excluded = if self.directory_excluded(above)? {
            true
        } else {
            let own = self.stack(above)?;
            let [exclude, global] = &self.shared;
            let files = in_order(&own, [exclude, global]);
            excluding(&files, directory, true, self.case) == Some(true)
        };
        self.leading.insert(directory.to_vec(), excluded);
        Ok(excluded)
    }

    /// `is_excluded`: whether the rules hide `path`.
    pub(super) fn excluded(&mut self, path: &[u8], is_dir: bool) -> Result<bool> {
        let above = parent(path);
        if self.directory_excluded(above)? {
            return Ok(true);
        }
        let own = self.stack(above)?;
        let [exclude, global] = &self.shared;
        let files = in_order(&own, [exclude, global]);
        Ok(excluding(&files, path, is_dir, self.case) == Some(true))
    }
}

/// How the walk treats a path, in `dir.c`'s order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Treatment {
    Nothing,
    Recurse,
    Excluded,
    Untracked,
}

/// What a walk shows, as the flags of `dir.c` say it.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct Flags {
    /// `DIR_SHOW_OTHER_DIRECTORIES`: an untracked directory is shown as
    /// one entry.
    pub(super) directories: bool,
    /// `DIR_HIDE_EMPTY_DIRECTORIES`.
    pub(super) hide_empty: bool,
    /// `DIR_SHOW_IGNORED`: ignored paths instead of untracked ones.
    pub(super) only_ignored: bool,
    /// `DIR_SHOW_IGNORED_TOO`: ignored paths beside untracked ones.
    pub(super) ignored_too: bool,
    /// `DIR_SHOW_IGNORED_TOO_MODE_MATCHING`.
    pub(super) matching: bool,
    /// `DIR_COLLECT_IGNORED`: ignored paths a pathspec names.
    pub(super) collect_ignored: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Directory,
    File,
    Link,
    Other,
}

fn kind_of(file_type: std::fs::FileType) -> Kind {
    if file_type.is_dir() {
        Kind::Directory
    } else if file_type.is_file() {
        Kind::File
    } else if file_type.is_symlink() {
        Kind::Link
    } else {
        Kind::Other
    }
}

/// One walk of a work tree.
pub(super) struct Walk<'a> {
    root: PathBuf,
    tracked: &'a Tracked,
    excludes: &'a mut Excludes,
    pathspec: &'a Pathspec,
    flags: Flags,
    fold: bool,
    precompose: bool,
    /// The real path of the repository's own directory.
    git_dir: Option<PathBuf>,
    /// What `dir.c` collects in `entries`: untracked paths, or ignored
    /// ones under `DIR_SHOW_IGNORED`.
    pub(super) entries: Vec<Vec<u8>>,
    /// What it collects in `ignored`.
    pub(super) ignored: Vec<Vec<u8>>,
}

impl<'a> Walk<'a> {
    pub(super) fn new(
        repo: &Repo,
        tracked: &'a Tracked,
        excludes: &'a mut Excludes,
        pathspec: &'a Pathspec,
        flags: Flags,
    ) -> Result<Self> {
        let precompose = repo.precomposes()?;
        let fold = excludes.fold;
        Ok(Walk {
            root: repo.root.clone(),
            tracked,
            excludes,
            pathspec,
            flags,
            fold,
            precompose,
            git_dir: repo.inner.git_dir().canonicalize().ok(),
            entries: Vec::new(),
            ignored: Vec::new(),
        })
    }
}

impl Walk<'_> {
    /// `fill_directory`: walks from the leading directories the pathspecs
    /// share and sorts what was found.
    pub(super) fn fill(&mut self) -> Result<()> {
        let prefix = self.pathspec.common_prefix().to_vec();
        if !prefix.is_empty() && self.beyond_link(&prefix) {
            return Ok(());
        }
        if prefix.is_empty() || self.treat_leading_path(&prefix)? {
            self.read_directory(&prefix, false, false)?;
        }
        self.entries.sort();
        self.ignored.sort();
        Ok(())
    }

    /// `has_symlink_leading_path` for a path that ends in a slash.
    fn beyond_link(&self, path: &[u8]) -> bool {
        path.iter().enumerate().any(|(at, byte)| {
            *byte == b'/'
                && byte_path(&path[..at]).is_ok_and(|leading| {
                    self.root
                        .join(leading)
                        .symlink_metadata()
                        .is_ok_and(|found| found.file_type().is_symlink())
                })
        })
    }

    fn same_name(&self, one: &[u8], two: &[u8]) -> bool {
        match self.fold {
            true => one.eq_ignore_ascii_case(two),
            false => one == two,
        }
    }

    /// `treat_leading_path`.
    fn treat_leading_path(&mut self, path: &[u8]) -> Result<bool> {
        let mut length = path.len();
        while length > 0 && path[length - 1] == b'/' {
            length -= 1;
        }
        if length == 0 {
            return Ok(true);
        }
        let (mut end, mut state) = (0, Treatment::Nothing);
        let mut last;
        loop {
            let start = end + usize::from(end != 0);
            end = path[start..length]
                .iter()
                .position(|byte| *byte == b'/')
                .map_or(length, |at| start + at);
            if !in_tree(&self.root, &path[..end])?.is_dir() {
                last = path[..end].to_vec();
                break;
            }
            let (treated, treated_path) =
                self.treat_path(&path[..start], &path[start..end], Kind::Directory)?;
            state = treated;
            last = treated_path;
            if state != Treatment::Recurse || length <= end {
                break;
            }
        }
        self.add_found(&last, state);
        Ok(state == Treatment::Recurse)
    }

    /// `treat_path`: how the walk treats the entry `name` of `base`.
    fn treat_path(&mut self, base: &[u8], name: &[u8], kind: Kind) -> Result<(Treatment, Vec<u8>)> {
        let mut path = base.to_vec();
        if name == b"." || name == b".." || self.same_name(name, b".git") {
            return Ok((Treatment::Nothing, path));
        }
        path.extend_from_slice(name);
        if self.pathspec.simplify_away(&path) {
            return Ok((Treatment::Nothing, path));
        }
        let held = self.tracked.file(&path).is_some();
        if kind != Kind::Directory && held {
            return Ok((Treatment::Nothing, path));
        }
        let excluded = self.excludes.excluded(&path, kind == Kind::Directory)?;
        if excluded && !(self.flags.only_ignored || self.flags.ignored_too) {
            return Ok((Treatment::Excluded, path));
        }
        match kind {
            Kind::Directory => {
                path.push(b'/');
                let state = self.treat_directory(&path, excluded)?;
                Ok((state, path))
            }
            Kind::File | Kind::Link => {
                if self.pathspec.matches(&path, false) == 0 {
                    return Ok((Treatment::Nothing, path));
                }
                match excluded {
                    true => Ok((Treatment::Excluded, path)),
                    false => Ok((Treatment::Untracked, path)),
                }
            }
            Kind::Other => Ok((Treatment::Nothing, path)),
        }
    }

    /// `treat_directory` for `directory`, which ends in a slash.
    fn treat_directory(&mut self, directory: &[u8], excluded: bool) -> Result<Treatment> {
        let bare = &directory[..directory.len() - 1];
        match self.tracked.directory(bare) {
            Held::Directory => return Ok(Treatment::Recurse),
            Held::Gitlink => return Ok(Treatment::Nothing),
            Held::Nothing => {}
        }
        let mut how = 0;
        if !excluded {
            how = self.pathspec.matches_with(
                directory,
                Asked {
                    directory: false,
                    leading: true,
                },
                None,
            );
            if how == 0 {
                return Ok(Treatment::Nothing);
            }
        }
        if self.nested_repository(bare)? {
            if how == MATCHED_LEADING {
                return Ok(Treatment::Nothing);
            }
            return Ok(match excluded {
                true => Treatment::Excluded,
                false => Treatment::Untracked,
            });
        }
        let flags = self.flags;
        if !flags.directories {
            if excluded && flags.ignored_too && flags.matching {
                if !flags.hide_empty {
                    return Ok(Treatment::Excluded);
                }
                if self.read_directory(directory, true, true)? == Treatment::Excluded {
                    return Ok(Treatment::Excluded);
                }
                return Ok(Treatment::Nothing);
            }
            return Ok(Treatment::Recurse);
        }
        if how == MATCHED_LEADING {
            return Ok(Treatment::Recurse);
        }
        if excluded {
            if !flags.hide_empty {
                return Ok(Treatment::Excluded);
            }
            if flags.ignored_too && flags.matching {
                return Ok(Treatment::Excluded);
            }
        }
        if !excluded && !(flags.only_ignored || flags.ignored_too || flags.hide_empty) {
            return Ok(Treatment::Untracked);
        }
        let check_only = flags.hide_empty && !flags.ignored_too;
        let stop_early = check_only && excluded;
        let (ignored_before, entries_before) = (self.ignored.len(), self.entries.len());
        let mut state = self.read_directory(directory, check_only, stop_early)?;
        if state == Treatment::Excluded {
            if flags.ignored_too && flags.matching {
                state = Treatment::Nothing;
            } else {
                self.ignored.truncate(ignored_before);
            }
        }
        if flags.ignored_too {
            self.entries.truncate(entries_before);
        }
        if state == Treatment::Nothing && !flags.hide_empty {
            state = match excluded {
                true => Treatment::Excluded,
                false => Treatment::Untracked,
            };
        }
        Ok(state)
    }

    /// `read_directory_recursive` for `base`, empty for the root or ending
    /// in a slash.
    fn read_directory(
        &mut self,
        base: &[u8],
        check_only: bool,
        stop_early: bool,
    ) -> Result<Treatment> {
        let mut state = Treatment::Nothing;
        let directory = match base.is_empty() {
            true => self.root.to_path_buf(),
            false => in_tree(&self.root, base)?,
        };
        // `git` passes over a directory it cannot read.
        let Ok(reader) = std::fs::read_dir(&directory) else {
            return Ok(state);
        };
        for entry in reader {
            let Ok(entry) = entry else { break };
            let name = entry.file_name();
            let mut name = name.as_encoded_bytes().to_vec();
            if self.precompose {
                name = precomposed(name)?;
            }
            let kind = match entry.file_type() {
                Ok(found) => kind_of(found),
                Err(_) => match entry.path().symlink_metadata() {
                    Ok(found) => kind_of(found.file_type()),
                    Err(_) => Kind::Other,
                },
            };
            let (treated, path) = self.treat_path(base, &name, kind)?;
            state = state.max(treated);
            if treated == Treatment::Recurse {
                state = state.max(self.read_directory(&path, check_only, stop_early)?);
            }
            if check_only {
                if stop_early && state >= Treatment::Excluded {
                    state = Treatment::Excluded;
                    break;
                }
                if state == Treatment::Untracked {
                    break;
                }
                continue;
            }
            self.add_found(&path, treated);
        }
        Ok(state)
    }

    /// `add_path_to_appropriate_result_list`.
    fn add_found(&mut self, path: &[u8], state: Treatment) {
        match state {
            Treatment::Excluded => {
                if self.flags.only_ignored {
                    self.add_entry(path);
                } else if (self.flags.ignored_too
                    || (self.flags.collect_ignored && self.pathspec.names(path)))
                    && self.tracked.is_other(path)
                {
                    self.ignored.push(path.to_vec());
                }
            }
            Treatment::Untracked if !self.flags.only_ignored => self.add_entry(path),
            _ => {}
        }
    }

    fn add_entry(&mut self, path: &[u8]) {
        if self.tracked.file(path).is_none() {
            self.entries.push(path.to_vec());
        }
    }

    /// Whether `directory` holds a repository of its own, as
    /// `is_nonbare_repository_dir` finds one, other than this one.
    fn nested_repository(&self, directory: &[u8]) -> Result<bool> {
        let directory = in_tree(&self.root, directory)?;
        if !holds_repository(&directory) {
            return Ok(false);
        }
        let own = directory.join(".git").canonicalize().ok();
        Ok(own.is_none() || own != self.git_dir)
    }
}

/// A name as `git` reads it from a directory or its command line under
/// `core.precomposeUnicode`: text with its decomposed characters composed.
/// `git` composes with the converter of the system, which leaves alone
/// what Unicode would replace by another character on its own, such as
/// the Kelvin sign, so a name that holds one is refused. A name that is no
/// text stays as it is.
pub(super) fn precomposed(name: Vec<u8>) -> Result<Vec<u8>> {
    if name.is_ascii() {
        return Ok(name);
    }
    let text = match String::from_utf8(name) {
        Ok(text) => text,
        Err(error) => return Ok(error.into_bytes()),
    };
    let mut one = [0; 4];
    for character in text.chars() {
        let alone: &str = character.encode_utf8(&mut one);
        if gix::utils::str::precompose(alone.into()) != alone {
            return unsupported(format!(
                "the name {text:?} under core.precomposeUnicode, whose character {character:?} \
                 Unicode composes otherwise than the system"
            ));
        }
    }
    Ok(gix::utils::str::precompose(text.into())
        .into_owned()
        .into_bytes())
}

/// `validate_headref`: a `HEAD` that names a ref or holds an object id.
fn valid_head(file: &Path) -> bool {
    let Ok(found) = file.symlink_metadata() else {
        return false;
    };
    if found.file_type().is_symlink() {
        return std::fs::read_link(file)
            .is_ok_and(|target| target.as_os_str().as_encoded_bytes().starts_with(b"refs/"));
    }
    let Ok(bytes) = std::fs::read(file) else {
        return false;
    };
    let bytes = &bytes[..bytes.len().min(255)];
    if let Some(name) = bytes.strip_prefix(b"ref:") {
        let name = name.trim_ascii_start();
        if name.starts_with(b"refs/") {
            return true;
        }
    }
    let hex = |length: usize| {
        bytes.len() >= length
            && bytes[..length].iter().all(u8::is_ascii_hexdigit)
            && bytes
                .get(length)
                .is_none_or(|after| !after.is_ascii_hexdigit())
    };
    hex(40) || hex(64)
}

/// Whether `path` is a directory a search may enter.
fn searchable(path: &Path) -> bool {
    match std::fs::metadata(path) {
        #[cfg(unix)]
        Ok(found) => {
            use std::os::unix::fs::PermissionsExt;
            found.permissions().mode() & 0o111 != 0
        }
        #[cfg(not(unix))]
        Ok(_) => true,
        Err(_) => false,
    }
}

/// `is_git_directory`.
pub(super) fn is_git_directory(directory: &Path) -> bool {
    if !valid_head(&directory.join("HEAD")) {
        return false;
    }
    let common = match std::env::var_os("GIT_COMMON_DIR") {
        Some(common) => PathBuf::from(common),
        None => match std::fs::read(directory.join("commondir")) {
            Ok(mut named) => {
                while named
                    .last()
                    .is_some_and(|byte| matches!(byte, b'\n' | b'\r'))
                {
                    named.pop();
                }
                match byte_path(&named) {
                    Ok(named) => directory.join(named),
                    Err(_) => return false,
                }
            }
            Err(_) => directory.to_path_buf(),
        },
    };
    let objects = match std::env::var_os("GIT_OBJECT_DIRECTORY") {
        Some(objects) => PathBuf::from(objects),
        None => common.join("objects"),
    };
    searchable(&objects) && searchable(&common.join("refs"))
}

/// `is_nonbare_repository_dir`: whether `directory/.git` is a repository
/// or a file that names one; a file that cannot be read counts.
pub(super) fn holds_repository(directory: &Path) -> bool {
    let dot_git = directory.join(".git");
    let Ok(found) = std::fs::metadata(&dot_git) else {
        return false;
    };
    if !found.is_file() {
        return is_git_directory(&dot_git);
    }
    if found.len() > 1 << 20 {
        return false;
    }
    let Ok(bytes) = std::fs::read(&dot_git) else {
        return true;
    };
    let Some(named) = bytes.strip_prefix(b"gitdir: ") else {
        return false;
    };
    let mut named = named;
    while named
        .last()
        .is_some_and(|byte| matches!(byte, b'\n' | b'\r'))
    {
        named = &named[..named.len() - 1];
    }
    if named.is_empty() {
        return false;
    }
    match byte_path(named) {
        Ok(named) => is_git_directory(&directory.join(named)),
        Err(_) => false,
    }
}

/// Which of the work tree's paths `ls_files` lists.
#[derive(Debug, Clone, Copy, Default)]
pub(in crate::git) struct Untracked {
    /// `--cached`: the paths of the index.
    pub(in crate::git) cached: bool,
    /// `--others`: the paths the index does not hold.
    pub(in crate::git) others: bool,
    /// `--ignored`: of those, the ignored ones instead.
    pub(in crate::git) ignored: bool,
    /// `--directory`: an untracked directory as one entry.
    pub(in crate::git) directory: bool,
}

impl Repo {
    /// The entries of the index file at `path`, none where there is no
    /// file: path, mode and stage.
    pub(super) fn tracked_entries(&self, path: &Path) -> Result<Vec<(Vec<u8>, u32, u8)>> {
        match self.read_index(path)? {
            Some(file) => tracked_of(&file, path),
            None => Ok(Vec::new()),
        }
    }

    /// `git check-ignore --quiet -- <path>`: whether a rule that is not
    /// negated hides `path` while the index holds nothing the path names
    /// as a pathspec. `None` where `git` refuses the path: one inside a
    /// submodule of the index.
    pub(in crate::git) fn ignores_untracked(
        &self,
        settings: &IgnoreSettings,
        path: &[u8],
    ) -> Result<Option<bool>> {
        let path = match self.precomposes()? {
            true => precomposed(path.to_vec())?,
            false => path.to_vec(),
        };
        let element = String::from_utf8(path.clone())
            .map_err(|_| crate::error::Error::message("a path that is no text"))?;
        let pathspec = Pathspec::parse(&[element], &self.root)?;
        let entries = self.tracked_entries(&self.index_path())?;
        let mut seen = vec![0; 1];
        for (entry, mode, _) in &entries {
            if *mode == MODE_GITLINK
                && path.len() > entry.len() + 1
                && path.starts_with(entry)
                && path[entry.len()] == b'/'
            {
                return Ok(None);
            }
        }
        for (entry, mode, _) in &entries {
            pathspec.matches_with(
                entry,
                Asked {
                    directory: *mode == MODE_GITLINK,
                    leading: false,
                },
                Some(&mut seen),
            );
        }
        if seen[0] != 0 {
            return Ok(Some(false));
        }
        let rules = self.ignore_rules(settings, &[path.as_slice()])?;
        let rule = rules.into_iter().next().flatten();
        Ok(Some(
            rule.is_some_and(|(_, _, pattern)| !pattern.starts_with(b"!")),
        ))
    }

    /// `pathspecs` as `git` parses them from its command line at the root,
    /// composed under `core.precomposeUnicode`.
    pub(super) fn pathspec(&self, pathspecs: &[String]) -> Result<Pathspec> {
        Pathspec::parse(&self.arguments(pathspecs)?, &self.root)
    }

    /// `texts` as `git` reads them from its command line
    /// (`precompose_argv_prefix`): composed under `core.precomposeUnicode`.
    pub(super) fn arguments<T: AsRef<str>>(&self, texts: &[T]) -> Result<Vec<String>> {
        let ascii = texts.iter().all(|text| text.as_ref().is_ascii());
        if ascii || !self.precomposes()? {
            return Ok(texts.iter().map(|text| text.as_ref().to_owned()).collect());
        }
        texts
            .iter()
            .map(|text| {
                let bytes = precomposed(text.as_ref().as_bytes().to_vec())?;
                Ok(String::from_utf8(bytes).expect("composed text"))
            })
            .collect()
    }

    /// Whether `git` composes the names it reads, which it does on macOS
    /// only.
    pub(super) fn precomposes(&self) -> Result<bool> {
        if !cfg!(target_os = "macos") {
            return Ok(false);
        }
        Ok(self
            .facts()
            .boolean("core.precomposeUnicode")
            .map_err(crate::error::Error::message)?
            .unwrap_or(false))
    }

    /// The rules of the walk of this checkout.
    pub(super) fn excludes(&self) -> Result<Excludes> {
        let (home, xdg) = (
            std::env::var_os("HOME"),
            std::env::var_os("XDG_CONFIG_HOME"),
        );
        let settings = self
            .facts()
            .ignore_settings(home.as_deref(), xdg.as_deref())?;
        let character_type = crate::process::git_character_type();
        let character_type = character_type
            .as_deref()
            .map(std::ffi::OsStr::as_encoded_bytes);
        super::character_type_refusal(settings.fold, character_type)?;
        let shared = self.shared_ignore_files(&settings)?;
        Ok(Excludes::new(&self.root, settings.fold, shared))
    }

    /// `git ls-files [--cached] [--others [--ignored] [--directory]]
    /// --exclude-standard -z -- <pathspecs>` with the index file at
    /// `index`, the checkout's own where there is none: the paths in the
    /// order `git` prints them, an entry of the index once for each stage.
    pub(in crate::git) fn ls_files(
        &self,
        index: Option<&Path>,
        listing: Untracked,
        pathspecs: &[String],
    ) -> Result<Vec<Vec<u8>>> {
        let Some(_) = self.inner.workdir() else {
            return failed("this operation must be run in a work tree");
        };
        self.refuse_sparse_checkout()?;
        let index = match index {
            Some(index) => index.to_path_buf(),
            None => self.index_path(),
        };
        let pathspec = self.pathspec(pathspecs)?;
        let mut excludes = self.excludes()?;
        let tracked = Tracked::new(self.tracked_entries(&index)?, excludes.fold);
        let mut listed = Vec::new();
        if listing.others {
            let flags = Flags {
                directories: listing.directory,
                only_ignored: listing.ignored,
                ..Flags::default()
            };
            let mut walk = Walk::new(self, &tracked, &mut excludes, &pathspec, flags)?;
            walk.fill()?;
            let prefix = pathspec.common_prefix().len();
            for entry in std::mem::take(&mut walk.entries) {
                if !tracked.is_other(&entry) {
                    continue;
                }
                // A leading directory of what the pathspecs share that the
                // walk found to stand for itself.
                if entry.len() < prefix {
                    return failed(
                        "git ls-files: internal error - directory entry not superset of prefix",
                    );
                }
                listed.push(entry);
            }
        }
        if listing.cached {
            for (path, mode, _) in tracked.entries() {
                // `git` takes the kind of an entry from its mode in the
                // byte order of the file, which on the machines it is
                // built for names no kind, and then asks the work tree,
                // which a rule for directories alone decides by.
                if listing.ignored {
                    let found = in_tree(&self.root, path)?.symlink_metadata();
                    let is_dir = found.is_ok_and(|found| found.is_dir());
                    if !excludes.excluded(path, is_dir)? {
                        continue;
                    }
                }
                if pathspec.matches(path, *mode == MODE_GITLINK) == 0 {
                    continue;
                }
                listed.push(path.clone());
            }
        }
        Ok(listed)
    }
}

/// The entries of the index file `file`, read from `path`: path, mode and
/// stage.
pub(super) fn tracked_of(file: &gix::index::File, path: &Path) -> Result<Vec<(Vec<u8>, u32, u8)>> {
    if file.is_sparse() {
        return unsupported(format!(
            "a sparse index at {} (index.sparse), which holds directories for files",
            path.display()
        ));
    }
    Ok(file
        .entries()
        .iter()
        .map(|entry| {
            (
                entry.path(file).to_vec(),
                entry.mode.bits(),
                entry.stage_raw() as u8,
            )
        })
        .collect())
}
