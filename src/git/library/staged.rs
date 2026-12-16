//! What `git diff --cached` finds between a tree and an index: the paths
//! that changed, the paths a change adds once renames are detected, and
//! the report of `--check`.

use std::cmp::Ordering;
use std::path::{Path, PathBuf};

use super::attributes::{Attributes, Value};
use super::index_writes::MODE_GITLINK;
use super::renames::{self, Pair, Spec};
use super::{Repo, failed, unsupported, whitespace, xdiff};
use crate::error::{Error, Result};

/// An entry of the index as `git diff --cached` compares it.
struct Staged {
    path: Vec<u8>,
    mode: u32,
    id: gix::ObjectId,
    stage: u8,
}

fn spec(path: &[u8], mode: u32, id: gix::ObjectId) -> Spec {
    Spec {
        path: path.to_vec(),
        mode,
        id,
    }
}

/// How alike two files of the same name have to be for a rename, in
/// hundredths of the way from the least score to an exact match, as
/// `GIT_BASENAME_FACTOR` may say.
pub(super) fn basename_factor() -> Result<i64> {
    match std::env::var_os("GIT_BASENAME_FACTOR") {
        None => Ok(50),
        Some(value) => {
            let factor = whitespace::leading_number(value.as_encoded_bytes());
            if !(0..=100).contains(&factor) {
                return unsupported("GIT_BASENAME_FACTOR outside of 0 to 100");
            }
            Ok(factor)
        }
    }
}

/// What the rename detection and the check read of the files: blobs, and
/// the text `git` shows for a submodule.
pub(super) struct Blobs<'r> {
    repo: &'r Repo,
    /// The index file whose attributes count, none for a comparison of two
    /// commits, for which `git` does not read the index.
    index: Option<PathBuf>,
    attributes: Option<Attributes<'r>>,
}

impl<'r> Blobs<'r> {
    /// The blobs of `repo`, with the attributes of the index file at
    /// `index` and the work tree.
    pub(super) fn new(repo: &'r Repo, index: PathBuf) -> Self {
        Blobs {
            repo,
            index: Some(index),
            attributes: None,
        }
    }

    /// The blobs of `repo`, with the attributes of the work tree alone.
    pub(super) fn of_trees(repo: &'r Repo) -> Self {
        Blobs {
            repo,
            index: None,
            attributes: None,
        }
    }

    fn attributes(&mut self) -> Result<&mut Attributes<'r>> {
        if self.attributes.is_none() {
            self.attributes = Some(self.repo.attributes_from(self.index.as_deref())?);
        }
        Ok(self.attributes.as_mut().expect("set above"))
    }
}

impl renames::Contents for Blobs<'_> {
    fn size(&mut self, spec: &Spec) -> Result<u64> {
        match self.repo.header(spec.id)? {
            Some(header) => Ok(header.size()),
            None => failed(format!("unable to read {}", spec.id)),
        }
    }

    fn bytes(&mut self, spec: &Spec) -> Result<Vec<u8>> {
        if spec.mode == MODE_GITLINK {
            return Ok(format!("Subproject commit {}\n", spec.id).into_bytes());
        }
        match self.repo.header(spec.id)? {
            Some(_) => Ok(self.repo.read(spec.id)?.1),
            None => failed(format!("unable to read {}", spec.id)),
        }
    }

    /// `diff_filespec_is_binary`: the diff driver of a regular file, which
    /// its attribute `diff` names, may say; a file of another kind has the
    /// driver `default`. Else a NUL among the first 8000 bytes makes it
    /// binary.
    fn is_binary(&mut self, spec: &Spec, bytes: &[u8]) -> Result<bool> {
        let said = match spec.mode & 0o170000 == 0o100000 {
            false => self.driver_says(b"default")?,
            true => match self.attributes()?.of(&spec.path, &[b"diff"])?.remove(0) {
                Value::Unset => Some(true),
                Value::Set => Some(false),
                Value::Unspecified => self.driver_says(b"default")?,
                Value::Text(driver) if self.repo.facts().has_subsection("diff", &driver) => {
                    self.driver_says(&driver)?
                }
                // A driver `git` knows by itself says nothing; one it does
                // not know is `default`.
                Value::Text(_) => match self.driver_says(b"default")? {
                    None => None,
                    Some(_) => {
                        return unsupported(
                            "a diff driver no diff.<driver> setting defines while \
                             diff.default.binary is set",
                        );
                    }
                },
            },
        };
        Ok(said.unwrap_or_else(|| bytes[..bytes.len().min(8000)].contains(&0)))
    }
}

impl Blobs<'_> {
    /// What `diff.<driver>.binary` says, `None` for `auto` or nothing.
    fn driver_says(&self, driver: &[u8]) -> Result<Option<bool>> {
        let Ok(driver) = std::str::from_utf8(driver) else {
            return unsupported("a diff driver whose name is not UTF-8");
        };
        let key = format!("diff.{driver}.binary");
        match self.repo.facts().bytes(&key) {
            None => Ok(None),
            Some(Some(value)) if value.eq_ignore_ascii_case(b"auto") => Ok(None),
            Some(value) => super::super::facts::boolean_of(value)
                .map(Some)
                .ok_or_else(|| {
                    Error::message(format!(
                        "fatal: bad boolean config value '{}' for '{key}'",
                        String::from_utf8_lossy(value.unwrap_or_default())
                    ))
                }),
        }
    }
}

impl Repo {
    /// The index file `git` reads with `GIT_INDEX_FILE` set to `index`,
    /// which is read from the root, and without it where there is none.
    pub(super) fn index_file(&self, index: Option<&Path>) -> PathBuf {
        match index {
            Some(index) => self.root.join(index),
            None => self.index_path(),
        }
    }

    /// The tree `git diff --cached` compares with: the one of `base`, or
    /// of `HEAD`, which on an unborn branch is the empty tree.
    fn compared_tree(&self, base: Option<&str>) -> Result<Option<gix::ObjectId>> {
        match base {
            Some(base) => self.root_tree(base).map(Some),
            None => match self.resolve("HEAD")? {
                Some(_) => self.root_tree("HEAD").map(Some),
                None => Ok(None),
            },
        }
    }

    /// The entries of an index as `git diff --cached` sees them: an entry
    /// added with intent to add is not there, and a directory of a sparse
    /// index stands for the entries of its tree. The entries below the
    /// directories of `same`, sorted, are left out.
    fn compared_entries(&self, file: &gix::index::File, same: &[Vec<u8>]) -> Result<Vec<Staged>> {
        let mut found = Vec::new();
        for entry in file.entries() {
            if entry
                .flags
                .contains(gix::index::entry::Flags::INTENT_TO_ADD)
            {
                continue;
            }
            let path: &[u8] = entry.path(file);
            // The greatest directory not after the path is the only one
            // that can hold it, because none of them holds another.
            let before = same.partition_point(|directory| directory.as_slice() <= path);
            if before > 0 && path.starts_with(&same[before - 1]) {
                continue;
            }
            let path = path.to_vec();
            if entry.mode.is_sparse() {
                let mut directory = path;
                if !directory.ends_with(b"/") {
                    directory.push(b'/');
                }
                for below in self.tree_files(entry.id)? {
                    let mut full = directory.clone();
                    full.extend_from_slice(&below.path);
                    found.push(Staged {
                        path: full,
                        mode: below.mode,
                        id: below.id,
                        stage: 0,
                    });
                }
                continue;
            }
            found.push(Staged {
                path,
                mode: entry.mode.bits(),
                id: entry.id,
                stage: entry.stage_raw() as u8,
            });
        }
        Ok(found)
    }

    /// The changes `git diff --cached` queues from the tree of `base` (or
    /// of `HEAD`) to the index file at `index`, among the paths
    /// `pathspecs` select (all where there is none), in the order of their
    /// paths, before renames are detected: an unresolved path once.
    fn staged_pairs(
        &self,
        index: &Path,
        base: Option<&str>,
        pathspecs: &[String],
    ) -> Result<Vec<Pair>> {
        let mut search = super::pathspec_search(&self.root, pathspecs, false)?;
        let mut selected = |path: &[u8], mode: u32| match search.as_mut() {
            None => true,
            Some(search) => search
                .pattern_matching_relative_path(
                    path.into(),
                    Some(mode == MODE_GITLINK),
                    &mut |_, _, _, _| false,
                )
                .is_some_and(|found| !found.is_excluded()),
        };
        let file = self.read_index(index)?;
        let pairs = self.compared_pairs(file.as_deref(), base, &mut selected)?;
        let gitlink =
            |side: &Option<Spec>| side.as_ref().is_some_and(|side| side.mode == MODE_GITLINK);
        if pairs
            .iter()
            .any(|pair| gitlink(&pair.one) || gitlink(&pair.two))
        {
            self.refuse_submodule_settings(index)?;
        }
        Ok(pairs)
    }

    /// The changes `git diff --cached` queues from the tree of `base` (or
    /// of `HEAD`) to the index `file` as read (none where there is no
    /// file), among the paths `selected` takes by path and mode, before
    /// renames are detected and whatever the settings of submodules say.
    pub(super) fn compared_pairs(
        &self,
        file: Option<&gix::index::File>,
        base: Option<&str>,
        selected: &mut dyn FnMut(&[u8], u32) -> bool,
    ) -> Result<Vec<Pair>> {
        if self.facts().bytes("diff.orderFile").is_some() {
            return unsupported("diff.orderFile, which orders what `git diff` lists");
        }
        let mut same = Vec::new();
        let tree = match self.compared_tree(base)? {
            Some(tree) => {
                let cache = file.and_then(|file| file.tree());
                self.tree_files_beside(tree, cache, &mut same)?
            }
            None => Vec::new(),
        };
        same.sort();
        let staged = match file {
            Some(file) => self.compared_entries(file, &same)?,
            None => Vec::new(),
        };
        let mut pairs = Vec::new();
        let (mut one, mut two) = (0, 0);
        while one < tree.len() || two < staged.len() {
            let order = match (tree.get(one), staged.get(two)) {
                (Some(old), Some(new)) => old.path.cmp(&new.path),
                (Some(_), None) => Ordering::Less,
                (None, _) => Ordering::Greater,
            };
            if order == Ordering::Less {
                let old = &tree[one];
                if selected(&old.path, old.mode) {
                    pairs.push(Pair {
                        path: old.path.clone(),
                        one: Some(spec(&old.path, old.mode, old.id)),
                        two: None,
                        unmerged: false,
                    });
                }
                one += 1;
                continue;
            }
            let new = &staged[two];
            let end = two
                + staged[two..]
                    .iter()
                    .take_while(|entry| entry.path == new.path)
                    .count();
            let unmerged = staged[two..end].iter().any(|entry| entry.stage != 0);
            let old = (order == Ordering::Equal).then(|| &tree[one]);
            if selected(&new.path, new.mode) {
                let one = old.map(|old| spec(&old.path, old.mode, old.id));
                let changed = old.is_none_or(|old| old.mode != new.mode || old.id != new.id);
                if unmerged {
                    pairs.push(Pair {
                        path: new.path.clone(),
                        one,
                        two: None,
                        unmerged: true,
                    });
                } else if changed {
                    pairs.push(Pair {
                        path: new.path.clone(),
                        one,
                        two: Some(spec(&new.path, new.mode, new.id)),
                        unmerged: false,
                    });
                }
            }
            if old.is_some() {
                one += 1;
            }
            two = end;
        }
        Ok(pairs)
    }

    /// Refuses the settings by which `git diff` may leave out a change of a
    /// submodule (`ignore`), which the comparison here does not read:
    /// `diff.ignoreSubmodules`, a `submodule.<name>.ignore` setting, and a
    /// .gitmodules file, which `git` reads from the work tree, else from
    /// the index at `index`, else from the tree of `HEAD`.
    pub(super) fn refuse_submodule_settings(&self, index: &Path) -> Result<()> {
        let facts = self.facts();
        let configured =
            facts.bytes("diff.ignoreSubmodules").is_some() || facts.has_submodule_ignore();
        if configured || self.lists_submodules(index)? {
            return unsupported(
                "a change of a submodule where `diff.ignoreSubmodules`, a `submodule.<name>.ignore` \
                 setting or a .gitmodules file may tell `git diff` to leave it out",
            );
        }
        Ok(())
    }

    /// Whether `git` finds a .gitmodules file to read: in the work tree,
    /// else in the index at `index`, else in the tree of `HEAD`. A `HEAD`
    /// whose tree cannot be read has none, as `git` then reads none.
    fn lists_submodules(&self, index: &Path) -> Result<bool> {
        const LISTED: &[u8] = b".gitmodules";
        if self.root.join(".gitmodules").symlink_metadata().is_ok() {
            return Ok(true);
        }
        if let Some(file) = self.read_index(index)? {
            let indexed = file.entries().iter().any(|entry| {
                let path: &[u8] = entry.path(&file);
                path == LISTED
            });
            if indexed {
                return Ok(true);
            }
        }
        let Ok(Some(_)) = self.resolve("HEAD") else {
            return Ok(false);
        };
        let Ok(head) = self.root_tree("HEAD") else {
            return Ok(false);
        };
        Ok(matches!(
            self.lookup().entry(head, ".gitmodules"),
            Ok(Some(_))
        ))
    }

    /// The paths at which the index file at `index` (or the checkout's)
    /// differs from the tree of `base` (or of `HEAD`), among those
    /// `pathspecs` select (all where there is none), as `git diff --cached
    /// --name-only --no-renames -z` lists them: in the order of their
    /// paths, a path of an unresolved merge once.
    pub(in crate::git) fn staged_changes(
        &self,
        index: Option<&Path>,
        base: Option<&str>,
        pathspecs: &[String],
    ) -> Result<Vec<Vec<u8>>> {
        let index = self.index_file(index);
        Ok(self
            .staged_pairs(&index, base, pathspecs)?
            .into_iter()
            .map(|pair| pair.path)
            .collect())
    }

    /// How `git diff` detects renames: `None` where it does not. `forced`
    /// is `--find-renames`, which detects renames and not copies whatever
    /// `diff.renames` says.
    pub(super) fn rename_settings(&self, forced: bool) -> Result<Option<renames::Settings>> {
        let facts = self.facts();
        let mut copies = false;
        if !forced {
            match facts.bytes("diff.renames") {
                None | Some(None) => {}
                Some(Some(value))
                    if value.eq_ignore_ascii_case(b"copies")
                        || value.eq_ignore_ascii_case(b"copy") =>
                {
                    copies = true;
                }
                Some(value) => match super::super::facts::boolean_of(value) {
                    Some(true) => {}
                    Some(false) => return Ok(None),
                    None => {
                        return failed(format!(
                            "bad boolean config value '{}' for 'diff.renames'",
                            String::from_utf8_lossy(value.unwrap_or_default())
                        ));
                    }
                },
            }
        }
        let limit = facts
            .integer("diff.renameLimit")
            .map_err(Error::message)?
            .unwrap_or(1000);
        Ok(Some(renames::Settings {
            copies,
            limit,
            minimum: renames::DEFAULT_SCORE,
            basename_factor: basename_factor()?,
        }))
    }

    /// The paths that the index file at `index` (or the checkout's) adds
    /// to the tree of `base`, renames not counted, as `git diff --cached
    /// --name-only --find-renames --diff-filter=A -z <base>` lists them.
    pub(in crate::git) fn staged_additions(
        &self,
        index: Option<&Path>,
        base: &str,
    ) -> Result<Vec<Vec<u8>>> {
        let index = self.index_file(index);
        let pairs = self.staged_pairs(&index, Some(base), &[])?;
        let settings = self.rename_settings(true)?.expect("renames are asked for");
        let mut blobs = Blobs::new(self, index);
        let pairs = renames::detected(pairs, &settings, &mut blobs)?;
        Ok(pairs
            .into_iter()
            .filter(|pair| !pair.unmerged && pair.one.is_none() && pair.two.is_some())
            .map(|pair| pair.path)
            .collect())
    }

    /// What `git diff --cached --check <base>` reports for the index file
    /// at `index` (or the checkout's): empty where it finds nothing.
    pub(in crate::git) fn staged_check(&self, index: Option<&Path>, base: &str) -> Result<String> {
        use renames::Contents;
        let configured = whitespace::configured(self.facts())?;
        let index = self.index_file(index);
        let pairs = self.staged_pairs(&index, Some(base), &[])?;
        let mut blobs = Blobs::new(self, index);
        let pairs = match self.rename_settings(false)? {
            Some(settings) => renames::detected(pairs, &settings, &mut blobs)?,
            None => pairs,
        };
        let mut report = Vec::new();
        for pair in &pairs {
            if pair.unmerged {
                continue;
            }
            let Some(two) = &pair.two else {
                continue;
            };
            // What `git` shows of a submodule has nothing to find.
            if two.mode == MODE_GITLINK {
                continue;
            }
            let new = blobs.bytes(two)?;
            if blobs.is_binary(two, &new)? {
                continue;
            }
            let old = match &pair.one {
                Some(one) => blobs.bytes(one)?,
                None => Vec::new(),
            };
            // The rules are those of the path the report names, the new
            // one of a rename.
            let name = &two.path;
            let values = blobs
                .attributes()?
                .of(name, &[b"whitespace", b"conflict-marker-size"])?;
            let rule = whitespace::path_rule(&values[0], configured)?;
            let size = whitespace::marker_size(&values[1]);
            if old.len() > xdiff::LARGEST || new.len() > xdiff::LARGEST {
                let named = pair.one.as_ref().map_or(name, |one| &one.path);
                return failed(format!(
                    "unable to generate checkdiff for {}",
                    String::from_utf8_lossy(named)
                ));
            }
            let added = xdiff::added_lines(&old, &new);
            for (number, (line, added)) in xdiff::records(&new).iter().zip(added).enumerate() {
                if !added {
                    continue;
                }
                let mut line = line.to_vec();
                if !line.ends_with(b"\n") {
                    if rule & whitespace::INCOMPLETE_LINE != 0 {
                        return unsupported(format!(
                            "the whitespace rule incomplete-line for {}, which only Git 2.53 and \
                             later know",
                            String::from_utf8_lossy(name)
                        ));
                    }
                    line.push(b'\n');
                }
                let number = number + 1;
                if whitespace::is_conflict_marker(&line, size) {
                    report.extend_from_slice(name);
                    report.extend_from_slice(
                        format!(":{number}: leftover conflict marker\n").as_bytes(),
                    );
                }
                let errors = whitespace::line_errors(&line, rule);
                if errors != 0 {
                    report.extend_from_slice(name);
                    report.extend_from_slice(
                        format!(":{number}: {}.\n+", whitespace::error_text(errors)).as_bytes(),
                    );
                    report.extend_from_slice(&line);
                }
            }
            if rule & whitespace::BLANK_AT_EOF != 0
                && let Some(at) = whitespace::blank_at_end(&old, &new)
            {
                report.extend_from_slice(name);
                report.extend_from_slice(format!(":{at}: new blank line at EOF.\n").as_bytes());
            }
        }
        Ok(String::from_utf8_lossy(&report).into_owned())
    }
}
