//! `git` itself as the oracle of the tests: for every query that
//! workspace-mgr answers in-process, the `git` commands that define what
//! the answer has to be. Nothing here is compiled into the program; the
//! tests run a query through [`Queries`] once on the repository, which
//! answers in-process, and once on its [`Oracle`], which runs `git`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use super::super::library::{IgnoredFiles, StatusRequest, Untracked, UntrackedFiles};
use super::super::{
    Changed, ConfigForm, DecidingRule, Expected, GitRepo, ListedObject, LoggedCommit, ObjectSize,
    RefEntry, Role, StagedEntry, Start, TreeChange, TreeEntry, TreeRecord, Worktree,
    deciding_rules, ignore_query, invalid_remote_name, is_oid, pathspec_batches,
    refuse_unsafe_remote_name,
};
use super::index_writes::{Decoded, decoded};
use super::worktrees::Step;
use crate::error::{Error, Result};
use crate::process::{ByteOutput, CommandOutput, run_bytes, run_unchecked};

/// The queries the tests ask of the program and of `git`.
pub(crate) trait Queries {
    fn root(&self) -> &Path;

    /// The top level of the checkout the root is in.
    fn top_level(&self) -> Result<PathBuf>;

    fn object_types(&self, oids: &[String]) -> Result<BTreeMap<String, Option<String>>>;
    fn unreplaced_object(&self, oid: &str) -> Result<(String, Vec<u8>)>;
    fn optional_oid(&self, reference: &str) -> Result<Option<String>>;
    fn symbolic_target(&self, reference: &str) -> Result<Option<String>>;
    fn current_branch(&self) -> Result<Option<String>>;
    fn write_blob(&self, bytes: &[u8]) -> Result<String>;
    fn hash_object(&self, kind: &str, bytes: &[u8], write: bool) -> Result<String>;
    fn update_ref(
        &self,
        name: &str,
        new: &str,
        expected: Expected<'_>,
        message: Option<&str>,
    ) -> Result<()>;
    fn config_read(&self, form: ConfigForm, key: &str) -> Result<CommandOutput>;
    fn remote_urls(&self, remote: &str, push: bool, all: bool) -> Result<CommandOutput>;
    fn remote_urls_bytes(&self, remote: &str, push: bool, all: bool) -> Result<Vec<u8>>;
    fn peel(&self, revisions: &[String], to_tree: bool) -> Result<Vec<Option<(String, String)>>>;
    fn tree_entries(&self, revision: &str, paths: &[String])
    -> Result<BTreeMap<String, TreeEntry>>;
    fn list_tree(
        &self,
        revision: &str,
        under: &[String],
        with_trees: bool,
        with_sizes: bool,
    ) -> Result<Vec<TreeRecord>>;
    fn file_ids(
        &self,
        revision: &str,
        paths: &[String],
        regular_only: bool,
        verify_existence: bool,
        blobs_only: bool,
    ) -> Result<BTreeMap<String, Option<String>>>;
    fn visit_blobs(
        &self,
        oids: &[String],
        visit: &mut dyn FnMut(&str, &[u8]) -> Result<()>,
    ) -> Result<()>;
    fn common_dir(&self) -> Result<PathBuf>;
    fn git_dir(&self) -> Result<PathBuf>;
    fn is_ancestor(&self, ancestor: &str, descendant: &str) -> Result<bool>;
    fn merge_bases(&self, one: &str, two: &str) -> Result<Vec<String>>;
    fn changed_paths(&self, old: &str, new: &str) -> Result<Vec<String>>;
    fn tree_changes(&self, old: &str, new: &str, keep: Changed<'_>) -> Result<Vec<TreeChange>>;
    fn new_objects(&self, wanted: &[Start<'_>], known: &[Start<'_>]) -> Result<Vec<ListedObject>>;
    fn range(&self, wanted: &[&str], excluded: &[&str]) -> Result<Vec<String>>;
    fn history_commits(
        &self,
        tip: &str,
        base: &str,
        keep: Changed<'_>,
    ) -> Result<Vec<(String, Vec<TreeChange>)>>;
    fn changes_within(&self, baseline: &str, current: &str, paths: &[&str]) -> Result<bool>;
    fn ignore_rules(&self, paths: &[&[u8]], failure: &str) -> Result<Vec<Option<DecidingRule>>>;
    fn ignores_unindexed(&self, path: &str) -> Result<bool>;
    fn is_valid_branch(&self, branch: &str) -> Result<bool>;
    fn validate_branch(&self, branch: &str) -> Result<()>;
    fn validate_remote_name(&self, remote: &str) -> Result<()>;
    fn object_format(&self) -> Result<String>;
    /// The entries of the index, or of the private index `index`, that
    /// `pathspecs` select, every entry for none; with `literal` every
    /// pathspec is read literally.
    fn staged_entries(
        &self,
        index: Option<&Path>,
        pathspecs: &[String],
        literal: bool,
    ) -> Result<Vec<StagedEntry>>;
    fn worktrees(&self) -> Result<Vec<Worktree>>;
    fn object_sizes(&self, oids: &[String]) -> Result<Vec<ObjectSize>>;
    fn refs_under(&self, prefix: &str, peel_tags: bool) -> Result<Vec<RefEntry>>;
    fn commit_message(&self, oid: &str) -> Result<String>;
    /// The identity of `role` dated now; `None` where `git` gives none.
    fn identity(&self, role: Role) -> Result<Option<String>>;
    fn commit_tree(&self, tree: &str, parents: &[&str], message: &str) -> Result<String>;
    fn delete_ref(&self, name: &str, expected: &str) -> Result<()>;
    fn remote_names(&self) -> Result<Vec<String>>;
    /// `git read-tree <tree>` into the index file `index`.
    fn read_tree_into(&self, index: &Path, tree: &str) -> Result<()>;
    /// `git read-tree --reset <tree>` of the checkout's index.
    fn reset_index(&self, tree: &str) -> Result<()>;
    /// `git update-index --add --cacheinfo <mode>,<oid>,<path>`.
    fn stage_entry(&self, index: &Path, mode: &str, oid: &str, path: &str) -> Result<()>;
    /// `git update-index --force-remove -- <paths>`.
    fn unstage(&self, index: &Path, paths: &[&str]) -> Result<()>;
    /// `git write-tree`.
    fn write_tree(&self, index: &Path) -> Result<String>;
    /// `git diff --cached --name-only --no-renames -z [<base>] -- <pathspecs>`.
    fn staged_changes(
        &self,
        index: Option<&Path>,
        base: Option<&str>,
        pathspecs: &[String],
    ) -> Result<Vec<Vec<u8>>>;
    /// `git reset -q <tree> -- <pathspecs>` of the checkout's index.
    fn reset_paths(&self, tree: &str, pathspecs: &[String]) -> Result<()>;
    /// `git restore --source <tree> --staged -- <pathspecs>`.
    fn restore_staged(&self, index: &Path, tree: &str, pathspecs: &[String]) -> Result<()>;
    /// What `git diff --cached --check <base>` reports, empty for nothing.
    fn staged_check(&self, index: &Path, base: &str) -> Result<String>;
    /// `git diff --cached --name-only --find-renames --diff-filter=A -z
    /// <base>`.
    fn added_paths(&self, index: &Path, base: &str) -> Result<Vec<String>>;
    /// The values of the attributes `names` for each of `paths` with the
    /// index file `index`, as `git check-attr -z` gives them: `set`,
    /// `unset`, `unspecified` or the text.
    fn attributes(
        &self,
        index: &Path,
        paths: &[Vec<u8>],
        names: &[&str],
    ) -> Result<Vec<Vec<Vec<u8>>>>;
    /// Whether `git check-ignore --quiet -- <path>` hides `path`, a
    /// failure read as no.
    fn ignores_untracked(&self, path: &str) -> Result<bool>;
    /// `git hash-object --filters -- <paths>`: the ids of the files of the
    /// work tree, of their content as the repository would store it.
    fn worktree_hashes(&self, paths: &[String]) -> Result<Vec<String>>;
    /// `git check-attr -z filter -- <path>`: the value of `filter`.
    fn filter_attribute(&self, path: &str) -> Result<String>;
    /// `git ls-files [--cached] [--others [--ignored] [--directory]]
    /// --exclude-standard -z -- <pathspecs>` with the index file `index`,
    /// the checkout's own for none.
    fn ls_files(
        &self,
        index: Option<&Path>,
        listing: Untracked,
        pathspecs: &[String],
    ) -> Result<Vec<Vec<u8>>>;
    /// What `git status --short [-z] [--untracked-files=<mode>]
    /// [--ignored[=matching]] [--no-renames] -- <pathspecs>` prints with
    /// the index file `index`, the checkout's own for none.
    fn status(
        &self,
        index: Option<&Path>,
        request: StatusRequest,
        pathspecs: &[String],
    ) -> Result<Vec<u8>>;

    /// `git add -A --pathspec-from-file=- --pathspec-file-nul` on a copy
    /// of the index file `index` that keeps its time, one for each side:
    /// the copy as it is then read back, none where there is no file, and
    /// whether the command failed. A refusal of the program is its error.
    fn add_all(&self, index: &Path, pathspecs: &[String]) -> Result<(Option<Decoded>, bool)>;

    /// `git checkout-index --force --stdin -z` of `paths`, run on a copy
    /// of the repository: what the work tree then holds, and whether the
    /// command failed.
    fn checkout_index(
        &self,
        index: Option<&Path>,
        paths: &[Vec<u8>],
        prefix: Option<&Path>,
        ignore_skip_worktree: bool,
    ) -> Result<(Vec<String>, bool)>;

    /// `git worktree add`, `remove` or `prune` as `step` names it.
    fn worktree(&self, step: Step<'_>) -> Result<()>;
    /// `git log --all --raw --no-renames -- <keep>`.
    fn logged_commits(&self, keep: Changed<'_>) -> Result<Vec<LoggedCommit>>;
    /// `git --literal-pathspecs log --all -1 -- <path>` shows a commit.
    fn ever_recorded(&self, path: &str) -> Result<bool>;
    /// `git diff --name-only <baseline> <current>`.
    fn changed_path_lines(&self, baseline: &str, current: &str) -> Result<String>;

    fn tree_entry(&self, revision: &str, path: &str) -> Result<Option<TreeEntry>> {
        Ok(self
            .tree_entries(revision, &[path.to_owned()])?
            .remove(path))
    }

    fn has_commit(&self, oid: &str) -> Result<bool> {
        let oid = oid.to_owned();
        match self
            .object_types(std::slice::from_ref(&oid))?
            .remove(&oid)
            .flatten()
            .as_deref()
        {
            Some("commit") => Ok(true),
            None => Ok(false),
            Some(kind) => Err(Error::message(format!(
                "Git object {oid} is a {kind}, not a commit"
            ))),
        }
    }

    fn read_blobs(&self, oids: &[String]) -> Result<BTreeMap<String, Vec<u8>>> {
        let mut contents = BTreeMap::new();
        self.visit_blobs(oids, &mut |oid, content| {
            contents.insert(oid.to_owned(), content.to_vec());
            Ok(())
        })?;
        Ok(contents)
    }

    fn blob_text(&self, oid: &str) -> Result<String> {
        let oid = oid.to_owned();
        let bytes = self
            .read_blobs(std::slice::from_ref(&oid))?
            .remove(&oid)
            .ok_or_else(|| {
                Error::message(format!("Git blob {oid} was absent from batch output"))
            })?;
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }

    fn file_bytes_at(&self, revision: &str, path: &str) -> Result<Option<Vec<u8>>> {
        let Some(entry) = self.tree_entry(revision, path)? else {
            return Ok(None);
        };
        if entry.kind != "blob" {
            return Err(Error::message(format!("{revision}:{path} is not a file")));
        }
        let bytes = self.read_blobs(std::slice::from_ref(&entry.oid))?;
        Ok(bytes.into_values().next())
    }

    fn file_text_at(&self, revision: &str, path: &str) -> Result<Option<String>> {
        Ok(self
            .file_bytes_at(revision, path)?
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned()))
    }

    fn blob_ids(
        &self,
        revision: &str,
        paths: &[String],
    ) -> Result<BTreeMap<String, Option<String>>> {
        self.file_ids(revision, paths, false, true, true)
    }

    fn existing_paths(&self, revision: &str, paths: &[String]) -> Result<BTreeSet<String>> {
        Ok(self
            .file_ids(revision, paths, false, true, false)?
            .into_iter()
            .filter_map(|(path, oid)| oid.map(|_| path))
            .collect())
    }

    fn show_files(&self, revision: &str, paths: &[String]) -> Result<BTreeMap<String, String>> {
        self.show_file_blobs(revision, paths, false)
    }

    fn show_regular_files(
        &self,
        revision: &str,
        paths: &[String],
    ) -> Result<BTreeMap<String, String>> {
        self.show_file_blobs(revision, paths, true)
    }

    fn show_file_blobs(
        &self,
        revision: &str,
        paths: &[String],
        regular_only: bool,
    ) -> Result<BTreeMap<String, String>> {
        let ids = self.file_ids(revision, paths, regular_only, false, true)?;
        let oids = ids.values().filter_map(Clone::clone).collect::<Vec<_>>();
        for (path, oid) in &ids {
            if oid.is_none() {
                return Err(Error::message(format!(
                    "Git blob {revision}:{path} is missing"
                )));
            }
        }
        let contents = self.read_blobs(&oids)?;
        ids.into_iter()
            .map(|(path, oid)| {
                let oid = oid.expect("validated blob identity");
                let content = contents.get(&oid).ok_or_else(|| {
                    Error::message(format!("Git blob {oid} was absent from batch output"))
                })?;
                Ok((path, String::from_utf8_lossy(content).into_owned()))
            })
            .collect()
    }

    fn history_changes(
        &self,
        tip: &str,
        base: &str,
        keep: Changed<'_>,
    ) -> Result<Vec<Vec<TreeChange>>> {
        let commits = self.history_commits(tip, base, keep)?;
        Ok(commits.into_iter().map(|(_, changes)| changes).collect())
    }
}

impl Queries for GitRepo {
    fn root(&self) -> &Path {
        &self.root
    }

    fn top_level(&self) -> Result<PathBuf> {
        GitRepo::discover(&self.root).map(|found| found.root)
    }

    fn object_types(&self, oids: &[String]) -> Result<BTreeMap<String, Option<String>>> {
        GitRepo::object_types(self, oids)
    }

    fn unreplaced_object(&self, oid: &str) -> Result<(String, Vec<u8>)> {
        GitRepo::unreplaced_object(self, oid)
    }

    fn optional_oid(&self, reference: &str) -> Result<Option<String>> {
        GitRepo::optional_oid(self, reference)
    }

    fn symbolic_target(&self, reference: &str) -> Result<Option<String>> {
        GitRepo::symbolic_target(self, reference)
    }

    fn current_branch(&self) -> Result<Option<String>> {
        GitRepo::current_branch(self)
    }

    fn write_blob(&self, bytes: &[u8]) -> Result<String> {
        GitRepo::write_blob(self, bytes)
    }

    fn hash_object(&self, kind: &str, bytes: &[u8], write: bool) -> Result<String> {
        GitRepo::hash_object(self, kind, bytes, write)
    }

    fn update_ref(
        &self,
        name: &str,
        new: &str,
        expected: Expected<'_>,
        message: Option<&str>,
    ) -> Result<()> {
        GitRepo::update_ref(self, name, new, expected, message)
    }

    fn config_read(&self, form: ConfigForm, key: &str) -> Result<CommandOutput> {
        GitRepo::config_read(self, form, key)
    }

    fn remote_urls(&self, remote: &str, push: bool, all: bool) -> Result<CommandOutput> {
        GitRepo::remote_urls(self, remote, push, all)
    }

    fn remote_urls_bytes(&self, remote: &str, push: bool, all: bool) -> Result<Vec<u8>> {
        GitRepo::remote_urls_bytes(self, remote, push, all)
    }

    fn peel(&self, revisions: &[String], to_tree: bool) -> Result<Vec<Option<(String, String)>>> {
        GitRepo::peel(self, revisions, to_tree)
    }

    fn tree_entries(
        &self,
        revision: &str,
        paths: &[String],
    ) -> Result<BTreeMap<String, TreeEntry>> {
        GitRepo::tree_entries(self, revision, paths)
    }

    fn list_tree(
        &self,
        revision: &str,
        under: &[String],
        with_trees: bool,
        with_sizes: bool,
    ) -> Result<Vec<TreeRecord>> {
        GitRepo::list_tree(self, revision, under, with_trees, with_sizes)
    }

    fn file_ids(
        &self,
        revision: &str,
        paths: &[String],
        regular_only: bool,
        verify_existence: bool,
        blobs_only: bool,
    ) -> Result<BTreeMap<String, Option<String>>> {
        GitRepo::file_ids(
            self,
            revision,
            paths,
            regular_only,
            verify_existence,
            blobs_only,
        )
    }

    fn visit_blobs(
        &self,
        oids: &[String],
        visit: &mut dyn FnMut(&str, &[u8]) -> Result<()>,
    ) -> Result<()> {
        GitRepo::visit_blobs(self, oids, visit)
    }

    fn common_dir(&self) -> Result<PathBuf> {
        GitRepo::common_dir(self)
    }

    fn git_dir(&self) -> Result<PathBuf> {
        GitRepo::git_dir(self)
    }

    fn is_ancestor(&self, ancestor: &str, descendant: &str) -> Result<bool> {
        GitRepo::is_ancestor(self, ancestor, descendant)
    }

    fn merge_bases(&self, one: &str, two: &str) -> Result<Vec<String>> {
        GitRepo::merge_bases(self, one, two)
    }

    fn changed_paths(&self, old: &str, new: &str) -> Result<Vec<String>> {
        GitRepo::changed_paths(self, old, new)
    }

    fn tree_changes(&self, old: &str, new: &str, keep: Changed<'_>) -> Result<Vec<TreeChange>> {
        GitRepo::tree_changes(self, old, new, keep)
    }

    fn new_objects(&self, wanted: &[Start<'_>], known: &[Start<'_>]) -> Result<Vec<ListedObject>> {
        GitRepo::new_objects(self, wanted, known)
    }

    fn range(&self, wanted: &[&str], excluded: &[&str]) -> Result<Vec<String>> {
        GitRepo::range(self, wanted, excluded)
    }

    fn history_commits(
        &self,
        tip: &str,
        base: &str,
        keep: Changed<'_>,
    ) -> Result<Vec<(String, Vec<TreeChange>)>> {
        GitRepo::history_commits(self, tip, base, keep)
    }

    fn changes_within(&self, baseline: &str, current: &str, paths: &[&str]) -> Result<bool> {
        GitRepo::changes_within(self, baseline, current, paths)
    }

    fn ignore_rules(&self, paths: &[&[u8]], failure: &str) -> Result<Vec<Option<DecidingRule>>> {
        GitRepo::ignore_rules(self, paths, failure)
    }

    fn ignores_unindexed(&self, path: &str) -> Result<bool> {
        GitRepo::ignores_unindexed(self, path)
    }

    fn is_valid_branch(&self, branch: &str) -> Result<bool> {
        GitRepo::is_valid_branch(self, branch)
    }

    fn validate_branch(&self, branch: &str) -> Result<()> {
        GitRepo::validate_branch(self, branch)
    }

    fn validate_remote_name(&self, remote: &str) -> Result<()> {
        GitRepo::validate_remote_name(self, remote)
    }

    fn object_format(&self) -> Result<String> {
        GitRepo::object_format(self)
    }

    fn staged_entries(
        &self,
        index: Option<&Path>,
        pathspecs: &[String],
        literal: bool,
    ) -> Result<Vec<StagedEntry>> {
        // `git` lists every entry for no pathspec, which the program asks
        // for by name.
        match (pathspecs.is_empty(), literal) {
            (true, _) => GitRepo::all_staged_entries(self, index),
            (false, true) => GitRepo::staged_entries_literally(self, index, pathspecs),
            (false, false) => GitRepo::staged_entries(self, index, pathspecs),
        }
    }

    fn worktrees(&self) -> Result<Vec<Worktree>> {
        GitRepo::worktrees(self)
    }

    fn object_sizes(&self, oids: &[String]) -> Result<Vec<ObjectSize>> {
        GitRepo::object_sizes(self, oids)
    }

    fn refs_under(&self, prefix: &str, peel_tags: bool) -> Result<Vec<RefEntry>> {
        GitRepo::refs_under(self, prefix, peel_tags)
    }

    fn commit_message(&self, oid: &str) -> Result<String> {
        GitRepo::commit_message(self, oid)
    }

    fn identity(&self, role: Role) -> Result<Option<String>> {
        Ok(GitRepo::identity(self, role)?.ok())
    }

    fn commit_tree(&self, tree: &str, parents: &[&str], message: &str) -> Result<String> {
        GitRepo::commit_tree(self, tree, parents, message)
    }

    fn delete_ref(&self, name: &str, expected: &str) -> Result<()> {
        GitRepo::delete_ref(self, name, expected)
    }

    fn remote_names(&self) -> Result<Vec<String>> {
        GitRepo::remote_names(self)
    }

    fn read_tree_into(&self, index: &Path, tree: &str) -> Result<()> {
        GitRepo::read_tree_into(self, index, tree)
    }

    fn reset_index(&self, tree: &str) -> Result<()> {
        GitRepo::reset_index(self, tree)
    }

    fn stage_entry(&self, index: &Path, mode: &str, oid: &str, path: &str) -> Result<()> {
        GitRepo::stage_entry(self, index, mode, oid, path)
    }

    fn unstage(&self, index: &Path, paths: &[&str]) -> Result<()> {
        GitRepo::unstage(self, index, paths)
    }

    fn write_tree(&self, index: &Path) -> Result<String> {
        GitRepo::write_tree(self, index)
    }

    fn staged_changes(
        &self,
        index: Option<&Path>,
        base: Option<&str>,
        pathspecs: &[String],
    ) -> Result<Vec<Vec<u8>>> {
        GitRepo::staged_changes(self, index, base, pathspecs)
    }

    fn reset_paths(&self, tree: &str, pathspecs: &[String]) -> Result<()> {
        GitRepo::reset_paths(self, tree, pathspecs)
    }

    fn restore_staged(&self, index: &Path, tree: &str, pathspecs: &[String]) -> Result<()> {
        GitRepo::restore_staged(self, index, tree, pathspecs)
    }

    fn staged_check(&self, index: &Path, base: &str) -> Result<String> {
        self.library(super::super::library::Purpose::Replaced)?
            .staged_check(Some(index), base)
    }

    fn added_paths(&self, index: &Path, base: &str) -> Result<Vec<String>> {
        GitRepo::added_paths(self, index, base)
    }

    fn attributes(
        &self,
        index: &Path,
        paths: &[Vec<u8>],
        names: &[&str],
    ) -> Result<Vec<Vec<Vec<u8>>>> {
        use super::super::library::{Purpose, Value};
        let repo = self.library(Purpose::Replaced)?;
        let mut attributes = repo.attributes(&self.root.join(index))?;
        let names: Vec<&[u8]> = names.iter().map(|name| name.as_bytes()).collect();
        let mut found = Vec::new();
        for path in paths {
            let values = attributes.of(path, &names)?;
            found.push(
                values
                    .into_iter()
                    .map(|value| match value {
                        Value::Set => b"set".to_vec(),
                        Value::Unset => b"unset".to_vec(),
                        Value::Unspecified => b"unspecified".to_vec(),
                        Value::Text(text) => text,
                    })
                    .collect(),
            );
        }
        Ok(found)
    }

    fn ignores_untracked(&self, path: &str) -> Result<bool> {
        GitRepo::ignores_untracked(self, path)
    }

    fn worktree_hashes(&self, paths: &[String]) -> Result<Vec<String>> {
        // In the order asked, a path asked twice too, which the map of
        // `filtered_worktree_hashes` would fold into one.
        let names = paths.iter().map(String::as_bytes).collect::<Vec<_>>();
        self.library(super::super::library::Purpose::Unreplaced)?
            .worktree_hashes(&names)
    }

    fn filter_attribute(&self, path: &str) -> Result<String> {
        GitRepo::filter_attribute(self, path)
    }

    fn ls_files(
        &self,
        index: Option<&Path>,
        listing: Untracked,
        pathspecs: &[String],
    ) -> Result<Vec<Vec<u8>>> {
        let index = index.map(|index| self.root.join(index));
        self.library(super::super::library::Purpose::Unreplaced)?
            .ls_files(index.as_deref(), listing, pathspecs)
    }

    fn status(
        &self,
        index: Option<&Path>,
        request: StatusRequest,
        pathspecs: &[String],
    ) -> Result<Vec<u8>> {
        GitRepo::status(self, index, request, pathspecs)
    }

    fn add_all(&self, index: &Path, pathspecs: &[String]) -> Result<(Option<Decoded>, bool)> {
        let copy = index_copy(self, index, "program")?;
        let failed = match GitRepo::add_all(self, &copy, pathspecs) {
            Ok(()) => false,
            Err(error) if error.to_string().contains(super::UNSUPPORTED) => return Err(error),
            Err(_) => true,
        };
        Ok((read_back(self, &copy)?, failed))
    }

    fn checkout_index(
        &self,
        index: Option<&Path>,
        paths: &[Vec<u8>],
        prefix: Option<&Path>,
        ignore_skip_worktree: bool,
    ) -> Result<(Vec<String>, bool)> {
        let twin = twin(self, "program")?;
        let failed =
            match GitRepo::checkout_index(&twin, index, paths, prefix, ignore_skip_worktree) {
                Ok(()) => false,
                Err(error) if error.to_string().contains(super::UNSUPPORTED) => {
                    let _ = std::fs::remove_dir_all(&twin.root);
                    return Err(error);
                }
                Err(_) => true,
            };
        Ok((described(self, &twin, index)?, failed))
    }

    fn worktree(&self, step: Step<'_>) -> Result<()> {
        match step {
            Step::Add(path, commit) => {
                GitRepo::add_worktree(self, &Step::placed(path, self), commit)
            }
            Step::Remove(path) => GitRepo::remove_worktree(self, &Step::placed(path, self)),
            Step::Prune => GitRepo::prune_worktrees(self),
        }
    }

    fn logged_commits(&self, keep: Changed<'_>) -> Result<Vec<LoggedCommit>> {
        GitRepo::logged_commits(self, keep)
    }

    fn ever_recorded(&self, path: &str) -> Result<bool> {
        GitRepo::ever_recorded(self, path)
    }

    fn changed_path_lines(&self, baseline: &str, current: &str) -> Result<String> {
        GitRepo::changed_path_lines(self, baseline, current)
    }

    fn tree_entry(&self, revision: &str, path: &str) -> Result<Option<TreeEntry>> {
        GitRepo::tree_entry(self, revision, path)
    }

    fn has_commit(&self, oid: &str) -> Result<bool> {
        GitRepo::has_commit(self, oid)
    }

    fn read_blobs(&self, oids: &[String]) -> Result<BTreeMap<String, Vec<u8>>> {
        GitRepo::read_blobs(self, oids)
    }

    fn blob_text(&self, oid: &str) -> Result<String> {
        GitRepo::blob_text(self, oid)
    }

    fn file_bytes_at(&self, revision: &str, path: &str) -> Result<Option<Vec<u8>>> {
        GitRepo::file_bytes_at(self, revision, path)
    }

    fn file_text_at(&self, revision: &str, path: &str) -> Result<Option<String>> {
        GitRepo::file_text_at(self, revision, path)
    }

    fn blob_ids(
        &self,
        revision: &str,
        paths: &[String],
    ) -> Result<BTreeMap<String, Option<String>>> {
        GitRepo::blob_ids(self, revision, paths)
    }

    fn existing_paths(&self, revision: &str, paths: &[String]) -> Result<BTreeSet<String>> {
        GitRepo::existing_paths(self, revision, paths)
    }

    fn show_files(&self, revision: &str, paths: &[String]) -> Result<BTreeMap<String, String>> {
        GitRepo::show_files(self, revision, paths)
    }

    fn show_regular_files(
        &self,
        revision: &str,
        paths: &[String],
    ) -> Result<BTreeMap<String, String>> {
        GitRepo::show_regular_files(self, revision, paths)
    }

    fn history_changes(
        &self,
        tip: &str,
        base: &str,
        keep: Changed<'_>,
    ) -> Result<Vec<Vec<TreeChange>>> {
        GitRepo::history_changes(self, tip, base, keep)
    }
}

/// `git`, run in the checkout of a repository.
pub(crate) struct Oracle<'a>(pub(crate) &'a GitRepo);

impl Queries for Oracle<'_> {
    fn root(&self) -> &Path {
        &self.0.root
    }

    fn top_level(&self) -> Result<PathBuf> {
        Self::discover_git(&self.0.root).map(|found| found.root)
    }

    fn object_types(&self, oids: &[String]) -> Result<BTreeMap<String, Option<String>>> {
        self.object_types_git(oids)
    }

    fn unreplaced_object(&self, oid: &str) -> Result<(String, Vec<u8>)> {
        self.unreplaced_object_git(oid)
    }

    fn optional_oid(&self, reference: &str) -> Result<Option<String>> {
        self.optional_oid_git(reference)
    }

    fn symbolic_target(&self, reference: &str) -> Result<Option<String>> {
        self.symbolic_target_git(reference)
    }

    fn current_branch(&self) -> Result<Option<String>> {
        self.current_branch_git()
    }

    fn write_blob(&self, bytes: &[u8]) -> Result<String> {
        self.write_blob_git(bytes)
    }

    fn hash_object(&self, kind: &str, bytes: &[u8], write: bool) -> Result<String> {
        self.hash_object_git(kind, bytes, write)
    }

    fn update_ref(
        &self,
        name: &str,
        new: &str,
        expected: Expected<'_>,
        message: Option<&str>,
    ) -> Result<()> {
        self.update_ref_git(name, new, expected, message)
    }

    fn config_read(&self, form: ConfigForm, key: &str) -> Result<CommandOutput> {
        self.config_read_git(form, key)
    }

    fn remote_urls(&self, remote: &str, push: bool, all: bool) -> Result<CommandOutput> {
        self.0.run(Self::remote_urls_args(remote, push, all))
    }

    fn remote_urls_bytes(&self, remote: &str, push: bool, all: bool) -> Result<Vec<u8>> {
        let args = Self::remote_urls_args(remote, push, all);
        Ok(run_bytes("git", args, &self.0.root, &BTreeMap::new(), None, true)?.stdout)
    }

    fn peel(&self, revisions: &[String], to_tree: bool) -> Result<Vec<Option<(String, String)>>> {
        self.peel_git(revisions, to_tree)
    }

    fn tree_entries(
        &self,
        revision: &str,
        paths: &[String],
    ) -> Result<BTreeMap<String, TreeEntry>> {
        if paths.is_empty() {
            return Ok(BTreeMap::new());
        }
        self.tree_entries_git(revision, paths)
    }

    fn list_tree(
        &self,
        revision: &str,
        under: &[String],
        with_trees: bool,
        with_sizes: bool,
    ) -> Result<Vec<TreeRecord>> {
        self.list_tree_git(revision, under, with_trees, with_sizes)
    }

    fn file_ids(
        &self,
        revision: &str,
        paths: &[String],
        regular_only: bool,
        verify_existence: bool,
        blobs_only: bool,
    ) -> Result<BTreeMap<String, Option<String>>> {
        let mut found = if paths.is_empty() {
            BTreeMap::new()
        } else {
            self.file_ids_git(revision, paths, regular_only, blobs_only)?
        };
        if verify_existence {
            let ids = found.values().filter_map(Clone::clone).collect::<Vec<_>>();
            let objects = self.object_types_git(&ids)?;
            for oid in found.values_mut() {
                if oid.as_ref().is_some_and(|oid| {
                    let kind = objects.get(oid).and_then(Option::as_deref);
                    kind.is_none() || (blobs_only && kind != Some("blob"))
                }) {
                    *oid = None;
                }
            }
        }
        Ok(found)
    }

    fn visit_blobs(
        &self,
        oids: &[String],
        visit: &mut dyn FnMut(&str, &[u8]) -> Result<()>,
    ) -> Result<()> {
        let mut seen = BTreeSet::new();
        let oids = oids
            .iter()
            .filter(|oid| seen.insert(*oid))
            .collect::<Vec<_>>();
        if oids.is_empty() {
            return Ok(());
        }
        for oid in &oids {
            if !is_oid(oid) {
                return Err(Error::message(format!(
                    "invalid Git blob object ID {oid:?}"
                )));
            }
        }
        self.visit_blobs_git(&oids, visit)
    }

    fn common_dir(&self) -> Result<PathBuf> {
        self.common_dir_git()
    }

    fn git_dir(&self) -> Result<PathBuf> {
        self.git_dir_git()
    }

    fn is_ancestor(&self, ancestor: &str, descendant: &str) -> Result<bool> {
        self.is_ancestor_git(ancestor, descendant)
    }

    fn merge_bases(&self, one: &str, two: &str) -> Result<Vec<String>> {
        self.merge_bases_git(one, two)
    }

    fn changed_paths(&self, old: &str, new: &str) -> Result<Vec<String>> {
        self.changed_paths_git(old, new)
    }

    fn tree_changes(&self, old: &str, new: &str, keep: Changed<'_>) -> Result<Vec<TreeChange>> {
        self.tree_changes_git(old, new, keep)
    }

    fn new_objects(&self, wanted: &[Start<'_>], known: &[Start<'_>]) -> Result<Vec<ListedObject>> {
        self.new_objects_git(wanted, known)
    }

    fn range(&self, wanted: &[&str], excluded: &[&str]) -> Result<Vec<String>> {
        let mut args = vec!["rev-list"];
        args.extend(wanted);
        args.push("--not");
        args.extend(excluded);
        let output = self.0.run(args)?;
        Ok(output.stdout.lines().map(str::to_owned).collect())
    }

    fn history_commits(
        &self,
        tip: &str,
        base: &str,
        keep: Changed<'_>,
    ) -> Result<Vec<(String, Vec<TreeChange>)>> {
        self.history_changes_git(tip, base, keep)
    }

    fn changes_within(&self, baseline: &str, current: &str, paths: &[&str]) -> Result<bool> {
        let mut args = vec!["diff", "--name-only", baseline, current, "--"];
        args.extend_from_slice(paths);
        Ok(!self.0.run(args)?.stdout.is_empty())
    }

    fn ignore_rules(&self, paths: &[&[u8]], failure: &str) -> Result<Vec<Option<DecidingRule>>> {
        self.ignore_rules_git(paths, failure)
    }

    fn ignores_unindexed(&self, path: &str) -> Result<bool> {
        Ok(self
            .0
            .run_unchecked(["check-ignore", "--no-index", path])?
            .success())
    }

    fn is_valid_branch(&self, branch: &str) -> Result<bool> {
        self.is_valid_branch_git(branch)
    }

    fn validate_branch(&self, branch: &str) -> Result<()> {
        self.validate_branch_git(branch)
    }

    fn validate_remote_name(&self, remote: &str) -> Result<()> {
        self.validate_remote_name_git(remote)
    }

    fn object_format(&self) -> Result<String> {
        let output = self.0.run(["rev-parse", "--show-object-format"])?;
        Ok(output.stdout.trim().to_owned())
    }

    fn staged_entries(
        &self,
        index: Option<&Path>,
        pathspecs: &[String],
        literal: bool,
    ) -> Result<Vec<StagedEntry>> {
        let mut args = vec!["-C".to_owned(), self.0.root.to_string_lossy().into_owned()];
        if literal {
            args.push("--literal-pathspecs".to_owned());
        }
        args.extend(["ls-files", "--stage", "-z", "--"].map(str::to_owned));
        args.extend(pathspecs.iter().cloned());
        let environment = index
            .map(|index| {
                BTreeMap::from([(
                    "GIT_INDEX_FILE".to_owned(),
                    index.to_string_lossy().into_owned(),
                )])
            })
            .unwrap_or_default();
        let listed = run_bytes("git", args, &self.0.root, &environment, None, true)?.stdout;
        listed
            .split(|byte| *byte == 0)
            .filter(|record| !record.is_empty())
            .map(|record| {
                let unexpected = || Error::message(format!("unexpected index entry {record:?}"));
                let tab = record
                    .iter()
                    .position(|byte| *byte == b'\t')
                    .ok_or_else(unexpected)?;
                let fields = std::str::from_utf8(&record[..tab]).map_err(|_| unexpected())?;
                let mut fields = fields.split(' ');
                let mut field = || fields.next().ok_or_else(unexpected);
                Ok(StagedEntry {
                    mode: field()?.to_owned(),
                    oid: field()?.to_owned(),
                    stage: field()?.parse().map_err(|_| unexpected())?,
                    path: record[tab + 1..].to_vec(),
                })
            })
            .collect()
    }

    fn worktrees(&self) -> Result<Vec<Worktree>> {
        let listed = self
            .0
            .run_bytes(["worktree", "list", "--porcelain", "-z"], None)?
            .stdout;
        let listed = String::from_utf8(listed)
            .map_err(|_| Error::message("Git worktree paths are not UTF-8"))?;
        Ok(listed
            .split("\0\0")
            .filter_map(|block| {
                let fields = block.split('\0').collect::<Vec<_>>();
                let path = fields
                    .iter()
                    .find_map(|field| field.strip_prefix("worktree "))?;
                Some(Worktree {
                    path: PathBuf::from(path),
                    branch: fields
                        .iter()
                        .find_map(|field| field.strip_prefix("branch refs/heads/"))
                        .map(str::to_owned),
                    bare: fields.contains(&"bare"),
                })
            })
            .collect())
    }

    fn object_sizes(&self, oids: &[String]) -> Result<Vec<ObjectSize>> {
        self.object_sizes_git(oids)
    }

    fn refs_under(&self, prefix: &str, peel_tags: bool) -> Result<Vec<RefEntry>> {
        self.refs_under_git(prefix, peel_tags)
    }

    fn commit_message(&self, oid: &str) -> Result<String> {
        Ok(self.0.run(["show", "-s", "--format=%B", oid])?.stdout)
    }

    fn identity(&self, role: Role) -> Result<Option<String>> {
        let variable = match role {
            Role::Author => "GIT_AUTHOR_IDENT",
            Role::Committer => "GIT_COMMITTER_IDENT",
        };
        let output = self.0.run_unchecked(["var", variable])?;
        if output.success() {
            return Ok(Some(output.stdout.trim_end_matches('\n').to_owned()));
        }
        // Git's reasons to give no identity, as opposed to a configuration
        // it cannot read.
        let refusals = [
            "empty ident name",
            "disallowed characters",
            "auto-detection is disabled",
            "unable to auto-detect",
        ];
        match refusals
            .iter()
            .any(|refusal| output.stderr.contains(refusal))
        {
            true => Ok(None),
            false => Err(Error::message(command_detail(
                &output.stderr,
                "git var failed",
            ))),
        }
    }

    fn commit_tree(&self, tree: &str, parents: &[&str], message: &str) -> Result<String> {
        let mut args = vec!["commit-tree", tree];
        for parent in parents {
            args.extend(["-p", parent]);
        }
        let output = self.0.run_bytes(args, Some(message.as_bytes()))?;
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
    }

    fn delete_ref(&self, name: &str, expected: &str) -> Result<()> {
        self.0
            .run(["update-ref", "--no-deref", "-d", name, expected])
            .map(drop)
    }

    fn remote_names(&self) -> Result<Vec<String>> {
        Ok(self
            .0
            .run(["remote"])?
            .stdout
            .lines()
            .map(str::to_owned)
            .collect())
    }

    fn read_tree_into(&self, index: &Path, tree: &str) -> Result<()> {
        self.indexed(Some(index), &["read-tree", tree], true)?;
        Ok(())
    }

    fn reset_index(&self, tree: &str) -> Result<()> {
        self.indexed(None, &["read-tree", "--reset", tree], true)?;
        Ok(())
    }

    fn stage_entry(&self, index: &Path, mode: &str, oid: &str, path: &str) -> Result<()> {
        let entry = format!("{mode},{oid},{path}");
        self.indexed(
            Some(index),
            &["update-index", "--add", "--cacheinfo", &entry],
            true,
        )?;
        Ok(())
    }

    fn unstage(&self, index: &Path, paths: &[&str]) -> Result<()> {
        let mut args = vec!["update-index", "--force-remove", "--"];
        args.extend_from_slice(paths);
        self.indexed(Some(index), &args, true)?;
        Ok(())
    }

    fn write_tree(&self, index: &Path) -> Result<String> {
        let output = self.indexed(Some(index), &["write-tree"], true)?;
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
    }

    fn staged_changes(
        &self,
        index: Option<&Path>,
        base: Option<&str>,
        pathspecs: &[String],
    ) -> Result<Vec<Vec<u8>>> {
        let mut args = vec!["diff", "--cached", "--name-only", "--no-renames", "-z"];
        args.extend(base);
        args.push("--");
        args.extend(pathspecs.iter().map(String::as_str));
        let output = self.indexed(index, &args, true)?;
        Ok(output
            .stdout
            .split(|byte| *byte == 0)
            .filter(|path| !path.is_empty())
            .map(<[u8]>::to_vec)
            .collect())
    }

    fn reset_paths(&self, tree: &str, pathspecs: &[String]) -> Result<()> {
        let mut args = vec!["reset", "-q", tree, "--"];
        args.extend(pathspecs.iter().map(String::as_str));
        self.indexed(None, &args, true)?;
        Ok(())
    }

    fn restore_staged(&self, index: &Path, tree: &str, pathspecs: &[String]) -> Result<()> {
        let mut args = vec!["restore", "--source", tree, "--staged", "--"];
        args.extend(pathspecs.iter().map(String::as_str));
        self.indexed(Some(index), &args, true)?;
        Ok(())
    }

    fn staged_check(&self, index: &Path, base: &str) -> Result<String> {
        let output = self.indexed(
            Some(index),
            &["diff", "--cached", "--check", base, "--"],
            false,
        )?;
        match output.code {
            0 | 2 => Ok(String::from_utf8_lossy(&output.stdout).into_owned()),
            code => Err(Error::Command {
                command: "git".to_owned(),
                code,
                detail: output.stderr.trim().to_owned(),
            }),
        }
    }

    fn added_paths(&self, index: &Path, base: &str) -> Result<Vec<String>> {
        let args = [
            "diff",
            "--cached",
            "--name-only",
            "--find-renames",
            "--diff-filter=A",
            "-z",
            base,
            "--",
        ];
        let output = self.indexed(Some(index), &args, true)?;
        Ok(output
            .stdout
            .split(|byte| *byte == 0)
            .filter(|path| !path.is_empty())
            .map(|path| String::from_utf8_lossy(path).into_owned())
            .collect())
    }

    fn ignores_untracked(&self, path: &str) -> Result<bool> {
        let output = self.indexed(None, &["check-ignore", "--quiet", "--", path], false)?;
        Ok(output.code == 0)
    }

    fn worktree_hashes(&self, paths: &[String]) -> Result<Vec<String>> {
        let mut args = vec!["hash-object", "--filters", "--"];
        args.extend(paths.iter().map(String::as_str));
        let output = self.indexed(None, &args, true)?;
        Ok(String::from_utf8_lossy(&output.stdout)
            .lines()
            .map(str::to_owned)
            .collect())
    }

    fn filter_attribute(&self, path: &str) -> Result<String> {
        let output = self.indexed(None, &["check-attr", "-z", "filter", "--", path], true)?;
        Ok(output.stdout.split(|byte| *byte == 0).nth(2).map_or_else(
            || "unspecified".to_owned(),
            |value| String::from_utf8_lossy(value).into_owned(),
        ))
    }

    fn ls_files(
        &self,
        index: Option<&Path>,
        listing: Untracked,
        pathspecs: &[String],
    ) -> Result<Vec<Vec<u8>>> {
        let mut args = vec!["ls-files"];
        for (asked, flag) in [
            (listing.cached, "--cached"),
            (listing.others, "--others"),
            (listing.ignored, "--ignored"),
            (listing.directory, "--directory"),
        ] {
            if asked {
                args.push(flag);
            }
        }
        args.extend(["--exclude-standard", "-z", "--"]);
        args.extend(pathspecs.iter().map(String::as_str));
        let output = self.indexed(index, &args, true)?;
        Ok(output
            .stdout
            .split(|byte| *byte == 0)
            .filter(|path| !path.is_empty())
            .map(<[u8]>::to_vec)
            .collect())
    }

    fn add_all(&self, index: &Path, pathspecs: &[String]) -> Result<(Option<Decoded>, bool)> {
        let copy = index_copy(self.0, index, "git")?;
        let mut input = Vec::new();
        for pathspec in pathspecs {
            input.extend_from_slice(pathspec.as_bytes());
            input.push(0);
        }
        let args = ["add", "-A", "--pathspec-from-file=-", "--pathspec-file-nul"];
        let output = self.indexed_fed(Some(&copy), &args, Some(&input), false)?;
        Ok((read_back(self.0, &copy)?, output.code != 0))
    }

    fn checkout_index(
        &self,
        index: Option<&Path>,
        paths: &[Vec<u8>],
        prefix: Option<&Path>,
        ignore_skip_worktree: bool,
    ) -> Result<(Vec<String>, bool)> {
        let twin = twin(self.0, "git")?;
        let mut input = Vec::new();
        for path in paths {
            input.extend_from_slice(path);
            input.push(0);
        }
        let prefix = prefix.map(|prefix| format!("--prefix={}/", prefix.display()));
        let mut args = vec!["checkout-index", "--force", "--stdin", "-z"];
        args.extend(prefix.as_deref());
        if ignore_skip_worktree {
            args.push("--ignore-skip-worktree-bits");
        }
        let output = Oracle(&twin).indexed_fed(index, &args, Some(&input), false)?;
        Ok((described(self.0, &twin, index)?, output.code != 0))
    }

    fn worktree(&self, step: Step<'_>) -> Result<()> {
        let placed = |path: &str| Step::placed(path, self.0).to_string_lossy().into_owned();
        let args = match step {
            Step::Add(path, commit) => vec![
                "add".to_owned(),
                "--quiet".to_owned(),
                "--detach".to_owned(),
                "--no-checkout".to_owned(),
                placed(path),
                commit.to_owned(),
            ],
            Step::Remove(path) => vec![
                "remove".to_owned(),
                "--force".to_owned(),
                "--force".to_owned(),
                placed(path),
            ],
            Step::Prune => vec!["prune".to_owned()],
        };
        let output = self
            .0
            .run_unchecked(std::iter::once("worktree".to_owned()).chain(args))?;
        match output.success() {
            true => Ok(()),
            false => Err(Error::message(output.stderr)),
        }
    }

    fn logged_commits(&self, keep: Changed<'_>) -> Result<Vec<LoggedCommit>> {
        let mut args = [
            "log",
            "--all",
            "--no-color",
            "--raw",
            "-z",
            "--no-renames",
            "--no-abbrev",
            "--format=%H",
            "--",
        ]
        .map(str::to_owned)
        .to_vec();
        args.extend(pathspecs(keep));
        let output = self.0.run_bytes(args, None)?;
        parse_logged(&output.stdout)
    }

    fn ever_recorded(&self, path: &str) -> Result<bool> {
        let args = [
            "--literal-pathspecs",
            "log",
            "--all",
            "-1",
            "--format=%H",
            "--",
            path,
        ];
        Ok(!self.0.run(args)?.stdout.trim().is_empty())
    }

    fn changed_path_lines(&self, baseline: &str, current: &str) -> Result<String> {
        let output = self
            .0
            .run_bytes(["diff", "--name-only", baseline, current], None)?;
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }

    fn status(
        &self,
        index: Option<&Path>,
        request: StatusRequest,
        pathspecs: &[String],
    ) -> Result<Vec<u8>> {
        let mut args = vec!["status", "--short"];
        if request.nul {
            args.push("-z");
        }
        args.push(match request.untracked {
            None => "--short",
            Some(UntrackedFiles::No) => "--untracked-files=no",
            Some(UntrackedFiles::Normal) => "--untracked-files=normal",
            Some(UntrackedFiles::All) => "--untracked-files=all",
        });
        match request.ignored {
            IgnoredFiles::No => {}
            IgnoredFiles::Traditional => args.push("--ignored"),
            IgnoredFiles::Matching => args.push("--ignored=matching"),
        }
        if !request.renames {
            args.push("--no-renames");
        }
        args.push("--");
        args.extend(pathspecs.iter().map(String::as_str));
        Ok(self.indexed(index, &args, true)?.stdout)
    }

    fn attributes(
        &self,
        index: &Path,
        paths: &[Vec<u8>],
        names: &[&str],
    ) -> Result<Vec<Vec<Vec<u8>>>> {
        let mut input = Vec::new();
        for path in paths {
            input.extend_from_slice(path);
            input.push(0);
        }
        let mut args = vec!["check-attr", "-z", "--stdin"];
        args.extend_from_slice(names);
        let output = self.indexed_fed(Some(index), &args, Some(&input), true)?;
        let fields: Vec<&[u8]> = output.stdout.split(|byte| *byte == 0).collect();
        let mut found = vec![Vec::new(); paths.len()];
        let mut record = fields.as_chunks::<3>().0.iter();
        for (at, path) in paths.iter().enumerate() {
            for name in names {
                let Some([listed, attribute, value]) = record.next() else {
                    return Err(Error::message("git check-attr listed too little"));
                };
                if listed != path || *attribute != name.as_bytes() {
                    return Err(Error::message("git check-attr listed out of order"));
                }
                found[at].push(value.to_vec());
            }
        }
        Ok(found)
    }
}

fn pathspecs(keep: Changed<'_>) -> Vec<String> {
    match keep {
        Changed::All => Vec::new(),
        Changed::Ending(suffixes) => suffixes.iter().map(|suffix| format!("*{suffix}")).collect(),
        Changed::Named(name) => vec![format!(":(glob)**/{name}")],
        Changed::Literal(path) => vec![format!(":(literal){path}")],
    }
}

fn revision(start: Start<'_>) -> String {
    match start {
        Start::Commit(oid) | Start::Tree(oid) => oid.to_owned(),
        Start::TreeOf(commit) => format!("{commit}^{{tree}}"),
    }
}

impl Oracle<'_> {
    /// Runs `git` at the root with the index file `index`, the checkout's
    /// where there is none, as the program runs it; `check` fails for an
    /// exit code other than 0.
    fn indexed(&self, index: Option<&Path>, args: &[&str], check: bool) -> Result<ByteOutput> {
        self.indexed_fed(index, args, None, check)
    }

    fn indexed_fed(
        &self,
        index: Option<&Path>,
        args: &[&str],
        input: Option<&[u8]>,
        check: bool,
    ) -> Result<ByteOutput> {
        let mut environment = BTreeMap::new();
        if let Some(index) = index {
            let index = self.0.root.join(index);
            environment.insert(
                "GIT_INDEX_FILE".to_owned(),
                index.to_string_lossy().into_owned(),
            );
        }
        let mut full = vec!["-c", "core.splitIndex=false"];
        full.extend_from_slice(args);
        run_bytes("git", full, &self.0.root, &environment, input, check)
    }
}

impl Oracle<'_> {
    fn discover_git(candidate: &Path) -> Result<GitRepo> {
        let output = run_unchecked(
            "git",
            [
                "-C",
                &candidate.to_string_lossy(),
                "rev-parse",
                "--show-toplevel",
            ],
            candidate,
        )?;
        if output.success() {
            return Ok(GitRepo::at(output.stdout.trim()));
        }
        Err(Error::message(if says_no_repository(&output.stderr) {
            format!("not inside a Git repository: {}", candidate.display())
        } else {
            format!(
                "cannot open the Git repository at {}: {}",
                candidate.display(),
                output.stderr.trim()
            )
        }))
    }

    fn remote_urls_args(remote: &str, push: bool, all: bool) -> Vec<&str> {
        let mut args = vec!["remote", "get-url"];
        if push {
            args.push("--push");
        }
        if all {
            args.push("--all");
        }
        args.push(remote);
        args
    }

    fn hash_object_git(&self, kind: &str, bytes: &[u8], write: bool) -> Result<String> {
        let mut args = vec![
            "--no-replace-objects",
            "hash-object",
            "--no-filters",
            "-t",
            kind,
        ];
        if write {
            args.push("-w");
        }
        args.push("--stdin");
        let output = run_bytes(
            "git",
            args,
            &self.0.root,
            &BTreeMap::new(),
            Some(bytes),
            true,
        )?;
        Ok(String::from_utf8(output.stdout)
            .map_err(|_| Error::message("archive Git control hash is not UTF-8"))?
            .trim()
            .to_owned())
    }

    fn write_blob_git(&self, bytes: &[u8]) -> Result<String> {
        let output = self
            .0
            .run_bytes(["hash-object", "-w", "--stdin"], Some(bytes))?;
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
    }

    fn update_ref_git(
        &self,
        name: &str,
        new: &str,
        expected: Expected<'_>,
        message: Option<&str>,
    ) -> Result<()> {
        let mut args = vec!["update-ref"];
        if let Some(message) = message {
            args.extend(["-m", message]);
        }
        args.extend([name, new]);
        // As many zeros as an id of the repository has digits.
        let absent = "0".repeat(if new.len() == 64 { 64 } else { 40 });
        match expected {
            Expected::Any => {}
            Expected::Absent => args.push(&absent),
            Expected::Value(old) => args.push(old),
        }
        self.0.run(args).map(drop)
    }

    fn config_read_git(&self, form: ConfigForm, key: &str) -> Result<CommandOutput> {
        match form {
            ConfigForm::Text => self.0.run_unchecked(["config", "--get", key]),
            ConfigForm::Bool => self.0.run_unchecked(["config", "--bool", key]),
        }
    }

    fn tree_entries_git(
        &self,
        revision: &str,
        paths: &[String],
    ) -> Result<BTreeMap<String, TreeEntry>> {
        let requested = paths.iter().map(String::as_str).collect::<BTreeSet<_>>();
        let literal = paths
            .iter()
            .map(|path| format!(":(literal){path}"))
            .collect::<Vec<_>>();
        let mut found = BTreeMap::new();
        for batch in pathspec_batches(&literal) {
            // Without `-r` Git descends only as far as a requested path
            // needs. `-t` keeps a requested tree that Git descends into
            // because a path below it was requested too.
            let mut args = vec!["ls-tree", "-t", "-z", revision, "--"]
                .into_iter()
                .map(str::to_owned)
                .collect::<Vec<_>>();
            args.extend(batch.iter().cloned());
            let output = self.0.run_bytes(args, None)?;
            for record in output
                .stdout
                .split(|byte| *byte == 0)
                .filter(|r| !r.is_empty())
            {
                let Some(separator) = record.iter().position(|byte| *byte == b'\t') else {
                    return Err(Error::message("unexpected Git tree entry"));
                };
                let Ok(path) = std::str::from_utf8(&record[separator + 1..]) else {
                    continue;
                };
                if !requested.contains(path) {
                    continue;
                }
                let attributes = std::str::from_utf8(&record[..separator])
                    .map_err(|_| Error::message("Git tree attributes are not UTF-8"))?;
                let fields = attributes.split(' ').collect::<Vec<_>>();
                let [mode, kind, oid] = fields.as_slice() else {
                    return Err(Error::message("unexpected Git tree attributes"));
                };
                found.insert(
                    path.to_owned(),
                    TreeEntry {
                        mode: (*mode).to_owned(),
                        kind: (*kind).to_owned(),
                        oid: (*oid).to_owned(),
                    },
                );
            }
        }
        Ok(found)
    }

    fn list_tree_git(
        &self,
        revision: &str,
        under: &[String],
        with_trees: bool,
        with_sizes: bool,
    ) -> Result<Vec<TreeRecord>> {
        let mut options = vec!["ls-tree".to_owned(), "-r".to_owned()];
        if with_trees {
            options.push("-t".to_owned());
        }
        if with_sizes {
            options.push("-l".to_owned());
        }
        options.extend(["-z".to_owned(), revision.to_owned(), "--".to_owned()]);
        let literal = under
            .iter()
            .map(|path| format!(":(literal){path}"))
            .collect::<Vec<_>>();
        let batches = if literal.is_empty() {
            vec![&literal[..]]
        } else {
            pathspec_batches(&literal)
        };
        // Git lists a path once per call; only separate calls can repeat it.
        let mut seen = (batches.len() > 1).then(BTreeSet::new);
        let mut records = Vec::new();
        for batch in batches {
            let mut args = options.clone();
            args.extend(batch.iter().cloned());
            let output = self.0.run_bytes(args, None)?;
            for raw in output
                .stdout
                .split(|byte| *byte == 0)
                .filter(|raw| !raw.is_empty())
            {
                let record = parse_tree_record(raw, with_sizes)?;
                if seen
                    .as_mut()
                    .is_none_or(|seen| seen.insert(record.path.clone()))
                {
                    records.push(record);
                }
            }
        }
        Ok(records)
    }

    fn peel_git(
        &self,
        revisions: &[String],
        to_tree: bool,
    ) -> Result<Vec<Option<(String, String)>>> {
        if revisions.is_empty() {
            return Ok(Vec::new());
        }
        let suffix = if to_tree { "^{tree}" } else { "^{}" };
        let mut input = String::new();
        for revision in revisions {
            // The batch protocol is one request per line, and Git answers a
            // request containing a space with a record of another shape.
            if revision.is_empty() || revision.chars().any(char::is_whitespace) {
                return Err(Error::message(format!("invalid Git revision {revision:?}")));
            }
            input.push_str(revision);
            input.push_str(suffix);
            input.push('\n');
        }
        let output = self.0.run_bytes(
            ["cat-file", "--batch-check=%(objectname) %(objecttype)"],
            Some(input.as_bytes()),
        )?;
        let text = std::str::from_utf8(&output.stdout)
            .map_err(|_| Error::message("Git object types are not UTF-8"))?;
        let records = text.lines().collect::<Vec<_>>();
        if records.len() != revisions.len() {
            return Err(Error::message(
                "Git object type batch omitted requested revisions",
            ));
        }
        revisions
            .iter()
            .zip(records)
            .map(|(revision, record)| {
                if record == format!("{revision}{suffix} missing") {
                    return Ok(None);
                }
                match record.split_once(' ') {
                    Some((oid, kind @ ("blob" | "tree" | "commit" | "tag"))) if is_oid(oid) => {
                        Ok(Some((oid.to_owned(), kind.to_owned())))
                    }
                    _ => Err(Error::message(format!(
                        "unexpected Git object type entry {record:?}"
                    ))),
                }
            })
            .collect()
    }

    fn unreplaced_object_git(&self, oid: &str) -> Result<(String, Vec<u8>)> {
        if !is_oid(oid) {
            return Err(Error::message(format!("invalid Git object ID {oid:?}")));
        }
        // One batch record answers kind and body together; the body equals
        // what `cat-file <kind> <oid>` prints.
        let output = self
            .0
            .run_bytes(
                ["--no-replace-objects", "cat-file", "--batch"],
                Some(format!("{oid}\n").as_bytes()),
            )?
            .stdout;
        let malformed = || Error::message(format!("unexpected Git object record for {oid}"));
        let end = output
            .iter()
            .position(|byte| *byte == b'\n')
            .ok_or_else(malformed)?;
        let header = std::str::from_utf8(&output[..end]).map_err(|_| malformed())?;
        let fields = header.split(' ').collect::<Vec<_>>();
        let (kind, size) = match fields.as_slice() {
            [_, "missing"] => {
                return Err(Error::message(format!(
                    "Git object {oid} is missing locally"
                )));
            }
            [found, kind @ ("blob" | "tree" | "commit" | "tag"), size]
                if found.eq_ignore_ascii_case(oid) =>
            {
                (*kind, size.parse::<usize>().map_err(|_| malformed())?)
            }
            _ => return Err(malformed()),
        };
        let body = &output[end + 1..];
        if body.len() != size + 1 || body[size] != b'\n' {
            return Err(malformed());
        }
        Ok((kind.to_owned(), body[..size].to_vec()))
    }

    /// The tree listing behind [`Self::file_ids`].
    fn file_ids_git(
        &self,
        revision: &str,
        paths: &[String],
        regular_only: bool,
        blobs_only: bool,
    ) -> Result<BTreeMap<String, Option<String>>> {
        let mut found = paths
            .iter()
            .map(|path| (path.clone(), None))
            .collect::<BTreeMap<_, _>>();
        let literal = paths
            .iter()
            .map(|path| format!(":(literal){path}"))
            .collect::<Vec<_>>();
        for batch in pathspec_batches(&literal) {
            let mut args = vec!["ls-tree", "-r", "-t", "-z", revision, "--"]
                .into_iter()
                .map(str::to_owned)
                .collect::<Vec<_>>();
            args.extend(batch.iter().cloned());
            let output = self.0.run_bytes(args, None)?;
            for record in output
                .stdout
                .split(|byte| *byte == 0)
                .filter(|r| !r.is_empty())
            {
                let Some(separator) = record.iter().position(|byte| *byte == b'\t') else {
                    return Err(Error::message("unexpected Git tree entry"));
                };
                let attributes = std::str::from_utf8(&record[..separator])
                    .map_err(|_| Error::message("Git tree attributes are not UTF-8"))?;
                let Ok(path) = std::str::from_utf8(&record[separator + 1..]) else {
                    // A descendant that was not requested can use arbitrary
                    // Git filename bytes without breaking a UTF-8 selection.
                    continue;
                };
                let fields = attributes.split(' ').collect::<Vec<_>>();
                let [mode, kind, oid] = fields.as_slice() else {
                    return Err(Error::message("unexpected Git tree attributes"));
                };
                if (!blobs_only || *kind == "blob")
                    && (!regular_only || matches!(*mode, "100644" | "100755"))
                    && let Some(value) = found.get_mut(path)
                {
                    *value = Some((*oid).to_owned());
                }
            }
        }
        Ok(found)
    }

    fn object_types_git(&self, oids: &[String]) -> Result<BTreeMap<String, Option<String>>> {
        let unique = oids.iter().collect::<BTreeSet<_>>();
        if unique.is_empty() {
            return Ok(BTreeMap::new());
        }
        for oid in &unique {
            if !matches!(oid.len(), 40 | 64) || !oid.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                return Err(Error::message(format!("invalid Git object ID {oid:?}")));
            }
        }
        let input = unique
            .iter()
            .map(|oid| format!("{oid}\n"))
            .collect::<String>();
        let output = self.0.run_bytes(
            ["cat-file", "--batch-check=%(objectname) %(objecttype)"],
            Some(input.as_bytes()),
        )?;
        let text = std::str::from_utf8(&output.stdout)
            .map_err(|_| Error::message("Git object types are not UTF-8"))?;
        let records = text.lines().collect::<Vec<_>>();
        if records.len() != unique.len() {
            return Err(Error::message(
                "Git object type batch omitted requested objects",
            ));
        }
        unique
            .into_iter()
            .zip(records)
            .map(|(expected, record)| {
                let (oid, kind) = record
                    .split_once(' ')
                    .ok_or_else(|| Error::message("unexpected Git object type entry"))?;
                if !expected.eq_ignore_ascii_case(oid) {
                    return Err(Error::message(
                        "Git object type batch returned an unexpected object",
                    ));
                }
                let kind = match kind {
                    "blob" | "tree" | "commit" | "tag" => Some(kind.to_owned()),
                    "missing" => None,
                    _ => return Err(Error::message("unexpected Git object type")),
                };
                Ok((expected.clone(), kind))
            })
            .collect()
    }

    /// `oids` are unique, valid and not empty.
    fn visit_blobs_git(
        &self,
        oids: &[&String],
        mut visit: impl FnMut(&str, &[u8]) -> Result<()>,
    ) -> Result<()> {
        let input = oids
            .iter()
            .map(|oid| format!("{oid}\n"))
            .collect::<String>();
        let mut decoder = BlobBatchDecoder::new(oids);
        self.0
            .stream(["cat-file", "--batch"], Some(input.as_bytes()), |chunk| {
                decoder.feed(chunk, &mut visit)
            })?;
        decoder.finish()
    }

    fn common_dir_git(&self) -> Result<PathBuf> {
        let raw = self.0.run(["rev-parse", "--git-common-dir"])?.stdout;
        let path = PathBuf::from(raw.trim());
        if path.is_absolute() {
            Ok(path)
        } else {
            Ok(self.0.root.join(path))
        }
    }

    fn git_dir_git(&self) -> Result<PathBuf> {
        let raw = self.0.run(["rev-parse", "--git-dir"])?.stdout;
        let path = PathBuf::from(raw.trim());
        if path.is_absolute() {
            Ok(path)
        } else {
            Ok(self.0.root.join(path))
        }
    }

    fn current_branch_git(&self) -> Result<Option<String>> {
        let output = self
            .0
            .run_unchecked(["symbolic-ref", "--quiet", "--short", "HEAD"])?;
        match output.code {
            0 => Ok(Some(output.stdout.trim().to_owned())),
            1 => Ok(None),
            _ => Err(Error::message(command_detail(
                &output.stderr,
                "failed to read current branch",
            ))),
        }
    }

    fn optional_oid_git(&self, reference: &str) -> Result<Option<String>> {
        if reference != "HEAD" && !reference.starts_with("refs/") {
            return Err(Error::message(format!(
                "cannot resolve {reference:?}: expected HEAD or a full ref name"
            )));
        }
        let output = self
            .0
            .run_unchecked(["rev-parse", "--verify", "--quiet", reference])?;
        match output.code {
            0 => Ok(Some(output.stdout.trim().to_owned())),
            // Git also exits 1 for a ref it found and could not use, and
            // says so only in a warning. Other text on stderr (a config
            // deprecation, `GIT_TRACE`) says nothing about the ref.
            1 => match skipped_ref_warning(&output.stderr) {
                Some(warning) => Err(Error::message(format!(
                    "failed to resolve {reference}: {warning}"
                ))),
                None => Ok(None),
            },
            _ => Err(Error::message(command_detail(
                &output.stderr,
                &format!("failed to resolve {reference}"),
            ))),
        }
    }

    fn symbolic_target_git(&self, reference: &str) -> Result<Option<String>> {
        let output = self
            .0
            .run_unchecked(["symbolic-ref", "--quiet", reference])?;
        match output.code {
            0 => Ok(Some(output.stdout.trim().to_owned())),
            1 => Ok(None),
            _ => Err(Error::message(command_detail(
                &output.stderr,
                &format!("failed to read symbolic ref {reference}"),
            ))),
        }
    }

    fn is_ancestor_git(&self, ancestor: &str, descendant: &str) -> Result<bool> {
        let output = self
            .0
            .run_unchecked(["merge-base", "--is-ancestor", ancestor, descendant])?;
        match output.code {
            0 => Ok(true),
            1 => Ok(false),
            _ => Err(Error::message(command_detail(
                &output.stderr,
                &format!("cannot compare {ancestor} with {descendant}"),
            ))),
        }
    }

    fn merge_bases_git(&self, one: &str, two: &str) -> Result<Vec<String>> {
        let output = self.0.run_unchecked(["merge-base", "--all", one, two])?;
        match output.code {
            0 => {
                let mut bases: Vec<String> = output.stdout.lines().map(ToOwned::to_owned).collect();
                bases.sort();
                Ok(bases)
            }
            1 => Ok(Vec::new()),
            _ => Err(Error::message(command_detail(
                &output.stderr,
                &format!("cannot find a common ancestor of {one} and {two}"),
            ))),
        }
    }

    fn changed_paths_git(&self, old: &str, new: &str) -> Result<Vec<String>> {
        let output = self.0.run(changed_paths_args(old, new))?;
        let mut paths: Vec<String> = output
            .stdout
            .split('\0')
            .filter(|path| !path.is_empty())
            .map(ToOwned::to_owned)
            .collect();
        paths.sort();
        Ok(paths)
    }

    fn tree_changes_git(&self, old: &str, new: &str, keep: Changed<'_>) -> Result<Vec<TreeChange>> {
        let output = self.0.run_bytes(tree_changes_args(old, new, keep), None)?;
        parse_raw_changes(&String::from_utf8_lossy(&output.stdout))
    }

    fn new_objects_git(
        &self,
        wanted: &[Start<'_>],
        known: &[Start<'_>],
    ) -> Result<Vec<ListedObject>> {
        let output = self.0.run_bytes(new_objects_args(wanted, known), None)?;
        let text = String::from_utf8_lossy(&output.stdout);
        let mut objects = Vec::new();
        for line in text.split('\n').filter(|line| !line.is_empty()) {
            let (oid, name) = match line.split_once(' ') {
                Some((oid, name)) => (oid, Some(name.to_owned())),
                None => (line, None),
            };
            if !is_object_id(oid) {
                return Err(Error::message(format!(
                    "unexpected Git object listing entry {line:?}"
                )));
            }
            objects.push(ListedObject {
                oid: oid.to_owned(),
                name,
            });
        }
        Ok(objects)
    }

    fn history_changes_git(
        &self,
        tip: &str,
        base: &str,
        keep: Changed<'_>,
    ) -> Result<Vec<(String, Vec<TreeChange>)>> {
        let output = self
            .0
            .run_bytes(history_changes_args(tip, base, keep), None)?;
        parse_raw_groups(&String::from_utf8_lossy(&output.stdout))
    }

    fn ignore_rules_git(
        &self,
        paths: &[&[u8]],
        failure: &str,
    ) -> Result<Vec<Option<DecidingRule>>> {
        let Some(query) = ignore_query(paths, failure)? else {
            return Ok(Vec::new());
        };
        let args = vec!["-C".to_owned(), self.0.root.to_string_lossy().into_owned()];
        deciding_rules(args, &self.0.root, paths, &query, failure)
    }

    fn is_valid_branch_git(&self, branch: &str) -> Result<bool> {
        let output = self
            .0
            .run_unchecked(["check-ref-format", &format!("refs/heads/{branch}")])?;
        match output.code {
            0 => Ok(true),
            1 => Ok(false),
            _ => Err(Error::message(command_detail(
                &output.stderr,
                &format!("failed to check the branch name {branch:?}"),
            ))),
        }
    }

    fn validate_branch_git(&self, branch: &str) -> Result<()> {
        self.0
            .run(["check-ref-format", &format!("refs/heads/{branch}")])?;
        Ok(())
    }

    fn validate_remote_name_git(&self, remote: &str) -> Result<()> {
        refuse_unsafe_remote_name(remote)?;
        let probe = format!("refs/remotes/{remote}/workspace-mgr-probe");
        let checked = self.0.run_unchecked(["check-ref-format", &probe])?;
        if !checked.success() {
            return Err(invalid_remote_name(remote));
        }
        Ok(())
    }
}

impl Oracle<'_> {
    fn object_sizes_git(&self, oids: &[String]) -> Result<Vec<ObjectSize>> {
        if oids.is_empty() {
            return Ok(Vec::new());
        }
        let mut input = String::new();
        for oid in oids {
            if !is_oid(oid) {
                return Err(Error::message(format!("invalid Git object ID {oid:?}")));
            }
            input.push_str(oid);
            input.push('\n');
        }
        let output = self.0.run_bytes(
            [
                "cat-file",
                "--batch-check=%(objectname) %(objecttype) %(objectsize) %(objectsize:disk)",
            ],
            Some(input.as_bytes()),
        )?;
        let text = String::from_utf8_lossy(&output.stdout);
        let records = text.lines().collect::<Vec<_>>();
        if records.len() != oids.len() {
            return Err(Error::message(
                "Git object size batch omitted requested objects",
            ));
        }
        oids.iter()
            .zip(records)
            .map(|(expected, line)| {
                let fields = line.split_whitespace().collect::<Vec<_>>();
                match fields.as_slice() {
                    [oid, kind, size, disk_size] if expected.eq_ignore_ascii_case(oid) => {
                        let parse = |value: &str| {
                            value.parse::<u64>().map_err(|_| {
                                Error::message(format!("unexpected Git object size in {line:?}"))
                            })
                        };
                        Ok(ObjectSize {
                            oid: (*oid).to_owned(),
                            kind: (*kind).to_owned(),
                            size: parse(size)?,
                            disk_size: parse(disk_size)?,
                        })
                    }
                    [oid, "missing"] => Err(Error::message(format!(
                        "Git object {oid} is missing locally"
                    ))),
                    _ => Err(Error::message(format!(
                        "unexpected Git object size entry {line:?}"
                    ))),
                }
            })
            .collect()
    }

    fn refs_under_git(&self, prefix: &str, peel_tags: bool) -> Result<Vec<RefEntry>> {
        let mut format = "--format=%(refname)%00%(objectname)%00%(symref)".to_owned();
        if peel_tags {
            format.push_str("%00%(*objectname)");
        }
        let output = self.0.run_unchecked(["for-each-ref", &format, prefix])?;
        if !output.success() {
            return Err(Error::message(command_detail(
                &output.stderr,
                &format!("failed to list refs under {prefix}"),
            )));
        }
        if let Some(skipped) = skipped_ref_warning(&output.stderr) {
            return Err(Error::message(format!(
                "failed to list refs under {prefix}: {skipped}"
            )));
        }
        let expected = if peel_tags { 4 } else { 3 };
        let optional = |field: &str| (!field.is_empty()).then(|| field.to_owned());
        output
            .stdout
            .lines()
            .map(|line| {
                let fields = line.split('\0').collect::<Vec<_>>();
                if fields.len() != expected || !is_oid(fields[1]) {
                    return Err(Error::message(format!(
                        "invalid ref listing under {prefix}"
                    )));
                }
                let peeled = fields.get(3).copied().and_then(optional);
                if peeled.as_deref().is_some_and(|oid| !is_oid(oid)) {
                    return Err(Error::message(format!(
                        "invalid ref listing under {prefix}"
                    )));
                }
                Ok(RefEntry {
                    name: fields[0].to_owned(),
                    oid: fields[1].to_owned(),
                    symbolic_target: optional(fields[2]),
                    peeled,
                })
            })
            .collect()
    }
}

/// What `git` said on its error output, or `fallback` where it said
/// nothing.
fn command_detail(stderr: &str, fallback: &str) -> String {
    let detail = stderr.trim();
    if detail.is_empty() {
        fallback.to_owned()
    } else {
        detail.to_owned()
    }
}

/// The line in which Git says that it left out a ref it could not use
/// (`ignoring broken ref`, `ignoring ref with broken name`). The wording is
/// stable because Git runs with `LC_MESSAGES=C`.
fn skipped_ref_warning(stderr: &str) -> Option<&str> {
    stderr
        .lines()
        .find(|line| line.starts_with("warning: ignoring "))
}

/// Whether Git's refusal to find a top level says there is no repository
/// here, as opposed to one it cannot open.
///
/// Git runs with LC_MESSAGES=C, so these texts do not depend on the user's
/// language. A `.git` file whose directory is gone or is not a repository is
/// "not a git repository" in Git 2.54 and "gitfile does not point to a valid
/// repository" in Git 2.56: the same condition, reworded.
fn says_no_repository(stderr: &str) -> bool {
    [
        "not a git repository",
        "must be run in a work tree",
        "gitfile does not point to a valid repository",
    ]
    .iter()
    .any(|marker| stderr.contains(marker))
}

struct BlobBatchDecoder {
    expected: Vec<String>,
    position: usize,
    buffer: Vec<u8>,
    pending: Option<(String, usize)>,
}

impl BlobBatchDecoder {
    fn new(oids: &[&String]) -> Self {
        Self {
            expected: oids.iter().map(|oid| (*oid).clone()).collect(),
            position: 0,
            buffer: Vec::new(),
            pending: None,
        }
    }

    fn feed(
        &mut self,
        chunk: &[u8],
        visit: &mut impl FnMut(&str, &[u8]) -> Result<()>,
    ) -> Result<()> {
        self.buffer.extend_from_slice(chunk);
        loop {
            if self.pending.is_none() {
                let Some(end) = self.buffer.iter().position(|byte| *byte == b'\n') else {
                    if self.buffer.len() > 256 {
                        return Err(Error::message("Git blob batch header is too long"));
                    }
                    return Ok(());
                };
                let header = std::str::from_utf8(&self.buffer[..end])
                    .map_err(|_| Error::message("Git blob batch header is not UTF-8"))?;
                let fields = header.split(' ').collect::<Vec<_>>();
                let (oid, size) = match fields.as_slice() {
                    [oid, "blob", size] => {
                        let size = size.parse::<usize>().map_err(|_| {
                            Error::message(format!("unexpected Git blob header {header:?}"))
                        })?;
                        ((*oid).to_owned(), size)
                    }
                    [oid, "missing"] => {
                        return Err(Error::message(format!(
                            "Git object {oid} is missing locally"
                        )));
                    }
                    _ => {
                        return Err(Error::message(format!(
                            "unexpected Git blob header {header:?}"
                        )));
                    }
                };
                if !self
                    .expected
                    .get(self.position)
                    .is_some_and(|expected| expected.eq_ignore_ascii_case(&oid))
                {
                    return Err(Error::message(
                        "Git blob batch returned an unexpected object",
                    ));
                }
                self.buffer.drain(..=end);
                self.pending = Some((oid, size));
            }
            let (oid, size) = self.pending.as_ref().expect("decoded header");
            let end = size
                .checked_add(1)
                .ok_or_else(|| Error::message("Git blob is too large to inspect"))?;
            if self.buffer.len() < end {
                return Ok(());
            }
            if self.buffer[*size] != b'\n' {
                return Err(Error::message(
                    "Git blob batch has an invalid content terminator",
                ));
            }
            visit(oid, &self.buffer[..*size])?;
            self.buffer.drain(..end);
            self.pending = None;
            self.position += 1;
        }
    }

    fn finish(self) -> Result<()> {
        if self.pending.is_some() || !self.buffer.is_empty() {
            return Err(Error::message("Git blob stream ended mid-record"));
        }
        if self.position != self.expected.len() {
            return Err(Error::message("Git blob stream omitted requested objects"));
        }
        Ok(())
    }
}

fn changed_paths_args(old: &str, new: &str) -> Vec<String> {
    ["diff", "--name-only", "--no-renames", "-z", old, new, "--"]
        .map(str::to_owned)
        .to_vec()
}

fn tree_changes_args(old: &str, new: &str, keep: Changed<'_>) -> Vec<String> {
    let mut args = [
        "diff-tree",
        "-r",
        "-z",
        "--no-color",
        "--no-renames",
        old,
        new,
    ]
    .map(str::to_owned)
    .to_vec();
    let pathspecs = pathspecs(keep);
    if !pathspecs.is_empty() {
        args.push("--".to_owned());
        args.extend(pathspecs);
    }
    args
}

fn new_objects_args(wanted: &[Start<'_>], known: &[Start<'_>]) -> Vec<String> {
    let mut args = vec!["rev-list".to_owned(), "--objects".to_owned()];
    args.extend(wanted.iter().map(|start| revision(*start)));
    args.push("--not".to_owned());
    args.extend(known.iter().map(|start| revision(*start)));
    args
}

fn history_changes_args(tip: &str, base: &str, keep: Changed<'_>) -> Vec<String> {
    let mut args = [
        "log",
        "--reverse",
        "--full-history",
        "--no-color",
        "--raw",
        "-z",
        "--no-renames",
        "--no-abbrev",
        "--format=%H",
        tip,
        "--not",
        base,
        "--",
    ]
    .map(str::to_owned)
    .to_vec();
    args.extend(pathspecs(keep));
    args
}

fn is_object_id(value: &str) -> bool {
    matches!(value.len(), 40 | 64) && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// Parses `-z --raw` output, skipping the commit IDs that `log` interleaves.
fn parse_raw_changes(output: &str) -> Result<Vec<TreeChange>> {
    let groups = parse_raw_groups(output)?;
    Ok(groups
        .into_iter()
        .flat_map(|(_, changes)| changes)
        .collect())
}

/// Parses `-z --raw` output into one group per commit ID that `log`
/// interleaves, each after that line of `log`. Output without commit IDs,
/// such as `diff-tree`, forms one group after an empty line.
fn parse_raw_groups(output: &str) -> Result<Vec<(String, Vec<TreeChange>)>> {
    let mut tokens = output.split('\0');
    let mut commits: Vec<(String, Vec<TreeChange>)> = Vec::new();
    while let Some(token) = tokens.next() {
        let token = token.trim_start_matches('\n');
        let Some(meta) = token.strip_prefix(':') else {
            if !token.is_empty() {
                commits.push((token.to_owned(), Vec::new()));
            }
            continue;
        };
        let fields = meta.split(' ').collect::<Vec<_>>();
        let [old_mode, new_mode, old_oid, new_oid, status] = fields.as_slice() else {
            return Err(Error::message(format!(
                "unexpected Git change record {meta:?}"
            )));
        };
        let path = tokens
            .next()
            .ok_or_else(|| Error::message("Git change record is missing its path"))?;
        let change = TreeChange {
            old_mode: (*old_mode).to_owned(),
            new_mode: (*new_mode).to_owned(),
            old_oid: (*old_oid).to_owned(),
            new_oid: (*new_oid).to_owned(),
            status: status.chars().next().unwrap_or('M'),
            path: path.to_owned(),
        };
        match commits.last_mut() {
            Some((_, changes)) => changes.push(change),
            None => commits.push((String::new(), vec![change])),
        }
    }
    Ok(commits)
}

/// Parses `git log --format=%H --raw -z` output: a commit's id, then its
/// records, each a head and a path.
fn parse_logged(output: &[u8]) -> Result<Vec<LoggedCommit>> {
    let mut tokens = output.split(|byte| *byte == 0);
    let mut commits: Vec<LoggedCommit> = Vec::new();
    while let Some(token) = tokens.next() {
        let start = token
            .iter()
            .position(|byte| *byte != b'\n')
            .unwrap_or(token.len());
        let token = &token[start..];
        let Some(meta) = token.strip_prefix(b":") else {
            if !token.is_empty() {
                commits.push(LoggedCommit {
                    commit: String::from_utf8_lossy(token).into_owned(),
                    changes: Vec::new(),
                    paths: Vec::new(),
                });
            }
            continue;
        };
        let meta = String::from_utf8_lossy(meta);
        let fields = meta.split(' ').collect::<Vec<_>>();
        let [old_mode, new_mode, old_oid, new_oid, status] = fields.as_slice() else {
            return Err(Error::message(format!(
                "unexpected Git change record {meta:?}"
            )));
        };
        let path = tokens
            .next()
            .ok_or_else(|| Error::message("Git change record is missing its path"))?;
        let Some(logged) = commits.last_mut() else {
            return Err(Error::message("a Git change record before any commit"));
        };
        logged.changes.push(TreeChange {
            old_mode: (*old_mode).to_owned(),
            new_mode: (*new_mode).to_owned(),
            old_oid: (*old_oid).to_owned(),
            new_oid: (*new_oid).to_owned(),
            status: status.chars().next().unwrap_or('M'),
            path: String::from_utf8_lossy(path).into_owned(),
        });
        logged.paths.push(path.to_vec());
    }
    Ok(commits)
}

/// Read one `ls-tree` record: `<mode> <kind> <oid>[ <size>]\t<path>`. With
/// sizes the column is padded, is `-` for trees and gitlinks, and is `BAD`
/// for a blob Git cannot read from the object store.
fn parse_tree_record(raw: &[u8], with_sizes: bool) -> Result<TreeRecord> {
    let malformed = || Error::message("unexpected Git tree entry");
    let separator = raw
        .iter()
        .position(|byte| *byte == b'\t')
        .ok_or_else(malformed)?;
    let header = std::str::from_utf8(&raw[..separator]).map_err(|_| malformed())?;
    let fields = header.split_ascii_whitespace().collect::<Vec<_>>();
    let (mode, kind, oid, size) = match (fields.as_slice(), with_sizes) {
        ([mode, kind, oid], false) => (mode, kind, oid, None),
        ([mode, kind, oid, "-" | "BAD"], true) => (mode, kind, oid, None),
        ([mode, kind, oid, size], true) => (
            mode,
            kind,
            oid,
            Some(size.parse().map_err(|_| malformed())?),
        ),
        _ => return Err(malformed()),
    };
    if !is_oid(oid) {
        return Err(malformed());
    }
    Ok(TreeRecord {
        path: raw[separator + 1..].to_vec(),
        mode: (*mode).to_owned(),
        kind: (*kind).to_owned(),
        oid: (*oid).to_owned(),
        size,
    })
}

/// A copy of the index file `index` of `repo` beside it for `side`, with
/// the time of the original, which tells `git` what may have changed in
/// the second it was written; none where there is no original.
fn index_copy(repo: &GitRepo, index: &Path, side: &str) -> Result<PathBuf> {
    let original = repo.root.join(index);
    let mut name = original.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".{side}"));
    let copy = original.with_file_name(name);
    let _ = std::fs::remove_file(&copy);
    if let Ok(found) = std::fs::metadata(&original) {
        std::fs::copy(&original, &copy).map_err(|source| Error::Io {
            path: copy.clone(),
            source,
        })?;
        let modified = found.modified().map_err(|source| Error::Io {
            path: original.clone(),
            source,
        })?;
        let file = std::fs::File::options()
            .write(true)
            .open(&copy)
            .map_err(|source| Error::Io {
                path: copy.clone(),
                source,
            })?;
        file.set_modified(modified).map_err(|source| Error::Io {
            path: copy.clone(),
            source,
        })?;
    }
    Ok(copy)
}

/// The index file at `path` read back field by field, without the
/// untracked cache, which `git` may write and the program does not.
fn read_back(repo: &GitRepo, path: &Path) -> Result<Option<Decoded>> {
    let Ok(bytes) = std::fs::read(path) else {
        return Ok(None);
    };
    let config = std::fs::read_to_string(repo.common_dir()?.join("config")).unwrap_or_default();
    let hash = if config.contains("sha256") { 32 } else { 20 };
    let mut found = decoded(&bytes, hash);
    found
        .extensions
        .retain(|extension| !extension.starts_with("UNTR "));
    Ok(Some(found))
}

/// A copy of the repository and its work tree beside it, named for `side`,
/// with the times of modification of the files kept, so that the copy
/// compares with its index as the original does where the comparison
/// leaves out what a copy changes: inodes, and times of change.
fn twin(repo: &GitRepo, side: &str) -> Result<GitRepo> {
    let mut name = repo.root.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".{side}"));
    let copy = repo.root.with_file_name(name);
    let _ = std::fs::remove_dir_all(&copy);
    copied(&repo.root, &copy)?;
    Ok(GitRepo::at(copy))
}

fn copied(from: &Path, to: &Path) -> Result<()> {
    let io = |path: &Path| {
        let path = path.to_path_buf();
        move |source| Error::Io { path, source }
    };
    let found = std::fs::symlink_metadata(from).map_err(io(from))?;
    if found.file_type().is_symlink() {
        let target = std::fs::read_link(from).map_err(io(from))?;
        std::os::unix::fs::symlink(target, to).map_err(io(to))?;
    } else if found.is_dir() {
        std::fs::create_dir(to).map_err(io(to))?;
        for entry in std::fs::read_dir(from).map_err(io(from))? {
            let entry = entry.map_err(io(from))?;
            copied(&entry.path(), &to.join(entry.file_name()))?;
        }
        std::fs::set_permissions(to, found.permissions()).map_err(io(to))?;
    } else if found.is_file() {
        std::fs::copy(from, to).map_err(io(to))?;
        let file = std::fs::File::options()
            .write(true)
            .open(to)
            .or_else(|_| std::fs::File::open(to))
            .map_err(io(to))?;
        file.set_modified(found.modified().map_err(io(from))?)
            .map_err(io(to))?;
    }
    Ok(())
}

/// What the work tree of `twin` holds, beside `.git`, and the index it was
/// written from, which no side may change; `twin` goes afterwards. A file
/// whose time of modification is still that of the same file of `repo`
/// was kept, any other written.
fn described(repo: &GitRepo, twin: &GitRepo, index: Option<&Path>) -> Result<Vec<String>> {
    fn walk(repo: &Path, twin: &Path, relative: &Path, lines: &mut Vec<String>) -> Result<()> {
        let directory = twin.join(relative);
        let mut entries = std::fs::read_dir(&directory)
            .map_err(|source| Error::Io {
                path: directory.clone(),
                source,
            })?
            .map(|entry| entry.map(|entry| entry.file_name()))
            .collect::<std::io::Result<Vec<_>>>()
            .map_err(|source| Error::Io {
                path: directory.clone(),
                source,
            })?;
        entries.sort();
        for name in entries {
            if relative.as_os_str().is_empty() && name == ".git" {
                continue;
            }
            let path = relative.join(&name);
            let file = twin.join(&path);
            let found = std::fs::symlink_metadata(&file).map_err(|source| Error::Io {
                path: file.clone(),
                source,
            })?;
            let shown = path.display();
            if found.file_type().is_symlink() {
                let target = std::fs::read_link(&file).unwrap_or_default();
                lines.push(format!("l {shown} -> {}", target.display()));
            } else if found.is_dir() {
                lines.push(format!("d {shown}"));
                walk(repo, twin, &path, lines)?;
            } else {
                use std::os::unix::fs::PermissionsExt;
                let executable = found.permissions().mode() & 0o100 != 0;
                let kept = std::fs::symlink_metadata(repo.join(&path)).is_ok_and(|before| {
                    before.is_file() && before.modified().ok() == found.modified().ok()
                });
                let content = std::fs::read(&file).unwrap_or_default();
                lines.push(format!(
                    "f {shown} {} {} {}",
                    if executable { "x" } else { "-" },
                    if kept { "kept" } else { "written" },
                    content.escape_ascii()
                ));
            }
        }
        Ok(())
    }
    let mut lines = Vec::new();
    walk(&repo.root, &twin.root, Path::new(""), &mut lines)?;
    for index in [Some(Path::new(".git/index")), index].into_iter().flatten() {
        let bytes = std::fs::read(twin.root.join(index)).unwrap_or_default();
        let before = std::fs::read(repo.root.join(index)).unwrap_or_default();
        lines.push(format!(
            "index {} {}",
            index.display(),
            if bytes == before { "kept" } else { "changed" }
        ));
    }
    let _ = std::fs::remove_dir_all(&twin.root);
    Ok(lines)
}
