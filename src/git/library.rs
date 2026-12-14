//! Local read-only queries answered by the Git library instead of a `git`
//! process. A body here returns a value only when it is the one `git` would
//! print; everything else is a [`Doubt`], and the caller then runs `git`.
//!
//! A repository is opened for one call and dropped with it, as a `git`
//! process would be: no handle is kept, so nothing read here can be stale and
//! nothing is shared between threads.

use std::borrow::Cow;
use std::cell::{Cell, OnceCell, RefCell};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::OnceLock;

use super::facts::{Facts, IgnoreSettings, Reads};

/// Why the library does not answer. It is never shown to the user: the answer
/// and any error then come from `git`.
#[derive(Debug, Clone, Copy)]
pub(super) struct Doubt(pub(super) &'static str);

impl<E: std::error::Error> From<E> for Doubt {
    fn from(_: E) -> Self {
        Self("the library reported an error")
    }
}

pub(super) type Answer<T> = Result<T, Doubt>;

fn doubt<T>(reason: &'static str) -> Answer<T> {
    Err(Doubt(reason))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Purpose {
    /// Objects are read as `git` shows them, so a repository with replace
    /// refs is left to `git`.
    Replaced,
    /// Objects are read as stored, as with `git --no-replace-objects`.
    Unreplaced,
}

pub(super) struct Repo {
    inner: gix::Repository,
    root: PathBuf,
    /// Why a pack did not pass [`packs_are_sound`], once that was asked.
    packs_unsound: OnceCell<Option<&'static str>>,
    /// The packed refs as this call last read them.
    packed: RefCell<Option<Rc<Packed>>>,
    /// Orders the reads of ref files within this call.
    clock: Cell<u64>,
    /// When each name was first found to have no loose file.
    missed: RefCell<HashMap<String, u64>>,
    /// Whether an answer needs the repository to have no replace ref.
    replaced: bool,
}

/// Variables that cannot change what a read answers. Any other `GIT_` name,
/// also one this list has never heard of, leaves the query to `git`: the
/// library reads none of them.
const HARMLESS_PREFIXES: &[&str] = &[
    "GIT_TRACE",
    "GIT_AUTHOR_",
    "GIT_COMMITTER_",
    "GIT_SSH",
    "GIT_HTTP_",
    "GIT_SSL_",
];
const HARMLESS: &[&str] = &[
    "GIT_ASKPASS",
    "GIT_TERMINAL_PROMPT",
    "GIT_EDITOR",
    "GIT_SEQUENCE_EDITOR",
    "GIT_PAGER",
    "GIT_CURL_VERBOSE",
    "GIT_PROGRESS_DELAY",
    "GIT_FLUSH",
    "GIT_OPTIONAL_LOCKS",
    "GIT_DEFAULT_HASH",
    "GIT_DEFAULT_REF_FORMAT",
];

/// The size from which `git` itself treats a file as big
/// (`core.bigFileThreshold`).
const LARGEST_OBJECT: usize = 512 * 1024 * 1024;

const ENVIRONMENT: &str = "a Git environment variable is set";

fn unsupported_variable(names: impl Iterator<Item = OsString>) -> Option<&'static str> {
    for name in names {
        let harmless = match name.to_str() {
            Some(name) => {
                !name.starts_with("GIT_")
                    || HARMLESS.contains(&name)
                    || HARMLESS_PREFIXES
                        .iter()
                        .any(|prefix| name.starts_with(prefix))
            }
            None => !name.as_encoded_bytes().starts_with(b"GIT_"),
        };
        if !harmless {
            return Some(ENVIRONMENT);
        }
    }
    None
}

/// The verdict on this process's environment, which it never changes.
pub(super) fn environment() -> Option<&'static str> {
    static VERDICT: OnceLock<Option<&'static str>> = OnceLock::new();
    *VERDICT.get_or_init(|| unsupported_variable(std::env::vars_os().map(|(name, _)| name)))
}

impl Repo {
    /// Opens the checkout at `root` reading only the repository's own
    /// configuration. Whatever `git` would take from elsewhere, or would
    /// treat in a way the library does not, is a doubt.
    pub(super) fn open(root: &Path, purpose: Purpose) -> Answer<Self> {
        if let Some(reason) = environment() {
            return doubt(reason);
        }
        // Every `git` gets the root as text, and fails for another one.
        if root.to_str().is_none() {
            return doubt("the root is not text");
        }
        // Without it `git` searches upwards, or is in a bare repository
        // where `safe.bareRepository` decides.
        let entry = root.join(".git");
        let Ok(entry_kind) = entry.metadata() else {
            return doubt("no .git entry in the root");
        };
        // The index of a damaged pack can name a place where the library
        // reads any size at all for an object, and it would fill that much
        // memory before it finds out. Larger objects are left to `git`.
        let limit = format!("gitoxide.objects.allocLimit={LARGEST_OBJECT}");
        let Ok(mut inner) = gix::open::Options::isolated()
            .strict_config(true)
            .config_overrides([limit])
            .open(root)
        else {
            return doubt("the library cannot open the repository");
        };
        if !is_root(inner.workdir(), root) {
            return doubt("the work tree is not the root");
        }
        // `git` refuses a repository of another user unless `safe.directory`
        // names it, and that key is not in the repository's own file.
        let owned =
            |path: &Path| gix::sec::identity::is_path_owned_by_current_user(path).unwrap_or(false);
        if inner.git_dir_trust() != gix::sec::Trust::Full
            || !owned(root)
            || (entry_kind.is_file() && !owned(&entry))
        {
            return doubt("ownership");
        }
        check_config(&inner)?;
        // `git` takes a directory for a repository only when its `HEAD`
        // names a ref below `refs/` or holds an id; the library opens it
        // whatever `HEAD` holds.
        let head = inner.git_dir().join("HEAD");
        let content = match head.symlink_metadata() {
            Ok(entry) if entry.is_file() => std::fs::read(&head).ok(),
            _ => None,
        };
        let hex = inner.object_hash().len_in_hex();
        match content.and_then(|content| parse_loose(&content, hex)) {
            Some(Loose::Id(_)) => {}
            Some(Loose::Symbolic(target)) if target.starts_with("refs/") => {}
            _ => return doubt("HEAD is not one the library vouches for"),
        }
        let common = inner.common_dir();
        if !common.join("objects").is_dir() || !common.join("refs").is_dir() {
            return doubt("no objects or no refs directory");
        }
        if !matches!(common.join("reftable").try_exists(), Ok(false)) {
            return doubt("reftable directory");
        }
        if !matches!(common.join("info/grafts").try_exists(), Ok(false)) {
            return doubt("grafts file");
        }
        shallow_file_is_sound(&common.join("shallow"), hex)?;
        // `git` follows a chain of alternates for a few stores only and
        // reads the file of a borrowed store by rules of its own. One
        // level is read alike.
        if !matches!(
            common.join("objects/info/alternates").try_exists(),
            Ok(false)
        ) {
            for store in inner.objects.store_ref().alternate_db_paths()? {
                if !matches!(store.join("info/alternates").try_exists(), Ok(false)) {
                    return doubt("nested alternates");
                }
            }
        }
        // The library's own list of replace refs is read in an order that
        // can miss one while `git` packs the refs, so it is never used.
        inner.objects.ignore_replacements = true;
        let repo = Self {
            inner,
            root: root.to_path_buf(),
            packs_unsound: OnceCell::new(),
            packed: RefCell::new(None),
            clock: Cell::new(0),
            missed: RefCell::new(HashMap::new()),
            replaced: purpose == Purpose::Replaced,
        };
        // Without a replace ref `core.useReplaceRefs`, wherever it is set,
        // changes nothing. Replace refs are looked for as `git` reads refs,
        // the loose files first and the packed file after them:
        // `git pack-refs` writes the packed file before it removes the
        // loose ones, so in this order a ref that exists is found.
        if repo.replaced {
            match std::fs::read_dir(repo.inner.common_dir().join("refs/replace")) {
                Ok(mut entries) => {
                    if entries.next().is_some() {
                        return doubt(REPLACE_REFS);
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => return doubt(REPLACE_REFS),
            }
        }
        Ok(repo)
    }

    /// The second half of the look for replace refs, to be passed before an
    /// object is read and before an answer leaves: no packed ref is one.
    /// Any reading of the packed refs in this call came after the look at
    /// the loose files.
    pub(super) fn no_replace_refs(&self) -> Answer<()> {
        if self.replaced && self.packed_since(0)?.replace {
            return doubt(REPLACE_REFS);
        }
        Ok(())
    }

    /// The configuration files of this repository that `git` reads.
    pub(super) fn config_files(&self) -> Vec<PathBuf> {
        let (own, common) = (self.inner.git_dir(), self.inner.common_dir());
        vec![
            common.join("config"),
            common.join("config.worktree"),
            own.join("config.worktree"),
        ]
    }

    /// The directory the repository shares with its linked checkouts.
    pub(super) fn common_dir(&self) -> &Path {
        self.inner.common_dir()
    }

    pub(super) fn hex_length(&self) -> usize {
        self.inner.object_hash().len_in_hex()
    }

    #[cfg(test)]
    pub(super) fn object_format(&self) -> Answer<&'static str> {
        match self.inner.object_hash() {
            gix::hash::Kind::Sha1 => Ok("sha1"),
            gix::hash::Kind::Sha256 => Ok("sha256"),
            _ => doubt("object format"),
        }
    }
}

const REPLACE_REFS: &str = "replace refs";
const MISSING: &str = "the library does not find the object";
const LARGE_OBJECT: &str = "the kind of a large object";

/// To know the kind of an object the library reads all of it and hashes
/// it, where `git` reads its header. Above this size that is left to `git`.
const KIND_WHOLE: u64 = 1024 * 1024;

/// `git` reads the `shallow` file when it parses a commit and fails on a
/// line that is no object id. A file of full ids, one a line, is read alike.
fn shallow_file_is_sound(file: &Path, hex: usize) -> Answer<()> {
    const UNSOUND: &str = "a shallow file the library does not vouch for";
    let content = match std::fs::read(file) {
        Ok(content) => content,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(_) => return doubt(UNSOUND),
    };
    let Some(lines) = content.strip_suffix(b"\n") else {
        return if content.is_empty() {
            Ok(())
        } else {
            doubt(UNSOUND)
        };
    };
    if lines
        .split(|byte| *byte == b'\n')
        .all(|line| lower_hex(line, hex))
    {
        Ok(())
    } else {
        doubt(UNSOUND)
    }
}
const UNSOUND_PACK: &str = "a pack does not match its index";

fn kind_name(kind: gix::objs::Kind) -> &'static str {
    match kind {
        gix::objs::Kind::Blob => "blob",
        gix::objs::Kind::Tree => "tree",
        gix::objs::Kind::Commit => "commit",
        gix::objs::Kind::Tag => "tag",
    }
}

impl Repo {
    /// The library panics when it is asked for an id of the other length;
    /// `git` reports such an object as missing.
    fn id(&self, hex: &str) -> Answer<gix::ObjectId> {
        let id = gix::ObjectId::from_hex(hex.as_bytes())?;
        if id.kind() != self.inner.object_hash() {
            return doubt("object id of the other format");
        }
        Ok(id)
    }

    /// The kind of an object, known once its content hashes to the id: the
    /// index of a pack may name a place where another object is, or none,
    /// and what `git` makes of that place is for `git` to say.
    pub(super) fn object_kind(&self, hex: &str) -> Answer<&'static str> {
        self.no_replace_refs()?;
        let id = self.id(hex)?;
        let Some(header) = self.inner.try_find_header(id)? else {
            return doubt(MISSING);
        };
        if header.size() > KIND_WHOLE {
            return doubt(LARGE_OBJECT);
        }
        match self.inner.try_find_object(id)? {
            Some(object) => {
                self.vouch_content(&id, object.kind, &object.data)?;
                Ok(kind_name(object.kind))
            }
            None => doubt(MISSING),
        }
    }

    /// The kind and the body of an object.
    pub(super) fn object(&self, hex: &str) -> Answer<(&'static str, Vec<u8>)> {
        self.no_replace_refs()?;
        let id = self.id(hex)?;
        match self.inner.try_find_object(id)? {
            Some(object) => {
                self.vouch_content(&id, object.kind, &object.data)?;
                Ok((kind_name(object.kind), object.detach().data))
            }
            None => doubt(MISSING),
        }
    }

    /// Hands each blob to `visit` in order, under its id in lower case, and
    /// returns the first error of `visit`. `visited` counts the blobs handed
    /// over, also when a doubt ends the call early.
    pub(super) fn visit_blobs(
        &self,
        ids: &[&String],
        visited: &mut usize,
        visit: &mut impl FnMut(&str, &[u8]) -> crate::error::Result<()>,
    ) -> Answer<crate::error::Result<()>> {
        self.no_replace_refs()?;
        for hex in ids {
            let id = self.id(hex)?;
            let Some(object) = self.inner.try_find_object(id)? else {
                return doubt(MISSING);
            };
            if object.kind != gix::objs::Kind::Blob {
                return doubt("the object is not a blob");
            }
            self.vouch_content(&id, object.kind, &object.data)?;
            let outcome = visit(&id.to_hex().to_string(), &object.data);
            *visited += 1;
            if outcome.is_err() {
                return Ok(outcome);
            }
        }
        Ok(Ok(()))
    }

    /// The object directories of the repository, when every pack in them
    /// passes the checks `git` makes when it opens one.
    fn sound_packs(&self) -> Answer<Vec<PathBuf>> {
        let store = self.inner.objects.store_ref();
        let mut directories = vec![store.path().to_path_buf()];
        directories.extend(store.alternate_db_paths()?);
        let hash = self.inner.object_hash();
        let unsound = self.packs_unsound.get_or_init(|| {
            directories
                .iter()
                .find_map(|directory| packs_are_sound(&directory.join("pack"), hash).err())
                .map(|doubt| doubt.0)
        });
        match unsound {
            Some(reason) => doubt(reason),
            None => Ok(directories),
        }
    }

    fn vouch_content(&self, id: &gix::oid, kind: gix::objs::Kind, data: &[u8]) -> Answer<()> {
        self.vouch(id, kind, data.len() as u64, Some(data))
    }

    /// Whether `git` would say of this object what the library has read.
    /// The library is less strict than `git` with a damaged store: it reads
    /// a pack that `git` refuses, and from a loose object it takes as many
    /// bytes as the header announces without looking at the checksum that
    /// ends the stream or at what follows. So every pack has to pass the
    /// checks `git` makes when it opens one, a loose file of the object has
    /// to be one whole stream that hashes to the id, and content the library
    /// hands out has to hash to the id wherever it came from.
    fn vouch(
        &self,
        id: &gix::oid,
        kind: gix::objs::Kind,
        size: u64,
        data: Option<&[u8]>,
    ) -> Answer<()> {
        let directories = self.sound_packs()?;
        let hex = id.to_hex().to_string();
        let header = format!("{} {size}\0", kind_name(kind));
        let Some(length) = usize::try_from(size)
            .ok()
            .and_then(|size| size.checked_add(header.len()))
        else {
            return doubt("object size");
        };
        let mut hashed = false;
        for directory in directories {
            let file = match std::fs::read(directory.join(&hex[..2]).join(&hex[2..])) {
                Ok(file) => file,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(_) => return doubt("a loose object cannot be read"),
            };
            // One byte more than the object needs shows a longer stream.
            let mut inflated = vec![0; length + 1];
            let (status, consumed, written) =
                gix::zlib::Inflate::default().once(&file, &mut inflated)?;
            inflated.truncate(written);
            let mut hasher = gix::hash::hasher(id.kind());
            hasher.update(&inflated);
            if status != gix::zlib::Status::StreamEnd
                || consumed != file.len()
                || written != length
                || !inflated.starts_with(header.as_bytes())
                || data.is_some_and(|data| data != &inflated[header.len()..])
                || hasher.try_finalize()? != id
            {
                return doubt("a damaged loose object");
            }
            hashed = true;
        }
        if let Some(data) = data
            && !hashed
            && gix::objs::compute_hash(id.kind(), kind, data)? != id
        {
            return doubt("the content does not hash to the id");
        }
        Ok(())
    }
}

const CHECKED_INPUT: &str = "an object git checks before it takes it";
const LARGE_WRITE: &str = "a large object to write";
const STORED_ELSEWHERE: &str = "the object is in a pack or in a borrowed store";
const UNWRITTEN: &str = "the library cannot write the object";
const UNFRESHENED: &str = "the library cannot freshen the object";

/// Far below the size from which `git` writes a blob into a pack.
const LARGEST_WRITE: usize = 32 * 1024 * 1024;

/// What the library did with a write it had begun. A doubt is for before
/// the first byte only: once the library writes, `git` is not asked to do
/// the same again.
pub(super) enum Outcome<T> {
    Done(T),
    /// Why what was written cannot be reported as done.
    Failed(String),
}

/// `<name> <<email>> <seconds> <zone>` in the one form `git` takes without
/// a complaint whatever its version.
fn plain_ident(ident: &[u8]) -> bool {
    let Some((name, rest)) = split_at_text(ident, b" <") else {
        return false;
    };
    let Some((email, rest)) = split_at_text(rest, b"> ") else {
        return false;
    };
    let Some((seconds, zone)) = split_at_text(rest, b" ") else {
        return false;
    };
    let named = |byte: &u8| byte.is_ascii_alphanumeric() || b"._ -".contains(byte);
    let mailed = |byte: &u8| byte.is_ascii_alphanumeric() || b"._@-".contains(byte);
    !name.is_empty()
        && name.iter().all(named)
        && name[0] != b' '
        && name[name.len() - 1] != b' '
        && !email.is_empty()
        && email.iter().all(mailed)
        && !seconds.is_empty()
        && seconds.len() <= 12
        && seconds.iter().all(u8::is_ascii_digit)
        && (seconds[0] != b'0' || seconds.len() == 1)
        && zone.len() == 5
        && matches!(zone[0], b'+' | b'-')
        && zone[1..].iter().all(u8::is_ascii_digit)
}

fn split_at_text<'a>(bytes: &'a [u8], mark: &[u8]) -> Option<(&'a [u8], &'a [u8])> {
    let at = bytes.windows(mark.len()).position(|part| part == mark)?;
    Some((&bytes[..at], &bytes[at + mark.len()..]))
}

/// The kind of an object `git hash-object` takes as it is. `git` checks a
/// tree and a commit as `fsck` does, in strict mode, and those checks
/// differ between its versions; one shape of each is known to pass: a tree
/// of one regular file with a plain name, and a commit without parents
/// that has nothing but a tree, an author, a committer and a message.
fn hashable(kind: &str, bytes: &[u8], hex: usize) -> Answer<gix::objs::Kind> {
    let raw = hex / 2;
    match kind {
        "blob" => Ok(gix::objs::Kind::Blob),
        "tree" => {
            let entry = bytes.strip_prefix(b"100644 ").and_then(|rest| {
                let end = rest.iter().position(|byte| *byte == 0)?;
                Some((&rest[..end], &rest[end + 1..]))
            });
            match entry {
                Some((name, id))
                    if name.first().is_some_and(u8::is_ascii_alphanumeric)
                        && name
                            .iter()
                            .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(byte))
                        && id.len() == raw
                        && id.iter().any(|byte| *byte != 0) =>
                {
                    Ok(gix::objs::Kind::Tree)
                }
                _ => doubt(CHECKED_INPUT),
            }
        }
        "commit" => {
            let mut rest = bytes;
            let mut line = |start: &[u8]| {
                let line = rest.strip_prefix(start)?;
                let end = line.iter().position(|byte| *byte == b'\n')?;
                rest = &line[end + 1..];
                Some(&line[..end])
            };
            let (tree, author, committer) = (line(b"tree "), line(b"author "), line(b"committer "));
            let message = rest.strip_prefix(b"\n");
            match (tree, author, committer, message) {
                (Some(tree), Some(author), Some(committer), Some(message))
                    if lower_hex(tree, hex)
                        && tree.iter().any(|byte| *byte != b'0')
                        && plain_ident(author)
                        && plain_ident(committer)
                        && !message.contains(&0) =>
                {
                    Ok(gix::objs::Kind::Commit)
                }
                _ => doubt(CHECKED_INPUT),
            }
        }
        _ => doubt(CHECKED_INPUT),
    }
}

impl Repo {
    /// The id `git hash-object -t <kind>` gives the bytes.
    pub(super) fn object_id(&self, kind: &str, bytes: &[u8]) -> Answer<String> {
        let kind = hashable(kind, bytes, self.hex_length())?;
        let id = gix::objs::compute_hash(self.inner.object_hash(), kind, bytes)?;
        Ok(id.to_hex().to_string())
    }

    /// Stores the bytes as a loose object, as `git hash-object -w` does
    /// where it neither syncs nor packs what it writes.
    pub(super) fn write_object(
        &self,
        kind: &str,
        bytes: &[u8],
        facts: &Facts,
    ) -> Answer<Outcome<String>> {
        let kind = hashable(kind, bytes, self.hex_length())?;
        if bytes.len() > LARGEST_WRITE {
            return doubt(LARGE_WRITE);
        }
        facts.unsynced()?;
        facts.own_store_settings(&self.inner.common_dir().join("config"))?;
        // What would keep the object from being read back is asked first.
        self.sound_packs()?;
        let id = gix::objs::compute_hash(self.inner.object_hash(), kind, bytes)?;
        let hex = id.to_hex().to_string();
        match gix::prelude::Header::try_header(&self.inner.objects, &id)? {
            None => {
                // The library writes a temporary file and renames it, so
                // after an error the object is not there and `git` may
                // write it.
                let written = gix::objs::Write::write_buf(&self.inner.objects, kind, bytes);
                let Ok(written) = written else {
                    return doubt(UNWRITTEN);
                };
                #[cfg(test)]
                super::after_object_write(
                    &self
                        .inner
                        .objects
                        .store_ref()
                        .path()
                        .join(&hex[..2])
                        .join(&hex[2..]),
                );
                let unreadable = || {
                    Outcome::Failed(format!(
                        "object {hex} written by the Git library cannot be read back"
                    ))
                };
                if written != id {
                    return Ok(unreadable());
                }
                Ok(match self.read(id) {
                    Ok((found, stored)) if found == kind && stored == bytes => Outcome::Done(hex),
                    _ => unreadable(),
                })
            }
            // `git` gives an object it is asked to write again the time
            // of now, which keeps it from a prune that has begun.
            Some(gix::odb::find::Header::Loose { .. }) => {
                let own = self.inner.objects.store_ref().path();
                let file = own.join(&hex[..2]).join(&hex[2..]);
                match file.symlink_metadata() {
                    Ok(entry) if entry.is_file() => {}
                    _ => return doubt(STORED_ELSEWHERE),
                }
                // What `git` says of a file that does not hold the object
                // is for `git` to say.
                match self.read(id)? {
                    (found, stored) if found == kind && stored == bytes => {}
                    _ => return doubt(UNFRESHENED),
                }
                // The file is read-only; its owner may still set its times.
                let Ok(opened) = std::fs::File::open(&file) else {
                    return doubt(UNFRESHENED);
                };
                let now = std::time::SystemTime::now();
                let times = std::fs::FileTimes::new()
                    .set_accessed(now)
                    .set_modified(now);
                if opened.set_times(times).is_err() {
                    return doubt(UNFRESHENED);
                }
                Ok(Outcome::Done(hex))
            }
            Some(_) => doubt(STORED_ELSEWHERE),
        }
    }
}

const NOT_A_REF: &str = "not a full ref name";
const BROKEN_REF: &str = "a ref file the library does not vouch for";
const REF_DISAGREES: &str = "two readings of a ref disagree";
const PACKED_REFS: &str = "a packed-refs file the library does not vouch for";
const NO_REF: &str = "the library does not find the ref";
const DEEP: &str = "a chain of symbolic refs is too long";
const NOT_A_BRANCH: &str = "HEAD does not name a branch";
const AMBIGUOUS: &str = "the branch name may be ambiguous";

/// `git` reads at most this many refs to resolve one name.
const CHAIN: usize = 5;

/// What a loose ref file holds: an object id in lower case, or the name of
/// another ref.
#[derive(Debug, PartialEq, Eq)]
enum Loose {
    Id(String),
    Symbolic(String),
}

/// Where a chain of symbolic refs that starts at a name ends.
enum End {
    /// The name has no loose file, so it is no symbolic ref.
    Missing,
    Direct,
    /// The last name in the chain, which may not exist.
    Symbolic(String),
}

/// `HEAD` or a full name below `refs/`, spelled as `git` would look it up.
fn ref_name(name: &str) -> Answer<()> {
    if name != "HEAD" && !(name.starts_with("refs/") && valid_ref_name(name)) {
        return doubt(NOT_A_REF);
    }
    plain(name)
}

fn lower_hex(bytes: &[u8], length: usize) -> bool {
    bytes.len() == length
        && bytes
            .iter()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

/// The content of a loose ref file when `git` and the library read it alike.
/// They differ on what may follow an id or a target, so only the plain forms
/// are taken: an id followed by nothing or by white space, and `ref: ` with
/// a name and at most a line end.
fn parse_loose(content: &[u8], hex: usize) -> Option<Loose> {
    if let Some(target) = content.strip_prefix(b"ref: ") {
        let target = target.strip_suffix(b"\n").unwrap_or(target);
        return Some(Loose::Symbolic(
            std::str::from_utf8(target).ok()?.to_owned(),
        ));
    }
    let id = content.get(..hex)?;
    if !id.iter().all(u8::is_ascii_hexdigit)
        || !matches!(content.get(hex), None | Some(b' ' | b'\t' | b'\n' | b'\r'))
    {
        return None;
    }
    Some(Loose::Id(
        std::str::from_utf8(id).ok()?.to_ascii_lowercase(),
    ))
}

/// A packed-refs file read once: its bytes, checked, and where its records
/// are.
struct Packed {
    content: Vec<u8>,
    /// The start of each record's line, in ascending order of the names.
    records: Vec<usize>,
    /// The library's reading of the same bytes; none for no file.
    theirs: Option<gix::refs::packed::Buffer>,
    /// Whether a record is a replace ref.
    replace: bool,
    /// When the file was read.
    taken: u64,
}

impl Packed {
    fn name(&self, record: usize, hex: usize) -> &[u8] {
        let rest = &self.content[record + hex + 1..];
        let end = rest.iter().position(|byte| *byte == b'\n');
        &rest[..end.unwrap_or(rest.len())]
    }

    /// The id of the record of exactly this name.
    fn find(&self, name: &[u8], hex: usize) -> Option<String> {
        let at = self
            .records
            .binary_search_by(|record| self.name(*record, hex).cmp(name))
            .ok()?;
        let record = self.records[at];
        std::str::from_utf8(&self.content[record..record + hex])
            .ok()
            .map(str::to_owned)
    }
}

/// Where the records of a packed-refs file start, when every line of the
/// file is one `git` writes: an optional header, then records in ascending
/// order of their names, each optionally followed by the peeled id. `git`
/// fails on some damaged files, sorts others and reads some differently
/// from the library, so any other file is a doubt.
fn packed_records(content: &[u8], hex: usize) -> Answer<Vec<usize>> {
    let Some(lines) = content.strip_suffix(b"\n") else {
        return if content.is_empty() {
            Ok(Vec::new())
        } else {
            doubt(PACKED_REFS)
        };
    };
    let mut records = Vec::new();
    let mut previous: Option<&[u8]> = None;
    let mut peelable = false;
    let mut start = 0;
    for (index, line) in lines.split(|byte| *byte == b'\n').enumerate() {
        let at = start;
        start += line.len() + 1;
        if line.iter().any(|byte| *byte < 0x20 || *byte == 0x7f) {
            return doubt(PACKED_REFS);
        }
        if index == 0 && line.starts_with(b"# pack-refs with: ") {
            continue;
        }
        if let Some(peeled) = line.strip_prefix(b"^") {
            if !peelable || !lower_hex(peeled, hex) {
                return doubt(PACKED_REFS);
            }
            peelable = false;
            continue;
        }
        let Some((id, [b' ', record @ ..])) = line.split_at_checked(hex) else {
            return doubt(PACKED_REFS);
        };
        if !lower_hex(id, hex) || record.is_empty() || previous.is_some_and(|name| name >= record) {
            return doubt(PACKED_REFS);
        }
        records.push(at);
        previous = Some(record);
        peelable = true;
    }
    Ok(records)
}

impl Repo {
    fn tick(&self) -> u64 {
        self.clock.set(self.clock.get() + 1);
        self.clock.get()
    }

    /// The file a loose ref of this name is, in this checkout: `HEAD` and
    /// three hierarchies belong to the checkout, all else to the repository.
    fn loose_path(&self, name: &str) -> PathBuf {
        let own = name == "HEAD"
            || ["refs/bisect/", "refs/worktree/", "refs/rewritten/"]
                .iter()
                .any(|prefix| name.starts_with(prefix));
        let base = if own {
            self.inner.git_dir()
        } else {
            self.inner.common_dir()
        };
        base.join(name)
    }

    /// The loose ref of exactly this name; `None` when there is no such
    /// file. The file is read here and by the library, which parse it
    /// independently, and only what both read is an answer.
    fn loose(&self, name: &str) -> Answer<Option<Loose>> {
        ref_name(name)?;
        let path = self.loose_path(name);
        let own = match path.symlink_metadata() {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            // A directory holds refs below this name; `git` then looks
            // among the packed refs as for a missing file.
            Ok(entry) if entry.is_dir() => None,
            // `git` may read a symbolic link as a symbolic ref.
            Ok(entry) if entry.is_file() => {
                let Ok(content) = std::fs::read(&path) else {
                    return doubt(BROKEN_REF);
                };
                match parse_loose(&content, self.hex_length()) {
                    Some(Loose::Symbolic(target)) => {
                        ref_name(&target)?;
                        Some(Loose::Symbolic(target))
                    }
                    Some(id) => Some(id),
                    None => return doubt(BROKEN_REF),
                }
            }
            _ => return doubt(BROKEN_REF),
        };
        // The library also tries other names when this one has no file.
        let theirs = match self.inner.refs.try_find_loose(name)? {
            Some(found) if found.name.as_bstr() != name => return doubt(REF_DISAGREES),
            Some(found) => Some(match found.target {
                gix::refs::Target::Object(id) => Loose::Id(id.to_hex().to_string()),
                gix::refs::Target::Symbolic(target) => {
                    Loose::Symbolic(target.as_bstr().to_string())
                }
            }),
            None => None,
        };
        if own != theirs {
            return doubt(REF_DISAGREES);
        }
        if own.is_none() {
            let now = self.tick();
            self.missed
                .borrow_mut()
                .entry(name.to_owned())
                .or_insert(now);
        }
        Ok(own)
    }

    /// The packed refs, read and checked after the moment `since`. The file
    /// is large in a repository with many refs, so one reading serves every
    /// question of this call that it may answer.
    fn packed_since(&self, since: u64) -> Answer<Rc<Packed>> {
        if let Some(packed) = self.packed.borrow().as_ref()
            && packed.taken > since
        {
            return Ok(Rc::clone(packed));
        }
        let taken = self.tick();
        let (content, theirs) = match std::fs::read(self.inner.refs.packed_refs_path()) {
            Ok(content) => {
                let hash = self.inner.object_hash();
                let theirs = gix::refs::packed::Buffer::from_bytes(&content, hash)?;
                (content, Some(theirs))
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => (Vec::new(), None),
            Err(_) => return doubt(PACKED_REFS),
        };
        let hex = self.hex_length();
        let records = packed_records(&content, hex)?;
        let mut packed = Packed {
            content,
            records,
            theirs,
            replace: false,
            taken,
        };
        packed.replace = packed
            .records
            .iter()
            .any(|record| packed.name(*record, hex).starts_with(b"refs/replace/"));
        let packed = Rc::new(packed);
        *self.packed.borrow_mut() = Some(Rc::clone(&packed));
        Ok(packed)
    }

    /// The id of the packed ref of exactly this name, to be asked only
    /// after [`Self::loose`] found no file: `git pack-refs` writes the
    /// packed file before it removes the loose one, so in this order a ref
    /// that exists is always found. A reading of the file answers only for
    /// names whose loose file was missed before it.
    fn packed(&self, name: &str) -> Answer<Option<String>> {
        ref_name(name)?;
        if name == "HEAD" {
            return doubt(NO_REF);
        }
        let missed = self.missed.borrow().get(name).copied();
        let packed = self.packed_since(missed.unwrap_or(self.clock.get()))?;
        let own = packed.find(name.as_bytes(), self.hex_length());
        let theirs = match &packed.theirs {
            Some(theirs) => theirs
                .try_find(name)?
                .map(|record| record.target.to_string()),
            None => None,
        };
        if own != theirs {
            return doubt(REF_DISAGREES);
        }
        Ok(own)
    }

    /// `git` reads the packed refs for nearly every question about a ref,
    /// also when a loose file answers it, and fails when it cannot. So an
    /// answer found without that file still needs the file to be sound,
    /// whenever in this call it was read.
    fn packed_refs_are_sound(&self) -> Answer<()> {
        self.packed_since(0).map(drop)
    }

    /// Looks for the loose files of the refs among `revisions` before any
    /// of them is resolved, so that one reading of the packed refs answers
    /// for all of them. What is found is asked again by who resolves.
    fn prime(&self, revisions: &[&str]) {
        for revision in revisions {
            if *revision == "HEAD" || revision.starts_with("refs/") {
                let _ = self.chain(revision);
            }
        }
    }

    /// The id a ref resolves to, as `git rev-parse --verify` prints it: a
    /// tag is not peeled and the object is not looked up. A name that
    /// resolves to nothing is a doubt: `git` then tries other names, tells
    /// an unborn `HEAD` from a dangling ref, and says what is absent.
    pub(super) fn ref_id(&self, name: &str) -> Answer<String> {
        let mut name = name.to_owned();
        for _ in 0..CHAIN {
            match self.loose(&name)? {
                Some(Loose::Id(id)) => {
                    self.packed_refs_are_sound()?;
                    return Ok(id);
                }
                Some(Loose::Symbolic(target)) => name = target,
                None => return self.packed(&name)?.ok_or(Doubt(NO_REF)),
            }
        }
        doubt(DEEP)
    }

    fn chain_end(&self, name: &str) -> Answer<End> {
        let end = self.chain(name)?;
        self.packed_refs_are_sound()?;
        Ok(end)
    }

    /// [`Self::chain_end`] without the look at the packed refs.
    fn chain(&self, name: &str) -> Answer<End> {
        let mut last = None;
        let mut name = name.to_owned();
        for _ in 0..CHAIN {
            match self.loose(&name)? {
                Some(Loose::Symbolic(target)) => {
                    last = Some(target.clone());
                    name = target;
                }
                found => {
                    return Ok(match (last, found) {
                        (Some(last), _) => End::Symbolic(last),
                        (None, Some(_)) => End::Direct,
                        (None, None) => End::Missing,
                    });
                }
            }
        }
        doubt(DEEP)
    }

    /// The name a symbolic ref finally points to, whether or not that ref
    /// exists; `None` for a name that is no symbolic ref. A symbolic ref is
    /// always a loose file, so a name without one is none.
    pub(super) fn symbolic_target(&self, name: &str) -> Answer<Option<String>> {
        Ok(match self.chain_end(name)? {
            End::Symbolic(last) => Some(last),
            // A directory without `HEAD` is no repository to `git`.
            End::Missing if name == "HEAD" => return doubt(NO_REF),
            End::Direct | End::Missing => None,
        })
    }

    /// The branch `HEAD` names, as `git symbolic-ref --short` prints it;
    /// `None` for a detached `HEAD`. `git` prints a longer name when the
    /// short one could be read as another ref, so the branch is an answer
    /// only when nothing exists that it could be taken for.
    pub(super) fn current_branch(&self) -> Answer<Option<String>> {
        let target = match self.chain("HEAD")? {
            End::Missing => return doubt(NO_REF),
            End::Direct => {
                self.packed_refs_are_sound()?;
                return Ok(None);
            }
            End::Symbolic(target) => target,
        };
        let Some(branch) = target.strip_prefix("refs/heads/") else {
            return doubt(NOT_A_BRANCH);
        };
        for directory in [self.inner.git_dir(), self.inner.common_dir()] {
            match directory.join(branch).symlink_metadata() {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                _ => return doubt(AMBIGUOUS),
            }
        }
        let candidates = [
            format!("refs/{branch}"),
            format!("refs/tags/{branch}"),
            format!("refs/remotes/{branch}"),
            format!("refs/remotes/{branch}/HEAD"),
        ];
        // Every loose file first: the packed refs are then read once, which
        // also shows them to be sound.
        for candidate in &candidates {
            if self.loose(candidate)?.is_some() {
                return doubt(AMBIGUOUS);
            }
        }
        for candidate in &candidates {
            if self.packed(candidate)?.is_some() {
                return doubt(AMBIGUOUS);
            }
        }
        Ok(Some(branch.to_owned()))
    }
}

const REF_NAMESPACE: &str = "a ref outside refs/heads and refs/remotes";
const ODD_ID: &str = "an object id git reads in its own way";
const SHORT_ZERO: &str = "git takes forty zeros for an absent ref";
const ODD_MESSAGE: &str = "a reflog message git would rewrite or refuse";
const HOOK: &str = "a reference-transaction hook";
const NOT_FOR_A_BRANCH: &str = "a branch holds a commit only";
const SYMBOLIC: &str = "the ref is symbolic";
const UNEXPECTED: &str = "the ref does not hold what is expected";
const HEAD_CHAIN: &str = "HEAD reaches the ref through another symbolic ref";
const HEAD_STATE: &str = "the state of HEAD cannot be told";
const IN_THE_WAY: &str = "a file or a directory is in the way of the ref";
const PACKED_IN_THE_WAY: &str = "a packed ref is in the way of the ref";
const LOCKED: &str = "a lock file of the ref store exists";
const UNLOCKED: &str = "the library cannot lock the ref";
const HEAD_CHANGED: &str = "HEAD changed while the ref was locked";
const REF_CHANGED: &str = "the ref changed before it was locked";
const CLOCK: &str = "the clock is before 1970";
const SAME_THROUGH_HEAD: &str = "HEAD names the ref, which holds the value already";
const UNREADY_LOG: &str = "a reflog of HEAD or of its branch is not there to append to";
const EMPTY_TOP: &str = "no loose ref keeps the directory of the refs";
const MANY_PACKED_REFS: &str = "a large packed-refs file";

/// The library reads the packed refs in full, twice for an update and once
/// of that under the locks; `git` searches the file in place. Above this
/// size the library is the slower one and holds the locks for longer.
pub(super) const LARGEST_PACKED_REFS: u64 = 1024 * 1024;

/// A message `git` writes into a reflog as it is given: `git` turns every
/// run of white space into one space, cuts the ends and refuses an empty
/// message.
fn plain_message(message: &str) -> bool {
    !message.is_empty()
        && !message.starts_with(' ')
        && !message.ends_with(' ')
        && !message.contains("  ")
        && message.bytes().all(|byte| byte >= 0x20 && byte != 0x7f)
}

/// The paths above `path` and below `base`, the nearest first.
fn parents<'a>(path: &'a Path, base: &'a Path) -> impl Iterator<Item = &'a Path> {
    path.ancestors()
        .skip(1)
        .take_while(move |parent| *parent != base && parent.starts_with(base))
}

fn lock_of(path: &Path) -> PathBuf {
    let mut lock = path.as_os_str().to_owned();
    lock.push(".lock");
    PathBuf::from(lock)
}

fn missing(path: &Path) -> bool {
    matches!(path.symlink_metadata(), Err(error) if error.kind() == std::io::ErrorKind::NotFound)
}

/// Where an update of one ref writes.
struct Way {
    /// The loose file of the ref and the file of its reflog, each with the
    /// directory `git` keeps such files below.
    files: [(PathBuf, PathBuf); 2],
    /// The reflogs that have to be there already.
    appended: Vec<PathBuf>,
    locks: Vec<PathBuf>,
}

impl Way {
    /// Whether the two files can be written where they belong: neither is
    /// a directory, also an empty one that `git` would remove, and nothing
    /// above them is a file. For an update through `HEAD` both reflogs
    /// are files that can be opened: the library appends to the one of
    /// `HEAD` first and `git` to the one of the branch, so where the
    /// second cannot be written they would leave different lines behind.
    fn is_clear(&self) -> Answer<()> {
        for log in &self.appended {
            let is_file = log.symlink_metadata().is_ok_and(|entry| entry.is_file());
            if !is_file || std::fs::OpenOptions::new().append(true).open(log).is_err() {
                return doubt(UNREADY_LOG);
            }
        }
        for (file, base) in &self.files {
            match file.symlink_metadata() {
                Ok(entry) if entry.is_file() => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                _ => return doubt(IN_THE_WAY),
            }
            for parent in parents(file, base) {
                match parent.symlink_metadata() {
                    Ok(entry) if entry.is_dir() => break,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    _ => return doubt(IN_THE_WAY),
                }
            }
        }
        Ok(())
    }

    /// Whether a file keeps the directory `top`, which is above the ref
    /// file, from becoming empty. The library removes the directories that
    /// are empty once it gives up a lock, up to `refs`; `git` always keeps
    /// `refs/heads` and `refs/remotes`. So one of the directories from the
    /// ref file up to `top` has to hold something that is not on the way
    /// to the ref file, or the ref file itself.
    fn is_kept(&self, top: &Path) -> Answer<()> {
        let (ref_file, _) = &self.files[0];
        // Compared without case: a file system may fold it.
        let folded = |name: &std::ffi::OsStr| name.to_string_lossy().to_lowercase();
        let mut below: Option<String> = None;
        for directory in ref_file.ancestors().skip(1) {
            let holds_another = std::fs::read_dir(directory).is_ok_and(|entries| {
                entries
                    .into_iter()
                    .any(|entry| entry.is_ok_and(|entry| Some(folded(&entry.file_name())) != below))
            });
            if holds_another {
                return Ok(());
            }
            if directory == top {
                break;
            }
            below = directory.file_name().map(folded);
        }
        doubt(EMPTY_TOP)
    }

    /// Whether no lock is held or left behind. What `git` says of one is
    /// for `git` to say, and it goes on where the library would wait.
    fn is_unlocked(&self) -> Answer<()> {
        match self.locks.iter().all(|lock| missing(lock)) {
            true => Ok(()),
            false => doubt(LOCKED),
        }
    }
}

impl Repo {
    /// Makes the next question about a ref read the files again.
    fn forget_refs(&self) {
        self.packed.replace(None);
        self.missed.borrow_mut().clear();
    }

    /// The id the ref of exactly this name holds, `None` when there is no
    /// such ref. A symbolic ref is a doubt.
    fn direct(&self, name: &str) -> Answer<Option<String>> {
        match self.loose(name)? {
            Some(Loose::Id(id)) => {
                self.packed_refs_are_sound()?;
                Ok(Some(id))
            }
            Some(Loose::Symbolic(_)) => doubt(SYMBOLIC),
            None => self.packed(name),
        }
    }

    /// The library creates `refs/x/y` beside a packed `refs/x` and the
    /// other way round; `git` refuses both.
    fn no_packed_ref_in_the_way(&self, name: &str) -> Answer<()> {
        let packed = self.packed_since(0)?;
        let hex = self.hex_length();
        let below = format!("{name}/");
        let at = packed
            .records
            .partition_point(|record| packed.name(*record, hex) < below.as_bytes());
        let first_below = packed.records.get(at);
        if first_below.is_some_and(|record| packed.name(*record, hex).starts_with(below.as_bytes()))
        {
            return doubt(PACKED_IN_THE_WAY);
        }
        let mut above = name;
        while let Some((parent, _)) = above.rsplit_once('/') {
            if packed.find(parent.as_bytes(), hex).is_some() {
                return doubt(PACKED_IN_THE_WAY);
            }
            above = parent;
        }
        Ok(())
    }

    /// Sets the ref `name` to `new` when it holds what is `expected`, as
    /// `git update-ref` does where it runs no hook, syncs nothing and
    /// writes the reflog by its default rule. Everything `git` would
    /// refuse, or do in a way of its own, is found before the first byte
    /// is written and is a doubt, so the refusal is the one of `git`.
    pub(super) fn update_ref(
        &self,
        name: &str,
        new: &str,
        expected: super::Expected<'_>,
        message: Option<&str>,
        facts: &Facts,
    ) -> Answer<Outcome<()>> {
        use super::Expected;
        use gix::refs::Target;
        use gix::refs::transaction::{Change, LogChange, PreviousValue, RefEdit, RefLog};

        // Elsewhere `git` writes no reflog, or one the library would not.
        if !name.starts_with("refs/heads/") && !name.starts_with("refs/remotes/") {
            return doubt(REF_NAMESPACE);
        }
        ref_name(name)?;
        let hex = self.hex_length();
        // `git` also takes short ids and names of revisions, and reads an
        // id of zeros as "no ref".
        let full = |id: &str| lower_hex(id.as_bytes(), hex) && id.bytes().any(|byte| byte != b'0');
        if !full(new) {
            return doubt(ODD_ID);
        }
        match expected {
            Expected::Value(old) if !full(old) => return doubt(ODD_ID),
            Expected::Absent if hex != 40 => return doubt(SHORT_ZERO),
            _ => {}
        }
        if message.is_some_and(|message| !plain_message(message)) {
            return doubt(ODD_MESSAGE);
        }
        let common = self.inner.common_dir();
        facts.plain_ref_log()?;
        facts.unsynced()?;
        facts.default_locks()?;
        facts.own_store_settings(&common.join("config"))?;
        let (committer, email) = facts.committer()?;
        facts.zone()?;
        // `git` runs the hook, or says that it is not executable.
        facts.no_configured_hooks()?;
        if !missing(&facts.hooks(common)?.join("reference-transaction")) {
            return doubt(HOOK);
        }
        match std::fs::metadata(self.inner.refs.packed_refs_path()) {
            Ok(file) if file.len() <= LARGEST_PACKED_REFS => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            _ => return doubt(MANY_PACKED_REFS),
        }
        let id = self.id(new)?;
        let (kind, _) = self.read(id)?;
        if name.starts_with("refs/heads/") && kind != gix::objs::Kind::Commit {
            return doubt(NOT_FOR_A_BRANCH);
        }
        // `git` also writes the reflog of `HEAD` when `HEAD` names the
        // ref. The library does that for an update addressed to `HEAD`,
        // and then it is the library that reads which ref `HEAD` names.
        // The state of the file is taken before it is read here and
        // compared once `HEAD` is locked: unchanged, both read the same.
        let own = self.inner.git_dir();
        let head_file = own.join("HEAD");
        let Some(head_state) = super::FileState::of(&head_file) else {
            return doubt(HEAD_STATE);
        };
        let through_head = match self.loose("HEAD")? {
            Some(Loose::Symbolic(target)) if target == name => true,
            Some(Loose::Symbolic(_)) => match self.chain("HEAD")? {
                End::Symbolic(last) if last == name => return doubt(HEAD_CHAIN),
                _ => false,
            },
            Some(Loose::Id(_)) => false,
            None => return doubt(NO_REF),
        };

        let ref_file = self.loose_path(name);
        let logs = common.join("logs");
        let log_file = logs.join(name);
        let packed_lock = lock_of(&self.inner.refs.packed_refs_path());
        let mut way = Way {
            locks: vec![packed_lock, lock_of(&ref_file)],
            appended: Vec::new(),
            files: [(ref_file, common.join("refs")), (log_file.clone(), logs)],
        };
        if through_head {
            way.locks.push(lock_of(&head_file));
            way.appended = vec![own.join("logs/HEAD"), log_file];
        }
        way.is_clear()?;
        way.is_unlocked()?;
        let heads = name.starts_with("refs/heads/");
        way.is_kept(&common.join(if heads { "refs/heads" } else { "refs/remotes" }))?;

        // Through `HEAD`, `git` notes in the reflog of `HEAD` also an
        // update to the value the branch has; the library notes nothing.
        let holds = |found: Option<String>, otherwise: &'static str| {
            let expected = match expected {
                Expected::Any => true,
                Expected::Absent => found.is_none(),
                Expected::Value(old) => found.as_deref() == Some(old),
            };
            if !expected {
                return doubt(otherwise);
            }
            if through_head && found.as_deref() == Some(new) {
                return doubt(SAME_THROUGH_HEAD);
            }
            Ok(())
        };
        holds(self.direct(name)?, UNEXPECTED)?;
        self.no_packed_ref_in_the_way(name)?;

        let previous = match expected {
            Expected::Any => PreviousValue::Any,
            Expected::Absent => PreviousValue::MustNotExist,
            Expected::Value(old) => PreviousValue::MustExistAndMatch(Target::Object(self.id(old)?)),
        };
        let Ok(edited) = gix::refs::FullName::try_from(if through_head { "HEAD" } else { name })
        else {
            return doubt(NOT_A_REF);
        };
        let edit = RefEdit {
            change: Change::Update {
                log: LogChange {
                    mode: RefLog::AndReference,
                    force_create_reflog: false,
                    message: message.unwrap_or_default().into(),
                },
                expected: previous,
                new: Target::Object(id),
            },
            name: edited,
            deref: through_head,
        };
        #[cfg(test)]
        super::before_ref_locks(&self.root);
        // The library takes the lock of the packed refs first, then the
        // one of `HEAD`, then the one of the ref; `git` takes them the
        // other way round. Waiting for one while holding another, the two
        // could keep each other out until both give up. So a lock that is
        // not free at once is left to `git`, which waits in its order.
        let at_once = gix::lock::acquire::Fail::Immediately;
        let Ok(transaction) = self
            .inner
            .refs
            .transaction()
            .prepare([edit], at_once, at_once)
        else {
            return doubt(UNLOCKED);
        };
        #[cfg(test)]
        super::after_ref_locks(&self.root);

        // The locks are held and nothing is written. The library compared
        // the ref with what is expected; it is compared once more here, by
        // the reading `git` and the library share, because the library
        // takes an existing ref of the new value for an absent one, reads
        // a broken file as none, and looks for no packed ref in the way.
        let locked = || -> Answer<String> {
            if super::FileState::of(&head_file).as_ref() != Some(&head_state) {
                return doubt(HEAD_CHANGED);
            }
            self.forget_refs();
            holds(self.direct(name)?, REF_CHANGED)?;
            self.no_packed_ref_in_the_way(name)?;
            way.is_clear()?;
            let zone = facts.zone()?;
            let Ok(now) = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) else {
                return doubt(CLOCK);
            };
            Ok(format!("{} {zone}", now.as_secs()))
        };
        let time = match locked() {
            Ok(time) => time,
            Err(reason) => {
                // Removes the locks and nothing else.
                drop(transaction);
                return Err(reason);
            }
        };

        #[cfg(test)]
        super::before_ref_commit(&self.root);

        // From here on `git` is not asked: the library has begun to write.
        let signature = gix::actor::SignatureRef {
            name: committer.as_str().into(),
            email: email.as_str().into(),
            time: &time,
        };
        match transaction.commit(signature) {
            Ok(edits) => {
                let written = edits.iter().map(|edit| edit.name.as_bstr().to_string());
                let meant: &[&str] = if through_head {
                    &["HEAD", name]
                } else {
                    &[name]
                };
                if written.clone().eq(meant.iter().copied()) {
                    Ok(Outcome::Done(()))
                } else {
                    let written: Vec<String> = written.collect();
                    Ok(Outcome::Failed(format!(
                        "the Git library wrote {}",
                        written.join(", ")
                    )))
                }
            }
            // The ref file is renamed last. Whether it was is read, not
            // concluded from the error.
            Err(error) => {
                self.forget_refs();
                match self.direct(name) {
                    Ok(Some(found)) if found == new => Ok(Outcome::Done(())),
                    _ => {
                        let causes: Vec<String> =
                            error.iter_errors().map(|cause| cause.to_string()).collect();
                        Ok(Outcome::Failed(causes.join(": ").replace('\n', " ")))
                    }
                }
            }
        }
    }
}

const NOT_A_REVISION: &str = "not a full object id or ref name";
const NOT_A_TREE: &str = "the revision does not name a tree";
const UNCLEAN_PATH: &str = "a path git would rewrite";
const ODD_TREE: &str = "a tree the library does not vouch for";
const ODD_OBJECT: &str = "a commit or tag the library does not vouch for";
const DEEP_TREE: &str = "a tree is too deep";
/// By default `git` stops much deeper, so no tree it would refuse is walked
/// here. A repository that sets `core.maxTreeDepth` is left to `git`.
const TREE_DEPTH: usize = 256;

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

/// A path `git` compares as it is given. From others it removes a trailing
/// slash and `.` components, and an empty one it reads as the whole tree.
fn clean_path(path: &str) -> Answer<()> {
    plain(path)?;
    let odd = |component: &str| matches!(component, "" | "." | "..");
    if path.len() > 4096 || path.contains('\0') || path.split('/').any(odd) {
        return doubt(UNCLEAN_PATH);
    }
    Ok(())
}

/// The entries of a tree `git` writes: the modes it writes (and the mode of
/// a group-writable file, which old versions wrote), names without a slash,
/// each once, in the order of `git`. `git` reads other trees too, and what
/// it lists of them depends on how it walks them.
fn parse_tree(data: &[u8], hash: gix::hash::Kind) -> Answer<Vec<Entry>> {
    let mut entries: Vec<Entry> = Vec::new();
    let mut names = HashSet::new();
    let mut rest = data;
    for entry in gix::objs::TreeRefIter::from_bytes(data, hash) {
        let entry = entry?;
        let mode: &[u8] = match entry.mode.value() {
            0o040000 => b"40000",
            0o100644 => b"100644",
            0o100664 => b"100664",
            0o100755 => b"100755",
            0o120000 => b"120000",
            0o160000 => b"160000",
            _ => return doubt(ODD_TREE),
        };
        let name: &[u8] = entry.filename;
        // What the library read has to be what is stored, byte for byte.
        let stored = [mode, b" ", name, b"\0", entry.oid.as_bytes()].concat();
        let Some(after) = rest.strip_prefix(stored.as_slice()) else {
            return doubt(ODD_TREE);
        };
        rest = after;
        let kind = entry.mode.kind();
        let ordered = entries.last().is_none_or(|last| {
            let (last_tree, tree) = (last.kind == EntryKind::Tree, kind == EntryKind::Tree);
            gix::objs::tree::name_order(&last.name, last_tree, name, tree).is_lt()
        });
        if name.is_empty() || name.contains(&b'/') || !ordered || !names.insert(name) {
            return doubt(ODD_TREE);
        }
        entries.push(Entry {
            kind,
            name: name.to_vec(),
            id: entry.oid.to_owned(),
        });
    }
    if !rest.is_empty() {
        return doubt(ODD_TREE);
    }
    Ok(entries)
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

/// The tree a commit names, when the commit starts as `git` requires of
/// one it parses: the tree, then the parents, then something more.
fn commit_tree(data: &[u8], hex: usize) -> Option<&[u8]> {
    let (tree, mut rest) = data.strip_prefix(b"tree ")?.split_at_checked(hex)?;
    rest = rest.strip_prefix(b"\n")?;
    while let Some(parent) = rest.strip_prefix(b"parent ") {
        let (parent, after) = parent.split_at_checked(hex)?;
        rest = after.strip_prefix(b"\n")?;
        if !lower_hex(parent, hex) {
            return None;
        }
    }
    (lower_hex(tree, hex) && !rest.is_empty()).then_some(tree)
}

/// The object a tag names and the kind the tag says it has, when the tag
/// starts as `git` requires of one it parses.
fn tag_target(data: &[u8], hex: usize) -> Option<(&[u8], gix::objs::Kind)> {
    let (target, rest) = data.strip_prefix(b"object ")?.split_at_checked(hex)?;
    let rest = rest.strip_prefix(b"\ntype ")?;
    let end = rest.iter().position(|byte| *byte == b'\n')?;
    let kind = kind_of(&rest[..end])?;
    let name = rest[end + 1..].strip_prefix(b"tag ")?;
    (lower_hex(target, hex) && name.contains(&b'\n')).then_some((target, kind))
}

/// One call's view of the trees it looks paths up in, each read once.
struct Lookup<'repo> {
    repo: &'repo Repo,
    trees: HashMap<gix::ObjectId, HashMap<Vec<u8>, (EntryKind, gix::ObjectId)>>,
    /// Trees known to be readable with all that is below them.
    whole: HashSet<gix::ObjectId>,
}

impl Lookup<'_> {
    /// The entry at exactly this path; `None` when the tree has none, also
    /// for a path below a file or below a submodule.
    fn entry(
        &mut self,
        root: gix::ObjectId,
        path: &str,
    ) -> Answer<Option<(EntryKind, gix::ObjectId)>> {
        clean_path(path)?;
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
        doubt(UNCLEAN_PATH)
    }

    /// Reads every tree below `tree`, as a recursive listing by `git` does,
    /// which fails when one of them is missing.
    fn read_whole(&mut self, tree: gix::ObjectId, depth: usize) -> Answer<()> {
        if depth > TREE_DEPTH {
            return doubt(DEEP_TREE);
        }
        if self.whole.contains(&tree) {
            return Ok(());
        }
        for entry in self.repo.tree(tree)? {
            if entry.kind == EntryKind::Tree {
                self.read_whole(entry.id, depth + 1)?;
            }
        }
        self.whole.insert(tree);
        Ok(())
    }
}

struct Listing<'a> {
    repo: &'a Repo,
    under: &'a [String],
    with_trees: bool,
    records: Vec<super::TreeRecord>,
}

impl Listing<'_> {
    fn walk(&mut self, tree: gix::ObjectId, path: &mut Vec<u8>, depth: usize) -> Answer<()> {
        if depth > TREE_DEPTH {
            return doubt(DEEP_TREE);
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
                self.records.push(super::TreeRecord {
                    path: path.clone(),
                    mode: mode.to_owned(),
                    kind: kind.to_owned(),
                    oid: entry.id.to_hex().to_string(),
                    size: None,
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

impl Repo {
    /// The kind and the body of an object the library vouches for.
    fn read(&self, id: gix::ObjectId) -> Answer<(gix::objs::Kind, Vec<u8>)> {
        self.no_replace_refs()?;
        match self.inner.try_find_object(id)? {
            Some(object) => {
                self.vouch_content(&id, object.kind, &object.data)?;
                Ok((object.kind, object.detach().data))
            }
            None => doubt(MISSING),
        }
    }

    /// The object a revision names when it is a full id, `HEAD` or a full
    /// ref name. The other ways to name a revision are for `git` to read.
    fn commitish(&self, revision: &str) -> Answer<gix::ObjectId> {
        plain(revision)?;
        if matches!(revision.len(), 40 | 64) && revision.bytes().all(|b| b.is_ascii_hexdigit()) {
            return self.id(revision);
        }
        if revision != "HEAD" && !revision.starts_with("refs/") {
            return doubt(NOT_A_REVISION);
        }
        self.id(&self.ref_id(revision)?)
    }

    /// Follows tags to the object they finally name, and with `to_tree` a
    /// commit to its tree: the id, the kind and the body of that object, or
    /// `None` for a blob when a tree was asked for. `git` parses every tag
    /// and commit on the way, and requires of a tag that its target has the
    /// kind the tag states.
    fn peeled(
        &self,
        mut id: gix::ObjectId,
        to_tree: bool,
    ) -> Answer<Option<(gix::ObjectId, gix::objs::Kind, Vec<u8>)>> {
        use gix::objs::Kind;
        let hash = self.inner.object_hash();
        let mut stated = None;
        loop {
            let (kind, data) = self.read(id)?;
            if stated.is_some_and(|stated| stated != kind) {
                return doubt(ODD_OBJECT);
            }
            let next = match kind {
                Kind::Tag => {
                    let Some((target, kind)) = tag_target(&data, self.hex_length()) else {
                        return doubt(ODD_OBJECT);
                    };
                    let theirs = gix::objs::TagRefIter::from_bytes(&data, hash).target_id()?;
                    (target, kind, theirs)
                }
                Kind::Commit => {
                    let Some(tree) = commit_tree(&data, self.hex_length()) else {
                        return doubt(ODD_OBJECT);
                    };
                    if !to_tree {
                        return Ok(Some((id, kind, data)));
                    }
                    let theirs = gix::objs::CommitRefIter::from_bytes(&data, hash).tree_id()?;
                    (tree, Kind::Tree, theirs)
                }
                Kind::Blob if to_tree => return Ok(None),
                Kind::Blob | Kind::Tree => return Ok(Some((id, kind, data))),
            };
            let (own, kind, theirs) = next;
            if theirs.to_hex().to_string().as_bytes() != own {
                return doubt(ODD_OBJECT);
            }
            stated = Some(kind);
            id = theirs;
        }
    }

    fn tree(&self, id: gix::ObjectId) -> Answer<Vec<Entry>> {
        let (kind, data) = self.read(id)?;
        if kind != gix::objs::Kind::Tree {
            return doubt(ODD_TREE);
        }
        parse_tree(&data, self.inner.object_hash())
    }

    fn root_tree(&self, revision: &str) -> Answer<gix::ObjectId> {
        match self.peeled(self.commitish(revision)?, true)? {
            Some((tree, _, _)) => Ok(tree),
            None => doubt(NOT_A_TREE),
        }
    }

    fn lookup(&self) -> Lookup<'_> {
        Lookup {
            repo: self,
            trees: HashMap::new(),
            whole: HashSet::new(),
        }
    }

    /// The entries at exactly the given paths; a path the tree does not
    /// have is left out.
    pub(super) fn tree_entries(
        &self,
        revision: &str,
        paths: &[String],
    ) -> Answer<BTreeMap<String, super::TreeEntry>> {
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
    /// one the filters leave out. As in the recursive listing of `git`,
    /// every tree below a requested directory is read.
    pub(super) fn file_ids(
        &self,
        revision: &str,
        paths: &[String],
        regular_only: bool,
        blobs_only: bool,
    ) -> Answer<BTreeMap<String, Option<String>>> {
        let root = self.root_tree(revision)?;
        let mut lookup = self.lookup();
        let mut found = BTreeMap::new();
        for path in paths {
            let entry = lookup.entry(root, path)?;
            if let Some((EntryKind::Tree, tree)) = entry {
                lookup.read_whole(tree, 0)?;
            }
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

    /// Every entry of the tree, or those at and below the prefixes, in the
    /// order of the stored trees, without sizes.
    pub(super) fn list_tree(
        &self,
        revision: &str,
        under: &[String],
        with_trees: bool,
    ) -> Answer<Vec<super::TreeRecord>> {
        for prefix in under {
            clean_path(prefix)?;
        }
        let root = self.root_tree(revision)?;
        let mut listing = Listing {
            repo: self,
            under,
            with_trees,
            records: Vec::new(),
        };
        listing.walk(root, &mut Vec::new(), 0)?;
        Ok(listing.records)
    }

    /// What each revision finally names, as an id and a kind; with
    /// `to_tree`, `None` for one that ends in a blob.
    pub(super) fn peel(
        &self,
        revisions: &[String],
        to_tree: bool,
    ) -> Answer<Vec<Option<(String, String)>>> {
        let names: Vec<&str> = revisions.iter().map(String::as_str).collect();
        self.prime(&names);
        let mut peeled = Vec::new();
        for revision in revisions {
            let end = self.peeled(self.commitish(revision)?, to_tree)?;
            peeled.push(
                end.map(|(id, kind, _)| (id.to_hex().to_string(), kind_name(kind).to_owned())),
            );
        }
        Ok(peeled)
    }
}

const HIDDEN_SUBMODULE: &str = "a submodule change git may hide";
const ODD_SELECTION: &str = "a selection git may match in its own way";
const NAMED_FILE: &str = "a file has the name of a revision";

type Changed<'a> = super::Changed<'a>;

/// The comparisons of one call, each tree parsed once. It walks two trees
/// as `git diff-tree -r` does: in the order of their entries, into every
/// directory that differs or that only one side has, and never into a
/// submodule or a blob.
struct Comparison<'a> {
    repo: &'a Repo,
    keep: Changed<'a>,
    trees: HashMap<gix::ObjectId, Rc<Vec<Entry>>>,
    /// How many trees are read whatever way they are stored.
    most: Option<usize>,
    zero: String,
    records: Vec<super::TreeChange>,
}

/// The most trees one comparison reads without asking how they are stored.
/// Past it a tree that is a loose file is left to `git`, which reads such
/// files quicker than the library: from about 300 of them the process it
/// starts is made up for. Out of a pack the library stays ahead.
const COMPARED_TREES: usize = 256;

impl<'a> Comparison<'a> {
    /// `keep` has to be made of plain words: `git` reads other characters
    /// of a pathspec as a pattern or as magic.
    fn new(repo: &'a Repo, keep: Changed<'a>) -> Answer<Self> {
        let word = |text: &str| {
            !text.is_empty()
                && text
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
        };
        let plain = match keep {
            Changed::All => true,
            Changed::Ending(suffixes) => suffixes.iter().all(|suffix| word(suffix)),
            // `git` reads a dot or two of them as a directory.
            Changed::Named(name) => word(name) && !matches!(name, "." | ".."),
        };
        if !plain {
            return doubt(ODD_SELECTION);
        }
        Ok(Self {
            repo,
            keep,
            trees: HashMap::new(),
            most: None,
            zero: "0".repeat(repo.hex_length()),
            records: Vec::new(),
        })
    }

    /// Whether `git` selects the path of a file with the pathspecs that
    /// `keep` stands for. A directory whose own name is the pattern is
    /// matched as a prefix, with all that is below it.
    fn keeps(&self, path: &[u8]) -> bool {
        let below = |path: &[u8], stars: &[u8], name: &[u8]| {
            path.strip_prefix(stars)
                .and_then(|rest| rest.strip_prefix(name))
                .is_some_and(|rest| rest.starts_with(b"/"))
        };
        match self.keep {
            Changed::All => true,
            Changed::Ending(suffixes) => {
                suffixes.is_empty()
                    || suffixes.iter().any(|suffix| {
                        path.ends_with(suffix.as_bytes()) || below(path, b"*", suffix.as_bytes())
                    })
            }
            Changed::Named(name) => {
                let name = name.as_bytes();
                path == name
                    || path
                        .strip_suffix(name)
                        .is_some_and(|before| before.ends_with(b"/"))
                    || below(path, b"**/", name)
            }
        }
    }

    fn entries(&mut self, tree: Option<gix::ObjectId>) -> Answer<Rc<Vec<Entry>>> {
        let Some(tree) = tree else {
            return Ok(Rc::default());
        };
        if let Some(entries) = self.trees.get(&tree) {
            return Ok(Rc::clone(entries));
        }
        if self.most.is_some_and(|most| self.trees.len() >= most) {
            self.packed(&tree)?;
        }
        let entries = Rc::new(self.repo.tree(tree)?);
        self.trees.insert(tree, Rc::clone(&entries));
        Ok(entries)
    }

    fn packed(&self, tree: &gix::oid) -> Answer<()> {
        let header = gix::prelude::Header::try_header(&self.repo.inner.objects, tree)?;
        match header {
            Some(gix::odb::find::Header::Loose { .. }) => doubt(MANY_TREES),
            _ => Ok(()),
        }
    }

    /// Hands a comparison that is sure to pass the bound to `git` before
    /// the trees below this level are read: every tree only one side has
    /// here will be read.
    fn foresee(&self, before: &[Entry], after: &[Entry]) -> Answer<()> {
        let Some(most) = self.most else {
            return Ok(());
        };
        let trees = |side: &[Entry]| -> HashSet<gix::ObjectId> {
            let trees = side.iter().filter(|entry| entry.kind == EntryKind::Tree);
            trees.map(|entry| entry.id).collect()
        };
        let (old, new) = (trees(before), trees(after));
        let unread = |tree: &&gix::ObjectId| !self.trees.contains_key(*tree);
        let count = old.symmetric_difference(&new).filter(unread).count();
        if self.trees.len() + count <= most {
            return Ok(());
        }
        // The first of them in the order of the new side, then of the old.
        let sides = after.iter().map(|entry| (entry, &old));
        let sides = sides.chain(before.iter().map(|entry| (entry, &new)));
        for (entry, other) in sides {
            if entry.kind == EntryKind::Tree && !other.contains(&entry.id) && unread(&&entry.id) {
                return self.packed(&entry.id);
            }
        }
        Ok(())
    }

    fn record(&mut self, old: Option<&Entry>, new: Option<&Entry>, status: char, path: &[u8]) {
        let side = |entry: Option<&Entry>| match entry {
            Some(entry) => (entry_text(entry.kind).0, entry.id.to_hex().to_string()),
            None => ("000000", self.zero.clone()),
        };
        let ((old_mode, old_oid), (new_mode, new_oid)) = (side(old), side(new));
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
    ) -> Answer<()> {
        let start = path.len();
        path.extend_from_slice(&entry.name);
        if entry.kind == EntryKind::Tree {
            path.push(b'/');
            let (old, new) = match added {
                true => (None, Some(entry.id)),
                false => (Some(entry.id), None),
            };
            self.compare(old, new, path, depth + 1)?;
        } else if self.keeps(path) {
            if entry.kind == EntryKind::Commit {
                return doubt(HIDDEN_SUBMODULE);
            }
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
    ) -> Answer<()> {
        if depth > TREE_DEPTH {
            return doubt(DEEP_TREE);
        }
        let (before, after) = (self.entries(old)?, self.entries(new)?);
        self.foresee(&before, &after)?;
        let (mut left, mut right) = (before.iter().peekable(), after.iter().peekable());
        loop {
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
                        self.compare(Some(one.id), Some(other.id), path, depth + 1)?;
                    } else if self.keeps(path) {
                        // `git` leaves a submodule that moved, came or went
                        // out when a setting says so, also one in a
                        // `.gitmodules` of the work tree or of the index,
                        // and reads the index to find it.
                        if one.kind == EntryKind::Commit && other.kind == EntryKind::Commit {
                            return doubt(HIDDEN_SUBMODULE);
                        }
                        let (from, to) = (entry_text(one.kind).0, entry_text(other.kind).0);
                        let status = if from[..3] == to[..3] { 'M' } else { 'T' };
                        self.record(Some(one), Some(other), status, path);
                    }
                    path.truncate(start);
                }
                (None, None) => return Ok(()),
            }
        }
    }
}

impl Repo {
    /// The directory of this checkout's own files, where its index is.
    pub(super) fn git_dir(&self) -> &Path {
        self.inner.git_dir()
    }

    /// Without `--` before them `git` takes a revision that is also the
    /// name of a file below the root for ambiguous, and fails.
    fn not_a_file(&self, revision: &str) -> Answer<()> {
        match std::fs::symlink_metadata(self.root.join(revision)) {
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) =>
            {
                Ok(())
            }
            _ => doubt(NAMED_FILE),
        }
    }

    fn compared(&self, old: &str, new: &str, keep: Changed<'_>) -> Answer<Vec<super::TreeChange>> {
        let mut comparison = Comparison::new(self, keep)?;
        #[cfg(test)]
        let most = super::COMPARED_TREES.get().unwrap_or(COMPARED_TREES);
        #[cfg(not(test))]
        let most = COMPARED_TREES;
        comparison.most = Some(most);
        let (old, new) = (self.root_tree(old)?, self.root_tree(new)?);
        comparison.compare(Some(old), Some(new), &mut Vec::new(), 0)?;
        Ok(comparison.records)
    }

    /// The records of `git diff-tree -r --no-renames <old> <new>` for the
    /// kept paths, in its order.
    pub(super) fn tree_changes(
        &self,
        facts: &Facts,
        old: &str,
        new: &str,
        keep: Changed<'_>,
    ) -> Answer<Vec<super::TreeChange>> {
        facts.quiet_for(Reads::DiffTree)?;
        if keep.pathspecs().is_empty() {
            self.not_a_file(old)?;
            self.not_a_file(new)?;
        }
        self.compared(old, new, keep)
    }

    /// The paths of `git diff --name-only --no-renames <old> <new> --`,
    /// sorted.
    pub(super) fn changed_paths(&self, facts: &Facts, old: &str, new: &str) -> Answer<Vec<String>> {
        facts.quiet_for(Reads::Diff)?;
        let records = self.compared(old, new, Changed::All)?;
        let mut paths: Vec<String> = records.into_iter().map(|record| record.path).collect();
        paths.sort();
        Ok(paths)
    }
}

const NOTHING_WANTED: &str = "nothing is wanted";
const MANY_TREES: &str = "many trees";
const TWO_KINDS: &str = "an object is named as a directory and as a file";
const UNSTORED_FILE: &str = "a listed file is not stored as a blob";

/// The most trees one listing reads, each of them whole and hashed. From
/// packs `git` is the quicker one past about this many; where the trees
/// are loose files it is so much earlier.
const LISTED_TREES: usize = 4_000;

type Start<'a> = super::Start<'a>;

/// One listing as `git rev-list --objects` makes it of trees: the objects
/// it has met, by whether a directory named them. `git` gives up when one
/// id is named as a directory and as a file.
struct ObjectListing<'a> {
    repo: &'a Repo,
    met: HashMap<gix::ObjectId, bool>,
    read: usize,
    most: usize,
    objects: Vec<super::ListedObject>,
    files: Vec<gix::ObjectId>,
}

impl ObjectListing<'_> {
    /// Whether the object is met for the first time.
    fn meet(&mut self, id: gix::ObjectId, tree: bool) -> Answer<bool> {
        match self.met.insert(id, tree) {
            None => Ok(true),
            Some(before) if before == tree => Ok(false),
            Some(_) => doubt(TWO_KINDS),
        }
    }

    fn tree(&mut self, id: gix::ObjectId) -> Answer<Vec<Entry>> {
        if self.read == self.most {
            return doubt(MANY_TREES);
        }
        self.read += 1;
        self.repo.tree(id)
    }

    /// Takes a tree and all that is below it for known. `git` passes over
    /// a tree it does not find here; the library does not judge that.
    fn exclude(&mut self, tree: gix::ObjectId, depth: usize) -> Answer<()> {
        if depth > TREE_DEPTH {
            return doubt(DEEP_TREE);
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
    fn list(&mut self, tree: gix::ObjectId, path: &mut Vec<u8>, depth: usize) -> Answer<()> {
        if depth > TREE_DEPTH {
            return doubt(DEEP_TREE);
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
    fn tree_of(&self, commit: gix::ObjectId) -> Answer<gix::ObjectId> {
        let (kind, data) = self.read(commit)?;
        if kind != gix::objs::Kind::Commit {
            return doubt(NOT_A_COMMIT);
        }
        let Some(tree) = commit_tree(&data, self.hex_length()) else {
            return doubt(ODD_OBJECT);
        };
        let theirs = gix::objs::CommitRefIter::from_bytes(&data, commit.kind()).tree_id()?;
        if theirs.to_hex().to_string().as_bytes() != tree {
            return doubt(ODD_OBJECT);
        }
        Ok(theirs)
    }

    /// The object each argument names. `git` reads an argument in many
    /// ways; here it is a full id in lower case that names no file.
    fn starts<'a>(
        &self,
        starts: impl Iterator<Item = &'a Start<'a>>,
    ) -> Answer<Vec<(&'a Start<'a>, gix::ObjectId)>> {
        let mut found = Vec::new();
        for start in starts {
            let (Start::Commit(hex) | Start::Tree(hex) | Start::TreeOf(hex)) = *start;
            // `git` reads other spellings of an id, and names.
            if !matches!(hex.len(), 40 | 64) || !lower_hex(hex.as_bytes(), hex.len()) {
                return doubt(ODD_ID);
            }
            // The revisions are given without `--` after them.
            self.not_a_file(&start.revision())?;
            found.push((start, self.id(hex)?));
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
        facts: &Facts,
        wanted: &[Start<'_>],
        known: &[Start<'_>],
    ) -> Answer<Vec<super::ListedObject>> {
        facts.quiet_for(Reads::RevList)?;
        if wanted.is_empty() {
            return doubt(NOTHING_WANTED);
        }
        let walked = wanted.iter().any(|start| matches!(start, Start::Commit(_)));
        if walked {
            self.whole_history()?;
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
            read: 0,
            #[cfg(test)]
            most: super::LISTED_TREES.get().unwrap_or(LISTED_TREES),
            #[cfg(not(test))]
            most: LISTED_TREES,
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
        // the file, and neither is it read here.
        self.sound_packs()?;
        for file in &listing.files {
            match gix::prelude::Header::try_header(&self.inner.objects, file)? {
                Some(header) if header.kind() == gix::objs::Kind::Blob => {}
                _ => return doubt(UNSTORED_FILE),
            }
        }
        Ok(listing.objects)
    }

    /// The commits of `git rev-list <wanted> --not <excluded>`, in its
    /// order.
    #[cfg(test)]
    pub(super) fn range(
        &self,
        facts: &Facts,
        wanted: &[&str],
        excluded: &[&str],
    ) -> Answer<Vec<String>> {
        facts.quiet_for(Reads::RevList)?;
        self.whole_history()?;
        let ids = |side: &[&str]| -> Answer<Vec<gix::ObjectId>> {
            let starts: Vec<Start<'_>> = side.iter().map(|hex| Start::Commit(hex)).collect();
            let found = self.starts(starts.iter())?;
            Ok(found.into_iter().map(|(_, id)| id).collect())
        };
        let mut range = Range::new(self, &ids(wanted)?, &ids(excluded)?)?;
        let walked = range.limit(|_, _| Ok(()));
        super::COMMITS_READ.set(range.history.read.get());
        walked?;
        let shown = range.shown();
        Ok(shown.iter().map(|id| id.to_hex().to_string()).collect())
    }
}

const NOT_A_COMMIT: &str = "the revision does not name a commit";
const SHALLOW: &str = "a shallow repository";
const LONG_HISTORY: &str = "the history is long";
const SEVERAL_BASES: &str = "more than one best common ancestor";
const UNREAD_COMMIT: &str = "a commit the walk did not read";

/// The most commits one question about ancestry reads. Each is read whole
/// and hashed; past this many `git`, which may have a commit-graph file, is
/// the quicker one.
const HISTORY: usize = 512;

/// The parents and the committer time of a commit whose head is the one
/// `git` writes: the tree, the parents, the author, then a committer line
/// that ends in a time and a zone. `git` and the library read other heads
/// differently, and the time decides in which order a history is walked.
fn commit_links(data: &[u8], hex: usize) -> Option<(Vec<&[u8]>, i64)> {
    commit_tree(data, hex)?;
    let mut rest = &data[b"tree \n".len() + hex..];
    let mut parents = Vec::new();
    while let Some(parent) = rest.strip_prefix(b"parent ") {
        parents.push(&parent[..hex]);
        rest = &parent[hex + 1..];
    }
    fn line<'a>(rest: &mut &'a [u8], start: &[u8]) -> Option<&'a [u8]> {
        let after = rest.strip_prefix(start)?;
        let end = after.iter().position(|byte| *byte == b'\n')?;
        *rest = &after[end + 1..];
        Some(&after[..end])
    }
    line(&mut rest, b"author ")?;
    let committer = line(&mut rest, b"committer ")?;
    let stamp = &committer[committer.iter().rposition(|byte| *byte == b'>')? + 1..];
    let [b' ', seconds @ .., b' ', b'+' | b'-', _, _, _, _] = stamp else {
        return None;
    };
    let zone = &stamp[stamp.len() - 4..];
    if seconds.is_empty()
        || seconds.len() > 18
        || !seconds.iter().chain(zone).all(u8::is_ascii_digit)
    {
        return None;
    }
    let seconds = std::str::from_utf8(seconds).ok()?.parse().ok()?;
    Some((parents, seconds))
}

/// The commits of a history as the walk of the library gets them: each one
/// vouched for, and read alike by this file and by the library. The walk
/// goes on without some commits it cannot get, so the first doubt is kept
/// and decides after the walk.
struct History<'repo> {
    repo: &'repo Repo,
    read: Cell<usize>,
    spoiled: Cell<Option<&'static str>>,
}

impl History<'_> {
    fn commit(&self, id: &gix::oid) -> Answer<Vec<u8>> {
        use gix::objs::commit::ref_iter::Token;

        if self.read.get() == HISTORY {
            return doubt(LONG_HISTORY);
        }
        self.read.set(self.read.get() + 1);
        let (kind, data) = self.repo.read(id.to_owned())?;
        if kind != gix::objs::Kind::Commit {
            return doubt(NOT_A_COMMIT);
        }
        let Some((parents, seconds)) = commit_links(&data, self.repo.hex_length()) else {
            return doubt(ODD_OBJECT);
        };
        let mut theirs = Vec::new();
        let mut their_seconds = None;
        for token in gix::objs::CommitRefIter::from_bytes(&data, id.kind()) {
            match token? {
                Token::Parent { id } => theirs.push(id.to_hex().to_string()),
                Token::Committer { signature } => {
                    their_seconds = Some(signature.seconds());
                    break;
                }
                Token::Tree { .. } | Token::Author { .. } => {}
                _ => return doubt(ODD_OBJECT),
            }
        }
        if their_seconds != Some(seconds)
            || !theirs
                .iter()
                .map(String::as_bytes)
                .eq(parents.iter().copied())
        {
            return doubt(ODD_OBJECT);
        }
        Ok(data)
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
            Err(Doubt(reason)) => {
                if self.spoiled.get().is_none() {
                    self.spoiled.set(Some(reason));
                }
                Err(gix::Error::from_error(std::io::Error::other(reason)))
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
    ) -> Answer<Self> {
        let history = History {
            repo,
            read: Cell::new(0),
            spoiled: Cell::new(None),
        };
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

    /// Reads a commit, once. Anything that is not a commit `git` and the
    /// library read alike ends the walk.
    fn parse(&mut self, commit: &gix::oid) -> Answer<()> {
        if self.commits.get(commit).is_some_and(|c| c.parsed.is_some()) {
            return Ok(());
        }
        let hex = self.history.repo.hex_length();
        let data = self.history.commit(commit)?;
        let (Some(tree), Some((parents, time))) =
            (commit_tree(&data, hex), commit_links(&data, hex))
        else {
            return doubt(ODD_OBJECT);
        };
        let theirs = gix::objs::CommitRefIter::from_bytes(&data, commit.kind()).tree_id()?;
        if theirs.to_hex().to_string().as_bytes() != tree {
            return doubt(ODD_OBJECT);
        }
        let parents = parents.into_iter().map(gix::ObjectId::from_hex);
        let parents = parents.collect::<Result<_, _>>()?;
        self.commits.entry(commit.to_owned()).or_default().parsed = Some((theirs, parents, time));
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

    fn tree(&self, commit: &gix::oid) -> Answer<gix::ObjectId> {
        match self.commits.get(commit).and_then(|c| c.parsed.as_ref()) {
            Some((tree, ..)) => Ok(*tree),
            None => doubt(UNREAD_COMMIT),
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
        mut changed: impl FnMut(&mut Self, gix::ObjectId) -> Answer<()>,
    ) -> Answer<()> {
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
        facts: &Facts,
        tip: &str,
        base: &str,
        keep: Changed<'_>,
    ) -> Answer<Vec<(String, Vec<super::TreeChange>)>> {
        facts.quiet_for(Reads::Log)?;
        if matches!(keep, Changed::Named(_)) {
            return doubt(ODD_SELECTION);
        }
        let mut comparison = Comparison::new(self, keep)?;
        self.whole_history()?;
        let id = |hex: &str| {
            // `git` reads other spellings of an id, and names.
            if !lower_hex(hex.as_bytes(), self.hex_length()) {
                return doubt(ODD_ID);
            }
            self.id(hex)
        };
        let (tip, base) = (id(tip)?, id(base)?);
        let mut compare = |old: Option<gix::ObjectId>, new: gix::ObjectId| {
            comparison.compare(old, Some(new), &mut Vec::new(), 0)?;
            Ok::<_, Doubt>(std::mem::take(&mut comparison.records))
        };
        // Without paths `git` shows every commit of the range.
        let pruned = !keep.pathspecs().is_empty();
        let mut same: HashSet<gix::ObjectId> = HashSet::new();
        let mut merges: HashMap<gix::ObjectId, Vec<bool>> = HashMap::new();
        let mut changes: HashMap<gix::ObjectId, Vec<super::TreeChange>> = HashMap::new();
        // What the walk decides is noted while it walks, and the trees are
        // compared when it is over: a range too long for the library is
        // then left to `git` before any tree is read.
        type Noted = (
            gix::ObjectId,
            gix::ObjectId,
            Vec<(Option<gix::ObjectId>, bool)>,
        );
        let mut noted: Vec<Noted> = Vec::new();
        let mut range = Range::new(self, &[tip], &[base])?;
        let walked = range.limit(|range, commit| {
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
        });
        #[cfg(test)]
        super::COMMITS_READ.set(range.history.read.get());
        walked?;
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
                (_, Some(records)) => records,
                (parents, None) => {
                    let old = match parents.first() {
                        Some(parent) => Some(range.tree(parent)?),
                        None => None,
                    };
                    compare(old, range.tree(&commit)?)?
                }
            };
            groups.push((commit.to_hex().to_string(), records));
        }
        groups.reverse();
        Ok(groups)
    }
}

impl Repo {
    /// The commit a revision names, through any tags.
    fn commit(&self, revision: &str) -> Answer<gix::ObjectId> {
        match self.peeled(self.commitish(revision)?, false)? {
            Some((id, gix::objs::Kind::Commit, _)) => Ok(id),
            _ => doubt(NOT_A_COMMIT),
        }
    }

    /// `git` ends a shallow history at the commits its `shallow` file names,
    /// whether or not their parents are stored.
    fn whole_history(&self) -> Answer<()> {
        match self.inner.common_dir().join("shallow").try_exists() {
            Ok(false) => Ok(()),
            _ => doubt(SHALLOW),
        }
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
    ) -> Answer<T> {
        let history = History {
            repo: self,
            read: Cell::new(0),
            spoiled: Cell::new(None),
        };
        let outcome = walk(&mut gix::revwalk::Graph::new(&history, None));
        match history.spoiled.get() {
            Some(reason) => doubt(reason),
            None => Ok(outcome?),
        }
    }

    /// Whether `ancestor` is reachable from `descendant`; a commit is its
    /// own ancestor.
    pub(super) fn is_ancestor(&self, ancestor: &str, descendant: &str) -> Answer<bool> {
        self.whole_history()?;
        self.prime(&[ancestor, descendant]);
        let ancestor = self.commit(ancestor)?;
        let descendant = self.commit(descendant)?;
        self.walk(|graph| {
            gix::revision::plumbing::merge_base::is_ancestor(ancestor, descendant, graph)
        })
    }

    /// The one best common ancestor of two commits, or `None` when they
    /// share no history. Which of several `git` prints depends on its walk.
    pub(super) fn merge_base(&self, one: &str, two: &str) -> Answer<Option<String>> {
        use gix::revision::plumbing::merge_base;

        self.whole_history()?;
        self.prime(&[one, two]);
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
        match best[..] {
            [] => Ok(None),
            [base] => Ok(Some(base.to_hex().to_string())),
            _ => doubt(SEVERAL_BASES),
        }
    }
}

const ODD_PATH: &str = "a path git would print differently";
const ODD_GIT_FILE: &str = "a .git file the library does not vouch for";

/// Whether the caller keeps this text when `git` prints it: `git` on macOS
/// composes the characters of a path, and the caller cuts white space off
/// the ends of the output.
fn as_printed(text: &str) -> bool {
    text.trim() == text && plain(text).is_ok()
}

/// Whether `git` prints this path as it is and the caller keeps it: nothing
/// in it is a symbolic link or spelled otherwise than stored.
fn printed_as_is(path: &Path) -> bool {
    path.to_str().is_some_and(as_printed)
        && path.is_absolute()
        // Compared as text: equal paths can still be spelled differently.
        && path
            .canonicalize()
            .is_ok_and(|real| real.as_os_str() == path.as_os_str())
}

/// Whether `git`, started in the canonical directory `candidate`, names it
/// as the top level of a checkout.
pub(super) fn is_top_level(candidate: &Path) -> Answer<()> {
    if !candidate.to_str().is_some_and(as_printed) {
        return doubt(ODD_PATH);
    }
    Ok(())
}

impl Repo {
    /// The Git directory of this checkout and the one of its repository,
    /// as `git rev-parse --git-dir` and `--git-common-dir` give them from
    /// the root: `.git` below the root as it was given when that is a
    /// directory, real paths when it is a file. The directory a `.git` file
    /// names is an answer only when the file spells its real path.
    pub(super) fn directories(&self) -> Answer<(PathBuf, PathBuf)> {
        let entry = self.root.join(".git");
        let kind = entry.metadata()?;
        if kind.is_dir() {
            return match entry.join("commondir").symlink_metadata() {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    Ok((entry.clone(), entry))
                }
                _ => doubt("a .git directory of a linked checkout"),
            };
        }
        let content = std::fs::read_to_string(&entry)?;
        let Some(named) = content
            .strip_prefix("gitdir: ")
            .and_then(|rest| rest.strip_suffix('\n'))
        else {
            return doubt(ODD_GIT_FILE);
        };
        let git_dir = PathBuf::from(named);
        if !printed_as_is(&git_dir) {
            return doubt(ODD_GIT_FILE);
        }
        let common_dir = match std::fs::read(git_dir.join("commondir")) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => git_dir.clone(),
            Ok(content) if content == b"../..\n" => match git_dir.ancestors().nth(2) {
                Some(common_dir) => common_dir.to_path_buf(),
                None => return doubt(ODD_GIT_FILE),
            },
            _ => return doubt("a commondir file the library does not vouch for"),
        };
        if self.inner.git_dir().canonicalize()? != git_dir
            || self.inner.common_dir().canonicalize()? != common_dir
            || !printed_as_is(&common_dir)
        {
            return doubt(ODD_PATH);
        }
        Ok((git_dir, common_dir))
    }
}

/// The checks `git` makes before it uses a pack: the pack and its index
/// name the same number of objects, and the index was written for this
/// pack. A multi-pack index is left to `git` altogether.
fn packs_are_sound(directory: &Path, hash: gix::hash::Kind) -> Answer<()> {
    use std::io::{Read, Seek, SeekFrom};

    let entries = match std::fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    let hash = hash.len_in_bytes() as u64;
    let read = |file: &mut std::fs::File, at: SeekFrom, length: u64| -> Answer<Vec<u8>> {
        file.seek(at)?;
        let mut bytes = vec![0; length as usize];
        file.read_exact(&mut bytes)?;
        Ok(bytes)
    };
    for entry in entries {
        let path = entry?.path();
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        if name.starts_with("multi-pack-index") {
            return doubt("multi-pack index");
        }
        if !name.ends_with(".idx") {
            continue;
        }
        let parts = || -> Answer<[Vec<u8>; 5]> {
            let mut index = std::fs::File::open(&path)?;
            let mut pack = std::fs::File::open(path.with_extension("pack"))?;
            Ok([
                read(&mut index, SeekFrom::Start(0), 8)?,
                read(&mut index, SeekFrom::Start(8 + 255 * 4), 4)?,
                read(&mut index, SeekFrom::End(-2 * hash as i64), hash)?,
                read(&mut pack, SeekFrom::Start(0), 12)?,
                read(&mut pack, SeekFrom::End(-(hash as i64)), hash)?,
            ])
        };
        let Ok([index_start, index_count, index_pack, pack_start, pack_end]) = parts() else {
            return doubt(UNSOUND_PACK);
        };
        if index_start != b"\xfftOc\0\0\0\x02"
            || !matches!(&pack_start[..8], b"PACK\0\0\0\x02" | b"PACK\0\0\0\x03")
            || pack_start[8..] != index_count[..]
            || pack_end != index_pack
        {
            return doubt(UNSOUND_PACK);
        }
    }
    Ok(())
}

fn is_root(workdir: Option<&Path>, root: &Path) -> bool {
    workdir.is_some_and(|workdir| {
        workdir == root
            || matches!(
                (workdir.canonicalize(), root.canonicalize()),
                (Ok(workdir), Ok(root)) if workdir == root
            )
    })
}

/// The library opens repositories whose format `git` refuses or stores
/// differently, and does not follow what the configuration points to.
fn check_config(repo: &gix::Repository) -> Answer<()> {
    let snapshot = repo.config_snapshot();
    let version = match snapshot.try_integer("core.repositoryformatversion") {
        Ok(None) => 0,
        Ok(Some(version @ (0 | 1))) => version,
        _ => return doubt("repository format version"),
    };
    for section in snapshot.plumbing().sections() {
        let header = section.header();
        let name = header.name().to_ascii_lowercase();
        let keys = || section.value_names().map(|key| key.to_ascii_lowercase());
        match name.as_slice() {
            b"extensions" => {
                if header.subsection_name().is_some() {
                    return doubt("repository extension");
                }
                for key in section.value_names() {
                    let values = section.values(&key);
                    let known = match (version, key.to_ascii_lowercase().as_str()) {
                        // With `worktreeConfig` a second file decides, among
                        // other things, whether there is a work tree.
                        (_, "noop" | "preciousobjects") => true,
                        (1, "objectformat") => {
                            !values.is_empty()
                                && values
                                    .iter()
                                    .all(|value| matches!(value.as_slice(), b"sha1" | b"sha256"))
                        }
                        (1, "refstorage") => {
                            !values.is_empty() && values.iter().all(|value| value == "files")
                        }
                        _ => false,
                    };
                    if !known {
                        return doubt("repository extension");
                    }
                }
            }
            b"include" | b"includeif" => return doubt("config include"),
            // `git` refuses a tree deeper than this, and counts the depth
            // in its own way for each command.
            b"core"
                if header.subsection_name().is_none()
                    && keys().any(|key| key == "maxtreedepth") =>
            {
                return doubt("tree depth limit");
            }
            // The one value found that `git` refuses only where it parses
            // a commit, so that asking it whether it starts shows nothing.
            b"core" if header.subsection_name().is_none() => {
                for key in section.value_names() {
                    if key.eq_ignore_ascii_case("hookspath")
                        && (section.values(&key).len() != 1
                            || section.value_implicit(&key) == Some(None))
                    {
                        return doubt("a hooks path git may refuse");
                    }
                }
            }
            // `git` fetches an object it misses from a promisor remote.
            b"remote" if keys().any(|key| key == "promisor" || key == "partialclonefilter") => {
                return doubt("promisor remote");
            }
            _ => {}
        }
    }
    Ok(())
}

/// `git` on macOS composes the characters of its arguments before it uses
/// them, so a name that this would change is not the name `git` looks up.
pub(super) fn plain(argument: &str) -> Answer<()> {
    if !argument.is_ascii() && matches!(gix::utils::str::precompose(argument.into()), Cow::Owned(_))
    {
        return doubt("argument is not precomposed");
    }
    Ok(())
}

/// Whether `name` is a full ref name `git check-ref-format` accepts.
pub(super) fn valid_ref_name(name: &str) -> bool {
    gix::validate::reference::name(name.into()).is_ok()
}

const ODD_QUERY: &str = "a path git reads in its own way";
const BEYOND_LINK: &str = "a path beyond a symbolic link";
const UNEXAMINED: &str = "a path the library cannot examine";
const LINKED_IGNORE: &str = "an ignore file that is a symbolic link";
const ODD_IGNORE: &str = "an ignore file that is not a file";
const ODD_EXCLUDE: &str = "an exclude file that is not a file";
const LARGE_IGNORE: &str = "a large ignore file";
const UNREAD_IGNORE: &str = "an ignore file the library cannot read";
const NUL_IN_IGNORE: &str = "a NUL byte in an ignore file";
const MARKED: &str = "an ignore file that may start with a byte order mark";
const ENDS_IN_CR: &str = "a carriage return at the end of an ignore file";
const BLANK_PATTERN: &str = "a pattern that is empty or blank";
const ESCAPED_DOLLAR: &str = "a pattern that starts with an escaped dollar";
const ASTERISKS: &str = "two asterisks beside other text";
const ODD_SET: &str = "a bracket and a colon that name no set";
const FOLDED_ESCAPE: &str = "an escape while case is folded";
const FOLDED_CLASS: &str = "a class while case is folded";
const FOLDED_BYTE: &str = "a byte beyond ASCII in a pattern while case is folded";
const FOLDED_CHARSET: &str = "a character set of the user's while case is folded";
const MANY_ASTERISKS: &str = "a pattern with very many asterisks";
const EXCLUDE_NAME: &str = "info/exclude under a name of git's";

/// `git` reads an ignore file of up to 100 MiB since 2.45.3 and of any
/// size before; larger ones than this are left to it.
pub(super) const LARGEST_IGNORE: u64 = 1024 * 1024;

/// From this length on `git` handles the path of a query in ways of its
/// own.
const LONGEST_QUERY: usize = 1000;

const UTF8_MARK: &[u8] = b"\xef\xbb\xbf";

/// The library gives up on a pattern, and takes it for one that does not
/// match, once it has gone this many asterisks deep; `git` goes on.
const DEEPEST_ASTERISKS: usize = 64;

/// Why the library does not fold case as the `git` of this user does,
/// `character_type` being the locale `git` reads `LC_CTYPE` from. Where it
/// holds a name or its end against a path, `git` folds with the C
/// library's table of that locale. The table of the C locale and, on the
/// systems looked at, that of a UTF-8 locale leave an ASCII byte to ASCII
/// and never bring another byte to one; the table of a character set of
/// one byte may (in `tr_TR.ISO8859-9` the byte 0xdd is a capital of `i`).
pub(super) fn character_type_doubt(fold: bool, character_type: Option<&[u8]>) -> Answer<()> {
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
        false => doubt(FOLDED_CHARSET),
    }
}

#[cfg(unix)]
fn byte_path(bytes: &[u8]) -> Answer<&Path> {
    use std::os::unix::ffi::OsStrExt;
    Ok(Path::new(std::ffi::OsStr::from_bytes(bytes)))
}

#[cfg(not(unix))]
fn byte_path(_: &[u8]) -> Answer<&Path> {
    doubt(UNEXAMINED)
}

#[cfg(unix)]
fn same_file(one: &std::fs::Metadata, other: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    (one.dev(), one.ino()) == (other.dev(), other.ino())
}

#[cfg(not(unix))]
fn same_file(_: &std::fs::Metadata, _: &std::fs::Metadata) -> bool {
    false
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

/// The lines of an ignore file as `git` counts them, each without its line
/// feed and without the carriage return before that, and whether there was
/// one.
fn ignore_lines(bytes: &[u8]) -> impl Iterator<Item = (&[u8], bool)> {
    let text = bytes.strip_prefix(UTF8_MARK).unwrap_or(bytes);
    let mut pieces = text.split(|byte| *byte == b'\n').peekable();
    std::iter::from_fn(move || {
        let piece = pieces.next()?;
        if pieces.peek().is_none() {
            return (!piece.is_empty()).then_some((piece, false));
        }
        Some(match piece.strip_suffix(b"\r") {
            Some(line) => (line, true),
            None => (piece, false),
        })
    })
}

/// Why `git` and the library may read `line` differently; it is not empty
/// and not a comment.
fn ignore_line_doubt(line: &[u8], fold: bool) -> Option<&'static str> {
    let trimmed = trim_trailing_spaces(line);
    let core = trimmed.strip_prefix(b"!").unwrap_or(trimmed);
    let blank = |byte: &u8| b" \t\n\x0b\x0c\r".contains(byte);
    let start = core.iter().position(|byte| !blank(byte));
    let end = core.iter().rposition(|byte| !blank(byte));
    match start.zip(end) {
        None => return Some(BLANK_PATTERN),
        Some((start, end)) if &core[start..=end] == b"/" => return Some(BLANK_PATTERN),
        Some(_) => {}
    }
    if core.starts_with(b"\\$") {
        return Some(ESCAPED_DOLLAR);
    }
    if core.iter().filter(|byte| **byte == b'*').count() >= DEEPEST_ASTERISKS {
        return Some(MANY_ASTERISKS);
    }
    // `git` before 2.52 reads two asterisks beside other text in another
    // way than later versions and the library do.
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
            return Some(ASTERISKS);
        }
        at += run;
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
    // In a UTF-8 locale the C library of some systems folds the bytes from
    // 0xc0 on as the letters of Latin-1, so that `git` takes the name
    // `\xc9` for the pattern `\xe9`; the library folds ASCII alone.
    if !core.is_ascii() {
        return Some(FOLDED_BYTE);
    }
    folded_line_doubt(core)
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
fn folded_line_doubt(pattern: &[u8]) -> Option<&'static str> {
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

/// Why the library does not vouch for an ignore file with this content,
/// `fold` being `core.ignoreCase`. With `None`, the patterns the library
/// parses from it match as `git`'s do and stand on the lines `git` counts.
pub(super) fn ignore_file_doubt(bytes: &[u8], fold: bool) -> Option<&'static str> {
    if bytes.len() as u64 > LARGEST_IGNORE {
        return Some(LARGE_IGNORE);
    }
    if bytes.contains(&0) {
        return Some(NUL_IN_IGNORE);
    }
    // The library skips the mark of any encoding, `git` that of UTF-8.
    let marked = |first: &u8| *first >= 0x80 || *first == 0x0e;
    if !bytes.starts_with(UTF8_MARK)
        && (bytes.first().is_some_and(marked) || bytes.starts_with(b"+/v"))
    {
        return Some(MARKED);
    }
    let last = bytes.rsplit(|byte| *byte == b'\n').next();
    if last.is_some_and(|last| last.ends_with(b"\r")) {
        return Some(ENDS_IN_CR);
    }
    for (line, cut) in ignore_lines(bytes) {
        if line.is_empty() && cut {
            return Some(BLANK_PATTERN);
        }
        if line.is_empty() || line[0] == b'#' {
            continue;
        }
        if let Some(reason) = ignore_line_doubt(line, fold) {
            return Some(reason);
        }
    }
    None
}

type IgnoreList = gix::glob::search::pattern::List<gix_ignore::search::Ignore>;

/// One ignore file that was read in full and passed [`ignore_file_doubt`].
struct IgnoreFile {
    list: IgnoreList,
    /// The name `git` prints for the file.
    source: Vec<u8>,
    bytes: Vec<u8>,
    /// Where each line starts and ends in `bytes`, once one was asked for.
    lines: OnceCell<Vec<(usize, usize)>>,
}

impl IgnoreFile {
    /// The content of `file`, or `None` where `git` finds no file. A
    /// shared file is followed through symbolic links, one of a directory
    /// is not.
    fn read(file: &Path, shared: bool) -> Answer<Option<Vec<u8>>> {
        use std::io::Read;
        let found = match shared {
            true => file.metadata(),
            false => file.symlink_metadata(),
        };
        let found = match found {
            Ok(found) => found,
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) =>
            {
                return Ok(None);
            }
            Err(_) => return doubt(UNREAD_IGNORE),
        };
        if !found.is_file() {
            return doubt(match (shared, found.file_type().is_symlink()) {
                (true, _) => ODD_EXCLUDE,
                (false, true) => LINKED_IGNORE,
                (false, false) => ODD_IGNORE,
            });
        }
        if found.len() > LARGEST_IGNORE {
            return doubt(LARGE_IGNORE);
        }
        let Ok(opened) = std::fs::File::open(file) else {
            return doubt(UNREAD_IGNORE);
        };
        // A link may have taken the place of the file since it was looked
        // at.
        if !shared
            && !opened
                .metadata()
                .is_ok_and(|opened| same_file(&opened, &found))
        {
            return doubt(UNREAD_IGNORE);
        }
        let mut bytes = Vec::new();
        match opened.take(LARGEST_IGNORE + 1).read_to_end(&mut bytes) {
            Ok(_) if bytes.len() as u64 <= LARGEST_IGNORE => Ok(Some(bytes)),
            Ok(_) => doubt(LARGE_IGNORE),
            Err(_) => doubt(UNREAD_IGNORE),
        }
    }

    /// The patterns of `file`, which `git` prints as `source`. A file of a
    /// directory has the name `<directory>/.gitignore` below the root and
    /// its patterns count from that directory.
    fn load(
        file: &Path,
        source: &[u8],
        shared: bool,
        (fold, scanned): (bool, bool),
    ) -> Answer<Option<Rc<Self>>> {
        let Some(bytes) = Self::read(file, shared)? else {
            return Ok(None);
        };
        if scanned && let Some(reason) = ignore_file_doubt(&bytes, fold) {
            return doubt(reason);
        }
        let parse = gix_ignore::search::Ignore {
            support_precious: false,
        };
        let name = byte_path(source)?.to_path_buf();
        let base = (!shared).then_some(Path::new(""));
        let list = IgnoreList::from_bytes(&bytes, name, base, parse)?;
        Ok(Some(Rc::new(Self {
            list,
            source: source.to_vec(),
            bytes,
            lines: OnceCell::new(),
        })))
    }

    /// The pattern on line `number` as `git` prints it: the line itself,
    /// not what the library made of it.
    fn pattern(&self, number: usize) -> Answer<Vec<u8>> {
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
            None => doubt(UNREAD_IGNORE),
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
) -> Answer<Option<Decided>> {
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

/// Whether `git` reads `path` as it stands and reaches it through no
/// symbolic link. `directories` keeps what was found for a leading name:
/// true for a directory.
fn plain_query(root: &Path, path: &[u8], directories: &mut HashMap<Vec<u8>, bool>) -> Answer<()> {
    if path.is_empty() || path.contains(&0) || path.starts_with(b"/") || path.starts_with(b":") {
        return doubt(ODD_QUERY);
    }
    let names: Vec<&[u8]> = path.split(|byte| *byte == b'/').collect();
    for (at, name) in names.iter().enumerate() {
        let closes = name.is_empty() && at > 0 && at + 1 == names.len();
        if (name.is_empty() && !closes) || *name == b"." || *name == b".." {
            return doubt(ODD_QUERY);
        }
    }
    if root.as_os_str().len() + 1 + path.len() >= LONGEST_QUERY {
        return doubt(ODD_QUERY);
    }
    let slashes = path.iter().enumerate().filter(|(_, byte)| **byte == b'/');
    for (end, _) in slashes {
        let leading = &path[..end];
        let is_directory = match directories.get(leading) {
            Some(known) => *known,
            None => {
                let found = match root.join(byte_path(leading)?).symlink_metadata() {
                    Ok(found) if found.file_type().is_symlink() => return doubt(BEYOND_LINK),
                    Ok(found) => found.is_dir(),
                    // `git` takes a name that is not there for a
                    // directory.
                    Err(error)
                        if matches!(
                            error.kind(),
                            std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                        ) =>
                    {
                        false
                    }
                    Err(_) => return doubt(UNEXAMINED),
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
    /// For each path the rule that decides it, as `git check-ignore -v
    /// --non-matching --no-index` names it: source, line and pattern. This
    /// is `git`'s own walk: the files are read in its order, a leading
    /// directory that a rule excludes decides for everything below it, and
    /// no file below such a directory is opened. Every file is read anew
    /// in each call, so nothing is stale. Either every path is answered or
    /// the call is a doubt.
    pub(super) fn ignore_rules(
        &self,
        settings: &IgnoreSettings,
        paths: &[&[u8]],
    ) -> Answer<Vec<Option<IgnoreRule>>> {
        self.walk_ignore_rules(settings, paths, true)
    }

    /// [`Self::ignore_rules`]; only a test walks without the scanner.
    fn walk_ignore_rules(
        &self,
        settings: &IgnoreSettings,
        paths: &[&[u8]],
        scanned: bool,
    ) -> Answer<Vec<Option<IgnoreRule>>> {
        let root = self.root.as_path();
        let mut directories = HashMap::new();
        for path in paths {
            plain_query(root, path, &mut directories)?;
        }
        let fold = settings.fold;
        let case = match fold {
            true => gix::glob::pattern::Case::Fold,
            false => gix::glob::pattern::Case::Sensitive,
        };
        const EXCLUDE: &[u8] = b".git/info/exclude";
        let read = (fold, scanned);
        let exclude =
            IgnoreFile::load(&self.common_dir().join("info/exclude"), EXCLUDE, true, read)?;
        let global = match &settings.global {
            Some(global) => IgnoreFile::load(&root.join(global), global.as_bytes(), true, read)?,
            None => None,
        };
        // `git` prints this name for the file of a repository whose `.git`
        // is a directory that names no other common directory, and another
        // one otherwise.
        let mut exclude_named = None;
        let mut named = |rule: &IgnoreRule| -> Answer<()> {
            match rule.0 != EXCLUDE
                || *exclude_named.get_or_insert_with(|| {
                    root.join(".git").is_dir()
                        && matches!(root.join(".git/commondir").try_exists(), Ok(false))
                }) {
                true => Ok(()),
                false => doubt(EXCLUDE_NAME),
            }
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
                        deciding_rule(&in_order(&own, [&exclude, &global]), directory, true, case)?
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
                        let file = root.join(byte_path(&source)?);
                        let file = IgnoreFile::load(&file, &source, false, read)?;
                        loaded.insert(directory.to_vec(), file.clone());
                        file
                    }
                };
                own.extend(file);
                reached += name.len() + 1;
            }
            if decided.is_none() {
                let is_dir = root
                    .join(byte_path(path)?)
                    .symlink_metadata()
                    .is_ok_and(|found| found.is_dir());
                let files = in_order(&own, [&exclude, &global]);
                decided = deciding_rule(&files, path, is_dir, case)?.map(|(rule, _)| rule);
            }
            if let Some(rule) = &decided {
                named(rule)?;
            }
            rules.push(decided);
        }
        Ok(rules)
    }
}

#[cfg(test)]
impl Repo {
    /// [`Self::ignore_rules`] with the scanner of the ignore files switched
    /// off and nothing else changed: what the tests hold against `git` to
    /// show which doubts of the scanner are needed.
    pub(super) fn ignore_rules_unscanned(
        &self,
        settings: &IgnoreSettings,
        paths: &[&[u8]],
    ) -> Answer<Vec<Option<IgnoreRule>>> {
        self.walk_ignore_rules(settings, paths, false)
    }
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
        assert_eq!(
            lines(b"a\n\xef\xbb\xbfb\n"),
            [plain(b"a"), plain(b"\xef\xbb\xbfb")]
        );
    }

    /// For each rule of the scanner the smallest files that need it and the
    /// nearest ones that do not.
    #[test]
    fn the_scanner_doubts_a_shape_and_not_its_neighbour() {
        let either: &[(&[u8], Option<&str>)] = &[
            (b"", None),
            (b"a", None),
            (b"a\n", None),
            (b"# c\n\na\n!b/\n", None),
            (b"\0", Some(NUL_IN_IGNORE)),
            (b"a\nb\0\n", Some(NUL_IN_IGNORE)),
            (b"# \0\n", Some(NUL_IN_IGNORE)),
            (b"\x80", Some(MARKED)),
            (b"\x7f", None),
            (b"\xff\xfe", Some(MARKED)),
            (b"\x0e", Some(MARKED)),
            (b"\x0f", None),
            (b"\x0d\n", Some(BLANK_PATTERN)),
            (b"+/v", Some(MARKED)),
            (b"+/v8-", Some(MARKED)),
            (b"+/w", None),
            (b"a+/v", None),
            (b"\xef\xbb\xbf", None),
            (b"\xef\xbb\xbf+/v\n", None),
            (b"\xef\xbb", Some(MARKED)),
            (b"a\r", Some(ENDS_IN_CR)),
            (b"\r", Some(ENDS_IN_CR)),
            (b"a\n\r", Some(ENDS_IN_CR)),
            (b"\xef\xbb\xbf\r", Some(ENDS_IN_CR)),
            (b"a\r\n", None),
            (b"a\rb", None),
            (b"a\r\r\n", None),
            (b"\r\n", Some(BLANK_PATTERN)),
            (b"a\r\n\r\nb\r\n", Some(BLANK_PATTERN)),
            (b"\r\r\n", Some(BLANK_PATTERN)),
            (b"\n", None),
            (b"a\n\nb\n", None),
            (b" ", Some(BLANK_PATTERN)),
            (b"   \n", Some(BLANK_PATTERN)),
            (b"\t", Some(BLANK_PATTERN)),
            (b"\x0b\x0c", Some(BLANK_PATTERN)),
            (b"/", Some(BLANK_PATTERN)),
            (b"/  ", Some(BLANK_PATTERN)),
            (b" /", Some(BLANK_PATTERN)),
            (b"\t/\t", Some(BLANK_PATTERN)),
            (b"!", Some(BLANK_PATTERN)),
            (b"!/", Some(BLANK_PATTERN)),
            (b"! ", Some(BLANK_PATTERN)),
            (b"a\n!\n", Some(BLANK_PATTERN)),
            (b"!a", None),
            (b"/a", None),
            (b"a/", None),
            (b"//", None),
            (b"!!", None),
            (b"\ta", None),
            (b"# \n#\n", None),
            (b"\\$", Some(ESCAPED_DOLLAR)),
            (b"\\$a", Some(ESCAPED_DOLLAR)),
            (b"!\\$a", Some(ESCAPED_DOLLAR)),
            (b"$", None),
            (b"$a", None),
            (b"a**", Some(ASTERISKS)),
            (b"**a", Some(ASTERISKS)),
            (b"***", Some(ASTERISKS)),
            (b"a/***/b", Some(ASTERISKS)),
            (b"a/**b", Some(ASTERISKS)),
            (b"a**/b", Some(ASTERISKS)),
            (b"** x", Some(ASTERISKS)),
            (b"**/a/**b", Some(ASTERISKS)),
            (b"!a**", Some(ASTERISKS)),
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
            (b"[:", Some(ODD_SET)),
            (b"[a[:", Some(ODD_SET)),
            (b"[a][:", Some(ODD_SET)),
            (b"[[:b ]", Some(ODD_SET)),
            (b"[[:alpha]]", Some(ODD_SET)),
            (b"[[:Alpha:]]", Some(ODD_SET)),
            (b"[[:word:]]", Some(ODD_SET)),
            (b"[[:alpha:][:b]", Some(ODD_SET)),
            (b"[a-[:alpha:]]", Some(ODD_SET)),
            (b"a[:b]", Some(ODD_SET)),
            (b"# [[:b ]\n", None),
        ];
        for (bytes, doubt) in either {
            for fold in [false, true] {
                assert_eq!(ignore_file_doubt(bytes, fold), *doubt, "{bytes:?} {fold}");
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
            (b"a\x80\n", Some(FOLDED_BYTE)),
            (b"\xef\xbb\xbf\x80\n", Some(FOLDED_BYTE)),
            (b"caf\xc3\xa9", Some(FOLDED_BYTE)),
            (b"a\n!*\xe3\x81\x82\n", Some(FOLDED_BYTE)),
            (b"[\xc9\xe9]", Some(FOLDED_BYTE)),
            (b"[a-\xff]", Some(FOLDED_BYTE)),
            (b"\\A\xc9", Some(FOLDED_BYTE)),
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
            (b"x\n[a-c]\n[c-a]\n", Some(FOLDED_CLASS)),
            (b"# [A]\\\n", None),
        ];
        for (bytes, doubt) in folded {
            assert_eq!(ignore_file_doubt(bytes, true), *doubt, "{bytes:?}");
            assert_eq!(ignore_file_doubt(bytes, false), None, "{bytes:?}");
        }
        for fold in [false, true] {
            let below = DEEPEST_ASTERISKS - 1;
            for (unit, count, doubt) in [
                (&b"*a"[..], below, None),
                (b"*a", below + 1, Some(MANY_ASTERISKS)),
                (b"?*", below + 1, Some(MANY_ASTERISKS)),
                (b"*/", below + 1, Some(MANY_ASTERISKS)),
                (b"\\*", below + 1, Some(MANY_ASTERISKS)),
                (b"**/", below / 2, None),
                (b"**/", below / 2 + 1, Some(MANY_ASTERISKS)),
            ] {
                let mut file = [&unit.repeat(count)[..], b"y\n"].concat();
                assert_eq!(ignore_file_doubt(&file, fold), doubt, "{unit:?} {count}");
                file.splice(0..0, *b"!");
                assert_eq!(ignore_file_doubt(&file, fold), doubt, "{unit:?} {count}");
                // Lines are counted one by one, and a comment is none.
                let lines = [&b"*a\n"[..]].concat().repeat(count);
                assert_eq!(ignore_file_doubt(&lines, fold), None);
                file.splice(0..0, *b"#");
                assert_eq!(ignore_file_doubt(&file, fold), None);
            }
        }
        let largest = vec![b'a'; LARGEST_IGNORE as usize];
        assert_eq!(ignore_file_doubt(&largest, false), None);
        let larger = vec![b'a'; LARGEST_IGNORE as usize + 1];
        assert_eq!(ignore_file_doubt(&larger, false), Some(LARGE_IGNORE));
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
                assert!(character_type_doubt(fold, *name).is_ok(), "{name:?}");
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
            let found = character_type_doubt(true, Some(name)).map_err(|doubt| doubt.0);
            assert_eq!(found, Err(FOLDED_CHARSET), "{name:?}");
            assert!(character_type_doubt(false, Some(name)).is_ok(), "{name:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_query_is_taken_as_it_stands_or_left_to_git() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        std::fs::create_dir_all(root.join("dir/sub")).unwrap();
        std::fs::write(root.join("file"), b"").unwrap();
        std::os::unix::fs::symlink("dir", root.join("link")).unwrap();
        std::os::unix::fs::symlink("sub", root.join("dir/inner")).unwrap();
        std::os::unix::fs::symlink("nowhere", root.join("dangling")).unwrap();
        let verdict = |path: &[u8]| plain_query(root, path, &mut HashMap::new()).err();
        let reason = |path: &[u8]| verdict(path).map(|doubt| doubt.0);
        for path in [
            &b"a"[..],
            b"a/",
            b"a/b/",
            b"dir/sub/x",
            b"dir/sub/",
            b"missing/x/y",
            b"file/x",
            b"file/",
            b"link",
            b"dangling",
            b"dir/inner",
            b"...",
            b".a/b.",
            b"a:b",
            b"\xff/\xfe",
            b".git/config",
        ] {
            assert_eq!(reason(path), None, "{path:?}");
        }
        for path in [
            &b""[..],
            b"/",
            b"/a",
            b":a",
            b":/",
            b"a\0",
            b"a//b",
            b"a//",
            b".",
            b"./a",
            b"a/.",
            b"a/./b",
            b"..",
            b"../a",
            b"a/..",
            b"a/../b",
        ] {
            assert_eq!(reason(path), Some(ODD_QUERY), "{path:?}");
        }
        for path in [
            &b"link/x"[..],
            b"link/",
            b"link/sub/x",
            b"dir/inner/x",
            b"dir/inner/",
            b"dangling/x",
            b"dangling/",
        ] {
            assert_eq!(reason(path), Some(BEYOND_LINK), "{path:?}");
        }
        let room = LONGEST_QUERY - root.as_os_str().len() - 1;
        assert_eq!(reason(&vec![b'a'; room - 1]), None);
        assert_eq!(reason(&vec![b'a'; room]), Some(ODD_QUERY));
        // What was found for a leading name is kept for the call.
        let mut kept = HashMap::new();
        plain_query(root, b"dir/sub/x", &mut kept).unwrap();
        plain_query(root, b"file/x/y", &mut kept).unwrap();
        plain_query(root, b"missing/x/y", &mut kept).unwrap();
        let mut found: Vec<(&[u8], bool)> = kept
            .iter()
            .map(|(name, is)| (name.as_slice(), *is))
            .collect();
        found.sort();
        let wanted: [(&[u8], bool); 4] = [
            (b"dir", true),
            (b"dir/sub", true),
            (b"file", false),
            (b"missing", false),
        ];
        assert_eq!(found, wanted);
    }

    #[test]
    fn only_listed_git_variables_keep_the_library() {
        let verdict = |name: &str| unsupported_variable([OsString::from(name)].into_iter());
        for name in [
            "GIT_DIR",
            "GIT_WORK_TREE",
            "GIT_COMMON_DIR",
            "GIT_OBJECT_DIRECTORY",
            "GIT_ALTERNATE_OBJECT_DIRECTORIES",
            "GIT_NAMESPACE",
            "GIT_CEILING_DIRECTORIES",
            "GIT_DISCOVERY_ACROSS_FILESYSTEM",
            "GIT_CONFIG_COUNT",
            "GIT_CONFIG_KEY_0",
            "GIT_CONFIG_VALUE_0",
            "GIT_CONFIG_PARAMETERS",
            "GIT_CONFIG_GLOBAL",
            "GIT_CONFIG_SYSTEM",
            "GIT_CONFIG_NOSYSTEM",
            "GIT_CONFIG",
            "GIT_NO_REPLACE_OBJECTS",
            "GIT_REPLACE_REF_BASE",
            "GIT_GRAFT_FILE",
            "GIT_SHALLOW_FILE",
            "GIT_INDEX_FILE",
            "GIT_QUARANTINE_PATH",
            "GIT_REF_PARANOIA",
            "GIT_NO_LAZY_FETCH",
            "GIT_LITERAL_PATHSPECS",
            "GIT_PREFIX",
            "GIT_EXEC_PATH",
            "GIT_",
            "GIT_SOMETHING_NEW",
        ] {
            assert_eq!(verdict(name), Some(ENVIRONMENT), "{name}");
        }
        for name in [
            "GIT_TRACE",
            "GIT_TRACE2_EVENT",
            "GIT_TRACE_PACKET",
            "GIT_AUTHOR_NAME",
            "GIT_AUTHOR_DATE",
            "GIT_COMMITTER_EMAIL",
            "GIT_SSH",
            "GIT_SSH_COMMAND",
            "GIT_HTTP_USER_AGENT",
            "GIT_SSL_NO_VERIFY",
            "GIT_ASKPASS",
            "GIT_TERMINAL_PROMPT",
            "GIT_EDITOR",
            "GIT_SEQUENCE_EDITOR",
            "GIT_PAGER",
            "GIT_CURL_VERBOSE",
            "GIT_PROGRESS_DELAY",
            "GIT_FLUSH",
            "GIT_OPTIONAL_LOCKS",
            "GIT_DEFAULT_HASH",
            "GIT_DEFAULT_REF_FORMAT",
            "GIT",
            "GITHUB_TOKEN",
            "HOME",
            "PATH",
            "WORKSPACE_MGR_GIT_BACKEND",
            "",
        ] {
            assert_eq!(verdict(name), None, "{name}");
        }
        assert_eq!(unsupported_variable(std::iter::empty()), None);
        let mixed = ["HOME", "GIT_TRACE", "GIT_DIR", "PATH"].map(OsString::from);
        assert_eq!(unsupported_variable(mixed.into_iter()), Some(ENVIRONMENT));
    }

    #[cfg(unix)]
    #[test]
    fn a_git_variable_whose_name_is_not_text_is_unsupported() {
        use std::os::unix::ffi::OsStringExt;
        let verdict =
            |name: &[u8]| unsupported_variable([OsString::from_vec(name.to_vec())].into_iter());
        assert_eq!(verdict(b"GIT_\xff"), Some(ENVIRONMENT));
        assert_eq!(verdict(b"OTHER_\xff"), None);
    }

    /// The id `name` has in the bytes of a packed-refs file.
    fn scan_packed(
        content: &[u8],
        name: &str,
        hex: usize,
    ) -> std::result::Result<Option<String>, &'static str> {
        let records = packed_records(content, hex).map_err(|doubt| doubt.0)?;
        let packed = Packed {
            content: content.to_vec(),
            records,
            theirs: None,
            replace: false,
            taken: 0,
        };
        Ok(packed.find(name.as_bytes(), hex))
    }

    #[test]
    fn a_loose_ref_is_read_only_in_its_plain_forms() {
        let id = "0123456789abcdef0123456789abcdef01234567";
        let read = |content: &str| parse_loose(content.as_bytes(), 40);
        let found = Some(Loose::Id(id.to_owned()));
        for tail in ["", "\n", " ", "\t", "\r\n", " junk\n", "\nmore\n"] {
            assert_eq!(read(&format!("{id}{tail}")), found, "{tail:?}");
        }
        assert_eq!(read(&id.to_ascii_uppercase()), found);
        for content in [
            String::new(),
            "\n".to_owned(),
            id[..39].to_owned(),
            format!("{}\n", &id[..39]),
            format!("{id}0"),
            format!("{id}junk"),
            format!("{id}\0"),
            format!(" {id}"),
            format!("{}g", &id[..39]),
            "ref:refs/heads/main".to_owned(),
            "Ref: refs/heads/main".to_owned(),
            "ref: refs/heads/\u{ff}".replace('\u{ff}', "\u{fffd}"),
        ] {
            let expected = content
                .ends_with('\u{fffd}')
                .then(|| Loose::Symbolic("refs/heads/\u{fffd}".to_owned()));
            assert_eq!(read(&content), expected, "{content:?}");
        }
        assert_eq!(parse_loose(b"ref: refs/heads/\xff\n", 40), None);
        assert_eq!(read(id), parse_loose(id.as_bytes(), 40));
        assert_eq!(parse_loose(id.as_bytes(), 64), None);
        // The target is taken as it is; whether it names a ref is asked later.
        for (content, target) in [
            ("ref: refs/heads/main\n", "refs/heads/main"),
            ("ref: refs/heads/main", "refs/heads/main"),
            ("ref:  refs/heads/main\n", " refs/heads/main"),
            ("ref: refs/heads/main \n", "refs/heads/main "),
            ("ref: refs/heads/main\r\n", "refs/heads/main\r"),
            ("ref: refs/heads/main\nmore\n", "refs/heads/main\nmore"),
        ] {
            assert_eq!(read(content), Some(Loose::Symbolic(target.to_owned())));
            let named = ref_name(target).is_ok();
            assert_eq!(named, target == "refs/heads/main", "{content:?}");
        }
    }

    #[test]
    fn packed_refs_are_read_only_as_git_writes_them() {
        let (a, b) = ("a".repeat(40), "b".repeat(40));
        let header = "# pack-refs with: peeled fully-peeled sorted \n";
        let scan = |content: &str, name: &str| scan_packed(content.as_bytes(), name, 40);
        let records = format!("{a} refs/heads/a\n{b} refs/tags/t\n^{a}\n");
        for content in [format!("{header}{records}"), records.clone()] {
            assert_eq!(scan(&content, "refs/heads/a"), Ok(Some(a.clone())));
            assert_eq!(scan(&content, "refs/tags/t"), Ok(Some(b.clone())));
            for name in ["refs/heads/b", "refs/heads", "refs/heads/a ", "refs/tags/T"] {
                assert_eq!(scan(&content, name), Ok(None), "{name}");
            }
        }
        assert_eq!(scan("", "refs/heads/a"), Ok(None));
        assert_eq!(scan(header, "refs/heads/a"), Ok(None));
        let upper = a.to_ascii_uppercase();
        for content in [
            "\n".to_owned(),
            records.trim_end().to_owned(),
            records.replace('\n', "\r\n"),
            format!("{records}\n"),
            format!("\n{records}"),
            format!("{header}{header}{records}"),
            format!("# pack-refs with:\n{records}"),
            format!("# comment\n{records}"),
            format!("^{a}\n{records}"),
            format!("{records}^{a}\n"),
            format!("{records}^{}\n", &a[..39]),
            format!("{b} refs/tags/t\n{a} refs/heads/a\n"),
            format!("{a} refs/heads/a\n{b} refs/heads/a\n"),
            format!("{upper} refs/heads/a\n"),
            format!("{} refs/heads/a\n", &a[..39]),
            format!("{a}0 refs/heads/a\n"),
            format!("{a}  refs/heads/a\n").replacen("  ", "\t", 1),
            format!("{a} \n"),
            format!("{a}\n"),
            format!("{a} refs/heads/a\0\n"),
            format!("{a} refs/heads/\u{7f}\n"),
            format!("{header}{a} refs/heads/a\tx\n"),
            "garbage here\n".to_owned(),
            format!("{} refs/heads/a\n", "a".repeat(64)),
        ] {
            assert_eq!(
                scan(&content, "refs/heads/a"),
                Err(PACKED_REFS),
                "{content:?}"
            );
        }
        let long = format!("{} refs/heads/a\n", "a".repeat(64));
        let found = scan_packed(long.as_bytes(), "refs/heads/a", 64);
        assert_eq!(found, Ok(Some("a".repeat(64))));
    }

    #[test]
    fn a_commit_is_linked_only_by_the_head_git_writes() {
        let id = "0123456789abcdef0123456789abcdef01234567";
        let who = "A U Thor <author@example.invalid>";
        let head = |parents: &str, committer: &str| {
            format!("tree {id}\n{parents}author {who} 5 +0000\ncommitter {committer}\n\ntext\n")
        };
        let links = |text: String| {
            commit_links(text.as_bytes(), 40).map(|(parents, seconds)| (parents.len(), seconds))
        };
        let parent = format!("parent {id}\n");
        assert_eq!(links(head("", &format!("{who} 17 +0100"))), Some((0, 17)));
        assert_eq!(
            links(head(&parent.repeat(3), &format!("{who} 0 -1130"))),
            Some((3, 0))
        );
        assert_eq!(
            links(head(
                "",
                "Odd > Name <odd@example.invalid> 123456789012345678 +0000"
            )),
            Some((0, 123_456_789_012_345_678))
        );
        for committer in [
            who.to_owned(),
            format!("{who} 17"),
            format!("{who} 17 0100"),
            format!("{who} 17 +100"),
            format!("{who} 17 +01000"),
            format!("{who}  17 +0100"),
            format!("{who} -17 +0100"),
            format!("{who} +17 +0100"),
            format!("{who} 1234567890123456789 +0000"),
            format!("{who} 17 +0100 "),
            "no mail 17 +0100".to_owned(),
        ] {
            assert_eq!(links(head("", &committer)), None, "{committer:?}");
        }
        let upper = format!("parent {}\n", id.to_uppercase());
        for parents in [&upper, "parent 0123\n", "parent  \n"] {
            assert_eq!(links(head(parents, &format!("{who} 17 +0100"))), None);
        }
        let text = head("", &format!("{who} 17 +0100"));
        assert_eq!(links(text.replacen("author", "Author", 1)), None);
        assert_eq!(links(text.replacen("tree ", "tree  ", 1)), None);
        assert_eq!(links(text[..text.len() - 5].to_owned()), Some((0, 17)));
        assert_eq!(links(text[..text.find("\n\n").unwrap()].to_owned()), None);
        assert_eq!(commit_links(text.as_bytes(), 64), None);
    }

    #[test]
    fn arguments_git_would_recompose_are_not_plain() {
        for argument in ["", "refs/heads/main", "\u{e4}", "\u{4e2d}\u{6587}"] {
            assert!(plain(argument).is_ok(), "{argument:?}");
        }
        assert!(plain("refs/heads/a\u{308}").is_err());
    }
}
