//! Linked checkouts as `builtin/worktree.c` makes and removes them: `git
//! worktree add --detach --no-checkout`, which registers a checkout of a
//! commit without writing its files; `git worktree remove --force
//! --force`, which deletes a checkout and its registration whatever it
//! holds; and `git worktree prune`, which drops the registrations whose
//! checkouts are gone.
//!
//! A registration is a directory `worktrees/<name>` of the common Git
//! directory: `gitdir` names the checkout's `.git` file, which names the
//! registration back; `commondir` leads to the common directory; `HEAD`
//! holds the commit, with its first line in `logs/HEAD` where the
//! repository keeps reflogs, and an empty `refs` directory, which Git 2.39
//! does not make and newer Git does. Refused are a sparse checkout, whose
//! patterns `git` copies to the new checkout; links between checkouts
//! written as relative paths, which Git 2.39 reads from the current
//! directory and newer Git from the registration; a `config.worktree`
//! that `git` would rewrite for the copy; a `reference-transaction` hook,
//! which `git` runs for the new `HEAD`; and a checkout named `@`, whose
//! registration `git` makes in a directory of its own.

use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::unix::ffi::OsStringExt;
use std::path::{Path, PathBuf};

use super::{Peeled, Repo, byte_path, failed, unsupported};
use crate::error::{Error, Result};

/// A linked checkout as `get_linked_worktree` reads it.
struct Linked {
    id: OsString,
    path: PathBuf,
}

/// The checkout `find_worktree` finds.
enum Found {
    Primary,
    Linked(Linked),
}

/// `refname_disposition` of a byte for `sanitize_refname_component`: 1
/// ends a component, 2 is a dot, 3 an opening brace, 4 is not allowed and
/// 5 is a star.
fn disposition(byte: u8) -> u8 {
    match byte {
        0 | b'/' => 1,
        b'.' => 2,
        b'{' => 3,
        b'*' => 5,
        1..=0x20 | 0x7f | b'~' | b'^' | b':' | b'?' | b'[' | b'\\' => 4,
        _ => 0,
    }
}

/// `sanitize_refname_component` of the last name of a path, which holds
/// no slash.
fn sanitized(name: &[u8]) -> Vec<u8> {
    let mut out: Vec<u8> = Vec::with_capacity(name.len());
    let mut last = 0;
    for &byte in name {
        out.push(byte);
        match disposition(byte) {
            2 if last == b'.' => {
                out.pop();
            }
            3 if last == b'@' => *out.last_mut().expect("pushed") = b'-',
            4 | 5 => *out.last_mut().expect("pushed") = b'-',
            _ => {}
        }
        last = byte;
    }
    if name.first() == Some(&b'.') {
        out[0] = b'-';
    }
    if name.ends_with(b".lock") {
        while out.ends_with(b".lock") {
            out.truncate(out.len() - b".lock".len());
        }
    }
    out
}

/// `strbuf_realpath` where only the last name may be missing; `None` where
/// more is.
fn real_path(path: &Path) -> Option<PathBuf> {
    if let Ok(real) = path.canonicalize() {
        return Some(real);
    }
    let name = path.file_name()?;
    let parent = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.canonicalize().ok()?,
        _ => std::env::current_dir().ok()?,
    };
    Some(parent.join(name))
}

/// `remove_dir_recursively`: what a directory holds, links not followed,
/// and then the directory; nothing for a path that is not there.
fn removed_recursively(path: &Path) -> std::io::Result<()> {
    use std::io::ErrorKind;
    let entries = match fs::read_dir(path) {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        // An empty directory may go though it cannot be read.
        Err(error) if error.kind() == ErrorKind::PermissionDenied => return fs::remove_dir(path),
        Err(error) => return Err(error),
    };
    for entry in entries {
        let child = entry?.path();
        match fs::symlink_metadata(&child) {
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error),
            Ok(found) if found.is_dir() => removed_recursively(&child)?,
            Ok(_) => match fs::remove_file(&child) {
                Err(error) if error.kind() != ErrorKind::NotFound => return Err(error),
                _ => {}
            },
        }
    }
    fs::remove_dir(path)
}

/// `file_exists`: whether `lstat` finds anything at `path`.
fn exists(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok()
}

/// Git 2.39 reads a checkout's path written as a relative one from the
/// current directory, newer Git from the checkout's registration.
fn refuse_relative(path: &Path) -> Result<()> {
    match path.is_absolute() || path.as_os_str().is_empty() {
        true => Ok(()),
        false => unsupported(format!(
            "a linked checkout registered by a relative path ({}), which versions of Git \
             read from different directories",
            path.display()
        )),
    }
}

/// `access(path, X_OK)`: whether `path` is there to be searched or run.
fn searchable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(path).is_ok_and(|found| found.permissions().mode() & 0o111 != 0)
}

/// `validate_headref`: a `HEAD` that is a link into `refs/`, names a ref
/// under `refs/`, or begins with an object id.
fn is_head(path: &Path) -> bool {
    let Ok(found) = fs::symlink_metadata(path) else {
        return false;
    };
    if found.file_type().is_symlink() {
        return fs::read_link(path)
            .is_ok_and(|target| target.as_os_str().as_encoded_bytes().starts_with(b"refs/"));
    }
    let Ok(file) = fs::File::open(path) else {
        return false;
    };
    let mut head = Vec::new();
    if std::io::Read::read_to_end(&mut std::io::Read::take(file, 255), &mut head).is_err() {
        return false;
    }
    if let Some(named) = head.strip_prefix(b"ref:") {
        let start = named
            .iter()
            .position(|byte| !matches!(byte, b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c))
            .unwrap_or(named.len());
        if named[start..].starts_with(b"refs/") {
            return true;
        }
    }
    head.len() >= 40 && head[..40].iter().all(u8::is_ascii_hexdigit)
}

/// `is_git_directory`: a valid `HEAD`, and the objects and refs of the
/// common directory it leads to.
fn is_git_directory(suspect: &Path) -> bool {
    if !is_head(&suspect.join("HEAD")) {
        return false;
    }
    let named = suspect.join("commondir");
    let common = match exists(&named) {
        false => suspect.to_path_buf(),
        true => {
            let Ok(named) = fs::read(&named) else {
                return false;
            };
            let end = named
                .iter()
                .rposition(|byte| !matches!(byte, b'\n' | b'\r'))
                .map_or(0, |last| last + 1);
            if end == 0 {
                return false;
            }
            match byte_path(&named[..end]) {
                Ok(named) if named.is_absolute() => named.to_path_buf(),
                Ok(named) => suspect.join(named),
                Err(_) => return false,
            }
        }
    };
    searchable(&common.join("objects")) && searchable(&common.join("refs"))
}

/// `read_gitfile_gently` of the `.git` file of a linked checkout: the
/// directory it names, which has to be a Git directory; `None` for
/// anything else.
fn git_file(dotgit: &Path) -> Option<PathBuf> {
    let found = fs::metadata(dotgit).ok()?;
    if !found.is_file() || found.len() > 1 << 20 {
        return None;
    }
    let content = fs::read(dotgit).ok()?;
    let rest = content.strip_prefix(b"gitdir: ")?;
    let end = rest
        .iter()
        .rposition(|byte| !matches!(byte, b'\n' | b'\r'))
        .map_or(0, |last| last + 1);
    if end == 0 {
        return None;
    }
    let named = byte_path(&rest[..end]).ok()?;
    let named = match named.is_absolute() {
        true => named.to_path_buf(),
        false => dotgit.parent()?.join(named),
    };
    is_git_directory(&named).then_some(named)
}

fn written(path: &Path, content: &[u8]) -> Result<()> {
    fs::write(path, content).map_err(|source| Error::Io {
        path: path.to_path_buf(),
        source,
    })
}

impl Repo {
    /// Whether `left` and `right` name one path, as `fspathcmp` compares
    /// them under `core.ignoreCase`.
    fn same_path(&self, left: &Path, right: &Path) -> Result<bool> {
        self.same_bytes(
            left.as_os_str().as_encoded_bytes(),
            right.as_os_str().as_encoded_bytes(),
        )
    }

    fn same_bytes(&self, left: &[u8], right: &[u8]) -> Result<bool> {
        let fold = self
            .facts()
            .boolean("core.ignorecase")
            .map_err(Error::message)?
            == Some(true);
        Ok(match fold {
            true => left.eq_ignore_ascii_case(right),
            false => left == right,
        })
    }

    /// The registry of linked checkouts in the common directory.
    fn registry(&self) -> PathBuf {
        self.common_dir().join("worktrees")
    }

    /// The linked checkouts `get_worktrees` reads, in the order of the
    /// registry's directory.
    fn linked(&self) -> Result<Vec<Linked>> {
        let mut linked = Vec::new();
        let Ok(entries) = fs::read_dir(self.registry()) else {
            return Ok(linked);
        };
        for entry in entries.flatten() {
            let id = entry.file_name();
            let recorded = match fs::read(self.registry().join(&id).join("gitdir")) {
                Ok(recorded) if !recorded.is_empty() => recorded,
                _ => continue,
            };
            let end = recorded
                .iter()
                .rposition(|byte| !byte.is_ascii_whitespace())
                .map_or(0, |last| last + 1);
            let recorded = &recorded[..end];
            let recorded = recorded.strip_suffix(b"/.git").unwrap_or(recorded);
            let path = byte_path(recorded)?;
            refuse_relative(path)?;
            linked.push(Linked {
                id,
                path: path.to_path_buf(),
            });
        }
        Ok(linked)
    }

    /// `git worktree add --quiet --detach --no-checkout <path> <commit>`:
    /// a linked checkout at `path` registered with `commit`, a full object
    /// id, detached as its `HEAD`, and none of its files written.
    pub(in crate::git) fn add_worktree(&self, path: &Path, commit: &str) -> Result<()> {
        let facts = self.facts();
        self.refuse_sparse_checkout()?;
        // `git` sets the new `HEAD` in a transaction, which runs this hook.
        if let Some(hook) = facts.hook("reference-transaction", &self.root, self.common_dir()) {
            return unsupported(format!(
                "a reference-transaction hook ({hook}), which an in-process ref update cannot run"
            ));
        }
        let own_settings = self.own_settings()?;
        if facts
            .boolean("worktree.userelativepaths")
            .map_err(Error::message)?
            == Some(true)
        {
            return unsupported(
                "links between checkouts written as relative paths (worktree.useRelativePaths), \
                 which change the format of the repository",
            );
        }
        let path = self.root.join(path);
        let shown = path.display().to_string();
        // `check_candidate_path`.
        let occupied = match fs::read_dir(&path) {
            Ok(mut entries) => entries.next().is_some(),
            Err(_) => fs::symlink_metadata(&path).is_ok(),
        };
        if occupied {
            return failed(format!("'{shown}' already exists"));
        }
        if let Some(real) = real_path(&path) {
            let primary = self.primary_worktree_path()?;
            let mut registered = vec![(None, primary)];
            registered.extend(
                self.linked()?
                    .into_iter()
                    .map(|linked| (Some(linked.id), linked.path)),
            );
            for (id, listed) in registered {
                let Some(listed) = real_path(&listed) else {
                    continue;
                };
                if !self.same_path(&real, &listed)? {
                    continue;
                }
                let locked = id.is_some_and(|id| exists(&self.registry().join(id).join("locked")));
                return failed(match locked {
                    true => format!(
                        "'{shown}' is a missing but locked worktree;\nuse 'add -f -f' to \
                         override, or 'unlock' and 'prune' or 'remove' to clear"
                    ),
                    false => format!(
                        "'{shown}' is a missing but already registered worktree;\nuse 'add -f' \
                         to override, or 'prune' or 'remove' to clear"
                    ),
                });
            }
        }
        // `lookup_commit_reference_by_name` of a full id, the only name the
        // program gives.
        if !(commit.len() == self.hex_length() && commit.bytes().all(|b| b.is_ascii_hexdigit())) {
            return failed(format!("invalid reference: {commit}"));
        }
        let commit = match self.resolve(commit)? {
            Some(id) => match self.peeled(id, false)? {
                Peeled::Object(id, gix::objs::Kind::Commit) => id,
                _ => return failed(format!("invalid reference: {commit}")),
            },
            None => return failed(format!("invalid reference: {commit}")),
        };
        // `worktree_basename`, made a name of a ref.
        let bytes = path.as_os_str().as_encoded_bytes();
        let end = bytes
            .iter()
            .rposition(|byte| *byte != b'/')
            .map_or(0, |last| last + 1);
        let start = bytes[..end]
            .iter()
            .rposition(|byte| *byte == b'/')
            .map_or(0, |at| at + 1);
        let base = &bytes[start..end];
        let name = sanitized(base);
        if base == b"@" || name.is_empty() {
            return unsupported(format!(
                "a checkout at '{shown}', whose name Git makes no single directory of"
            ));
        }
        let name = OsString::from_vec(name);
        let registry = self.registry();
        fs::create_dir_all(&registry).map_err(|error| {
            Error::message(format!(
                "could not create leading directories of '{}': {error}",
                registry.join(&name).display()
            ))
        })?;
        let mut counter = 0;
        let own = loop {
            let mut candidate = name.clone();
            if counter > 0 {
                candidate.push(counter.to_string());
            }
            let candidate = registry.join(candidate);
            match fs::create_dir(&candidate) {
                Ok(()) => break candidate,
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => counter += 1,
                Err(error) => {
                    return failed(format!(
                        "could not create directory of '{}': {error}",
                        candidate.display()
                    ));
                }
            }
        };
        // `remove_junk`: the registration, and the checkout once its
        // directories are made.
        let mut junk = false;
        let result = self.fill_worktree(&own, &path, commit, own_settings.as_deref(), &mut junk);
        if result.is_err() {
            let _ = removed_recursively(&own);
            if junk {
                let _ = removed_recursively(&path);
            }
        }
        result
    }

    /// The files of the new registration `own` and of the checkout at
    /// `path`, under a lock that keeps `git worktree prune` away; `junk`
    /// tells when the checkout's directories are made.
    fn fill_worktree(
        &self,
        own: &Path,
        path: &Path,
        commit: gix::ObjectId,
        own_settings: Option<&[u8]>,
        junk: &mut bool,
    ) -> Result<()> {
        let locked = own.join("locked");
        written(&locked, b"initializing\n")?;
        fs::create_dir_all(path).map_err(|error| {
            Error::message(format!(
                "could not create leading directories of '{}/.git': {error}",
                path.display()
            ))
        })?;
        *junk = true;
        let real = |path: &Path| {
            path.canonicalize().map_err(|source| Error::Io {
                path: path.to_path_buf(),
                source,
            })
        };
        let mut gitdir = real(path)?.into_os_string().into_vec();
        gitdir.extend_from_slice(b"/.git\n");
        written(&own.join("gitdir"), &gitdir)?;
        let mut dotgit = b"gitdir: ".to_vec();
        dotgit.extend_from_slice(real(own)?.as_os_str().as_encoded_bytes());
        dotgit.push(b'\n');
        written(&path.join(".git"), &dotgit)?;
        written(&own.join("commondir"), b"../..\n")?;
        let made = |directory: PathBuf| {
            fs::create_dir(&directory).map_err(|source| Error::Io {
                path: directory,
                source,
            })
        };
        // The refs of the checkout's own, which newer Git makes.
        made(own.join("refs"))?;
        let hex = commit.to_hex().to_string();
        written(&own.join("HEAD"), format!("{hex}\n").as_bytes())?;
        if self.logs_head()? {
            let (name, email, time) = self.reflog_signer();
            let mut line = format!("{} {hex} ", "0".repeat(hex.len())).into_bytes();
            line.extend_from_slice(&name);
            line.extend_from_slice(b" <");
            line.extend_from_slice(&email);
            line.extend_from_slice(b"> ");
            line.extend_from_slice(time.as_bytes());
            line.push(b'\n');
            made(own.join("logs"))?;
            written(&own.join("logs/HEAD"), &line)?;
        }
        // `copy_filtered_worktree_config`.
        if let Some(settings) = own_settings {
            written(&own.join("config.worktree"), settings)?;
        }
        fs::remove_file(&locked).map_err(|source| Error::Io {
            path: locked,
            source,
        })
    }

    /// Whether an update of `HEAD` gets a line in its reflog:
    /// `core.logAllRefUpdates`, which is on by default where there is a
    /// work tree.
    fn logs_head(&self) -> Result<bool> {
        match self.facts().bytes("core.logallrefupdates") {
            Some(Some(value)) if value.eq_ignore_ascii_case(b"always") => Ok(true),
            Some(value) => match super::super::facts::boolean_of(value) {
                Some(logs) => Ok(logs),
                None => failed(format!(
                    "bad boolean config value '{}' for 'core.logallrefupdates'",
                    String::from_utf8_lossy(value.unwrap_or_default())
                )),
            },
            None => Ok(self.inner.workdir().is_some()),
        }
    }

    /// The settings of this checkout, which `copy_filtered_worktree_config`
    /// gives the new one under `extensions.worktreeConfig`. `git` takes
    /// `core.bare` and `core.worktree` out of the copy, rewriting it; a
    /// file that may hold them is refused.
    fn own_settings(&self) -> Result<Option<Vec<u8>>> {
        let facts = self.facts();
        if facts
            .boolean("extensions.worktreeconfig")
            .map_err(Error::message)?
            != Some(true)
        {
            return Ok(None);
        }
        let from = self.inner.git_dir().join("config.worktree");
        if !exists(&from) {
            return Ok(None);
        }
        let content = fs::read(&from).map_err(|source| Error::Io {
            path: from.clone(),
            source,
        })?;
        let lowered = content.to_ascii_lowercase();
        let holds = |word: &[u8]| lowered.windows(word.len()).any(|window| window == word);
        if holds(b"bare") || holds(b"worktree") {
            return unsupported(
                "a config.worktree that may set core.bare or core.worktree, which `git worktree \
                 add` takes out of the copy for the new checkout",
            );
        }
        Ok(Some(content))
    }

    /// The checkout `git worktree` finds for `argument`: the one whose
    /// path alone ends with it at a slash, else the one at its real path.
    fn find_worktree(&self, argument: &Path) -> Result<Option<Found>> {
        let primary = self.primary_worktree_path()?;
        let linked = self.linked()?;
        let wanted = argument.as_os_str().as_encoded_bytes();
        let mut candidates = vec![(None, primary.clone())];
        candidates.extend(
            linked
                .iter()
                .enumerate()
                .map(|(at, linked)| (Some(at), linked.path.clone())),
        );
        if !wanted.is_empty() {
            let mut found = Vec::new();
            for (at, path) in &candidates {
                let bytes = path.as_os_str().as_encoded_bytes();
                let Some(start) = bytes.len().checked_sub(wanted.len()) else {
                    continue;
                };
                if (start == 0 || bytes[start - 1] == b'/')
                    && self.same_bytes(&bytes[start..], wanted)?
                {
                    found.push(*at);
                    if found.len() > 1 {
                        break;
                    }
                }
            }
            if let [at] = found[..] {
                return Ok(Some(match at {
                    None => Found::Primary,
                    Some(at) => Found::Linked(linked.into_iter().nth(at).expect("listed")),
                }));
            }
        }
        let Some(real) = real_path(&self.root.join(argument)) else {
            return Ok(None);
        };
        for (at, path) in candidates {
            let Some(listed) = real_path(&path) else {
                continue;
            };
            if self.same_path(&real, &listed)? {
                return Ok(Some(match at {
                    None => Found::Primary,
                    Some(at) => Found::Linked(linked.into_iter().nth(at).expect("listed")),
                }));
            }
        }
        Ok(None)
    }

    /// `git worktree remove --force --force <path>`: the checkout at `path`
    /// and its registration go, whatever the checkout holds and whether
    /// or not it is locked.
    pub(in crate::git) fn remove_worktree(&self, path: &Path) -> Result<()> {
        let shown = path.display();
        let linked = match self.find_worktree(path)? {
            None => return failed(format!("'{shown}' is not a working tree")),
            Some(Found::Primary) => return failed(format!("'{shown}' is a main working tree")),
            Some(Found::Linked(linked)) => linked,
        };
        // `validate_worktree`, with the checkout allowed to be gone.
        let own = self.registry().join(&linked.id);
        let invalid = |why: String| -> Result<()> {
            failed(format!(
                "validation failed, cannot remove working tree: {why}"
            ))
        };
        if exists(&linked.path) {
            let dotgit = linked.path.join(".git");
            if !exists(&dotgit) {
                return invalid(format!("'{}' does not exist", dotgit.display()));
            }
            let Some(named) = git_file(&dotgit) else {
                return invalid(format!("'{}' is not a .git file", dotgit.display()));
            };
            let back = real_path(&named);
            let registered = real_path(&own);
            let points_back = match (back, registered) {
                (Some(back), Some(registered)) => self.same_path(&back, &registered)?,
                _ => false,
            };
            if !points_back {
                return invalid(format!(
                    "'{}' does not point back to '{}'",
                    linked.path.display(),
                    own.display()
                ));
            }
        }
        let mut problems = Vec::new();
        if exists(&linked.path)
            && let Err(error) = removed_recursively(&linked.path)
        {
            problems.push(format!(
                "failed to delete '{}': {error}",
                linked.path.display()
            ));
        }
        if let Err(problem) = self.delete_registration(&linked.id) {
            problems.push(problem);
        }
        let _ = fs::remove_dir(self.registry());
        match problems.is_empty() {
            true => Ok(()),
            false => failed(problems.join("\n")),
        }
    }

    /// `delete_git_dir`: the registration `id`, a directory or else a file.
    fn delete_registration(&self, id: &OsStr) -> std::result::Result<(), String> {
        let own = self.registry().join(id);
        let removed = match removed_recursively(&own) {
            Err(error) if error.kind() == std::io::ErrorKind::NotADirectory => {
                fs::remove_file(&own)
            }
            other => other,
        };
        removed.map_err(|error| format!("failed to delete '{}': {error}", own.display()))
    }

    /// `git worktree prune`: the registrations that are no directory, have
    /// no readable `gitdir`, or name a checkout that is gone, unless they
    /// are locked; then those that name the checkout an earlier one names,
    /// the primary one first. As with `git`, a registration that cannot be
    /// deleted fails nothing.
    pub(in crate::git) fn prune_worktrees(&self) -> Result<()> {
        let registry = self.registry();
        let Ok(entries) = fs::read_dir(&registry) else {
            return Ok(());
        };
        let mut kept: Vec<(Vec<u8>, Option<OsString>)> = Vec::new();
        for entry in entries.flatten() {
            let id = entry.file_name();
            match self.worktree_to_prune(&id)? {
                Verdict::Locked => {}
                Verdict::Keep(path) => kept.push((path, Some(id))),
                Verdict::Prune => {
                    let _ = self.delete_registration(&id);
                }
            }
        }
        // `prune_dups`, with the common directory as `git` names it from
        // where it runs: its directory as the system resolves it.
        let common = self.common_dir();
        let main = match (common.parent(), common.file_name()) {
            (Some(parent), Some(name)) => parent
                .canonicalize()
                .map_or_else(|_| common.to_path_buf(), |parent| parent.join(name)),
            _ => common.to_path_buf(),
        };
        kept.push((main.into_os_string().into_vec(), None));
        let fold = self
            .facts()
            .boolean("core.ignorecase")
            .map_err(Error::message)?
            == Some(true);
        let key = |path: &[u8]| match fold {
            true => path.to_ascii_lowercase(),
            false => path.to_vec(),
        };
        kept.sort_by(|left, right| {
            key(&left.0)
                .cmp(&key(&right.0))
                .then_with(|| match (&left.1, &right.1) {
                    (None, _) => std::cmp::Ordering::Less,
                    (_, None) => std::cmp::Ordering::Greater,
                    (Some(left), Some(right)) => {
                        left.as_encoded_bytes().cmp(right.as_encoded_bytes())
                    }
                })
        });
        let mut seen = HashSet::new();
        for (path, id) in kept {
            if !seen.insert(key(&path))
                && let Some(id) = id
            {
                let _ = self.delete_registration(&id);
            }
        }
        let _ = fs::remove_dir(&registry);
        Ok(())
    }

    /// `should_prune_worktree` with no time of expiry.
    fn worktree_to_prune(&self, id: &OsStr) -> Result<Verdict> {
        let own = self.registry().join(id);
        if !own.is_dir() {
            return Ok(Verdict::Prune);
        }
        if exists(&own.join("locked")) {
            return Ok(Verdict::Locked);
        }
        let Ok(mut recorded) = fs::read(own.join("gitdir")) else {
            return Ok(Verdict::Prune);
        };
        while recorded
            .last()
            .is_some_and(|byte| matches!(byte, b'\n' | b'\r'))
        {
            recorded.pop();
        }
        if recorded.is_empty() {
            return Ok(Verdict::Prune);
        }
        let dotgit = byte_path(&recorded)?;
        refuse_relative(dotgit)?;
        Ok(match exists(dotgit) {
            true => Verdict::Keep(recorded),
            false => Verdict::Prune,
        })
    }
}

/// What `git worktree prune` does with a registration.
enum Verdict {
    Locked,
    Prune,
    /// Kept, with the path its `gitdir` names.
    Keep(Vec<u8>),
}
