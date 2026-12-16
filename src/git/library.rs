//! The local Git queries workspace-mgr answers in-process, with the Git
//! library, instead of starting a `git` process. Each query here has this
//! one body: there is no `git` to fall back on. What the library cannot
//! answer rightly is an error that names the setup, and a query that could
//! not be answered rightly for ordinary repositories is not here at all but
//! runs `git` in `git.rs`.
//!
//! A repository is opened for one call and dropped with it, as a `git`
//! process would be: no handle is kept, so nothing read here can be stale and
//! nothing is shared between threads. The library reads the configuration
//! as `git` does: the files of the system, of the user and of the
//! repository, their includes, and the environment.

use std::cell::OnceCell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use super::facts::{Facts, IgnoreSettings};
use crate::error::{Error, Result};

mod attributes;
mod checkout;
#[cfg(test)]
pub(in crate::git) use attributes::Value;
#[cfg(test)]
pub(in crate::git) use checkout::STREAMED;
pub(crate) use status::{IgnoredFiles, StatusRequest, UntrackedFiles};
pub(crate) use temporary::{TemporaryFile, TemporaryPath, remove_temporary_files_on_termination};
pub(in crate::git) use walk::Untracked;
mod adding;
mod commits;
mod filters;
mod index_writes;
mod log;
mod pathspec;
mod ref_listing;
mod renames;
mod replaced;
mod sizes;
mod staged;
mod status;
mod streamed;
mod temporary;
mod walk;
mod whitespace;
mod worktrees;
mod xdiff;

/// How the error for a setup the library does not handle starts.
pub(super) const UNSUPPORTED: &str = "unsupported Git setup: ";

/// The error for a repository set up in a way these in-process queries do
/// not handle. It names the setup, so that the user can change it.
pub(super) fn unsupported<T>(setup: impl std::fmt::Display) -> Result<T> {
    Err(Error::message(format!(
        "{UNSUPPORTED}{setup}; workspace-mgr reads Git repositories in-process and does not handle this"
    )))
}

/// The settings of `GIT_CONFIG_PARAMETERS`, each as `key=value` or as a
/// key alone: words in single quotes, as `git` writes them.
fn config_parameters(handed: &str) -> Vec<String> {
    let mut settings = Vec::new();
    let mut word = String::new();
    let (mut quoted, mut begun) = (false, false);
    let mut characters = handed.chars().peekable();
    while let Some(character) = characters.next() {
        match character {
            '\'' => {
                quoted = !quoted;
                begun = true;
            }
            '\\' if !quoted => {
                word.extend(characters.next());
                begun = true;
            }
            character if !quoted && character.is_whitespace() => {
                if begun {
                    settings.push(std::mem::take(&mut word));
                }
                begun = false;
            }
            character => {
                word.push(character);
                begun = true;
            }
        }
    }
    if begun {
        settings.push(word);
    }
    settings
}

fn failed<T>(text: impl Into<String>) -> Result<T> {
    Err(Error::message(text))
}

/// Turns an error of the library into one of this crate.
pub(super) trait Lib<T> {
    fn lib(self) -> Result<T>;
}

impl<T, E: std::fmt::Display> Lib<T> for std::result::Result<T, E> {
    fn lib(self) -> Result<T> {
        self.map_err(|error| Error::message(format!("Git library: {error}")))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Purpose {
    /// Objects are read as `git` shows them, through replace refs.
    Replaced,
    /// Objects are read as stored, as with `git --no-replace-objects`.
    Unreplaced,
}

pub(super) struct Repo {
    inner: gix::Repository,
    root: PathBuf,
    /// What `git -c` handed down when the repository was opened.
    handed: String,
    /// The repository opened once more after an object was not found,
    /// with the objects its replace refs take past what `git` follows.
    reopened: OnceCell<(gix::Repository, HashSet<gix::ObjectId>)>,
    /// The objects whose replace refs go on past what `git` follows, which
    /// it refuses to read through them.
    too_deep: HashSet<gix::ObjectId>,
    facts: OnceCell<Facts>,
    /// The commits at which a shallow history ends, once they were asked
    /// for.
    shallow: OnceCell<HashSet<gix::ObjectId>>,
    /// The object directories as objects written are freshened in them,
    /// once listed.
    freshening: std::cell::RefCell<Option<Vec<sizes::Store>>>,
}

/// The extensions of a repository these queries read rightly.
const EXTENSIONS: &[&str] = &[
    "noop",
    "preciousobjects",
    "objectformat",
    "refstorage",
    "worktreeconfig",
    "partialclone",
    "relativeworktrees",
];

/// How a repository is opened, with what `git -c` handed down.
fn opening(handed: &str) -> gix::open::Options {
    gix::open::Options::default().cli_overrides(config_parameters(handed))
}

/// Has `repo` read objects as `purpose` says; gives the objects `git` does
/// not read through replace refs.
fn read_as(repo: &mut gix::Repository, purpose: Purpose) -> Result<HashSet<gix::ObjectId>> {
    match purpose {
        Purpose::Replaced => replaced::follow(repo),
        Purpose::Unreplaced => {
            repo.objects.ignore_replacements = true;
            Ok(HashSet::new())
        }
    }
}

impl Repo {
    /// Opens the checkout at `root` with the configuration `git` would
    /// read for it.
    pub(super) fn open(root: &Path, purpose: Purpose) -> Result<Self> {
        Self::open_with(root, purpose, false)
    }

    /// Opens the Git directory `git_dir` itself, as `git --git-dir` does:
    /// a directory that only holds one is not opened.
    pub(super) fn open_git_dir(git_dir: &Path) -> Result<Self> {
        Self::open_with(git_dir, Purpose::Unreplaced, true)
    }

    fn open_with(root: &Path, purpose: Purpose, as_is: bool) -> Result<Self> {
        // What `git -c` hands to the commands it starts, a hook or an
        // alias among them.
        let handed = std::env::var("GIT_CONFIG_PARAMETERS").unwrap_or_default();
        let options = opening(&handed).open_path_as_is(as_is);
        let mut inner = gix::open_opts(root, options).map_err(|error| {
            Error::message(format!(
                "cannot open the Git repository at {}: {error}",
                root.display()
            ))
        })?;
        let too_deep = read_as(&mut inner, purpose)?;
        // `GIT_NAMESPACE` moves the refs a transfer shows, not the ones
        // `git rev-parse` or `git update-ref` name.
        inner.refs.namespace = None;
        let repo = Self {
            inner,
            root: root.to_path_buf(),
            handed,
            reopened: OnceCell::new(),
            too_deep,
            facts: OnceCell::new(),
            shallow: OnceCell::new(),
            freshening: std::cell::RefCell::new(None),
        };
        repo.is_supported(as_is)?;
        whitespace::configured(repo.facts())?;
        Ok(repo)
    }

    /// Refuses the setups the library reads differently from `git`: a
    /// repository format or extension it does not know, refs kept in a
    /// reftable, and an environment that sends `git` to another repository
    /// than the one opened. A Git directory opened by its path, as `git
    /// --git-dir` names one, goes before `GIT_DIR`, and `GIT_WORK_TREE` does
    /// not move it.
    fn is_supported(&self, git_dir_named: bool) -> Result<()> {
        let facts = self.facts();
        let text = |key: &str| facts.text(key).ok().flatten();
        let version = text("core.repositoryformatversion");
        let version = version.as_deref().map(str::trim).unwrap_or("0");
        if !matches!(version, "0" | "1") {
            return unsupported(format!("repository format version {version}"));
        }
        for name in facts.variables("extensions") {
            if !EXTENSIONS.contains(&name.as_str()) {
                return unsupported(format!("the repository extension `{name}`"));
            }
        }
        let storage = text("extensions.refstorage");
        let in_files = storage
            .as_deref()
            .is_none_or(|storage| storage.eq_ignore_ascii_case("files"));
        if !in_files || self.inner.common_dir().join("reftable").is_dir() {
            return unsupported("refs stored in a reftable (extensions.refStorage)");
        }
        for variable in ["GIT_OBJECT_DIRECTORY", "GIT_ALTERNATE_OBJECT_DIRECTORIES"] {
            if std::env::var_os(variable).is_some_and(|value| !value.is_empty()) {
                return unsupported(format!(
                    "{variable} is set, which places objects outside the repository"
                ));
            }
        }
        let real = |path: &Path| path.canonicalize().ok();
        for (variable, opened) in [
            ("GIT_DIR", Some(self.inner.git_dir())),
            ("GIT_COMMON_DIR", Some(self.inner.common_dir())),
            // The library takes the variable for the work tree itself.
            ("GIT_WORK_TREE", Some(self.root.as_path())),
        ] {
            if git_dir_named && variable != "GIT_COMMON_DIR" {
                continue;
            }
            let Some(named) = std::env::var_os(variable).filter(|value| !value.is_empty()) else {
                continue;
            };
            // `git` reads a relative one from the directory it runs in.
            let named = self.root.join(named);
            if opened
                .and_then(real)
                .is_none_or(|opened| Some(opened) != real(&named))
            {
                return unsupported(format!(
                    "{variable} names {}, which is not the repository at {}",
                    named.display(),
                    self.root.display()
                ));
            }
        }
        Ok(())
    }

    pub(super) fn facts(&self) -> &Facts {
        self.facts.get_or_init(|| Facts::of(&self.inner))
    }

    /// The directory the repository shares with its linked checkouts.
    pub(super) fn common_dir(&self) -> &Path {
        self.inner.common_dir()
    }

    fn hex_length(&self) -> usize {
        self.inner.object_hash().len_in_hex()
    }

    #[cfg(test)]
    pub(super) fn object_format(&self) -> &'static str {
        match self.inner.object_hash() {
            gix::hash::Kind::Sha1 => "sha1",
            _ => "sha256",
        }
    }

    /// The error for an object that is not stored. In a partial clone
    /// `git` would fetch it; these queries never contact a remote.
    fn missing<T>(&self, id: impl std::fmt::Display) -> Result<T> {
        if self.facts().has_promisor() {
            return unsupported(format!(
                "object {id} is not stored locally and the repository is a partial clone (it has a promisor remote); fetch the object with `git` first"
            ));
        }
        failed(format!("Git object {id} is missing locally"))
    }
}

fn kind_name(kind: gix::objs::Kind) -> &'static str {
    match kind {
        gix::objs::Kind::Blob => "blob",
        gix::objs::Kind::Tree => "tree",
        gix::objs::Kind::Commit => "commit",
        gix::objs::Kind::Tag => "tag",
    }
}

fn kind_of(name: &[u8]) -> Option<gix::objs::Kind> {
    match name {
        b"blob" => Some(gix::objs::Kind::Blob),
        b"tree" => Some(gix::objs::Kind::Tree),
        b"commit" => Some(gix::objs::Kind::Commit),
        b"tag" => Some(gix::objs::Kind::Tag),
        _ => None,
    }
}

impl Repo {
    /// The id a full hexadecimal name stands for; `None` for one of the
    /// other object format, which names no object here.
    fn id(&self, hex: &str) -> Option<gix::ObjectId> {
        let id = gix::ObjectId::from_hex(hex.as_bytes()).ok()?;
        (id.kind() == self.inner.object_hash()).then_some(id)
    }

    /// The kind of an object, from its header; `None` for one that is not
    /// stored.
    pub(super) fn object_kind(&self, hex: &str) -> Result<Option<&'static str>> {
        let Some(id) = self.id(hex) else {
            return Ok(None);
        };
        match self.header(id)? {
            Some(header) => Ok(Some(kind_name(header.kind()))),
            None if self.facts().has_promisor() => self.missing(hex),
            None => Ok(None),
        }
    }

    /// The kind and the body of an object.
    pub(super) fn object(&self, hex: &str) -> Result<(&'static str, Vec<u8>)> {
        let Some(id) = self.id(hex) else {
            return self.missing(hex);
        };
        let (kind, data) = self.read(id)?;
        Ok((kind_name(kind), data))
    }

    /// Hands each blob to `visit` in order, under its id in lower case, and
    /// stops at the first error: of `visit`, or for an object that is
    /// missing or no blob.
    pub(super) fn visit_blobs(
        &self,
        ids: &[&String],
        visit: &mut impl FnMut(&str, &[u8]) -> Result<()>,
    ) -> Result<()> {
        for hex in ids {
            let Some(id) = self.id(hex) else {
                return self.missing(hex);
            };
            let (kind, data) = self.read(id)?;
            if kind != gix::objs::Kind::Blob {
                return failed(format!(
                    "Git object {hex} is a {}, not a blob",
                    kind_name(kind)
                ));
            }
            visit(&id.to_hex().to_string(), &data)?;
        }
        Ok(())
    }

    /// The size of a blob from its header; `None` for one that is not
    /// stored.
    fn blob_size(&self, id: gix::ObjectId) -> Result<Option<u64>> {
        Ok(self
            .header(id)?
            .filter(|header| header.kind() == gix::objs::Kind::Blob)
            .map(|header| header.size()))
    }
}

impl Repo {
    /// The kind `git hash-object -t` takes, and the bytes as an object of
    /// it: `git` refuses a tree, a commit or a tag it cannot parse.
    fn hashable(&self, kind: &str, bytes: &[u8]) -> Result<gix::objs::Kind> {
        let Some(kind) = kind_of(kind.as_bytes()) else {
            return failed(format!("invalid Git object type {kind:?}"));
        };
        if kind != gix::objs::Kind::Blob
            && gix::objs::ObjectRef::from_bytes(bytes, kind, self.inner.object_hash()).is_err()
        {
            return failed(format!(
                "refusing to hash a malformed Git {}",
                kind_name(kind)
            ));
        }
        Ok(kind)
    }

    /// The id `git hash-object -t <kind>` gives the bytes.
    pub(super) fn object_id(&self, kind: &str, bytes: &[u8]) -> Result<String> {
        let kind = self.hashable(kind, bytes)?;
        let id = gix::objs::compute_hash(self.inner.object_hash(), kind, bytes).lib()?;
        Ok(id.to_hex().to_string())
    }

    /// Stores the bytes as a loose object, as `git hash-object -w` does,
    /// and gives the id. An object that is stored already is not written
    /// again where it can be freshened as `git` freshens it, which keeps it
    /// from a prune that has begun ([`Self::freshened`]); where it cannot,
    /// it is written anew, as `git` writes it.
    pub(super) fn write_object(&self, kind: &str, bytes: &[u8]) -> Result<String> {
        let kind = self.hashable(kind, bytes)?;
        let id = gix::objs::compute_hash(self.inner.object_hash(), kind, bytes).lib()?;
        let hex = id.to_hex().to_string();
        if self.stored(id)? && self.freshened(&id) {
            return Ok(hex);
        }
        // A collection that runs meanwhile removes a directory it finds
        // empty, between its creation here and the file that goes into it.
        let mut tries = 0;
        let written = loop {
            match gix::objs::Write::write_buf(&self.inner.objects, kind, bytes) {
                Ok(written) => break written,
                Err(_) if tries < 3 => tries += 1,
                Err(error) => {
                    return failed(format!("cannot write Git object {hex}: {error}"));
                }
            }
        };
        if written != id || !self.stored(id)? {
            return failed(format!(
                "Git object {hex} written by the Git library cannot be read back"
            ));
        }
        Ok(hex)
    }
}

impl Repo {
    /// Stores the blob of the `size` bytes of the file at `file`, whose ID
    /// read before is `id`, as a loose object read as it is written; an
    /// object stored already is freshened as [`Self::write_object`]
    /// freshens it. The ID of what was written, which is another where the
    /// file changed meanwhile.
    fn write_streamed(
        &self,
        file: &Path,
        size: u64,
        id: gix::ObjectId,
    ) -> Result<std::result::Result<gix::ObjectId, filters::Unindexed>> {
        if self.stored(id)? && self.freshened(&id) {
            return Ok(Ok(id));
        }
        let mut tries = 0;
        let written = loop {
            let opened = match std::fs::File::open(file) {
                Ok(opened) => opened,
                Err(error) => return Ok(Err(filters::Unindexed::Open(error))),
            };
            let mut exact = filters::Exact::new(opened, size);
            let kind = gix::objs::Kind::Blob;
            match gix::objs::Write::write_stream(&self.inner.objects, kind, size, &mut exact) {
                Ok(written) => break written,
                Err(_) if exact.short => return Ok(Err(filters::Unindexed::Short)),
                Err(_) if tries < 3 => tries += 1,
                Err(error) => return failed(format!("cannot write Git object {id}: {error}")),
            }
        };
        if !self.stored(written)? {
            return failed(format!(
                "Git object {written} written by the Git library cannot be read back"
            ));
        }
        Ok(Ok(written))
    }
}

/// `git` reads at most this many refs to resolve one name.
const CHAIN: usize = 5;

impl Repo {
    /// The ref of exactly this name, which is `HEAD` or a full name below
    /// `refs/`; `None` when there is none, also for a name no ref can
    /// have. Loose files, packed refs of any size and the refs of a linked
    /// checkout are read by the library.
    fn find_ref(&self, name: &str) -> Result<Option<gix::refs::Reference>> {
        if name != "HEAD" && !(name.starts_with("refs/") && valid_ref_name(name)) {
            return Ok(None);
        }
        // `git` reads a ref file that is a symbolic link to a name below
        // `refs/` as a symbolic ref to that name, as
        // `core.preferSymlinkRefs` writes one; the library would follow
        // the link to the file.
        for directory in [self.inner.git_dir(), self.inner.common_dir()] {
            let Ok(target) = std::fs::read_link(directory.join(name)) else {
                continue;
            };
            if target.as_os_str().as_encoded_bytes().starts_with(b"refs/") {
                return unsupported(format!(
                    "the Git ref {name} is a symbolic link to {}, which Git reads as a \
                     symbolic ref (core.preferSymlinkRefs)",
                    target.display()
                ));
            }
        }
        let found =
            self.inner.refs.try_find(name).map_err(|error| {
                Error::message(format!("cannot read the Git ref {name}: {error}"))
            })?;
        // The library also tries longer names when this one is no ref.
        Ok(found.filter(|found| found.name.as_bstr() == name))
    }

    /// The id a ref resolves to through symbolic refs, as `git rev-parse
    /// --verify` prints it: a tag is not peeled and the object is not
    /// looked up. `None` for a ref that does not exist or points at one
    /// that does not, such as an unborn `HEAD`.
    pub(super) fn ref_id(&self, name: &str) -> Result<Option<String>> {
        let asked = name;
        let mut name = name.to_owned();
        for _ in 0..CHAIN {
            match self.find_ref(&name)?.map(|found| found.target) {
                Some(gix::refs::Target::Object(id)) => return Ok(Some(id.to_hex().to_string())),
                Some(gix::refs::Target::Symbolic(target)) => name = target.as_bstr().to_string(),
                // An unborn `HEAD` is no ref yet; any other symbolic ref
                // without its target is one `git` warns about and skips.
                None if name == asked || asked == "HEAD" => return Ok(None),
                None => {
                    return failed(format!(
                        "failed to resolve {asked}: a dangling symbolic ref, {name} does not exist"
                    ));
                }
            }
        }
        failed(format!("the symbolic Git ref {name} is nested too deeply"))
    }

    /// The name a symbolic ref finally points to, whether or not that ref
    /// exists; `None` for a name that is no symbolic ref.
    pub(super) fn symbolic_target(&self, name: &str) -> Result<Option<String>> {
        let mut last = None;
        let mut name = name.to_owned();
        for _ in 0..CHAIN {
            match self.find_ref(&name)?.map(|found| found.target) {
                Some(gix::refs::Target::Symbolic(target)) => {
                    name = target.as_bstr().to_string();
                    last = Some(name.clone());
                }
                _ => return Ok(last),
            }
        }
        failed(format!("the symbolic Git ref {name} is nested too deeply"))
    }

    /// The branch `HEAD` names; `None` for a detached `HEAD` and for one
    /// that names a ref outside `refs/heads/`.
    pub(super) fn current_branch(&self) -> Result<Option<String>> {
        let target = self.symbolic_target("HEAD")?;
        Ok(target.and_then(|target| target.strip_prefix("refs/heads/").map(str::to_owned)))
    }
}

/// A message as `git` writes it into a reflog: every run of white space
/// is one space and the ends are cut.
fn reflog_message(message: &str) -> String {
    message.split_whitespace().collect::<Vec<_>>().join(" ")
}

impl Repo {
    /// The refs a packed ref of this name cannot stand beside: `git`
    /// keeps no `refs/x` together with a `refs/x/y`.
    fn packed_ref_in_the_way(&self, name: &str) -> Result<Option<String>> {
        let Some(packed) = self.inner.refs.cached_packed_buffer().lib()? else {
            return Ok(None);
        };
        let below = format!("{name}/");
        if let Some(found) = packed.iter_prefixed(below.into()).lib()?.next() {
            return Ok(Some(found.lib()?.name.as_bstr().to_string()));
        }
        let mut above = name;
        while let Some((parent, _)) = above.rsplit_once('/') {
            if parent != "refs" && packed.try_find(parent).lib()?.is_some() {
                return Ok(Some(parent.to_owned()));
            }
            above = parent;
        }
        Ok(None)
    }

    /// Who a line of a reflog names and when: the committer, or the
    /// account at `localhost` where none is configured, dated now unless
    /// `GIT_COMMITTER_DATE` dates it.
    fn reflog_signer(&self) -> (Vec<u8>, Vec<u8>, String) {
        let committer = self.inner.committer().and_then(std::result::Result::ok);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |since| since.as_secs());
        let time = format!("{now} {}", Facts::zone());
        let dated = std::env::var_os("GIT_COMMITTER_DATE").is_some();
        match committer {
            Some(committer) => (
                committer.name.to_vec(),
                committer.email.to_vec(),
                if dated {
                    committer.time.to_owned()
                } else {
                    time
                },
            ),
            None => {
                let account = std::env::var("USER").unwrap_or_else(|_| "unknown".to_owned());
                let address = format!("{account}@localhost");
                (account.into_bytes(), address.into_bytes(), time)
            }
        }
    }

    /// Sets the ref `name` to `new` when it holds what is `expected`, as
    /// `git update-ref` does: under the locks of the ref store, with a
    /// line in the reflog where the repository keeps one, and in the one
    /// of `HEAD` as well when `HEAD` names the ref. An error is the class
    /// and the exit code `git` gives a ref it could not write.
    pub(super) fn update_ref(
        &self,
        name: &str,
        new: &str,
        expected: super::Expected<'_>,
        message: Option<&str>,
    ) -> Result<()> {
        // The library removes the directories its lock leaves empty, up
        // to `refs` itself, without which `git` takes the directory for
        // no repository. The deepest one that was there is put back.
        let refs = self.common_dir().join("refs");
        let mut kept = self.common_dir().join(name);
        while kept.pop() && kept.starts_with(&refs) && !kept.is_dir() {}
        let result = self.update_ref_under_locks(name, new, expected, message);
        if kept.starts_with(&refs) {
            let _ = std::fs::create_dir_all(&kept);
        }
        result
    }

    fn update_ref_under_locks(
        &self,
        name: &str,
        new: &str,
        expected: super::Expected<'_>,
        message: Option<&str>,
    ) -> Result<()> {
        use super::Expected;
        use gix::refs::Target;
        use gix::refs::file::transaction::prepare::{MustNotExist, ReferenceOutOfDate};
        use gix::refs::transaction::{Change, LogChange, PreviousValue, RefEdit, RefLog};

        let refused = |detail: String| Error::RefUpdate {
            name: name.to_owned(),
            detail,
            locked: false,
        };
        // In `git`'s words, which tell a lock apart.
        let unlockable = |text: String| Error::RefUpdate {
            name: name.to_owned(),
            detail: format!("cannot lock ref '{name}': {text}"),
            locked: true,
        };
        if !name.starts_with("refs/") || !valid_ref_name(name) {
            return Err(refused(format!(
                "refusing to update ref with bad name '{name}'"
            )));
        }
        let object = |revision: &str| -> Result<gix::ObjectId> {
            let id = self.commitish(revision)?;
            if id.is_null() {
                return Err(refused(format!("'{revision}' names no object")));
            }
            Ok(id)
        };
        let id = object(new)?;
        let Some(header) = self.header(id)? else {
            return match self.facts().has_promisor() {
                true => self.missing(id),
                false => Err(refused(format!(
                    "trying to write ref '{name}' with nonexistent object {id}"
                ))),
            };
        };
        if name.starts_with("refs/heads/") && header.kind() != gix::objs::Kind::Commit {
            return Err(refused(format!(
                "trying to write non-commit object {id} to branch '{name}'"
            )));
        }
        let empty = message == Some("");
        let message = message.map(reflog_message);
        if empty {
            return Err(refused(
                "refusing to perform update with empty message".to_owned(),
            ));
        }
        // An id of zeros stands for a ref that is not there, as for `git`.
        let expected = match expected {
            Expected::Value(old)
                if old.len() == self.hex_length() && old.bytes().all(|digit| digit == b'0') =>
            {
                Expected::Absent
            }
            other => other,
        };
        let facts = self.facts();
        // `git` runs this hook for every update of a ref, and the hook may
        // refuse the update. Nothing here runs hooks.
        if let Some(hook) = facts.hook("reference-transaction", &self.root, self.common_dir()) {
            return unsupported(format!(
                "a reference-transaction hook ({hook}), which an in-process ref update cannot run"
            ));
        }
        // `git` also writes the reflog of `HEAD` when `HEAD` names the
        // ref. The library does that for an update addressed to `HEAD`.
        let through_head = matches!(
            self.find_ref("HEAD")?.map(|head| head.target),
            Some(Target::Symbolic(target)) if target.as_bstr() == name
        );
        let edited = gix::refs::FullName::try_from(if through_head { "HEAD" } else { name })
            .map_err(|error| refused(error.to_string()))?;
        // What the ref holds, read anew: `None` where it is not there.
        let holds = || -> Result<Option<gix::ObjectId>> {
            match self.find_ref(name)?.map(|found| found.target) {
                Some(Target::Object(found)) => Ok(Some(found)),
                Some(Target::Symbolic(_)) => Err(unlockable("the ref is symbolic".to_owned())),
                None => Ok(None),
            }
        };
        // Whether the ref, read anew, holds `against`, and otherwise the
        // refusal in `git`'s words. The library takes an existing ref of the
        // new value for an absent one.
        let differs = |against: Option<gix::ObjectId>| -> Result<Option<Error>> {
            Ok(match (against, holds()?) {
                (None, None) => None,
                (None, Some(_)) => Some(unlockable("reference already exists".to_owned())),
                (Some(old), None) => Some(unlockable(format!(
                    "unable to resolve reference '{name}', expected {old}"
                ))),
                (Some(old), Some(found)) if found != old => {
                    Some(unlockable(format!("is at {found} but expected {old}")))
                }
                (Some(_), Some(_)) => None,
            })
        };
        // The library looks for no packed ref in the way.
        let in_the_way = || -> Result<()> {
            match self.packed_ref_in_the_way(name)? {
                Some(other) => Err(unlockable(format!(
                    "'{other}' exists; cannot create '{name}'"
                ))),
                None => Ok(()),
            }
        };
        // The update is made against a value: the one expected, or, where
        // any value will do, the one the ref holds, so that the reflog line
        // names the value it replaced. The library reads `packed-refs`
        // before it locks the file; where `git pack-refs` replaces it in
        // between and prunes the loose ref, the library compares the ref
        // with a value it no longer holds, or finds no ref at all where the
        // file it read did not hold the ref yet. The ref is therefore read
        // anew under the locks, and an update the library alone saw a change
        // for is tried again, as is one of any value that another writer
        // changed.
        const ATTEMPTS: usize = 5;
        let mut attempt = 0;
        let transaction = loop {
            attempt += 1;
            let again = attempt < ATTEMPTS;
            let any = matches!(expected, Expected::Any) && again;
            let against = match expected {
                Expected::Any => holds()?,
                Expected::Absent => None,
                Expected::Value(old) => Some(object(old)?),
            };
            let edit = RefEdit {
                change: Change::Update {
                    log: LogChange {
                        mode: RefLog::AndReference,
                        force_create_reflog: false,
                        message: message.clone().unwrap_or_default().into(),
                    },
                    expected: match against {
                        Some(old) => PreviousValue::MustExistAndMatch(Target::Object(old)),
                        None => PreviousValue::MustNotExist,
                    },
                    new: Target::Object(id),
                },
                name: edited.clone(),
                deref: through_head,
            };
            let prepared = self.inner.refs.transaction().prepare(
                [edit],
                facts
                    .lock_timeout("core.filesreflocktimeout", 100)
                    .map_err(Error::message)?,
                facts
                    .lock_timeout("core.packedrefstimeout", 1000)
                    .map_err(Error::message)?,
            );
            match prepared {
                Ok(transaction) => {
                    // Under the locks the ref does not change: another value
                    // than `against` is one the library did not see.
                    let checked = match differs(against) {
                        Ok(None) => in_the_way(),
                        Ok(Some(_)) if any => {
                            // Drops the locks and nothing else.
                            drop(transaction);
                            continue;
                        }
                        Ok(Some(refusal)) => Err(refusal),
                        Err(error) => Err(error),
                    };
                    match checked {
                        Ok(()) => break transaction,
                        Err(error) => {
                            drop(transaction);
                            return Err(error);
                        }
                    }
                }
                Err(error) => {
                    // What the library found under the locks is said in
                    // `git`'s words where a look anew finds it too.
                    if let Some(refusal) = differs(against)? {
                        match any {
                            true => continue,
                            false => return Err(refusal),
                        }
                    }
                    in_the_way()?;
                    // Another value is a conflict to the library; no ref,
                    // where it expected one, a ref not found.
                    let conflict = error.downcast_any_ref::<ReferenceOutOfDate>().is_some()
                        || error.downcast_any_ref::<MustNotExist>().is_some()
                        || (against.is_some() && error.is_not_found());
                    if !(conflict && again) {
                        return Err(unlockable(with_causes(&error)));
                    }
                }
            }
        };

        let (signer, address, time) = self.reflog_signer();
        let signature = gix::actor::SignatureRef {
            name: signer.as_slice().into(),
            email: address.as_slice().into(),
            time: &time,
        };
        match transaction.commit(signature) {
            Ok(_) => Ok(()),
            // The ref file is renamed last. Whether it was is read, not
            // concluded from the error.
            Err(error) => match self.find_ref(name) {
                Ok(Some(found)) if found.target == Target::Object(id) => Ok(()),
                _ => Err(refused(error.to_string().replace('\n', " "))),
            },
        }
    }
}

/// The deepest tree these queries walk. `git` stops at 2048 by default
/// (`core.maxTreeDepth`); a walk here keeps a frame of the stack for each
/// level.
const TREE_DEPTH: usize = 128;

fn too_deep<T>() -> Result<T> {
    unsupported(format!(
        "a tree nested deeper than {TREE_DEPTH} directories"
    ))
}

type EntryKind = gix::objs::tree::EntryKind;

struct Entry {
    kind: EntryKind,
    name: Vec<u8>,
    id: gix::ObjectId,
}

/// The mode and the kind `git ls-tree` prints, which are the canonical
/// ones whatever mode is stored.
fn entry_text(kind: EntryKind) -> (&'static str, &'static str) {
    match kind {
        EntryKind::Tree => ("040000", "tree"),
        EntryKind::Blob => ("100644", "blob"),
        EntryKind::BlobExecutable => ("100755", "blob"),
        EntryKind::Link => ("120000", "blob"),
        EntryKind::Commit => ("160000", "commit"),
    }
}

/// A literal path without the slashes at its end, and whether it had any:
/// then it selects a directory or a submodule only.
fn literal_path(path: &str) -> (&str, bool) {
    let core = path.trim_end_matches('/');
    (core, core.len() < path.len())
}

/// Whether a path names an entry as it stands: no component is empty, `.`
/// or `..`. No tree has an entry at another path.
fn clean_path(path: &str) -> bool {
    let odd = |component: &str| matches!(component, "" | "." | "..");
    !path.contains('\0') && !path.split('/').any(odd)
}

/// The entries of a tree in the order they are stored.
fn parse_tree(data: &[u8], hash: gix::hash::Kind) -> Result<Vec<Entry>> {
    let mut entries: Vec<Entry> = Vec::new();
    for entry in gix::objs::TreeRefIter::from_bytes(data, hash) {
        let entry =
            entry.map_err(|error| Error::message(format!("malformed Git tree: {error}")))?;
        if entry.filename.is_empty() {
            return failed("malformed Git tree: an entry without a name");
        }
        entries.push(Entry {
            kind: entry.mode.kind(),
            name: entry.filename.to_vec(),
            id: entry.oid.to_owned(),
        });
    }
    Ok(entries)
}

/// The tree, the parents and the committer time of a commit. A commit
/// whose committer line holds no time counts as of time zero, as for
/// `git`.
fn commit_head(data: &[u8], id: &gix::oid) -> Result<(gix::ObjectId, Vec<gix::ObjectId>, i64)> {
    use gix::objs::commit::ref_iter::Token;

    let mut tree = None;
    let mut parents = Vec::new();
    let mut seconds = 0;
    for token in gix::objs::CommitRefIter::from_bytes(data, id.kind()) {
        match token {
            Ok(Token::Tree { id }) => tree = Some(id),
            Ok(Token::Parent { id }) => parents.push(id),
            Ok(Token::Committer { signature }) => {
                seconds = signature.seconds();
                break;
            }
            Ok(Token::Author { .. }) => {}
            // Past the parents nothing but the time is read.
            Ok(_) | Err(_) => break,
        }
    }
    match tree {
        Some(tree) => Ok((tree, parents, seconds)),
        None => failed(format!("malformed Git commit {id}")),
    }
}

/// One call's view of the trees it looks paths up in, each read once.
struct Lookup<'repo> {
    repo: &'repo Repo,
    trees: HashMap<gix::ObjectId, HashMap<Vec<u8>, (EntryKind, gix::ObjectId)>>,
}

impl Lookup<'_> {
    /// The entry at exactly this path; `None` when the tree has none, also
    /// for a path below a file or below a submodule.
    fn entry(
        &mut self,
        root: gix::ObjectId,
        path: &str,
    ) -> Result<Option<(EntryKind, gix::ObjectId)>> {
        if !clean_path(path) {
            return Ok(None);
        }
        let mut tree = root;
        let mut components = path.split('/').peekable();
        while let Some(component) = components.next() {
            if !self.trees.contains_key(&tree) {
                let entries = self.repo.tree(tree)?;
                let named = entries
                    .into_iter()
                    .map(|entry| (entry.name, (entry.kind, entry.id)))
                    .collect();
                self.trees.insert(tree, named);
            }
            match self.trees[&tree].get(component.as_bytes()) {
                None => return Ok(None),
                Some(found) if components.peek().is_none() => return Ok(Some(*found)),
                Some((EntryKind::Tree, below)) => tree = *below,
                Some(_) => return Ok(None),
            }
        }
        Ok(None)
    }
}

struct Listing<'a> {
    repo: &'a Repo,
    under: &'a [String],
    with_trees: bool,
    with_sizes: bool,
    records: Vec<super::TreeRecord>,
}

impl Listing<'_> {
    fn walk(&mut self, tree: gix::ObjectId, path: &mut Vec<u8>, depth: usize) -> Result<()> {
        if depth > TREE_DEPTH {
            return too_deep();
        }
        for entry in self.repo.tree(tree)? {
            let start = path.len();
            path.extend_from_slice(&entry.name);
            let below = |longer: &[u8], shorter: &[u8]| {
                longer.len() > shorter.len()
                    && longer.starts_with(shorter)
                    && longer[shorter.len()] == b'/'
            };
            let prefixes = || self.under.iter().map(String::as_bytes);
            let selected = self.under.is_empty()
                || prefixes().any(|prefix| path == prefix || below(path, prefix));
            let is_tree = entry.kind == EntryKind::Tree;
            // A tree on the way to a prefix is entered, and listed as one.
            let entered = is_tree && (selected || prefixes().any(|prefix| below(prefix, path)));
            if entered && self.with_trees || selected && !is_tree {
                let (mode, kind) = entry_text(entry.kind);
                // The size of a blob is in its header; the blob is not
                // read.
                let size = match self.with_sizes && kind == "blob" {
                    true => self.repo.blob_size(entry.id)?,
                    false => None,
                };
                self.records.push(super::TreeRecord {
                    path: path.clone(),
                    mode: mode.to_owned(),
                    kind: kind.to_owned(),
                    oid: entry.id.to_hex().to_string(),
                    size,
                });
            }
            if entered {
                path.push(b'/');
                self.walk(entry.id, path, depth + 1)?;
            }
            path.truncate(start);
        }
        Ok(())
    }
}

/// Where the peeling of an object ends.
enum Peeled {
    Object(gix::ObjectId, gix::objs::Kind),
    /// A tree was asked for and the object is, or names, a blob.
    NoTree,
    /// This object is not stored.
    Missing(gix::ObjectId),
}

impl Repo {
    /// The kind and the body of an object; `None` for one that is not
    /// stored.
    fn try_read(&self, id: gix::ObjectId) -> Result<Option<(gix::objs::Kind, Vec<u8>)>> {
        if self.too_deep.contains(&id) {
            return replaced::too_deep(&id);
        }
        if let Ok(Some(object)) = self.inner.try_find_object(id) {
            return Ok(Some((object.kind, object.detach().data)));
        }
        let (again, too_deep) = self.reopened()?;
        if too_deep.contains(&id) {
            return replaced::too_deep(&id);
        }
        let found = again
            .try_find_object(id)
            .map_err(|error| Error::message(format!("cannot read Git object {id}: {error}")))?;
        Ok(found.map(|object| (object.kind, object.detach().data)))
    }

    /// The repository opened once more, as it was opened first, at the
    /// first object that was not found. A `git repack` or `git gc` that
    /// ran since the packs were listed has replaced them, and an object
    /// the old packs held is then found by a handle that lists them anew.
    /// One query opens it once; its store looks for new packs itself. Its
    /// replace refs are read anew with it, and so are the objects they
    /// take past what `git` follows.
    fn reopened(&self) -> Result<(&gix::Repository, &HashSet<gix::ObjectId>)> {
        if let Some((again, too_deep)) = self.reopened.get() {
            return Ok((again, too_deep));
        }
        let mut again = gix::open_opts(self.inner.git_dir(), opening(&self.handed)).lib()?;
        let purpose = match self.inner.objects.ignore_replacements {
            true => Purpose::Unreplaced,
            false => Purpose::Replaced,
        };
        let too_deep = read_as(&mut again, purpose)?;
        again.refs.namespace = None;
        let (again, too_deep) = self.reopened.get_or_init(|| (again, too_deep));
        Ok((again, too_deep))
    }

    /// The header of an object; `None` for one that is not stored.
    fn header(&self, id: gix::ObjectId) -> Result<Option<gix::odb::find::Header>> {
        if self.too_deep.contains(&id) {
            return replaced::too_deep(&id);
        }
        if let Ok(Some(header)) = self.inner.try_find_header(id) {
            return Ok(Some(header));
        }
        let (again, too_deep) = self.reopened()?;
        if too_deep.contains(&id) {
            return replaced::too_deep(&id);
        }
        again.try_find_header(id).lib()
    }

    /// Whether the object is stored, as `git` looks for one before it
    /// writes it, under the files of a tree it lists, and under the entries
    /// of an index it writes trees of: without its replace refs, the empty
    /// tree being built in.
    fn stored(&self, id: gix::ObjectId) -> Result<bool> {
        Ok(self.inner.has_object(id) || self.reopened()?.0.has_object(id))
    }

    /// The kind and the body of an object that has to be stored.
    fn read(&self, id: gix::ObjectId) -> Result<(gix::objs::Kind, Vec<u8>)> {
        match self.try_read(id)? {
            Some(object) => Ok(object),
            None => self.missing(id),
        }
    }

    /// The object a revision names, by the rules of `git rev-parse`;
    /// `None` for one that names nothing. A full id is taken as it is,
    /// whether or not the object is stored.
    fn resolve(&self, revision: &str) -> Result<Option<gix::ObjectId>> {
        if matches!(revision.len(), 40 | 64) && revision.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Ok(self.id(revision));
        }
        if revision == "HEAD" || revision.starts_with("refs/") {
            let exact = self.ref_id(revision)?;
            if let Some(id) = exact.as_deref().and_then(|hex| self.id(hex)) {
                return Ok(Some(id));
            }
        }
        let parsed = self.inner.rev_parse_single(revision.as_bytes());
        Ok(parsed.ok().map(gix::Id::detach))
    }

    /// The object a revision names, which has to name one.
    fn commitish(&self, revision: &str) -> Result<gix::ObjectId> {
        match self.resolve(revision)? {
            Some(id) => Ok(id),
            None => failed(format!("unknown Git revision {revision:?}")),
        }
    }

    /// Follows tags to the object they finally name, and with `to_tree` a
    /// commit to its tree.
    fn peeled(&self, mut id: gix::ObjectId, to_tree: bool) -> Result<Peeled> {
        use gix::objs::Kind;
        let hash = self.inner.object_hash();
        // A tag that names itself through others never ends.
        for _ in 0..64 {
            let Some((kind, data)) = self.try_read(id)? else {
                return Ok(Peeled::Missing(id));
            };
            id = match kind {
                Kind::Tag => gix::objs::TagRefIter::from_bytes(&data, hash)
                    .target_id()
                    .map_err(|error| Error::message(format!("malformed Git tag {id}: {error}")))?,
                Kind::Commit if to_tree => commit_head(&data, &id)?.0,
                Kind::Blob if to_tree => return Ok(Peeled::NoTree),
                Kind::Commit | Kind::Blob | Kind::Tree => return Ok(Peeled::Object(id, kind)),
            };
        }
        failed(format!("the Git tag {id} is nested too deeply"))
    }

    fn tree(&self, id: gix::ObjectId) -> Result<Vec<Entry>> {
        let (kind, data) = self.read(id)?;
        if kind != gix::objs::Kind::Tree {
            return failed(format!(
                "Git object {id} is a {}, not a tree",
                kind_name(kind)
            ));
        }
        parse_tree(&data, self.inner.object_hash())
    }

    fn root_tree(&self, revision: &str) -> Result<gix::ObjectId> {
        match self.peeled(self.commitish(revision)?, true)? {
            Peeled::Object(tree, _) => Ok(tree),
            Peeled::NoTree => failed(format!("Git revision {revision:?} does not name a tree")),
            Peeled::Missing(id) => self.missing(id),
        }
    }

    fn lookup(&self) -> Lookup<'_> {
        Lookup {
            repo: self,
            trees: HashMap::new(),
        }
    }

    /// The entries at exactly the given paths; a path the tree does not
    /// have is left out.
    pub(super) fn tree_entries(
        &self,
        revision: &str,
        paths: &[String],
    ) -> Result<BTreeMap<String, super::TreeEntry>> {
        let root = self.root_tree(revision)?;
        let mut lookup = self.lookup();
        let mut found = BTreeMap::new();
        for path in paths {
            if let Some((kind, id)) = lookup.entry(root, path)? {
                let (mode, kind) = entry_text(kind);
                let entry = super::TreeEntry {
                    mode: mode.to_owned(),
                    kind: kind.to_owned(),
                    oid: id.to_hex().to_string(),
                };
                found.insert(path.clone(), entry);
            }
        }
        Ok(found)
    }

    /// The id at each path, or `None` where the tree has no entry there or
    /// one the filters leave out.
    pub(super) fn file_ids(
        &self,
        revision: &str,
        paths: &[String],
        regular_only: bool,
        blobs_only: bool,
    ) -> Result<BTreeMap<String, Option<String>>> {
        let root = self.root_tree(revision)?;
        let mut lookup = self.lookup();
        let mut found = BTreeMap::new();
        for path in paths {
            let entry = lookup.entry(root, path)?;
            let id = entry.and_then(|(kind, id)| {
                let (mode, kind) = entry_text(kind);
                let kept = (!blobs_only || kind == "blob")
                    && (!regular_only || matches!(mode, "100644" | "100755"));
                kept.then(|| id.to_hex().to_string())
            });
            found.insert(path.clone(), id);
        }
        Ok(found)
    }

    /// Whether the two revisions differ at or below one of the paths: a
    /// path differs when the entries the two trees have there do.
    pub(super) fn differs_within(&self, old: &str, new: &str, paths: &[&str]) -> Result<bool> {
        let (old, new) = (self.root_tree(old)?, self.root_tree(new)?);
        if old == new {
            return Ok(false);
        }
        let mut lookup = self.lookup();
        for path in paths {
            let path = path.trim_end_matches('/');
            if path.is_empty() || path == "." {
                return Ok(true);
            }
            if lookup.entry(old, path)? != lookup.entry(new, path)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Every entry of the tree, or those at and below the prefixes, in the
    /// order of the stored trees. A prefix is read as a path: a trailing
    /// slash and `.` components say nothing, and an empty one is the whole
    /// tree.
    pub(super) fn list_tree(
        &self,
        revision: &str,
        under: &[String],
        with_trees: bool,
        with_sizes: bool,
    ) -> Result<Vec<super::TreeRecord>> {
        let mut prefixes = Vec::new();
        let mut whole = under.is_empty();
        for prefix in under {
            let named = |part: &&str| !part.is_empty() && *part != ".";
            let parts: Vec<&str> = prefix.split('/').filter(named).collect();
            if parts.contains(&"..") {
                return failed(format!("the path {prefix:?} leaves the Git tree"));
            }
            match parts.is_empty() {
                true => whole = true,
                false => prefixes.push(parts.join("/")),
            }
        }
        if whole {
            prefixes.clear();
        }
        let root = self.root_tree(revision)?;
        let mut listing = Listing {
            repo: self,
            under: &prefixes,
            with_trees,
            with_sizes,
            records: Vec::new(),
        };
        listing.walk(root, &mut Vec::new(), 0)?;
        Ok(listing.records)
    }

    /// What each revision finally names, as an id and a kind. `None` for
    /// a revision that names nothing, for one whose object is not stored,
    /// and with `to_tree` for one that ends in a blob.
    pub(super) fn peel(
        &self,
        revisions: &[String],
        to_tree: bool,
    ) -> Result<Vec<Option<(String, String)>>> {
        let mut peeled = Vec::new();
        for revision in revisions {
            let end = match self.resolve(revision)? {
                Some(id) => self.peeled(id, to_tree)?,
                None => Peeled::NoTree,
            };
            peeled.push(match end {
                Peeled::Object(id, kind) => {
                    Some((id.to_hex().to_string(), kind_name(kind).to_owned()))
                }
                Peeled::Missing(id) if self.facts().has_promisor() => return self.missing(id),
                Peeled::NoTree | Peeled::Missing(_) => None,
            });
        }
        Ok(peeled)
    }
}

type Changed<'a> = super::Changed<'a>;

/// The comparisons of one call, each tree parsed once. It walks two trees
/// as `git diff-tree -r` does: in the order of their entries, into every
/// directory that differs or that only one side has and that may hold a
/// kept path, and never into a submodule or a blob.
struct Comparison<'a> {
    repo: &'a Repo,
    keep: Keep,
    trees: HashMap<gix::ObjectId, Rc<Vec<Entry>>>,
    /// The entries of the trees kept, which are let go of all at once past
    /// [`KEPT_ENTRIES`].
    kept_entries: usize,
    zero: String,
    records: Vec<super::TreeChange>,
    /// The path of each record as stored, which the record gives lossily.
    paths: Vec<Vec<u8>>,
    /// Stops at the first record, as `git` stops when it only asks whether
    /// two trees differ.
    quick: bool,
}

/// The entries of trees a [`Comparison`] keeps at most: a walk of a long
/// history compares each commit with the one before, so the trees of a
/// few commits are what it reads again.
const KEPT_ENTRIES: usize = 1 << 18;

/// What a [`Comparison`] keeps: [`Changed`] with its texts as `git` reads
/// them from its command line, composed under `core.precomposeUnicode`.
#[derive(Debug)]
enum Keep {
    All,
    Ending(Vec<String>),
    Named(String),
    Literal(String),
}

impl<'a> Comparison<'a> {
    /// `keep` is matched as text. A word with a character that `git`
    /// reads as a pattern or as pathspec magic is refused: what it would
    /// select is not what the text says.
    fn new(repo: &'a Repo, keep: Changed<'_>) -> Result<Self> {
        let word = |text: &str| {
            !text.is_empty() && !text.starts_with(':') && !text.contains(['*', '?', '[', '\\', '/'])
        };
        let one = |text: &str| -> Result<String> {
            Ok(repo.arguments(&[text])?.pop().expect("one argument"))
        };
        let keep = match keep {
            Changed::All => Keep::All,
            Changed::Ending(suffixes) => Keep::Ending(repo.arguments(suffixes)?),
            Changed::Named(name) => Keep::Named(one(name)?),
            Changed::Literal(path) => Keep::Literal(one(path)?),
        };
        let plain = match &keep {
            Keep::All => true,
            Keep::Ending(suffixes) => suffixes.iter().all(|suffix| word(suffix)),
            // `git` reads a dot or two of them as a directory.
            Keep::Named(name) => word(name) && !matches!(name.as_str(), "." | ".."),
            // `git` makes a path of a pathspec before it reads it literally;
            // a slash at its end is kept.
            Keep::Literal(path) => {
                let (core, _) = literal_path(path);
                !core.is_empty() && clean_path(core)
            }
        };
        if !plain {
            return failed(format!("unsupported selection of changed paths: {keep:?}"));
        }
        Ok(Self {
            repo,
            keep,
            trees: HashMap::new(),
            kept_entries: 0,
            zero: "0".repeat(repo.hex_length()),
            records: Vec::new(),
            paths: Vec::new(),
            quick: false,
        })
    }

    /// Whether a directory, given with its slash, may hold a path `keep`
    /// selects: `git` reads no other.
    fn descends(&self, directory: &[u8]) -> bool {
        match &self.keep {
            Keep::Literal(path) => {
                let path = [literal_path(path).0.as_bytes(), b"/"].concat();
                path.starts_with(directory) || directory.starts_with(&path)
            }
            Keep::All | Keep::Ending(_) | Keep::Named(_) => true,
        }
    }

    /// The records and their paths as stored, taken.
    fn taken(&mut self) -> (Vec<super::TreeChange>, Vec<Vec<u8>>) {
        (
            std::mem::take(&mut self.records),
            std::mem::take(&mut self.paths),
        )
    }

    /// Whether `git` selects the path of a file of the kind given with the
    /// pathspecs that `keep` stands for. A directory whose own name is the
    /// pattern is matched as a prefix, with all that is below it.
    fn keeps(&self, path: &[u8], kind: EntryKind) -> bool {
        let below = |path: &[u8], stars: &[u8], name: &[u8]| {
            path.strip_prefix(stars)
                .and_then(|rest| rest.strip_prefix(name))
                .is_some_and(|rest| rest.starts_with(b"/"))
        };
        match &self.keep {
            Keep::All => true,
            Keep::Ending(suffixes) => {
                suffixes.is_empty()
                    || suffixes.iter().any(|suffix| {
                        path.ends_with(suffix.as_bytes()) || below(path, b"*", suffix.as_bytes())
                    })
            }
            Keep::Named(name) => {
                let name = name.as_bytes();
                path == name
                    || path
                        .strip_suffix(name)
                        .is_some_and(|before| before.ends_with(b"/"))
                    || below(path, b"**/", name)
            }
            // A path with a slash at its end selects no file of its own
            // path but a submodule.
            Keep::Literal(kept) => {
                let (core, directory) = literal_path(kept);
                match path.strip_prefix(core.as_bytes()) {
                    Some([]) => !directory || kind == EntryKind::Commit,
                    Some(rest) => rest.starts_with(b"/"),
                    None => false,
                }
            }
        }
    }

    fn entries(&mut self, tree: Option<gix::ObjectId>) -> Result<Rc<Vec<Entry>>> {
        let Some(tree) = tree else {
            return Ok(Rc::default());
        };
        if let Some(entries) = self.trees.get(&tree) {
            return Ok(Rc::clone(entries));
        }
        let entries = Rc::new(self.repo.tree(tree)?);
        if self.kept_entries + entries.len() > KEPT_ENTRIES {
            self.trees.clear();
            self.kept_entries = 0;
        }
        self.kept_entries += entries.len();
        self.trees.insert(tree, Rc::clone(&entries));
        Ok(entries)
    }

    fn record(&mut self, old: Option<&Entry>, new: Option<&Entry>, status: char, path: &[u8]) {
        let side = |entry: Option<&Entry>| match entry {
            Some(entry) => (entry_text(entry.kind).0, entry.id.to_hex().to_string()),
            None => ("000000", self.zero.clone()),
        };
        let ((old_mode, old_oid), (new_mode, new_oid)) = (side(old), side(new));
        self.paths.push(path.to_vec());
        self.records.push(super::TreeChange {
            old_mode: old_mode.to_owned(),
            new_mode: new_mode.to_owned(),
            old_oid,
            new_oid,
            status,
            path: String::from_utf8_lossy(path).into_owned(),
        });
    }

    /// An entry only one side has.
    fn one_sided(
        &mut self,
        entry: &Entry,
        added: bool,
        path: &mut Vec<u8>,
        depth: usize,
    ) -> Result<()> {
        let start = path.len();
        path.extend_from_slice(&entry.name);
        if entry.kind == EntryKind::Tree {
            path.push(b'/');
            let (old, new) = match added {
                true => (None, Some(entry.id)),
                false => (Some(entry.id), None),
            };
            if self.descends(path) {
                self.compare(old, new, path, depth + 1)?;
            }
        } else if self.keeps(path, entry.kind) {
            match added {
                true => self.record(None, Some(entry), 'A', path),
                false => self.record(Some(entry), None, 'D', path),
            }
        }
        path.truncate(start);
        Ok(())
    }

    fn compare(
        &mut self,
        old: Option<gix::ObjectId>,
        new: Option<gix::ObjectId>,
        path: &mut Vec<u8>,
        depth: usize,
    ) -> Result<()> {
        if depth > TREE_DEPTH {
            return too_deep();
        }
        let (before, after) = (self.entries(old)?, self.entries(new)?);
        let (mut left, mut right) = (before.iter().peekable(), after.iter().peekable());
        loop {
            if self.quick && !self.records.is_empty() {
                return Ok(());
            }
            let order = match (left.peek(), right.peek()) {
                (None, None) => return Ok(()),
                (Some(_), None) => std::cmp::Ordering::Less,
                (None, Some(_)) => std::cmp::Ordering::Greater,
                // A file and a directory of one name are two entries, the
                // file first.
                (Some(one), Some(other)) => gix::objs::tree::name_order(
                    &one.name,
                    one.kind == EntryKind::Tree,
                    &other.name,
                    other.kind == EntryKind::Tree,
                ),
            };
            let one = left.next_if(|_| order.is_le());
            let other = right.next_if(|_| order.is_ge());
            match (one, other) {
                (Some(one), None) => self.one_sided(one, false, path, depth)?,
                (None, Some(other)) => self.one_sided(other, true, path, depth)?,
                (Some(one), Some(other)) if one.kind == other.kind && one.id == other.id => {}
                (Some(one), Some(other)) => {
                    let start = path.len();
                    path.extend_from_slice(&one.name);
                    if one.kind == EntryKind::Tree {
                        path.push(b'/');
                        if self.descends(path) {
                            self.compare(Some(one.id), Some(other.id), path, depth + 1)?;
                        }
                    } else {
                        // `git` selects the entries of each side alone.
                        match (self.keeps(path, one.kind), self.keeps(path, other.kind)) {
                            (true, true) => {
                                let (from, to) = (entry_text(one.kind).0, entry_text(other.kind).0);
                                let status = if from[..3] == to[..3] { 'M' } else { 'T' };
                                self.record(Some(one), Some(other), status, path);
                            }
                            (true, false) => self.record(Some(one), None, 'D', path),
                            (false, true) => self.record(None, Some(other), 'A', path),
                            (false, false) => {}
                        }
                    }
                    path.truncate(start);
                }
                (None, None) => return Ok(()),
            }
        }
    }
}

impl Repo {
    fn compared(&self, old: &str, new: &str, keep: Changed<'_>) -> Result<Vec<super::TreeChange>> {
        let mut comparison = Comparison::new(self, keep)?;
        let (old, new) = (self.root_tree(old)?, self.root_tree(new)?);
        comparison.compare(Some(old), Some(new), &mut Vec::new(), 0)?;
        Ok(comparison.records)
    }

    /// The records of `git diff-tree -r --no-renames <old> <new>` for the
    /// kept paths, in its order.
    pub(super) fn tree_changes(
        &self,
        old: &str,
        new: &str,
        keep: Changed<'_>,
    ) -> Result<Vec<super::TreeChange>> {
        self.compared(old, new, keep)
    }

    /// What `git diff --name-only <old> <new>` prints: the path of each
    /// change a line, in Git's order once renames (and with
    /// `diff.renames=copies` copies) are detected, quoted as `core.quotePath`
    /// says. A rename is listed by its new path alone.
    pub(super) fn changed_path_lines(&self, old: &str, new: &str) -> Result<Vec<u8>> {
        use renames::{Pair, Spec};
        if self.facts().bytes("diff.orderFile").is_some() {
            return unsupported("diff.orderFile, which orders what `git diff` lists");
        }
        let (old, new) = (self.root_tree(old)?, self.root_tree(new)?);
        let mut comparison = Comparison::new(self, Changed::All)?;
        comparison.compare(Some(old), Some(new), &mut Vec::new(), 0)?;
        let (records, paths) = comparison.taken();
        let side = |mode: &str, id: &str, path: &[u8]| -> Result<Option<Spec>> {
            if mode == "000000" {
                return Ok(None);
            }
            let mode = u32::from_str_radix(mode, 8)
                .map_err(|error| Error::message(format!("odd mode {mode}: {error}")))?;
            let id = gix::ObjectId::from_hex(id.as_bytes())
                .map_err(|error| Error::message(format!("odd id {id}: {error}")))?;
            Ok(Some(Spec {
                path: path.to_vec(),
                mode,
                id,
            }))
        };
        let mut pairs = Vec::new();
        for (record, path) in records.iter().zip(paths) {
            pairs.push(Pair {
                one: side(&record.old_mode, &record.old_oid, &path)?,
                two: side(&record.new_mode, &record.new_oid, &path)?,
                path,
                unmerged: false,
            });
        }
        let gitlink = |side: &Option<Spec>| {
            side.as_ref()
                .is_some_and(|side| side.mode == index_writes::MODE_GITLINK)
        };
        let submodule = pairs
            .iter()
            .any(|pair| gitlink(&pair.one) || gitlink(&pair.two));
        if submodule {
            self.refuse_submodule_settings(&self.index_path())?;
        }
        let pairs = match self.rename_settings(false)? {
            Some(settings) => {
                // `git` reads no index here, and so the attributes of the
                // work tree alone, unless a change of a submodule made it
                // read the index for the settings of submodules.
                let mut blobs = match submodule {
                    true => staged::Blobs::new(self, self.index_path()),
                    false => staged::Blobs::of_trees(self),
                };
                renames::detected(pairs, &settings, &mut blobs)?
            }
            None => pairs,
        };
        let fully = status::last_boolean(self, "core.quotePath", true)?;
        let mut lines = Vec::new();
        for pair in pairs {
            lines.extend(status::quoted_path(&pair.path, fully, false));
            lines.push(b'\n');
        }
        Ok(lines)
    }

    /// The paths of `git diff --name-only --no-renames <old> <new> --`,
    /// sorted.
    pub(super) fn changed_paths(&self, old: &str, new: &str) -> Result<Vec<String>> {
        let records = self.compared(old, new, Changed::All)?;
        let mut paths: Vec<String> = records.into_iter().map(|record| record.path).collect();
        paths.sort();
        Ok(paths)
    }
}

type Start<'a> = super::Start<'a>;

/// One listing as `git rev-list --objects` makes it of trees: the objects
/// it has met, by whether a directory named them. `git` gives up when one
/// id is named as a directory and as a file.
struct ObjectListing<'a> {
    repo: &'a Repo,
    met: HashMap<gix::ObjectId, bool>,
    objects: Vec<super::ListedObject>,
    files: Vec<gix::ObjectId>,
}

impl ObjectListing<'_> {
    /// Whether the object is met for the first time.
    fn meet(&mut self, id: gix::ObjectId, tree: bool) -> Result<bool> {
        match self.met.insert(id, tree) {
            None => Ok(true),
            Some(before) if before == tree => Ok(false),
            Some(_) => failed(format!(
                "Git object {id} is named as a directory and as a file"
            )),
        }
    }

    fn tree(&mut self, id: gix::ObjectId) -> Result<Vec<Entry>> {
        self.repo.tree(id)
    }

    /// Takes a tree and all that is below it for known.
    fn exclude(&mut self, tree: gix::ObjectId, depth: usize) -> Result<()> {
        if depth > TREE_DEPTH {
            return too_deep();
        }
        if !self.meet(tree, true)? {
            return Ok(());
        }
        for entry in self.tree(tree)? {
            match entry.kind {
                EntryKind::Tree => self.exclude(entry.id, depth + 1)?,
                // A submodule's commit is no object of this repository.
                EntryKind::Commit => {}
                _ => {
                    self.meet(entry.id, false)?;
                }
            }
        }
        Ok(())
    }

    fn show(&mut self, id: gix::ObjectId, path: &[u8]) {
        // `git` ends the name where the path has a line feed.
        let end = path.iter().position(|byte| *byte == b'\n');
        let name = &path[..end.unwrap_or(path.len())];
        self.objects.push(super::ListedObject {
            oid: id.to_hex().to_string(),
            name: Some(String::from_utf8_lossy(name).into_owned()),
        });
    }

    /// Lists a tree and what is below it in the stored order, each object
    /// where it is met first and under the path it has there.
    fn list(&mut self, tree: gix::ObjectId, path: &mut Vec<u8>, depth: usize) -> Result<()> {
        if depth > TREE_DEPTH {
            return too_deep();
        }
        if !self.meet(tree, true)? {
            return Ok(());
        }
        let entries = self.tree(tree)?;
        self.show(tree, path);
        let start = path.len();
        if start > 0 {
            path.push(b'/');
        }
        let below = path.len();
        for entry in entries {
            path.extend_from_slice(&entry.name);
            match entry.kind {
                EntryKind::Tree => self.list(entry.id, path, depth + 1)?,
                EntryKind::Commit => {}
                _ => {
                    if self.meet(entry.id, false)? {
                        self.files.push(entry.id);
                        self.show(entry.id, path);
                    }
                }
            }
            path.truncate(below);
        }
        path.truncate(start);
        Ok(())
    }
}

impl Repo {
    /// The tree of a commit that is given by its own id.
    fn tree_of(&self, commit: gix::ObjectId) -> Result<gix::ObjectId> {
        let (kind, data) = self.read(commit)?;
        if kind != gix::objs::Kind::Commit {
            return not_a_commit(commit, kind);
        }
        Ok(commit_head(&data, &commit)?.0)
    }

    /// The object each argument names.
    fn starts<'a>(
        &self,
        starts: impl Iterator<Item = &'a Start<'a>>,
    ) -> Result<Vec<(&'a Start<'a>, gix::ObjectId)>> {
        let mut found = Vec::new();
        for start in starts {
            let (Start::Commit(hex) | Start::Tree(hex) | Start::TreeOf(hex)) = *start;
            found.push((start, self.commitish(hex)?));
        }
        Ok(found)
    }

    /// The lines of `git rev-list --objects <wanted> --not <known>`: the
    /// commits of the range from the wanted commits down to the known
    /// ones, then the wanted trees and the trees of those commits with
    /// what is below them, less what `git` takes for known. That is what
    /// is below the known trees and below the trees of the commits at the
    /// edge of the range, not all that the known commits reach. Where no
    /// commit is wanted a known commit takes nothing away; `git` reads it
    /// all the same.
    pub(super) fn new_objects(
        &self,
        wanted: &[Start<'_>],
        known: &[Start<'_>],
    ) -> Result<Vec<super::ListedObject>> {
        if wanted.is_empty() {
            return Ok(Vec::new());
        }
        let walked = wanted.iter().any(|start| matches!(start, Start::Commit(_)));
        if walked {
            self.history_as_stored()?;
        }
        let mut trees = Vec::new();
        let mut commits = [Vec::new(), Vec::new()];
        for (side, starts) in [wanted, known].into_iter().enumerate() {
            for (start, id) in self.starts(starts.iter())? {
                match start {
                    Start::Tree(_) => trees.push((id, side)),
                    Start::TreeOf(_) => trees.push((self.tree_of(id)?, side)),
                    Start::Commit(_) if walked => commits[side].push(id),
                    Start::Commit(_) => {
                        self.tree_of(id)?;
                    }
                }
            }
        }
        let mut listing = ObjectListing {
            repo: self,
            met: HashMap::new(),
            objects: Vec::new(),
            files: Vec::new(),
        };
        for (tree, _) in trees.iter().filter(|(_, side)| *side == 1) {
            listing.exclude(*tree, 0)?;
        }
        let mut shown = Vec::new();
        if walked {
            let [wanted, known] = &commits;
            let mut range = Range::new(self, wanted, known)?;
            range.limit(|_, _| Ok(()))?;
            // `git` takes the trees at the edge of the range for known:
            // of a commit the walk took and excluded later, and of each
            // excluded parent of a commit it kept.
            for commit in &range.taken {
                if range.is_excluded(commit) {
                    listing.exclude(range.tree(commit)?, 0)?;
                    continue;
                }
                for parent in range.parents(commit) {
                    if range.is_excluded(parent) {
                        listing.exclude(range.tree(parent)?, 0)?;
                    }
                }
            }
            for commit in range.shown() {
                listing.objects.push(super::ListedObject {
                    oid: commit.to_hex().to_string(),
                    name: None,
                });
                shown.push(range.tree(&commit)?);
            }
        }
        let wanted = trees.iter().filter(|(_, side)| *side == 0);
        for tree in wanted.map(|(tree, _)| tree).chain(&shown) {
            listing.list(*tree, &mut Vec::new(), 0)?;
        }
        // `git` fails when a file it lists is not stored. It does not read
        // the file, nor look for it through its replace refs, and neither
        // is it here.
        for file in &listing.files {
            if !self.stored(*file)? {
                return self.missing(file);
            }
        }
        Ok(listing.objects)
    }

    /// The commits of `git rev-list <wanted> --not <excluded>`, in its
    /// order.
    #[cfg(test)]
    pub(super) fn range(&self, wanted: &[&str], excluded: &[&str]) -> Result<Vec<String>> {
        self.history_as_stored()?;
        let ids = |side: &[&str]| -> Result<Vec<gix::ObjectId>> {
            let starts: Vec<Start<'_>> = side.iter().map(|hex| Start::Commit(hex)).collect();
            let found = self.starts(starts.iter())?;
            Ok(found.into_iter().map(|(_, id)| id).collect())
        };
        let mut range = Range::new(self, &ids(wanted)?, &ids(excluded)?)?;
        range.limit(|_, _| Ok(()))?;
        let shown = range.shown();
        Ok(shown.iter().map(|id| id.to_hex().to_string()).collect())
    }
}

fn not_a_commit<T>(id: impl std::fmt::Display, kind: gix::objs::Kind) -> Result<T> {
    failed(format!(
        "Git object {id} is a {}, not a commit",
        kind_name(kind)
    ))
}

/// The body of a commit without its parents.
fn without_parents(data: &[u8]) -> Vec<u8> {
    let head = data
        .windows(2)
        .position(|pair| pair == b"\n\n")
        .map_or(data.len(), |end| end + 1);
    let mut cut = Vec::with_capacity(data.len());
    for line in data[..head].split_inclusive(|byte| *byte == b'\n') {
        if !line.starts_with(b"parent ") {
            cut.extend_from_slice(line);
        }
    }
    cut.extend_from_slice(&data[head..]);
    cut
}

/// The commits of a history as a walk gets them: as they are stored,
/// except that a commit at which a shallow history ends has no parents.
/// The walk of the library goes on without some commits it cannot get, so
/// the first error is kept and decides after the walk.
struct History<'repo> {
    repo: &'repo Repo,
    spoiled: std::cell::RefCell<Option<Error>>,
}

impl<'repo> History<'repo> {
    fn of(repo: &'repo Repo) -> Self {
        Self {
            repo,
            spoiled: std::cell::RefCell::new(None),
        }
    }

    fn commit(&self, id: &gix::oid) -> Result<Vec<u8>> {
        let (kind, data) = self.repo.read(id.to_owned())?;
        if kind != gix::objs::Kind::Commit {
            return not_a_commit(id, kind);
        }
        match self.repo.shallow()?.contains(id) {
            true => Ok(without_parents(&data)),
            false => Ok(data),
        }
    }
}

impl gix::objs::Find for History<'_> {
    fn try_find<'a>(
        &self,
        id: &gix::oid,
        buffer: &'a mut Vec<u8>,
    ) -> gix::Result<Option<gix::objs::Data<'a>>> {
        match self.commit(id) {
            Ok(data) => {
                *buffer = data;
                Ok(Some(gix::objs::Data {
                    kind: gix::objs::Kind::Commit,
                    object_hash: id.kind(),
                    data: buffer,
                }))
            }
            Err(error) => {
                let text = error.to_string();
                self.spoiled.borrow_mut().get_or_insert(error);
                Err(gix::Error::from_error(std::io::Error::other(text)))
            }
        }
    }
}

/// What a range walk knows of one commit, as `git` flags it.
#[derive(Default)]
struct Walked {
    /// The tree, the parents in their order and the committer time, once
    /// the commit is read.
    parsed: Option<(gix::ObjectId, Vec<gix::ObjectId>, i64)>,
    seen: bool,
    excluded: bool,
    added: bool,
    /// Named as excluded by the caller.
    bottom: bool,
}

/// The commits `git rev-list <wanted> --not <excluded>` walks, by the
/// steps of its `limit_list`. Where commit times are not in the order of
/// the history that is not the set of commits the wanted ones reach and
/// the excluded ones do not: `git` stops looking for excluded commits a
/// few commits after the last one it needed, and what it prints then is
/// what has to be printed here.
struct Range<'repo> {
    history: History<'repo>,
    commits: HashMap<gix::ObjectId, Walked>,
    /// By time, latest first; of equal times the one queued first.
    queue: Vec<gix::ObjectId>,
    /// The commits taken while they were not excluded, in that order.
    taken: Vec<gix::ObjectId>,
}

/// How many excluded commits in a row `git` looks at once nothing but
/// excluded commits is queued and none of them is later than the last
/// commit it took.
const SLOP: u32 = 5;

impl<'repo> Range<'repo> {
    fn new(
        repo: &'repo Repo,
        wanted: &[gix::ObjectId],
        excluded: &[gix::ObjectId],
    ) -> Result<Self> {
        let history = History::of(repo);
        let mut range = Self {
            history,
            commits: HashMap::new(),
            queue: Vec::new(),
            taken: Vec::new(),
        };
        // `git` flags the arguments while it reads its command line,
        // before it reads a commit.
        for commit in excluded {
            let walked = range.commits.entry(*commit).or_default();
            walked.excluded = true;
            walked.bottom = true;
        }
        for commit in wanted.iter().chain(excluded) {
            range.parse(commit)?;
            if range.is_excluded(commit) {
                range.exclude_parents(commit);
            }
            let walked = range.commits.entry(*commit).or_default();
            if !walked.seen {
                walked.seen = true;
                range.queue.push(*commit);
            }
        }
        let mut queue = std::mem::take(&mut range.queue);
        queue.sort_by_key(|commit| std::cmp::Reverse(range.time(commit)));
        range.queue = queue;
        Ok(range)
    }

    /// Reads a commit, once. Anything that is not a commit ends the walk.
    fn parse(&mut self, commit: &gix::oid) -> Result<()> {
        if self.commits.get(commit).is_some_and(|c| c.parsed.is_some()) {
            return Ok(());
        }
        let data = self.history.commit(commit)?;
        let parsed = commit_head(&data, commit)?;
        self.commits.entry(commit.to_owned()).or_default().parsed = Some(parsed);
        Ok(())
    }

    fn is_excluded(&self, commit: &gix::oid) -> bool {
        self.commits.get(commit).is_some_and(|c| c.excluded)
    }

    /// The parents of a commit that is read; none of one that is not, as
    /// `git` knows none then.
    fn parents(&self, commit: &gix::oid) -> &[gix::ObjectId] {
        match self.commits.get(commit).and_then(|c| c.parsed.as_ref()) {
            Some((_, parents, _)) => parents,
            None => &[],
        }
    }

    fn tree(&self, commit: &gix::oid) -> Result<gix::ObjectId> {
        match self.commits.get(commit).and_then(|c| c.parsed.as_ref()) {
            Some((tree, ..)) => Ok(*tree),
            None => failed(format!("the walk did not read the Git commit {commit}")),
        }
    }

    fn time(&self, commit: &gix::oid) -> i64 {
        let parsed = self.commits.get(commit).and_then(|c| c.parsed.as_ref());
        parsed.map_or(0, |(.., time)| *time)
    }

    /// Excludes what a commit is known to reach: its parents, and from
    /// each that was not excluded before, as far as commits are read.
    fn exclude_parents(&mut self, commit: &gix::oid) {
        let mut pending = self.parents(commit).to_vec();
        while let Some(parent) = pending.pop() {
            let walked = self.commits.entry(parent).or_default();
            if walked.excluded {
                continue;
            }
            walked.excluded = true;
            if let Some((_, parents, _)) = &walked.parsed {
                pending.extend_from_slice(parents);
            }
        }
    }

    /// Queues a commit that was not queued before, after every queued
    /// commit of its time or a later one.
    fn queue(&mut self, commit: gix::ObjectId) {
        let walked = self.commits.entry(commit).or_default();
        if walked.seen {
            return;
        }
        walked.seen = true;
        let time = self.time(&commit);
        let at = self
            .queue
            .partition_point(|queued| self.time(queued) >= time);
        self.queue.insert(at, commit);
    }

    /// Walks the range. `changed` is asked about each commit that is not
    /// excluded when the walk comes to it, before its parents are read.
    fn limit(
        &mut self,
        mut changed: impl FnMut(&mut Self, gix::ObjectId) -> Result<()>,
    ) -> Result<()> {
        let mut slop = SLOP;
        // Later than every time, as `git` starts.
        let mut last_taken = i64::MAX;
        while !self.queue.is_empty() {
            let commit = self.queue.remove(0);
            let walked = self.commits.entry(commit).or_default();
            if !walked.added {
                walked.added = true;
                let excluded = walked.excluded;
                if !excluded {
                    changed(self, commit)?;
                }
                for parent in self.parents(&commit).to_vec() {
                    if excluded {
                        self.commits.entry(parent).or_default().excluded = true;
                    }
                    self.parse(&parent)?;
                    if excluded {
                        self.exclude_parents(&parent);
                    }
                    self.queue(parent);
                }
            }
            if !self.is_excluded(&commit) {
                last_taken = self.time(&commit);
                self.taken.push(commit);
                continue;
            }
            self.exclude_parents(&commit);
            let Some(first) = self.queue.first() else {
                break;
            };
            if last_taken <= self.time(first) || !self.queue.iter().all(|c| self.is_excluded(c)) {
                slop = SLOP;
                continue;
            }
            slop -= 1;
            if slop == 0 {
                break;
            }
        }
        Ok(())
    }

    /// The commits `git` prints: those taken that no later step excluded.
    fn shown(&self) -> Vec<gix::ObjectId> {
        let kept = self.taken.iter().filter(|c| !self.is_excluded(c));
        kept.copied().collect()
    }
}

/// Whether `git log` leaves a commit out as one that changed nothing: by
/// its relevant parents when it has any, else by the others. `relevant` and
/// `same` hold one answer for each parent.
fn unchanged(relevant: &[bool], same: &[bool]) -> bool {
    let judged = relevant.contains(&true);
    let mut parents = relevant.iter().zip(same);
    parents.all(|(relevant, same)| *relevant != judged || *same)
}

impl Range<'_> {
    /// Whether `git` counts a parent when it judges a commit: one it has
    /// not excluded, or the excluded commit the caller named.
    fn is_relevant(&self, commit: &gix::oid) -> bool {
        (self.commits.get(commit)).is_none_or(|walked| !walked.excluded || walked.bottom)
    }
}

impl Repo {
    /// The commits of `git log --reverse --full-history --raw <tip> --not
    /// <base> -- <kept paths>`, each with the records `git` prints below
    /// it: none for a merge. With paths to keep, `git` leaves out every
    /// commit that changed none of them, and judges that while it walks:
    /// by the parents it has not excluded at that moment, and once more for
    /// the merges when the walk is over.
    pub(super) fn history_changes(
        &self,
        tip: &str,
        base: &str,
        keep: Changed<'_>,
    ) -> Result<Vec<(String, Vec<super::TreeChange>)>> {
        let mut comparison = Comparison::new(self, keep)?;
        self.history_as_stored()?;
        if self.follows(keep)? {
            return unsupported(
                "log.follow, with which `git log` follows the renames of the one path it is \
                 given",
            );
        }
        // A commit without parents shows no records where this is false.
        let show_root = status::last_boolean(self, "log.showRoot", true)?;
        let (tip, base) = (self.commit(tip)?, self.commit(base)?);
        let mut compare = |old: Option<gix::ObjectId>, new: gix::ObjectId| {
            comparison.compare(old, Some(new), &mut Vec::new(), 0)?;
            Ok::<_, Error>(comparison.taken().0)
        };
        // Without paths `git` shows every commit of the range.
        let pruned = match keep {
            Changed::All => false,
            Changed::Ending(suffixes) => !suffixes.is_empty(),
            Changed::Named(_) | Changed::Literal(_) => true,
        };
        let mut same: HashSet<gix::ObjectId> = HashSet::new();
        let mut merges: HashMap<gix::ObjectId, Vec<bool>> = HashMap::new();
        let mut changes: HashMap<gix::ObjectId, Vec<super::TreeChange>> = HashMap::new();
        // What the walk decides is noted while it walks, and the trees are
        // compared when it is over.
        type Noted = (
            gix::ObjectId,
            gix::ObjectId,
            Vec<(Option<gix::ObjectId>, bool)>,
        );
        let mut noted: Vec<Noted> = Vec::new();
        let mut range = Range::new(self, &[tip], &[base])?;
        range.limit(|range, commit| {
            if !pruned {
                return Ok(());
            }
            let tree = range.tree(&commit)?;
            let mut sides = Vec::new();
            for parent in range.parents(&commit).to_vec() {
                let relevant = range.is_relevant(&parent);
                range.parse(&parent)?;
                sides.push((Some(range.tree(&parent)?), relevant));
            }
            if sides.is_empty() {
                sides.push((None, true));
            }
            noted.push((commit, tree, sides));
            Ok(())
        })?;
        for (commit, tree, sides) in noted {
            let relevant: Vec<bool> = sides.iter().map(|(_, relevant)| *relevant).collect();
            if let [(old, _)] = sides[..] {
                let records = compare(old, tree)?;
                if unchanged(&relevant, &[records.is_empty()]) {
                    same.insert(commit);
                }
                changes.insert(commit, records);
                continue;
            }
            let mut equal = Vec::new();
            for (old, _) in sides {
                equal.push(compare(old, tree)?.is_empty());
            }
            if unchanged(&relevant, &equal) {
                same.insert(commit);
            }
            merges.insert(commit, equal);
        }
        // A parent excluded since may have been the one that differed.
        for commit in &range.taken {
            if let Some(equal) = merges.get(commit)
                && !range.is_excluded(commit)
            {
                let parents = range.parents(commit).iter();
                let relevant: Vec<bool> = parents.map(|parent| range.is_relevant(parent)).collect();
                if unchanged(&relevant, equal) {
                    same.insert(*commit);
                }
            }
        }
        let mut groups = Vec::new();
        for commit in range.shown() {
            if same.contains(&commit) {
                continue;
            }
            let records = match (range.parents(&commit), changes.remove(&commit)) {
                ([_, _, ..], _) => Vec::new(),
                ([], _) if !show_root => Vec::new(),
                (_, Some(records)) => records,
                (parents, None) => {
                    let old = match parents.first() {
                        Some(parent) => Some(range.tree(parent)?),
                        None => None,
                    };
                    compare(old, range.tree(&commit)?)?
                }
            };
            if records.iter().any(of_submodule) {
                self.refuse_submodule_settings(&self.index_path())?;
            }
            groups.push((commit.to_hex().to_string(), records));
        }
        groups.reverse();
        Ok(groups)
    }
}

/// Whether a record `git` prints is of a submodule on either side, which
/// its settings may tell `git` to leave out.
fn of_submodule(record: &super::TreeChange) -> bool {
    record.old_mode == "160000" || record.new_mode == "160000"
}

impl Repo {
    /// The commit a revision names, through any tags.
    fn commit(&self, revision: &str) -> Result<gix::ObjectId> {
        match self.peeled(self.commitish(revision)?, false)? {
            Peeled::Object(id, gix::objs::Kind::Commit) => Ok(id),
            Peeled::Object(id, kind) => not_a_commit(id, kind),
            Peeled::Missing(id) => self.missing(id),
            Peeled::NoTree => failed(format!("Git revision {revision:?} names no commit")),
        }
    }

    /// The commits at which a shallow history ends: `git` reads no parents
    /// of them, whether or not they are stored.
    fn shallow(&self) -> Result<&HashSet<gix::ObjectId>> {
        if let Some(shallow) = self.shallow.get() {
            return Ok(shallow);
        }
        let commits = self.inner.shallow_commits().lib()?;
        let ends = commits
            .map(|commits| commits.iter().copied().collect())
            .unwrap_or_default();
        Ok(self.shallow.get_or_init(|| ends))
    }

    /// Whether the stored commits are the history: a grafts file gives
    /// `git` other parents, and nothing here reads one.
    fn history_as_stored(&self) -> Result<()> {
        let grafts = self.inner.common_dir().join("info/grafts");
        let grafted = std::fs::read(&grafts).is_ok_and(|content| {
            content
                .split(|byte| *byte == b'\n')
                .any(|line| !line.is_empty() && !line.starts_with(b"#"))
        });
        if grafted || std::env::var_os("GIT_GRAFT_FILE").is_some() {
            return unsupported(format!(
                "a grafts file ({}), which rewrites the history `git` sees",
                grafts.display()
            ));
        }
        Ok(())
    }

    /// Runs `walk` over the history as the stored commits give it. The
    /// commit-graph file is not read: whatever it holds, the commits decide.
    fn walk<T>(
        &self,
        walk: impl FnOnce(
            &mut gix::revwalk::Graph<
                '_,
                '_,
                gix::revwalk::graph::Commit<gix::revision::plumbing::merge_base::Flags>,
            >,
        ) -> gix::Result<T>,
    ) -> Result<T> {
        let history = History::of(self);
        let outcome = walk(&mut gix::revwalk::Graph::new(&history, None));
        match history.spoiled.take() {
            Some(error) => Err(error),
            None => outcome.lib(),
        }
    }

    /// Whether `ancestor` is reachable from `descendant`; a commit is its
    /// own ancestor.
    pub(super) fn is_ancestor(&self, ancestor: &str, descendant: &str) -> Result<bool> {
        self.history_as_stored()?;
        let ancestor = self.commit(ancestor)?;
        let descendant = self.commit(descendant)?;
        self.walk(|graph| {
            gix::revision::plumbing::merge_base::is_ancestor(ancestor, descendant, graph)
        })
    }

    /// The best common ancestors of two commits, sorted by id; none when
    /// they share no history.
    pub(super) fn merge_bases(&self, one: &str, two: &str) -> Result<Vec<String>> {
        use gix::revision::plumbing::merge_base;

        self.history_as_stored()?;
        let one = self.commit(one)?;
        let two = self.commit(two)?;
        let best = self.walk(|graph| {
            let Some(bases) = merge_base(one, &[two], graph)? else {
                return Ok(Vec::new());
            };
            // The library leaves some common ancestors in its list that
            // another one descends from; each is tried against the others.
            let mut best = Vec::new();
            for base in &bases {
                let mut below = false;
                for other in bases.iter().filter(|other| *other != base) {
                    below = below || merge_base::is_ancestor(*base, *other, graph)?;
                }
                if !below {
                    best.push(*base);
                }
            }
            Ok(best)
        })?;
        let mut best: Vec<String> = best.iter().map(|base| base.to_hex().to_string()).collect();
        best.sort();
        Ok(best)
    }
}

/// The top level of the checkout that `candidate`, a canonical directory,
/// is in, found as `git` finds it: upwards, within the ceilings the
/// environment sets. `None` where there is no checkout: outside of every
/// repository, in a bare one, and inside a `.git` directory.
pub(super) fn top_level(candidate: &Path) -> Result<Option<PathBuf>> {
    let mut options = gix::discover::upwards::Options::default().apply_environment();
    options.match_ceiling_dir_or_error = false;
    let Ok((found, _)) = gix::discover::upwards_opts(candidate, options) else {
        // A `.git` file that names no directory is a repository `git`
        // refuses, not the absence of one.
        let entry = candidate.join(".git");
        let pointer = entry
            .is_file()
            .then(|| std::fs::read(&entry).ok())
            .flatten();
        if pointer.is_some_and(|pointer| !pointer.starts_with(b"gitdir:")) {
            return failed(format!(
                "cannot open the Git repository at {}: invalid gitfile format: {}",
                candidate.display(),
                entry.display()
            ));
        }
        return Ok(None);
    };
    let (_, work_tree) = found.into_repository_and_work_tree_directories();
    let Some(work_tree) = work_tree else {
        return Ok(None);
    };
    let work_tree = match work_tree.is_absolute() {
        true => work_tree,
        false => candidate.join(work_tree),
    };
    let repo = Repo::open(&work_tree, Purpose::Unreplaced)?;
    // `core.worktree` may name another directory than the one found, and
    // `core.bare` may say that there is none.
    let Some(top) = repo.inner.workdir() else {
        return Ok(None);
    };
    // Inside the Git directory there is no work tree.
    let inside = |directory: &Path| {
        let directory = directory.canonicalize();
        directory.is_ok_and(|directory| candidate.starts_with(directory))
    };
    if inside(repo.inner.git_dir()) || inside(repo.inner.common_dir()) {
        return Ok(None);
    }
    match top.canonicalize() {
        Ok(top) => Ok(Some(top)),
        Err(error) => failed(format!(
            "cannot open the Git repository at {}: {error}",
            candidate.display()
        )),
    }
}

impl Repo {
    /// The Git directory of this checkout and the one of its repository,
    /// as `git rev-parse --git-dir` and `--git-common-dir` give them from
    /// the root: `.git` below the root when that is a directory, real
    /// paths for a linked checkout.
    pub(super) fn directories(&self) -> Result<(PathBuf, PathBuf)> {
        let entry = self.root.join(".git");
        let real = |path: &Path| -> Result<PathBuf> {
            path.canonicalize().map_err(|source| Error::Io {
                path: path.to_path_buf(),
                source,
            })
        };
        let own = entry.is_dir() && real(&entry)? == real(self.inner.git_dir())?;
        let git_dir = match own {
            true => entry,
            false => real(self.inner.git_dir())?,
        };
        let shared = real(self.inner.common_dir())?;
        let common_dir = match shared == real(&git_dir)? {
            true => git_dir.clone(),
            false => shared,
        };
        Ok((git_dir, common_dir))
    }

    /// The value of a path setting in the configuration file of the
    /// repository whose Git directory is `git_dir`, that file alone, as it
    /// stands.
    pub(super) fn own_configured_path(git_dir: &Path, key: &str) -> Result<Option<PathBuf>> {
        let repo = Self::open(git_dir, Purpose::Unreplaced)?;
        repo.facts().own_path(key).map_err(Error::message)
    }

    /// The path `git worktree list` gives the primary checkout: the real
    /// path of the common Git directory without a last `/.git`. With
    /// `--separate-git-dir` that is the Git directory itself.
    pub(super) fn primary_worktree_path(&self) -> Result<PathBuf> {
        let common = self.inner.common_dir();
        let real = common.canonicalize().map_err(|source| Error::Io {
            path: common.to_path_buf(),
            source,
        })?;
        Ok(
            match real.file_name() == Some(std::ffi::OsStr::new(".git")) {
                true => real
                    .parent()
                    .map_or_else(|| real.clone(), Path::to_path_buf),
                false => real,
            },
        )
    }

    /// The checkouts of the repository as `git worktree list --porcelain`
    /// lists them: the primary one first, then the linked ones by the path
    /// each one's `gitdir` file records, in the order of their paths, which
    /// ignores case where `core.ignoreCase` is set. A linked checkout whose
    /// file cannot be read or is empty is not listed, as by `git`. The
    /// primary checkout is bare by `core.bare`, or without that setting
    /// where the repository has no work tree.
    pub(super) fn worktrees(&self) -> Result<Vec<super::Worktree>> {
        let facts = self.facts();
        let bare_setting = facts.boolean("core.bare").map_err(Error::message)?;
        let bare = bare_setting == Some(true)
            || (bare_setting.is_none() && self.inner.workdir().is_none());
        let common = self.inner.common_dir();
        let primary = super::Worktree {
            path: self.primary_worktree_path()?,
            branch: match bare {
                true => None,
                false => self.worktree_branch(&common.join("HEAD")),
            },
            bare,
        };
        let mut linked = Vec::new();
        let registry = common.join("worktrees");
        // `git` lists no linked checkout where it cannot read the directory.
        if let Ok(entries) = std::fs::read_dir(&registry) {
            for entry in entries.flatten() {
                let directory = registry.join(entry.file_name());
                let recorded = match std::fs::read(directory.join("gitdir")) {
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
                let path = match path.is_absolute() {
                    true => path.to_path_buf(),
                    // `relativeworktrees` records the path from the
                    // checkout's own directory in the registry.
                    false => forgiving_real_path(&directory.join(path)),
                };
                linked.push(super::Worktree {
                    path,
                    branch: self.worktree_branch(&directory.join("HEAD")),
                    bare: false,
                });
            }
        }
        let fold = facts.boolean("core.ignorecase").map_err(Error::message)? == Some(true);
        linked.sort_by(|left, right| {
            let (left, right) = (
                left.path.as_os_str().as_encoded_bytes(),
                right.path.as_os_str().as_encoded_bytes(),
            );
            match fold {
                true => left
                    .iter()
                    .map(u8::to_ascii_lowercase)
                    .cmp(right.iter().map(u8::to_ascii_lowercase)),
                false => left.cmp(right),
            }
        });
        let mut listed = vec![primary];
        listed.extend(linked);
        Ok(listed)
    }

    /// The branch the `HEAD` file of a checkout finally names, as `git
    /// worktree list` gives it: through symbolic refs, whether or not the
    /// last one exists; `None` for a detached `HEAD`, one that names a ref
    /// outside `refs/heads/`, and one `git` does not resolve: a ref it
    /// cannot read, such as an empty file, or more than [`CHAIN`] refs to
    /// read, `HEAD` the first of them. `git` lists such a checkout all the
    /// same, without its branch.
    fn worktree_branch(&self, head: &Path) -> Option<String> {
        let mut name = match symlinked_ref(head) {
            Some(name) => name,
            // Any other `HEAD`, a link to another file among them, is read
            // for what it holds.
            None => {
                let content = std::fs::read(head).ok()?;
                let target = content.strip_prefix(b"ref:")?;
                std::str::from_utf8(target).ok()?.trim().to_owned()
            }
        };
        for _ in 1..CHAIN {
            // `git` stops at a name it cannot take, and only a name below
            // `refs/` ends at a branch.
            if !(name.starts_with("refs/") && valid_ref_name(&name)) {
                return None;
            }
            let next = match symlinked_ref(&self.inner.common_dir().join(&name)) {
                Some(next) => next,
                // A ref that is not there, also where a directory or a file
                // stands in its way, is a branch yet to be born.
                None => match self.find_ref(&name).ok()?.map(|found| found.target) {
                    Some(gix::refs::Target::Symbolic(next)) => next.as_bstr().to_string(),
                    _ => return name.strip_prefix("refs/heads/").map(str::to_owned),
                },
            };
            name = next;
        }
        None
    }
}

/// The name that the ref file at `path` gives where it is a symbolic link
/// that `git` reads as a symbolic ref, as `core.preferSymlinkRefs` writes
/// one: a link to a valid name below `refs/`. `git` follows any other link
/// to the file it names.
fn symlinked_ref(path: &Path) -> Option<String> {
    let target = std::fs::read_link(path).ok()?;
    let target = target.to_str()?;
    (target.starts_with("refs/") && valid_ref_name(target)).then(|| target.to_owned())
}

/// `path` with the longest leading part that exists resolved to its real
/// path and the rest added as it stands, `..` taking away the part before
/// it, as `git` resolves a path that may be missing.
fn forgiving_real_path(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut resolved = PathBuf::new();
    let mut missing = false;
    for component in path.components() {
        match component {
            Component::Prefix(_) | Component::RootDir => resolved.push(component),
            Component::CurDir => {}
            Component::ParentDir => {
                resolved.pop();
            }
            Component::Normal(name) => {
                resolved.push(name);
                if !missing {
                    match resolved.canonicalize() {
                        Ok(real) => resolved = real,
                        Err(_) => missing = true,
                    }
                }
            }
        }
    }
    resolved
}

/// Decoded index files, each kept with the checksum at its end. `git`
/// writes an index anew and renames it into place, and that checksum
/// covers all of it, so a file that ends in the same checksum holds the
/// same entries: what is kept is never stale. A file without a checksum
/// (`index.skipHash`) is read anew each time.
static INDEXES: std::sync::Mutex<Vec<KeptIndex>> = std::sync::Mutex::new(Vec::new());

/// How many index files are kept at a time.
const KEPT_INDEXES: usize = 8;

struct KeptIndex {
    path: PathBuf,
    checksum: gix::ObjectId,
    file: std::sync::Arc<gix::index::File>,
}

/// The checksum an index file ends with; `None` for one that has none
/// or is too short to have one.
fn index_checksum(path: &Path, hash: gix::hash::Kind) -> Result<Option<gix::ObjectId>> {
    use std::io::{Read, Seek, SeekFrom};
    let length = hash.len_in_bytes();
    let mut file = std::fs::File::open(path).map_err(|source| Error::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let size = file
        .metadata()
        .map_err(|source| Error::Io {
            path: path.to_path_buf(),
            source,
        })?
        .len();
    // The header of 12 bytes comes before any checksum.
    if size < (12 + length) as u64 {
        return Ok(None);
    }
    let mut trailer = vec![0; length];
    file.seek(SeekFrom::Start(size - length as u64))
        .and_then(|_| file.read_exact(&mut trailer))
        .map_err(|source| Error::Io {
            path: path.to_path_buf(),
            source,
        })?;
    let checksum = gix::ObjectId::from_bytes_or_panic(&trailer);
    Ok((!checksum.is_null()).then_some(checksum))
}

impl Repo {
    /// The index `git` reads for this checkout: the file `GIT_INDEX_FILE`
    /// names, from the root, or the one in the Git directory.
    fn index_path(&self) -> PathBuf {
        match std::env::var_os("GIT_INDEX_FILE").filter(|value| !value.is_empty()) {
            Some(named) => self.root.join(named),
            None => self.inner.index_path(),
        }
    }

    /// The index file at `path` as it stands; `None` where there is none,
    /// which `git` reads as an index without entries.
    fn read_index(&self, path: &Path) -> Result<Option<std::sync::Arc<gix::index::File>>> {
        let hash = self.inner.object_hash();
        let checksum = match index_checksum(path, hash) {
            Ok(checksum) => checksum,
            Err(Error::Io { source, .. }) if source.kind() == std::io::ErrorKind::NotFound => {
                return Ok(None);
            }
            Err(error) => return Err(error),
        };
        let kept = |indexes: &Vec<KeptIndex>, checksum: gix::ObjectId| {
            indexes
                .iter()
                .find(|kept| kept.checksum == checksum && kept.path == path)
                .map(|kept| kept.file.clone())
        };
        if let Some(checksum) = checksum
            && let Some(file) = kept(&INDEXES.lock().expect("index cache"), checksum)
        {
            return Ok(Some(file));
        }
        let options = gix::index::decode::Options {
            thread_limit: None,
            min_extension_block_in_bytes_for_threading: 0,
            expected_checksum: None,
            alloc_limit_bytes: None,
        };
        // `git` does not verify the checksum of an index it reads either.
        let file = match gix::index::File::at(path, hash, true, options) {
            Ok(file) => std::sync::Arc::new(file),
            Err(error) => {
                if !path.exists() {
                    return Ok(None);
                }
                return failed(format!(
                    "cannot read the Git index {}: {error}",
                    path.display()
                ));
            }
        };
        // Kept by the checksum of what was decoded, which a file renamed
        // into place since the checksum above was read may have changed.
        if let Some(checksum) = file.checksum().filter(|checksum| !checksum.is_null()) {
            let mut indexes = INDEXES.lock().expect("index cache");
            if kept(&indexes, checksum).is_none() {
                indexes.retain(|kept| kept.path != path);
                if indexes.len() >= KEPT_INDEXES {
                    indexes.remove(0);
                }
                indexes.push(KeptIndex {
                    path: path.to_path_buf(),
                    checksum,
                    file: file.clone(),
                });
            }
        }
        Ok(Some(file))
    }

    /// The entries of the checkout's index, or of the index file `index`
    /// (from the root), that `pathspecs` select, as `git ls-files --stage
    /// -z -- <pathspecs>` lists them: in the order of the index, an entry
    /// of an unresolved merge once for each of its stages. The pathspecs
    /// are read as `git` reads them without the pathspec variables of the
    /// environment, which no `git` this program starts sees, and with
    /// `literal` as `git --literal-pathspecs` reads them; without any
    /// every entry is listed. A sparse index is read in full, as by `git
    /// ls-files`.
    pub(super) fn index_entries(
        &self,
        index: Option<&Path>,
        pathspecs: &[String],
        literal: bool,
    ) -> Result<Vec<super::StagedEntry>> {
        let path = match index {
            Some(index) => self.root.join(index),
            None => self.index_path(),
        };
        let Some(file) = self.read_index(&path)? else {
            return Ok(Vec::new());
        };
        // Composed as `git ls-files` reads its command line.
        let pathspecs = self.arguments(pathspecs)?;
        let mut search = pathspec_search(&self.root, &pathspecs, literal)?;
        let mut selected = |path: &[u8], is_dir: bool| match search.as_mut() {
            None => true,
            Some(search) => search
                .pattern_matching_relative_path(path.into(), Some(is_dir), &mut |_, _, _, _| false)
                .is_some_and(|found| !found.is_excluded()),
        };
        let mut found = Vec::new();
        for entry in file.entries() {
            let path = entry.path(&file);
            if entry.mode.is_sparse() {
                // A directory the sparse index keeps as one entry stands
                // for every entry of its tree.
                let mut directory = path.to_vec();
                if !directory.ends_with(b"/") {
                    directory.push(b'/');
                }
                for record in self.list_tree(&entry.id.to_hex().to_string(), &[], false, false)? {
                    let mut full = directory.clone();
                    full.extend_from_slice(&record.path);
                    if selected(&full, record.mode == "160000") {
                        found.push(super::StagedEntry {
                            mode: record.mode,
                            oid: record.oid,
                            stage: 0,
                            path: full,
                        });
                    }
                }
                continue;
            }
            if selected(path, entry.mode.is_submodule()) {
                found.push(super::StagedEntry {
                    mode: format!("{:06o}", entry.mode.bits()),
                    oid: entry.id.to_hex().to_string(),
                    stage: entry.stage_raw() as u8,
                    path: path.to_vec(),
                });
            }
        }
        Ok(found)
    }
}

/// The search `pathspecs` make, read as `git` reads them from the root of
/// a checkout; `None` for no pathspec, which selects everything.
fn pathspec_search(
    root: &Path,
    pathspecs: &[String],
    literal: bool,
) -> Result<Option<gix_pathspec::Search>> {
    if pathspecs.is_empty() {
        return Ok(None);
    }
    let defaults = gix_pathspec::Defaults {
        literal,
        search_mode: match literal {
            true => gix_pathspec::SearchMode::Literal,
            false => gix_pathspec::SearchMode::default(),
        },
        ..Default::default()
    };
    let invalid = |error: &dyn std::fmt::Display| {
        Error::message(format!("invalid pathspecs {pathspecs:?}: {error}"))
    };
    let mut patterns = Vec::with_capacity(pathspecs.len());
    let mut everything = false;
    for pathspec in pathspecs {
        let mut text = pathspec.as_bytes();
        let mut defaults = defaults;
        // A literal pathspec still names a directory with a slash at its
        // end, which the library only reads so when it parses magic.
        if literal && text.len() > 1 && text.ends_with(b"/") {
            text = &text[..text.len() - 1];
            defaults.signature |= gix_pathspec::MagicSignature::MUST_BE_DIR;
        }
        let pattern = gix_pathspec::parse(text, defaults)
            .map_err(|error| Error::message(format!("invalid pathspec {pathspec:?}: {error}")))?;
        if !pattern.attributes.is_empty() {
            return unsupported(format!(
                "the pathspec {pathspec:?}, which selects by attributes"
            ));
        }
        // A pathspec that takes in everything, such as `.`, is left to the
        // search as no pathspec at all: the library would take its `.` for
        // the start of every path it matches.
        let mut normalized = pattern.clone();
        normalized
            .normalize(Path::new(""), root)
            .map_err(|error| invalid(&error))?;
        if normalized.always_matches() && !normalized.is_excluded() {
            everything = true;
            continue;
        }
        patterns.push(pattern);
    }
    if everything {
        // Everything but what the exclusions take out.
        patterns.retain(gix_pathspec::Pattern::is_excluded);
        if patterns.is_empty() {
            return Ok(None);
        }
    }
    gix_pathspec::Search::from_specs(patterns, None, root)
        .map(Some)
        .map_err(|error| invalid(&error))
}

/// Whether `name` is a full ref name `git check-ref-format` accepts.
pub(super) fn valid_ref_name(name: &str) -> bool {
    gix::validate::reference::name(name.into()).is_ok()
}

/// The longest path the system takes in one piece, with its closing NUL
/// (`PATH_MAX`, `MAXPATHLEN`).
#[cfg(target_os = "macos")]
const PATH_MAX: usize = 1024;
#[cfg(not(target_os = "macos"))]
const PATH_MAX: usize = 4096;

/// `relative`, a path of the work tree, below `root`, to be looked at or
/// read. Where the whole path is longer than the system takes
/// (`ENAMETOOLONG`) while `relative` is not, `git`, which names the path
/// from the root of the work tree, reaches what the program cannot: the
/// path is refused, unless a leading directory short enough to look at is
/// missing or is a file. Then the path is as absent as that makes it, and
/// what is given instead is a short path that is so in the same way.
fn in_tree(root: &Path, relative: &[u8]) -> Result<PathBuf> {
    let path = root.join(byte_path(relative)?);
    if path.as_os_str().len() < PATH_MAX || relative.len() >= PATH_MAX {
        return Ok(path);
    }
    for (at, byte) in relative.iter().enumerate() {
        if *byte != b'/' {
            continue;
        }
        let leading = root.join(byte_path(&relative[..at])?);
        // Room for the `/.` of a file that stands where a directory would.
        if leading.as_os_str().len() + 2 >= PATH_MAX {
            break;
        }
        match leading.symlink_metadata() {
            Ok(found) if found.is_dir() => {}
            // `ENOTDIR`, as below a file.
            Ok(found) if found.is_file() => return Ok(leading.join(".")),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(leading),
            _ => break,
        }
    }
    too_long(&path, relative)
}

/// [`in_tree`] for a path to be written, whose leading directories may be
/// made: refused whenever the whole path is longer than the system takes
/// while `relative` is not.
fn written_in_tree(root: &Path, relative: &[u8]) -> Result<PathBuf> {
    let path = root.join(byte_path(relative)?);
    if path.as_os_str().len() < PATH_MAX || relative.len() >= PATH_MAX {
        return Ok(path);
    }
    too_long(&path, relative)
}

fn too_long(path: &Path, relative: &[u8]) -> Result<PathBuf> {
    unsupported(format!(
        "a path of the work tree longer from the root of the file system than the system takes \
         ({} bytes, {PATH_MAX} at most), which `git` reaches from the root of the work tree: {}",
        path.as_os_str().len(),
        String::from_utf8_lossy(relative)
    ))
}

#[cfg(unix)]
fn byte_path(bytes: &[u8]) -> Result<&Path> {
    use std::os::unix::ffi::OsStrExt;
    Ok(Path::new(std::ffi::OsStr::from_bytes(bytes)))
}

#[cfg(not(unix))]
fn byte_path(bytes: &[u8]) -> Result<&Path> {
    match std::str::from_utf8(bytes) {
        Ok(text) => Ok(Path::new(text)),
        Err(_) => failed("a path that is not UTF-8 cannot be examined on this system"),
    }
}

/// `line` without the spaces `git` drops from its end: those after the
/// last byte that is neither a space nor escaped.
fn trim_trailing_spaces(line: &[u8]) -> &[u8] {
    let mut run = None;
    let mut at = 0;
    while at < line.len() {
        match line[at] {
            b' ' => {
                run.get_or_insert(at);
            }
            b'\\' => {
                at += 1;
                if at >= line.len() {
                    return line;
                }
                run = None;
            }
            _ => run = None,
        }
        at += 1;
    }
    &line[..run.unwrap_or(line.len())]
}

const UTF8_MARK: &[u8] = b"\xef\xbb\xbf";

/// The lines of an ignore file as `git` counts them, each without its line
/// feed and without the carriage return before that, and whether there was
/// one. `git` gives the file a line feed at its end before it cuts it, so
/// a carriage return as the last byte goes as well.
fn ignore_lines(bytes: &[u8]) -> impl Iterator<Item = (&[u8], bool)> {
    let text = bytes.strip_prefix(UTF8_MARK).unwrap_or(bytes);
    let mut pieces = text.split(|byte| *byte == b'\n').peekable();
    std::iter::from_fn(move || {
        let piece = pieces.next()?;
        if pieces.peek().is_none() && piece.is_empty() {
            return None;
        }
        Some(match piece.strip_suffix(b"\r") {
            Some(line) => (line, true),
            None => (piece, false),
        })
    })
}

// What an ignore file may hold that the library reads otherwise than
// `git`. Such a file is refused, never read in another way.
const NUL_IN_IGNORE: &str = "a NUL byte";
const BLANK_PATTERN: &str = "a pattern of white space other than spaces alone";
const ASTERISKS: &str = "two asterisks beside other text or more than two in a row, \
     which Git releases before 2.52 read in another way";
const MANY_ASTERISKS: &str = "64 asterisks or more, after which the library stops matching";
const ODD_SET: &str = "a bracket and a colon that name no character set";
const FOLDED_ESCAPE: &str = "an escaped capital letter or a backslash at the end of a pattern \
     while core.ignoreCase is true, which Git does not fold";
const FOLDED_CLASS: &str = "a class that Git does not fold the way the library does while \
     core.ignoreCase is true; write both cases of a letter in it, as in `[Dd]`";
const FOLDED_BYTE: &str = "a letter of Latin-1 in capitals while core.ignoreCase is true, \
     which the C library of some systems folds and the library does not";

/// `git` 2.45.3 and later pass over an ignore file larger than this;
/// earlier ones read it.
pub(super) const LARGEST_IGNORE: u64 = 100 * 1024 * 1024;

/// The library gives up on a pattern, and takes it for one that does not
/// match, once it has gone this many asterisks deep; `git` goes on.
const DEEPEST_ASTERISKS: usize = 64;

/// Refuses folded case where the C library of the locale `git` reads its
/// character type from, `character_type`, may bring a byte beyond ASCII to
/// an ASCII letter. Where it holds a name or its end against a path, `git`
/// folds with the C library's table of that locale. The table of the C
/// locale and, on the systems looked at, that of a UTF-8 locale leave an
/// ASCII byte to ASCII and never bring another byte to one; the table of a
/// character set of one byte may (in `tr_TR.ISO8859-9` the byte 0xdd is a
/// capital of `i`).
pub(super) fn character_type_refusal(fold: bool, character_type: Option<&[u8]>) -> Result<()> {
    let name = character_type.unwrap_or_default();
    let name = name.split(|byte| *byte == b'@').next().unwrap_or_default();
    let plain = name.is_empty() || name == b"C" || name == b"POSIX";
    let codeset = name.rsplit(|byte| *byte == b'.').next().unwrap_or_default();
    // `UTF-8` alone is a locale of macOS.
    let unicode = name == b"UTF-8"
        || (name.contains(&b'.')
            && (codeset.eq_ignore_ascii_case(b"UTF-8") || codeset.eq_ignore_ascii_case(b"UTF8")));
    match !fold || plain || unicode {
        true => Ok(()),
        false => unsupported(format!(
            "core.ignoreCase is true and the locale {:?} has a character set of one byte, \
             whose case Git folds by rules of its own",
            String::from_utf8_lossy(name)
        )),
    }
}

/// Why `git` and the library would read `line` differently; it is not
/// empty and not a comment.
fn ignore_line_refusal(line: &[u8], fold: bool) -> Option<&'static str> {
    let trimmed = trim_trailing_spaces(line);
    let core = trimmed.strip_prefix(b"!").unwrap_or(trimmed);
    pattern_refusal(core, fold)
}

/// Why `git` and the library would match `core`, a pattern without its
/// `!`, differently.
fn pattern_refusal(core: &[u8], fold: bool) -> Option<&'static str> {
    // The library passes over a pattern of white space; `git` takes it
    // as it is. Spaces alone are dropped from the end by both.
    if !core.is_empty() && core.iter().all(u8::is_ascii_whitespace) {
        return Some(BLANK_PATTERN);
    }
    if core.iter().filter(|byte| **byte == b'*').count() >= DEEPEST_ASTERISKS {
        return Some(MANY_ASTERISKS);
    }
    // Inside a class `git` takes a bracket and a colon for the start of a
    // named set, and the library goes on in its own way from one that names
    // none or stands where a range ends.
    for at in (0..core.len()).filter(|at| core[*at..].starts_with(b"[:")) {
        let name = &core[at + 2..];
        let length = name.iter().take_while(|byte| byte.is_ascii_lowercase());
        let length = length.count();
        let known = NAMED_SETS.contains(&&name[..length]) && name[length..].starts_with(b":]");
        if !known || core[..at].ends_with(b"-") {
            return Some(ODD_SET);
        }
    }
    if !fold {
        return None;
    }
    // In a UTF-8 locale the C library of some systems (macOS among them)
    // folds the bytes 0xc0 to 0xde as the capitals of Latin-1, so that
    // `git` takes the name `\xe9` for the pattern `\xc9`; the library folds
    // ASCII alone. A byte of a pattern above 0xde is folded by neither,
    // and a path of UTF-8 holds no byte that the table brings to one of
    // the pattern without the pattern holding such a capital too.
    let latin_capital = |byte: &u8| (0xc0..=0xde).contains(byte) && *byte != 0xd7;
    if core.iter().any(latin_capital) {
        return Some(FOLDED_BYTE);
    }
    folded_line_refusal(core)
}

/// Whether `core`, a pattern without its `!`, has two asterisks beside
/// other text, or more than two in a row, which `git` before 2.52 reads
/// in another way than later versions and the library do.
fn odd_asterisks(core: &[u8]) -> bool {
    let mut at = 0;
    while at < core.len() {
        if !core[at..].starts_with(b"**") {
            at += 1;
            continue;
        }
        let run = core[at..].iter().take_while(|byte| **byte == b'*').count();
        let before = at == 0 || core[at - 1] == b'/';
        let after = core.get(at + run).is_none_or(|byte| *byte == b'/');
        if run != 2 || !before || !after {
            return true;
        }
        at += run;
    }
    false
}

/// The first line of an ignore file with a pattern [`odd_asterisks`]
/// holds; only a `git` older than 2.52 reads it otherwise.
pub(super) fn odd_asterisks_line(bytes: &[u8]) -> Option<usize> {
    ignore_lines(bytes)
        .position(|(line, _)| {
            let trimmed = trim_trailing_spaces(line);
            let core = trimmed.strip_prefix(b"!").unwrap_or(trimmed);
            !line.starts_with(b"#") && odd_asterisks(core)
        })
        .map(|index| index + 1)
}

/// The sets a class can name between `[:` and `:]`.
#[rustfmt::skip]
const NAMED_SETS: [&[u8]; 12] = [
    b"alnum", b"alpha", b"blank", b"cntrl", b"digit", b"graph", b"lower", b"print", b"punct",
    b"space", b"upper", b"xdigit",
];

/// One byte of a class, or the first and the last byte of a range.
type ClassMember = (u8, Option<u8>);

/// The members of the class that starts at the bracket `class[0]` as
/// `git` reads them, whether an exclamation mark or a caret turns the
/// class around, and its length with both brackets. `None` for a class
/// that does not end and for one that names a set between colons.
fn class_members(class: &[u8]) -> Option<(Vec<ClassMember>, bool, usize)> {
    let mut at = 1;
    let negated = matches!(class.get(at), Some(b'!' | b'^'));
    at += usize::from(negated);
    let mut members = Vec::new();
    // The byte a hyphen would start a range from.
    let mut previous = None;
    loop {
        let byte = *class.get(at)?;
        let next = class.get(at + 1).copied();
        match byte {
            b'\\' => {
                let escaped = next?;
                members.push((escaped, None));
                previous = Some(escaped);
                at += 2;
            }
            b'-' if previous.is_some() && next.is_some_and(|next| next != b']') => {
                let mut last = next?;
                at += 2;
                if last == b'\\' {
                    last = *class.get(at)?;
                    at += 1;
                }
                members.push((previous.take()?, Some(last)));
            }
            b'[' if next == Some(b':') => return None,
            _ => {
                members.push((byte, None));
                previous = Some(byte);
                at += 1;
            }
        }
        if class.get(at) == Some(&b']') {
            return Some((members, negated, at + 1));
        }
    }
}

/// Whether `git` and the library let the same bytes stand for the class
/// that starts `pattern` and has these members, case being folded. `git`
/// lowers the byte of the path and holds it against the members as they
/// are written, and against a range once more as a capital; the library
/// lowers the members as well. So `[Dd]` is one class to both and `[D]`,
/// which no byte matches for `git`, is not.
fn folded_class_agrees(
    pattern: &[u8],
    (members, negated, length): &(Vec<ClassMember>, bool, usize),
) -> bool {
    use gix::glob::wildmatch::Mode;
    let class = &pattern[..*length];
    let agrees = |byte: u8| {
        let capital = byte.to_ascii_uppercase();
        let within = |member: &ClassMember| match *member {
            (one, None) => one == byte,
            (first, Some(last)) => {
                (first..=last).contains(&byte)
                    || (byte.is_ascii_lowercase() && (first..=last).contains(&capital))
            }
        };
        let git = members.iter().any(within) != *negated;
        git == gix::glob::wildmatch(class.into(), [byte][..].into(), Mode::IGNORE_CASE)
    };
    // A capital never reaches the class, and a path holds no NUL.
    (1..=u8::MAX)
        .filter(|byte| !byte.is_ascii_uppercase())
        .all(agrees)
}

/// Why `git` and the library may match `pattern` differently while case is
/// folded. Both lower the path and what the pattern holds outside of
/// classes and escapes. An escaped byte is held against the lowered path
/// as it is by `git` and lowered by the library, so an escaped capital
/// matches nothing for `git`. A class is admitted when both give it the
/// same bytes.
fn folded_line_refusal(pattern: &[u8]) -> Option<&'static str> {
    let mut at = 0;
    while at < pattern.len() {
        match pattern[at] {
            b'\\' => {
                if pattern.get(at + 1).is_none_or(u8::is_ascii_uppercase) {
                    return Some(FOLDED_ESCAPE);
                }
                at += 2;
            }
            b'[' => match class_members(&pattern[at..]) {
                Some(class) if folded_class_agrees(&pattern[at..], &class) => at += class.2,
                Some(_) => return Some(FOLDED_CLASS),
                None if pattern[at..].windows(2).any(|pair| pair == b"[:") => {
                    return Some(FOLDED_CLASS);
                }
                // A class that does not end matches nothing.
                None => return None,
            },
            _ => at += 1,
        }
    }
    None
}

/// What in an ignore file with this content the library would read
/// otherwise than `git`, `fold` being `core.ignoreCase`, with the number
/// of the line where that is: the line is `None` for the size of the
/// file. With `None`, the patterns the library parses from the lines of
/// [`ignore_lines`] match as `git`'s do and stand on the lines `git`
/// counts.
pub(super) fn ignore_file_refusal(
    bytes: &[u8],
    fold: bool,
) -> Option<(Option<usize>, &'static str)> {
    if bytes.len() as u64 > LARGEST_IGNORE {
        return Some((
            None,
            "a size above 100 MiB, which Git releases differ about",
        ));
    }
    for (number, (line, _)) in ignore_lines(bytes).enumerate() {
        let at = Some(number + 1);
        // `git` reads a line up to its first NUL.
        if line.contains(&0) {
            return Some((at, NUL_IN_IGNORE));
        }
        if line.is_empty() || line[0] == b'#' {
            continue;
        }
        if let Some(reason) = ignore_line_refusal(line, fold) {
            return Some((at, reason));
        }
    }
    None
}

type IgnoreList = gix::glob::search::pattern::List<gix_ignore::search::Ignore>;

/// One ignore file, read in full.
struct IgnoreFile {
    list: IgnoreList,
    /// The name `git` prints for the file.
    source: Vec<u8>,
    bytes: Vec<u8>,
    /// Where each line starts and ends in `bytes`, once one was asked for.
    lines: OnceCell<Vec<(usize, usize)>>,
}

impl IgnoreFile {
    /// The content of `file`, or `None` where `git` reads no rules: no
    /// file, one it cannot read, and anything that is not a file. A shared
    /// file is followed through symbolic links; one of a directory is not,
    /// and `git` reads no rules from a link there.
    fn read(file: &Path, shared: bool) -> Option<Vec<u8>> {
        let found = match shared {
            true => file.metadata(),
            false => file.symlink_metadata(),
        };
        if !found.ok()?.is_file() {
            return None;
        }
        std::fs::read(file).ok()
    }

    /// The patterns of `file`, which `git` prints as `source`. A file of a
    /// directory has the name `<directory>/.gitignore` below the root and
    /// its patterns count from that directory. A file that holds what the
    /// library would read otherwise than `git` is refused.
    fn load(file: &Path, source: &[u8], shared: bool, fold: bool) -> Result<Option<Rc<Self>>> {
        let shown = String::from_utf8_lossy(source);
        // `git` stops at `info/exclude` or the file of the user where it
        // is a directory; it passes over a `.gitignore` that is one.
        if shared && file.metadata().is_ok_and(|found| found.is_dir()) {
            return failed(format!("cannot use {shown} as an exclude file"));
        }
        let Some(bytes) = Self::read(file, shared) else {
            return Ok(None);
        };
        if let Some((line, reason)) = ignore_file_refusal(&bytes, fold) {
            return match line {
                Some(line) => unsupported(format!(
                    "line {line} of the ignore file {shown} holds {reason}"
                )),
                None => unsupported(format!("the ignore file {shown} has {reason}")),
            };
        }
        // Which Git reads the file is not asked: no `git` runs for it.
        if let Some(line) = odd_asterisks_line(&bytes) {
            return unsupported(format!(
                "line {line} of the ignore file {shown} holds {ASTERISKS}"
            ));
        }
        let parse = gix_ignore::search::Ignore {
            support_precious: false,
        };
        let name = byte_path(source)?.to_path_buf();
        let base = (!shared).then_some(Path::new(""));
        // The library is given the lines as `git` cuts them, each with a
        // line feed. In front stands the byte order mark of UTF-8, which
        // `git` passes over as the library does; with that mark first the
        // library passes over no other.
        let mut read = UTF8_MARK.to_vec();
        for (line, _) in ignore_lines(&bytes) {
            read.extend_from_slice(line);
            read.push(b'\n');
        }
        let list = IgnoreList::from_bytes(&read, name, base, parse).lib()?;
        Ok(Some(Rc::new(Self {
            list,
            source: source.to_vec(),
            bytes,
            lines: OnceCell::new(),
        })))
    }

    /// The pattern on line `number` as `git` prints it: the line itself,
    /// not what the library made of it.
    fn pattern(&self, number: usize) -> Result<Vec<u8>> {
        let lines = self.lines.get_or_init(|| {
            let start = self.bytes.as_ptr() as usize;
            ignore_lines(&self.bytes)
                .map(|(line, _)| (line.as_ptr() as usize - start, line.len()))
                .collect()
        });
        match number.checked_sub(1).and_then(|index| lines.get(index)) {
            Some((start, length)) => {
                Ok(trim_trailing_spaces(&self.bytes[*start..start + length]).to_vec())
            }
            None => failed(format!(
                "the ignore file {} has no line {number}",
                String::from_utf8_lossy(&self.source)
            )),
        }
    }
}

/// The rule that decides a path: source, line and pattern.
pub(super) type IgnoreRule = (Vec<u8>, usize, Vec<u8>);

/// A rule and whether it is negated.
type Decided = (IgnoreRule, bool);

/// The files in the order `git` asks them: those of the directories of a
/// path, the deepest first, then `info/exclude`, then the file of the user.
fn in_order<'a>(
    own: &'a [Rc<IgnoreFile>],
    shared: [&'a Option<Rc<IgnoreFile>>; 2],
) -> Vec<&'a IgnoreFile> {
    let shared = shared.into_iter().flatten();
    own.iter().rev().chain(shared).map(Rc::as_ref).collect()
}

/// The last rule that matches `path` in the first of `files` that has one.
fn deciding_rule(
    files: &[&IgnoreFile],
    path: &[u8],
    is_dir: bool,
    case: gix::glob::pattern::Case,
) -> Result<Option<Decided>> {
    let name = path.iter().rposition(|byte| *byte == b'/').map(|at| at + 1);
    for file in files {
        let matched = gix_ignore::search::pattern_matching_relative_path(
            &file.list,
            path.into(),
            name,
            Some(is_dir),
            case,
        );
        if let Some(matched) = matched {
            let pattern = file.pattern(matched.sequence_number)?;
            let rule = (file.source.clone(), matched.sequence_number, pattern);
            return Ok(Some((rule, matched.pattern.is_negative())));
        }
    }
    Ok(None)
}

/// Refuses a path that names no place below the root as it stands, and
/// one that is reached through a symbolic link, which `git` refuses as
/// well. `directories` keeps what was found for a leading name: true for
/// a directory.
fn plain_query(root: &Path, path: &[u8], directories: &mut HashMap<Vec<u8>, bool>) -> Result<()> {
    let shown = String::from_utf8_lossy(path);
    let names: Vec<&[u8]> = path.split(|byte| *byte == b'/').collect();
    let odd = names.iter().enumerate().any(|(at, name)| {
        let closes = name.is_empty() && at > 0 && at + 1 == names.len();
        (name.is_empty() && !closes) || *name == b"." || *name == b".."
    });
    if path.is_empty() || path.contains(&0) || odd {
        return failed(format!(
            "{shown:?} is not a plain path below the root of the checkout"
        ));
    }
    // `git check-ignore` reads a leading colon as the magic of a pathspec.
    if path.starts_with(b":") {
        return failed(format!(
            "{shown:?} begins with a colon, which Git reads as pathspec magic"
        ));
    }
    let slashes = path.iter().enumerate().filter(|(_, byte)| **byte == b'/');
    for (end, _) in slashes {
        let leading = &path[..end];
        let is_directory = match directories.get(leading) {
            Some(known) => *known,
            None => {
                let found = match in_tree(root, leading)?.symlink_metadata() {
                    Ok(found) if found.file_type().is_symlink() => {
                        return failed(format!("{shown:?} is beyond a symbolic link"));
                    }
                    Ok(found) => found.is_dir(),
                    // A name that is not there is no link.
                    Err(_) => false,
                };
                directories.insert(leading.to_vec(), found);
                found
            }
        };
        if !is_directory {
            break;
        }
    }
    Ok(())
}

impl Repo {
    /// `info/exclude` and the user's ignore file, as `git` reads and names
    /// them for this checkout.
    fn shared_ignore_files(
        &self,
        settings: &IgnoreSettings,
    ) -> Result<[Option<Rc<IgnoreFile>>; 2]> {
        let root = self.root.as_path();
        // `git` names the file of a repository whose `.git` is a directory
        // of its own relative to the root, and by its path otherwise.
        // `git` names the file by the real path of the common directory,
        // which in a linked checkout is reached through `..`.
        // `git` names the file below the common directory as it found that
        // directory: as `GIT_COMMON_DIR` spells it, or `GIT_DIR` where that
        // is no linked checkout, relative to the root where it is relative
        // and the root is where `git` runs. Without them it names the file
        // of a repository whose `.git` is a directory of its own relative
        // to the root, and by its real path otherwise.
        let common = self.common_dir();
        let common = common
            .canonicalize()
            .unwrap_or_else(|_| common.to_path_buf());
        let shared = common.join("info/exclude");
        let set = |variable| std::env::var_os(variable).filter(|value| !value.is_empty());
        let directory = set("GIT_DIR").filter(|given| {
            let given = root.join(given);
            given.is_dir() && !given.join("commondir").exists()
        });
        let own = root.join(".git").is_dir() && !root.join(".git/commondir").exists();
        let shared_name = match set("GIT_COMMON_DIR").or(directory) {
            Some(spelled) => {
                let mut name = spelled.into_encoded_bytes();
                if !name.ends_with(b"/") {
                    name.push(b'/');
                }
                name.extend_from_slice(b"info/exclude");
                name
            }
            None if own => b".git/info/exclude".to_vec(),
            None => shared.as_os_str().as_encoded_bytes().to_vec(),
        };
        let fold = settings.fold;
        let exclude = IgnoreFile::load(&shared, &shared_name, true, fold)?;
        let global = match &settings.global {
            Some(global) => {
                let name = global.as_encoded_bytes();
                IgnoreFile::load(&root.join(global), name, true, fold)?
            }
            None => None,
        };
        Ok([exclude, global])
    }

    /// For each path the rule that decides it, as `git check-ignore -v
    /// --non-matching --no-index` names it: source, line and pattern. This
    /// is `git`'s own walk: the files are read in its order, a leading
    /// directory that a rule excludes decides for everything below it, and
    /// no file below such a directory is opened. Every file is read anew
    /// in each call, so nothing is stale. The patterns are parsed and
    /// matched by the library.
    pub(super) fn ignore_rules(
        &self,
        settings: &IgnoreSettings,
        paths: &[&[u8]],
    ) -> Result<Vec<Option<IgnoreRule>>> {
        let root = self.own_work_tree()?;
        let shared = self.shared_ignore_files(settings)?;
        rules_below(root, &shared, settings.fold, paths)
    }

    /// The work tree, which is the root: `core.worktree` may send `git` to
    /// another work tree than the root, with other files.
    pub(super) fn own_work_tree(&self) -> Result<&Path> {
        let Some(work_tree) = self.inner.workdir() else {
            return failed("this operation must be run in a work tree");
        };
        let root = self.root.as_path();
        let real = |path: &Path| path.canonicalize().ok();
        if real(work_tree) != real(root) {
            return unsupported(format!(
                "core.worktree names {}, another work tree than {}",
                work_tree.display(),
                root.display()
            ));
        }
        Ok(root)
    }

    /// [`Self::ignore_rules`] in `stand_in`, a directory that stands in for
    /// the work tree, as `git --git-dir <real Git directory> --work-tree
    /// <stand_in> check-ignore` run there reads them: the stand-in's own
    /// ignore files, `info/exclude` of this repository under the real path
    /// of its common directory, and the user's file, read from `global_from`
    /// where its name is relative.
    pub(super) fn stand_in_ignore_rules(
        &self,
        settings: &IgnoreSettings,
        stand_in: &Path,
        global_from: &Path,
        paths: &[&[u8]],
    ) -> Result<Vec<Option<IgnoreRule>>> {
        let fold = settings.fold;
        let exclude = match std::env::var_os("GIT_COMMON_DIR").filter(|value| !value.is_empty()) {
            Some(spelled) if !Path::new(&spelled).is_absolute() => {
                return unsupported(format!(
                    "GIT_COMMON_DIR={}, a relative path, which `git` would read below a \
                     directory standing in for the work tree",
                    spelled.to_string_lossy()
                ));
            }
            Some(spelled) => {
                let mut name = spelled.into_encoded_bytes();
                if !name.ends_with(b"/") {
                    name.push(b'/');
                }
                name.extend_from_slice(b"info/exclude");
                IgnoreFile::load(byte_path(&name)?, &name, true, fold)?
            }
            None => {
                let common = self.common_dir();
                let common = common.canonicalize().map_err(|source| Error::Io {
                    path: common.to_path_buf(),
                    source,
                })?;
                let file = common.join("info/exclude");
                let name = file.as_os_str().as_encoded_bytes().to_vec();
                IgnoreFile::load(&file, &name, true, fold)?
            }
        };
        let global = match &settings.global {
            Some(global) => {
                let name = global.as_encoded_bytes();
                IgnoreFile::load(&global_from.join(global), name, true, fold)?
            }
            None => None,
        };
        rules_below(stand_in, &[exclude, global], fold, paths)
    }
}

/// For each path below `root` the rule that decides it, with the shared
/// files `info/exclude` and the user's file after the work tree's own.
fn rules_below(
    root: &Path,
    shared: &[Option<Rc<IgnoreFile>>; 2],
    fold: bool,
    paths: &[&[u8]],
) -> Result<Vec<Option<IgnoreRule>>> {
    let [exclude, global] = shared;
    let mut directories = HashMap::new();
    for path in paths {
        plain_query(root, path, &mut directories)?;
    }
    let case = match fold {
        true => gix::glob::pattern::Case::Fold,
        false => gix::glob::pattern::Case::Sensitive,
    };
    let mut loaded: HashMap<Vec<u8>, Option<Rc<IgnoreFile>>> = HashMap::new();
    let mut rules = Vec::with_capacity(paths.len());
    for path in paths {
        // The file of the root first and the deepest one last.
        let mut own: Vec<Rc<IgnoreFile>> = Vec::new();
        let mut decided = None;
        let mut reached = 0;
        for name in path.split(|byte| *byte == b'/') {
            let directory = &path[..reached.max(1) - 1];
            if reached > 0
                && let Some((rule, negated)) =
                    deciding_rule(&in_order(&own, [exclude, global]), directory, true, case)?
                && !negated
            {
                decided = Some(rule);
                break;
            }
            let file = match loaded.get(directory) {
                Some(file) => file.clone(),
                None => {
                    let mut source = directory.to_vec();
                    if !source.is_empty() {
                        source.push(b'/');
                    }
                    source.extend_from_slice(b".gitignore");
                    let file = in_tree(root, &source)?;
                    let file = IgnoreFile::load(&file, &source, false, fold)?;
                    loaded.insert(directory.to_vec(), file.clone());
                    file
                }
            };
            own.extend(file);
            reached += name.len() + 1;
        }
        if decided.is_none() {
            let is_dir = in_tree(root, path)?
                .symlink_metadata()
                .is_ok_and(|found| found.is_dir());
            let files = in_order(&own, [exclude, global]);
            decided = deciding_rule(&files, path, is_dir, case)?.map(|(rule, _)| rule);
        }
        rules.push(decided);
    }
    Ok(rules)
}

/// An error with the errors that caused it, outermost first.
fn with_causes(error: &(dyn std::error::Error + 'static)) -> String {
    let mut text = error.to_string();
    let mut cause = error.source();
    while let Some(next) = cause {
        text.push_str(": ");
        text.push_str(&next.to_string());
        cause = next.source();
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The lists of the library are built by `gix-ignore` and matched
    /// through the `gix-glob` of `gix`: they have to be one crate.
    #[test]
    fn the_ignore_lists_share_the_glob_crate_of_the_library() {
        let lock = Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.lock");
        let lock = std::fs::read_to_string(lock).unwrap();
        let versions = |name: &str| -> Vec<&str> {
            let named = format!("name = \"{name}\"");
            lock.split("[[package]]")
                .filter(|package| package.lines().any(|line| line == named))
                .map(|package| {
                    let version = package
                        .lines()
                        .find_map(|line| line.strip_prefix("version = "));
                    version.unwrap().trim_matches('"')
                })
                .collect()
        };
        assert_eq!(versions("gix-glob"), ["0.30.0"]);
        assert_eq!(versions("gix-ignore"), ["0.25.0"]);
        assert_eq!(versions("gix"), ["0.91.0"]);
    }

    #[test]
    fn trailing_spaces_are_dropped_as_git_drops_them() {
        let rows: [(&[u8], &[u8]); 12] = [
            (b"", b""),
            (b"a", b"a"),
            (b"a  ", b"a"),
            (b"  ", b""),
            (b" a", b" a"),
            (b"a b  ", b"a b"),
            (b"a\t ", b"a\t"),
            (b"a \t", b"a \t"),
            (b"a\\ ", b"a\\ "),
            (b"a\\  ", b"a\\ "),
            (b"a \\ ", b"a \\ "),
            // A backslash as the last byte: nothing is dropped.
            (b"a  b  \\", b"a  b  \\"),
        ];
        for (line, trimmed) in rows {
            assert_eq!(trim_trailing_spaces(line), trimmed, "{line:?}");
        }
    }

    /// For each rule of the scanner the smallest files that need it and the
    /// nearest ones that do not.
    #[test]
    fn the_scanner_refuses_a_shape_and_not_its_neighbour() {
        // The line and the reason of a refusal, if the file is refused.
        type Refusal = Option<(Option<usize>, &'static str)>;
        let line = |reason: &'static str| Some((Some(1), reason));
        let either: &[(&[u8], Refusal)] = &[
            (b"", None),
            (b"a", None),
            (b"a\n", None),
            (b"# c\n\na\n!b/\n", None),
            (b"\0", line(NUL_IN_IGNORE)),
            (b"a\nb\0\n", Some((Some(2), NUL_IN_IGNORE))),
            (b"# \0\n", line(NUL_IN_IGNORE)),
            // The marks of other encodings are no marks to either: the
            // library is given that of UTF-8 in front.
            (b"\x80", None),
            (b"\xff\xfe", None),
            (b"\x0e", None),
            (b"+/v", None),
            (b"\xef\xbb", None),
            // Lines are cut as `git` cuts them before the library sees
            // them.
            (b"a\r", None),
            (b"\r", None),
            (b"a\n\r", None),
            (b"\r\n", None),
            (b"a\r\n\r\nb\r\n", None),
            (b"a\r\r\n", None),
            (b" ", None),
            (b"   \n", None),
            (b"!", None),
            (b"! ", None),
            (b"/", None),
            (b"\x0b", None),
            (b"\t", line(BLANK_PATTERN)),
            (b"\r\r\n", line(BLANK_PATTERN)),
            (b" \t", line(BLANK_PATTERN)),
            (b"!\t", line(BLANK_PATTERN)),
            (b"\x0c", line(BLANK_PATTERN)),
            (b"a\n\t\n", Some((Some(2), BLANK_PATTERN))),
            (b"\ta", None),
            (b"\t/", None),
            (b"# \n#\n", None),
            (b"\\$", None),
            (b"**", None),
            (b"**  ", None),
            (b"!**", None),
            (b"**/a", None),
            (b"!**/a", None),
            (b"a/**", None),
            (b"a/**/b", None),
            (b"**/a/**/b/**", None),
            (b"a*", None),
            (b"*/*", None),
            (b"*a*", None),
            (b"# a**\n", None),
            (b"[:", line(ODD_SET)),
            (b"[a[:", line(ODD_SET)),
            (b"[a][:", line(ODD_SET)),
            (b"[[:b ]", line(ODD_SET)),
            (b"[[:alpha]]", line(ODD_SET)),
            (b"[[:Alpha:]]", line(ODD_SET)),
            (b"[[:word:]]", line(ODD_SET)),
            (b"[[:alpha:][:b]", line(ODD_SET)),
            (b"[a-[:alpha:]]", line(ODD_SET)),
            (b"a[:b]", line(ODD_SET)),
            (b"# [[:b ]\n", None),
        ];
        for (bytes, refusal) in either {
            for fold in [false, true] {
                assert_eq!(
                    ignore_file_refusal(bytes, fold),
                    *refusal,
                    "{bytes:?} {fold}"
                );
            }
        }
        let asterisks: &[(&[u8], Option<usize>)] = &[
            (b"a**", Some(1)),
            (b"**a", Some(1)),
            (b"***", Some(1)),
            (b"a/***/b", Some(1)),
            (b"a/**b", Some(1)),
            (b"a**/b", Some(1)),
            (b"** x", Some(1)),
            (b"**/a/**b", Some(1)),
            (b"!a**", Some(1)),
            (b"x\n# a**\nb**\n", Some(3)),
            (b"**", None),
            (b"**  ", None),
            (b"!**", None),
            (b"**/a", None),
            (b"!**/a", None),
            (b"a/**", None),
            (b"a/**/b", None),
            (b"**/a/**/b/**", None),
            (b"a*", None),
            (b"*/*", None),
            (b"*a*", None),
            (b"# a**\n", None),
        ];
        for (bytes, line) in asterisks {
            assert_eq!(odd_asterisks_line(bytes), *line, "{bytes:?}");
            for fold in [false, true] {
                assert_eq!(ignore_file_refusal(bytes, fold), None, "{bytes:?} {fold}");
            }
        }
        let folded: &[(&[u8], Option<&str>)] = &[
            (b"\\", Some(FOLDED_ESCAPE)),
            (b"a\\", Some(FOLDED_ESCAPE)),
            (b"\\A", Some(FOLDED_ESCAPE)),
            (b"a\\Zb", Some(FOLDED_ESCAPE)),
            (b"[a]\\B", Some(FOLDED_ESCAPE)),
            (b"a\\$", None),
            (b"/\\$", None),
            (b"a\\ ", None),
            (b"\\#a", None),
            (b"\\#*\\#", None),
            (b".\\#*", None),
            (b"\\a\\z\\0\\[\\]\\*\\?\\\\", None),
            (b"\\\xc9", Some(FOLDED_BYTE)),
            (b"caf\xc3\xa9", Some(FOLDED_BYTE)),
            (b"[\xc9\xe9]", Some(FOLDED_BYTE)),
            (b"\\A\xc9", Some(FOLDED_BYTE)),
            (b"\xde", Some(FOLDED_BYTE)),
            (b"\xc0", Some(FOLDED_BYTE)),
            // The bytes of Chinese, Japanese and Korean in UTF-8, and the
            // sign of multiplication, are folded by neither.
            (b"\xd7", None),
            (b"\xdf", None),
            (b"a\x80\n", None),
            (b"\xef\xbb\xbf\x80\n", None),
            (b"a\n!*\xe3\x81\x82\n", None),
            (b"\xe4\xb8\xad\xe6\x96\x87*.txt", None),
            (b"[a-\xff]", None),
            (b"# caf\xc3\xa9\na\n", None),
            (b"a\x7f", None),
            (b"[A]", Some(FOLDED_CLASS)),
            (b"[Dd]esktop.ini", None),
            (b"[dD]", None),
            (b"[Dd]E", None),
            (b"[Dde]", None),
            (b"[DdE]", Some(FOLDED_CLASS)),
            (b"[!Dd]", None),
            (b"[^Dd]", None),
            (b"[!D]", Some(FOLDED_CLASS)),
            (b"[a]B", None),
            (b"B[a]", None),
            (b"[", None),
            (b"[a", None),
            (b"[A", None),
            (b"[]", None),
            (b"[a]", None),
            (b"[]a]", None),
            (b"[]A]", Some(FOLDED_CLASS)),
            (b"aB", None),
            (b"A-b", None),
            (b"*.py[cod]", None),
            (b"[!a]", None),
            (b"[[:alpha:]]", Some(FOLDED_CLASS)),
            (b"[x[:digit:][:xdigit:]]", Some(FOLDED_CLASS)),
            (b"[a:]", None),
            (b"[a-c]", None),
            (b"[a-a]", None),
            (b"[0-9]", None),
            (b"[a-cx-z0-3]", None),
            (b"[A-Z]", None),
            (b"[A-C]", None),
            (b"[!A-C]", None),
            (b"[A-Ca-c]", None),
            (b"[A-Cx]", None),
            (b"[A-CX]", Some(FOLDED_CLASS)),
            (b"[a-Z]", Some(FOLDED_CLASS)),
            (b"[A-z]", Some(FOLDED_CLASS)),
            (b"[A-c]", Some(FOLDED_CLASS)),
            (b"[c-a]", Some(FOLDED_CLASS)),
            (b"[C-A]", Some(FOLDED_CLASS)),
            (b"[9-0]", None),
            (b"[a-9]", None),
            (b"[b-9]", Some(FOLDED_CLASS)),
            (b"[b-A]", Some(FOLDED_CLASS)),
            (b"[0-z]", None),
            (b"[0-Z]", Some(FOLDED_CLASS)),
            (b"[%-a]", Some(FOLDED_CLASS)),
            (b"[a-]", None),
            (b"[-a]", None),
            (b"[A-]", Some(FOLDED_CLASS)),
            (b"[a]-", None),
            (b"-[a]", None),
            (b"[\\a]", None),
            (b"[\\A]", Some(FOLDED_CLASS)),
            (b"[\\Aa]", None),
            (b"[\\]]", None),
            (b"[a\\-c]", None),
            (b"[a-\\c]", None),
            (b"[a-\\C]", Some(FOLDED_CLASS)),
            (b"[\\", None),
            (b"[a]\\", Some(FOLDED_ESCAPE)),
            (b"![Dd]", None),
            (b"![D]", Some(FOLDED_CLASS)),
            (b"[Dd]  ", None),
            (b"a-b[c]", None),
            (b"# [A]\\\n", None),
        ];
        for (bytes, reason) in folded {
            let refusal = reason.map(|reason| (Some(1), reason));
            assert_eq!(ignore_file_refusal(bytes, true), refusal, "{bytes:?}");
            assert_eq!(ignore_file_refusal(bytes, false), None, "{bytes:?}");
        }
        let third = ignore_file_refusal(b"x\n[a-c]\n[c-a]\n", true);
        assert_eq!(third, Some((Some(3), FOLDED_CLASS)));
        for fold in [false, true] {
            let below = DEEPEST_ASTERISKS - 1;
            for (unit, count, reason) in [
                (&b"*a"[..], below, None),
                (b"*a", below + 1, Some(MANY_ASTERISKS)),
                (b"?*", below + 1, Some(MANY_ASTERISKS)),
                (b"*/", below + 1, Some(MANY_ASTERISKS)),
                (b"\\*", below + 1, Some(MANY_ASTERISKS)),
                (b"**/", below / 2, None),
                (b"**/", below / 2 + 1, Some(MANY_ASTERISKS)),
            ] {
                let refusal = reason.map(|reason| (Some(1), reason));
                let mut file = [&unit.repeat(count)[..], b"y\n"].concat();
                assert_eq!(
                    ignore_file_refusal(&file, fold),
                    refusal,
                    "{unit:?} {count}"
                );
                file.splice(0..0, *b"!");
                assert_eq!(
                    ignore_file_refusal(&file, fold),
                    refusal,
                    "{unit:?} {count}"
                );
                // Lines are counted one by one, and a comment is none.
                let lines = [&b"*a\n"[..]].concat().repeat(count);
                assert_eq!(ignore_file_refusal(&lines, fold), None);
                file.splice(0..0, *b"#");
                assert_eq!(ignore_file_refusal(&file, fold), None);
            }
        }
        let largest = vec![b'a'; LARGEST_IGNORE as usize];
        assert_eq!(ignore_file_refusal(&largest, false), None);
        let larger = vec![b'a'; LARGEST_IGNORE as usize + 1];
        let refused = ignore_file_refusal(&larger, false);
        assert!(matches!(refused, Some((None, _))), "{refused:?}");
    }

    #[test]
    fn case_is_folded_by_the_library_in_the_c_locale_and_in_utf_8_ones() {
        let sure: &[Option<&[u8]>] = &[
            None,
            Some(b""),
            Some(b"C"),
            Some(b"POSIX"),
            Some(b"UTF-8"),
            Some(b"C.UTF-8"),
            Some(b"en_US.UTF-8"),
            Some(b"zh_CN.utf8"),
            Some(b"tr_TR.UTF-8"),
            Some(b"sr_RS.UTF-8@latin"),
        ];
        for name in sure {
            for fold in [false, true] {
                assert!(character_type_refusal(fold, *name).is_ok(), "{name:?}");
            }
        }
        let unsure: &[&[u8]] = &[
            b"tr_TR.ISO8859-9",
            b"en_US.ISO8859-1",
            b"en_US",
            b"ru_RU.KOI8-R",
            b"zh_CN.GBK",
            b"utf8",
            b"c",
            b"en_US.UTF-8.x",
            b"en_US.UTF-16",
            b"de_DE@euro",
            b"\xff",
        ];
        for name in unsure {
            assert!(
                character_type_refusal(false, Some(name)).is_ok(),
                "{name:?}"
            );
            let refused = character_type_refusal(true, Some(name)).unwrap_err();
            assert!(refused.to_string().starts_with(UNSUPPORTED), "{refused}");
        }
    }

    #[test]
    fn lines_are_cut_and_counted_as_git_does() {
        let lines = |bytes: &'static [u8]| ignore_lines(bytes).collect::<Vec<_>>();
        let plain = |line: &'static [u8]| (line, false);
        assert_eq!(lines(b""), []);
        assert_eq!(lines(b"\n"), [plain(b"")]);
        assert_eq!(lines(b"a"), [plain(b"a")]);
        assert_eq!(lines(b"a\n"), [plain(b"a")]);
        assert_eq!(lines(b"a\n\nb"), [plain(b"a"), plain(b""), plain(b"b")]);
        let cut: (&[u8], bool) = (b"a", true);
        assert_eq!(lines(b"a\r\nb\n"), [cut, plain(b"b")]);
        assert_eq!(lines(b"a\r\r\n"), [(&b"a\r"[..], true)]);
        assert_eq!(lines(b"\r\n"), [(&b""[..], true)]);
        assert_eq!(lines(b"\xef\xbb\xbfa\n"), [plain(b"a")]);
        assert_eq!(lines(b"\xef\xbb\xbf"), []);
        // `git` ends the file with a line feed before it cuts it.
        assert_eq!(lines(b"a\r"), [cut]);
        assert_eq!(lines(b"a\n\r"), [plain(b"a"), (&b""[..], true)]);
        assert_eq!(
            lines(b"a\n\xef\xbb\xbfb\n"),
            [plain(b"a"), plain(b"\xef\xbb\xbfb")]
        );
    }
}
