//! The refs below a prefix as `git for-each-ref` lists them, and the
//! deletion of a ref as `git update-ref -d` makes it.
//!
//! The listing reads every loose ref before it reads `packed-refs`, as
//! `git` does: a `git pack-refs` that runs meanwhile writes a ref into
//! `packed-refs` before it removes the loose file, so a ref that exists
//! throughout is listed whatever moment the pack falls on. The listing
//! decides which objects in a bucket are still referenced, so a ref left
//! out would let them go.

use std::collections::BTreeMap;
use std::path::PathBuf;

use super::super::RefEntry;
use super::super::facts::boolean_of;
use super::{Lib, Peeled, Repo, failed, unsupported, valid_ref_name};
use crate::error::{Error, Result};

/// The refs a checkout keeps for itself, in its own Git directory.
const OWN_REFS: [&str; 3] = ["refs/bisect/", "refs/worktree/", "refs/rewritten/"];

/// What the loose file of a ref holds, as `git` reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Raw {
    Object(gix::ObjectId),
    Symbolic(Vec<u8>),
    /// Neither: a file `git` cannot read as a ref.
    Broken,
}

/// The white space of `git`, which has no vertical tab and no form feed.
fn space(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\n' | b'\r')
}

/// The contents of a loose ref file as `git` reads them: white space cut
/// from the end, the text up to a NUL, `ref:` and a name, or an id that
/// white space or the end follows.
fn parse_loose(contents: &[u8], kind: gix::hash::Kind) -> Raw {
    let end = contents
        .iter()
        .rposition(|byte| !space(*byte))
        .map_or(0, |last| last + 1);
    let text = &contents[..end];
    let text = &text[..text
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(text.len())];
    if let Some(rest) = text.strip_prefix(b"ref:") {
        let start = rest
            .iter()
            .position(|byte| !space(*byte))
            .unwrap_or(rest.len());
        return Raw::Symbolic(rest[start..].to_vec());
    }
    let length = kind.len_in_hex();
    match text.get(..length) {
        Some(hex)
            if hex.iter().all(u8::is_ascii_hexdigit)
                && text.get(length).is_none_or(|byte| space(*byte)) =>
        {
            gix::ObjectId::from_hex(hex).map_or(Raw::Broken, Raw::Object)
        }
        _ => Raw::Broken,
    }
}

/// Whether `for-each-ref` lists `name` for `pattern`, which holds no
/// wildcard: the name is the pattern or continues it after a slash.
fn matches_as_path(name: &[u8], pattern: &[u8]) -> bool {
    name.starts_with(pattern)
        && (name.len() == pattern.len()
            || name[pattern.len()] == b'/'
            || pattern.last() == Some(&b'/'))
}

/// A ref as the listing finds it, before it is formatted.
enum Found {
    Listed {
        id: gix::ObjectId,
        symbolic: Option<String>,
    },
    /// A symbolic ref that does not resolve, which `git` leaves out.
    Dangling,
    /// A ref `git` warns about and skips: this program fails instead.
    Broken(&'static str),
}

impl Repo {
    /// The directory below which `git` keeps the loose file and the reflog
    /// of the ref or the directory of refs `name`: the Git directory of the
    /// checkout for the refs it keeps for itself, the directory all
    /// checkouts share for the others.
    fn ref_base(&self, name: &str) -> &std::path::Path {
        let own = !name.starts_with("refs/")
            || OWN_REFS
                .iter()
                .any(|own| name.starts_with(own) || name == &own[..own.len() - 1]);
        match own {
            true => self.inner.git_dir(),
            false => self.common_dir(),
        }
    }

    /// Where `git` keeps the loose file of the ref or the directory of
    /// refs `name`.
    fn loose_path(&self, name: &str) -> PathBuf {
        self.ref_base(name).join(name)
    }

    /// What the loose file of `name` holds; `None` where there is none.
    fn loose_raw(&self, name: &str) -> Result<Option<Raw>> {
        let path = self.loose_path(name);
        let metadata = match std::fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) =>
            {
                return Ok(None);
            }
            Err(error) => {
                return failed(format!("cannot read the Git ref {name}: {error}"));
            }
        };
        if metadata.file_type().is_symlink()
            && let Ok(target) = std::fs::read_link(&path)
            && target.as_os_str().as_encoded_bytes().starts_with(b"refs/")
        {
            return unsupported(format!(
                "the Git ref {name} is a symbolic link to {}, which Git reads as a \
                 symbolic ref (core.preferSymlinkRefs)",
                target.display()
            ));
        }
        if std::fs::metadata(&path).is_ok_and(|metadata| metadata.is_dir()) {
            return Ok(None);
        }
        match std::fs::read(&path) {
            Ok(contents) => Ok(Some(parse_loose(&contents, self.inner.object_hash()))),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => failed(format!("cannot read the Git ref {name}: {error}")),
        }
    }

    /// Every loose ref whose name begins with `prefix`, with what its file
    /// holds, in the order of the directories.
    fn loose_refs(
        &self,
        directory: &str,
        prefix: &[u8],
        found: &mut Vec<(Vec<u8>, Raw)>,
    ) -> Result<()> {
        let path = self.loose_path(directory);
        let mut names: Vec<Vec<u8>> = match std::fs::read_dir(&path) {
            Ok(entries) => {
                let mut names = Vec::new();
                for entry in entries {
                    let entry = entry.map_err(|error| {
                        Error::message(format!(
                            "cannot list the Git refs in {}: {error}",
                            path.display()
                        ))
                    })?;
                    names.push(entry.file_name().into_encoded_bytes());
                }
                names
            }
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) =>
            {
                Vec::new()
            }
            Err(error) => {
                return failed(format!(
                    "cannot list the Git refs in {}: {error}",
                    path.display()
                ));
            }
        };
        // The refs of the checkout itself stand in its Git directory,
        // whether or not the shared directory has a directory of the name.
        if directory == "refs/" {
            for own in OWN_REFS {
                let name = own.as_bytes()["refs/".len()..own.len() - 1].to_vec();
                if !names.contains(&name) {
                    names.push(name);
                }
            }
        }
        for name in names {
            if name.first() == Some(&b'.') || name.ends_with(b".lock") {
                continue;
            }
            let Ok(text) = String::from_utf8(name) else {
                // A name that is not UTF-8 cannot be a full ref name here.
                return unsupported(format!(
                    "a Git ref in {} whose name is not UTF-8",
                    path.display()
                ));
            };
            let full = format!("{directory}{text}");
            let within = |name: &[u8]| name.starts_with(prefix) || prefix.starts_with(name);
            if !within(full.as_bytes()) {
                continue;
            }
            // Through a symbolic link, as `git` looks; what is neither a
            // directory nor a file is passed over.
            match std::fs::metadata(self.loose_path(&full)) {
                Ok(metadata) if metadata.is_dir() => {
                    let below = format!("{full}/");
                    if within(below.as_bytes()) {
                        self.loose_refs(&below, prefix, found)?;
                    }
                }
                Ok(metadata) if metadata.is_file() && full.as_bytes().starts_with(prefix) => {
                    if let Some(raw) = self.loose_raw(&full)? {
                        found.push((full.into_bytes(), raw));
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// The refs of `packed-refs`, read anew, by name.
    fn packed_refs(&self) -> Result<BTreeMap<Vec<u8>, gix::ObjectId>> {
        let mut packed = BTreeMap::new();
        let Some(buffer) = self.inner.refs.open_packed_buffer().lib()? else {
            return Ok(packed);
        };
        for reference in buffer.iter().lib()? {
            let reference = reference.map_err(|error| {
                Error::message(format!(
                    "failed to list refs: ignoring broken ref in packed-refs: {error}"
                ))
            })?;
            packed.insert(reference.name.as_bstr().to_vec(), reference.target());
        }
        Ok(packed)
    }

    /// The object a symbolic ref's target resolves to through at most
    /// `left` more refs, as `git` resolves a ref for reading, and the name
    /// of the last ref; `None` where it does not resolve.
    fn resolve_target(
        &self,
        mut target: Vec<u8>,
        packed: &BTreeMap<Vec<u8>, gix::ObjectId>,
        left: usize,
    ) -> Result<Option<(String, gix::ObjectId)>> {
        for _ in 0..left {
            let Ok(name) = String::from_utf8(target) else {
                return Ok(None);
            };
            if !valid_ref_name(&name) {
                return Ok(None);
            }
            let raw = match self.loose_raw(&name)? {
                Some(raw) => raw,
                None => match packed.get(name.as_bytes()) {
                    Some(id) => Raw::Object(*id),
                    None => return Ok(None),
                },
            };
            match raw {
                Raw::Object(id) if id.is_null() => return Ok(None),
                Raw::Object(id) => return Ok(Some((name, id))),
                Raw::Symbolic(next) => target = next,
                Raw::Broken => return Ok(None),
            }
        }
        Ok(None)
    }

    /// The refs whose names are `prefix` or continue it after a slash, as
    /// `git for-each-ref --format=%(refname)%00%(objectname)%00%(symref)
    /// <prefix>` lists them, and with `peel_tags` the object a tag finally
    /// names as `%(*objectname)` gives it. A ref `git` warns about and
    /// skips fails the listing; a symbolic ref that does not resolve is
    /// left out, as `git` leaves it out.
    pub(in crate::git) fn refs_under(
        &self,
        prefix: &str,
        peel_tags: bool,
    ) -> Result<Vec<RefEntry>> {
        if prefix.is_empty() || prefix.contains(['*', '?', '[', '\\']) {
            return failed(format!(
                "refs are listed below a literal prefix, not {prefix:?}"
            ));
        }
        if let Some(paranoia) = std::env::var_os("GIT_REF_PARANOIA")
            && boolean_of(Some(paranoia.as_encoded_bytes())) != Some(true)
        {
            return unsupported(
                "GIT_REF_PARANOIA set to false, with which `git` leaves out refs it cannot read",
            );
        }
        let start = match prefix.rfind('/') {
            Some(slash) => &prefix[..=slash],
            None => "refs/",
        };
        let mut loose = Vec::new();
        if start.starts_with("refs/") {
            self.loose_refs(start, prefix.as_bytes(), &mut loose)?;
        } else if !"refs/".starts_with(prefix) {
            return Ok(Vec::new());
        } else {
            self.loose_refs("refs/", b"refs/", &mut loose)?;
        }
        // Only now, after every loose ref.
        let packed = self.packed_refs()?;

        let mut found: BTreeMap<Vec<u8>, Found> = BTreeMap::new();
        for (name, raw) in loose {
            let text = String::from_utf8_lossy(&name).into_owned();
            let named = valid_ref_name(&text);
            // A name `git` refuses is not even read.
            let entry = match raw {
                _ if !named => Found::Broken("ignoring ref with broken name"),
                Raw::Broken => Found::Broken("ignoring broken ref"),
                Raw::Object(id) if id.is_null() => Found::Broken("ignoring broken ref"),
                Raw::Object(id) => Found::Listed { id, symbolic: None },
                Raw::Symbolic(target) => match self.resolve_target(target, &packed, 4)? {
                    Some((last, id)) => Found::Listed {
                        id,
                        symbolic: Some(last),
                    },
                    None => Found::Dangling,
                },
            };
            found.insert(name, entry);
        }
        for (name, id) in &packed {
            if !found.contains_key(name) {
                let named = std::str::from_utf8(name).is_ok_and(valid_ref_name);
                let entry = match named {
                    true => Found::Listed {
                        id: *id,
                        symbolic: None,
                    },
                    false => Found::Broken("ignoring ref with broken name"),
                };
                found.insert(name.clone(), entry);
            }
        }

        let mut listed = Vec::new();
        // `git` visits every ref whose name begins with the prefix, warns
        // about a broken one, and only then matches the rest as paths.
        for (name, entry) in found {
            if !name.starts_with(prefix.as_bytes()) {
                continue;
            }
            let shown = String::from_utf8_lossy(&name).into_owned();
            let (id, symbolic) = match entry {
                Found::Listed { id, symbolic } => (id, symbolic),
                Found::Dangling => continue,
                Found::Broken(warning) => {
                    return failed(format!(
                        "failed to list refs under {prefix}: warning: {warning} {shown}"
                    ));
                }
            };
            if !matches_as_path(&name, prefix.as_bytes()) {
                continue;
            }
            let name = shown;
            let peeled = match peel_tags {
                false => None,
                true => self.peeled_tag(&name, id)?,
            };
            listed.push(RefEntry {
                name,
                oid: id.to_hex().to_string(),
                symbolic_target: symbolic,
                peeled: peeled.map(|id| id.to_hex().to_string()),
            });
        }
        Ok(listed)
    }

    /// What `git rev-list --all` starts from, in the order it reads them:
    /// the refs by name, `HEAD`, and the `HEAD` of every other checkout
    /// whose registration names one, in the order of the directory. A
    /// `HEAD` that does not resolve is passed over; a broken ref fails, as
    /// `git` fails for it.
    pub(super) fn all_tips(&self) -> Result<Vec<(String, gix::ObjectId)>> {
        if self.inner.git_dir() != self.common_dir() {
            return unsupported(
                "`--all` in a linked checkout, whose own refs and the main checkout's HEAD \
                 `git` adds",
            );
        }
        let mut tips = Vec::new();
        for entry in self.refs_under("refs/", false)? {
            let id = gix::ObjectId::from_hex(entry.oid.as_bytes())
                .map_err(|error| Error::message(format!("bad object {}: {error}", entry.name)))?;
            tips.push((entry.name, id));
        }
        let packed = self.packed_refs()?;
        let mut head = |name: String, file: PathBuf| -> Result<()> {
            let contents = match std::fs::read(&file) {
                Ok(contents) => contents,
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                    ) =>
                {
                    return Ok(());
                }
                // A directory or an unreadable file resolves to nothing.
                Err(_) => return Ok(()),
            };
            let id = match parse_loose(&contents, self.inner.object_hash()) {
                Raw::Object(id) => Some(id),
                Raw::Symbolic(target) => self.resolve_target(target, &packed, 4)?.map(|(_, id)| id),
                Raw::Broken => None,
            };
            match id {
                Some(id) if id.is_null() => failed(format!("bad object {name}")),
                Some(id) => {
                    tips.push((name, id));
                    Ok(())
                }
                None => Ok(()),
            }
        };
        head("HEAD".to_owned(), self.inner.git_dir().join("HEAD"))?;
        let registry = self.common_dir().join("worktrees");
        let Ok(entries) = std::fs::read_dir(&registry) else {
            return Ok(tips);
        };
        for entry in entries {
            let entry = entry.map_err(|error| {
                Error::message(format!("cannot list {}: {error}", registry.display()))
            })?;
            let own = entry.path();
            // `git` knows a checkout by the path its registration names.
            if std::fs::read(own.join("gitdir")).is_ok_and(|named| !named.is_empty()) {
                let name = format!("worktrees/{}/HEAD", entry.file_name().to_string_lossy());
                head(name, own.join("HEAD"))?;
            }
        }
        Ok(tips)
    }

    /// What `%(*objectname)` gives for a ref to `id`: for a tag, the
    /// object it finally names; nothing for any other object.
    fn peeled_tag(&self, name: &str, id: gix::ObjectId) -> Result<Option<gix::ObjectId>> {
        let Some(header) = self.header(id)? else {
            return failed(format!("missing object {id} for {name}"));
        };
        if header.kind() != gix::objs::Kind::Tag {
            return Ok(None);
        }
        match self.peeled(id, false)? {
            Peeled::Object(target, _) => Ok(Some(target)),
            Peeled::Missing(missing) => failed(format!("missing object {missing} for {name}")),
            Peeled::NoTree => failed(format!("bad tag {id} for {name}")),
        }
    }

    /// Deletes the ref `name` where it holds `expected`, as `git update-ref
    /// [--no-deref] -d <name> <expected>` does: its loose file, its line in
    /// `packed-refs` and its reflog, under the locks of the ref store. A
    /// symbolic ref, and the branch `HEAD` names, whose deletion `git` also
    /// writes into the reflog of `HEAD`, are refused as setups not handled.
    pub(in crate::git) fn delete_ref(&self, name: &str, expected: &str) -> Result<()> {
        use gix::refs::Target;
        use gix::refs::transaction::{Change, PreviousValue, RefEdit, RefLog};

        let refused = |detail: String| Error::RefUpdate {
            name: name.to_owned(),
            detail,
            locked: false,
        };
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
        let Some(old) = self.resolve(expected)? else {
            return Err(refused(format!("{expected}: not a valid SHA1")));
        };
        let facts = self.facts();
        if let Some(hook) = facts.hook("reference-transaction", &self.root, self.common_dir()) {
            return unsupported(format!(
                "a reference-transaction hook ({hook}), which an in-process ref update cannot run"
            ));
        }
        if let Some(Target::Symbolic(target)) = self.find_ref("HEAD")?.map(|head| head.target)
            && target.as_bstr() == name
        {
            return unsupported(format!(
                "deleting {name}, which HEAD names: `git` also writes the deletion into the \
                 reflog of HEAD"
            ));
        }
        // `git` keeps the directory of each kind of ref, such as
        // `refs/heads`, and its reflogs; the library may remove it.
        let kept: Vec<PathBuf> = {
            let mut parts = name.splitn(3, '/');
            let kind = match (parts.next(), parts.next()) {
                (Some(first), Some(second)) => format!("{first}/{second}"),
                _ => name.to_owned(),
            };
            let base = self.ref_base(name);
            [base.join(&kind), base.join("logs").join(&kind)]
                .into_iter()
                .filter(|directory| directory.is_dir())
                .collect()
        };
        let full =
            gix::refs::FullName::try_from(name).map_err(|error| refused(error.to_string()))?;
        // The library reads `packed-refs` before it locks the ref; a `git
        // pack-refs` in between moves the ref out of its sight. The ref is
        // read anew and the deletion tried again while it holds `expected`.
        const ATTEMPTS: usize = 5;
        let mut attempt = 0;
        let result = loop {
            attempt += 1;
            match self.find_ref(name)?.map(|found| found.target) {
                Some(Target::Symbolic(_)) => {
                    break unsupported(format!("deleting {name}, which is a symbolic ref"));
                }
                Some(Target::Object(found)) if found != old => {
                    break Err(unlockable(format!("is at {found} but expected {old}")));
                }
                Some(Target::Object(_)) => {}
                None => {
                    break Err(unlockable(format!("unable to resolve reference '{name}'")));
                }
            }
            let edit = RefEdit {
                change: Change::Delete {
                    expected: PreviousValue::MustExistAndMatch(Target::Object(old)),
                    log: RefLog::AndReference,
                },
                name: full.clone(),
                deref: false,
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
            let error = match prepared {
                Ok(transaction) => match transaction.commit(None::<gix::actor::SignatureRef<'_>>) {
                    Ok(_) => break Ok(()),
                    Err(error) => error.to_string(),
                },
                Err(error) => error.to_string(),
            };
            // The library takes `packed-refs` anew only where its time is
            // later than the one it read, which a `git pack-refs` within the
            // same second of a coarse clock is not: it is read anew here,
            // before a ref it no longer finds is taken for gone.
            if self.inner.refs.packed_refs_path().exists() {
                self.inner
                    .refs
                    .force_refresh_packed_buffer()
                    .map_err(|error| refused(error.to_string()))?;
            }
            let still = self.find_ref(name)?.map(|found| found.target);
            if still.is_none() {
                // Gone, which is what was asked.
                break Ok(());
            }
            if attempt >= ATTEMPTS || still != Some(Target::Object(old)) {
                break Err(unlockable(error.replace('\n', " ")));
            }
        };
        for directory in kept {
            let _ = std::fs::create_dir_all(directory);
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loose_files_are_read_as_git_reads_them() {
        let kind = gix::hash::Kind::Sha1;
        let hex = "0123456789abcdef0123456789abcdef01234567";
        let id = gix::ObjectId::from_hex(hex.as_bytes()).unwrap();
        assert_eq!(
            parse_loose(format!("{hex}\n").as_bytes(), kind),
            Raw::Object(id)
        );
        assert_eq!(
            parse_loose(format!("{hex} trailing").as_bytes(), kind),
            Raw::Object(id)
        );
        assert_eq!(
            parse_loose(hex.to_uppercase().as_bytes(), kind),
            Raw::Object(id)
        );
        assert_eq!(parse_loose(format!("{hex}x").as_bytes(), kind), Raw::Broken);
        assert_eq!(parse_loose(&hex.as_bytes()[..39], kind), Raw::Broken);
        assert_eq!(parse_loose(b"garbage\n", kind), Raw::Broken);
        assert_eq!(
            parse_loose(b"ref:  refs/heads/main \n", kind),
            Raw::Symbolic(b"refs/heads/main".to_vec())
        );
        assert_eq!(
            parse_loose(b"ref:refs/heads/main", kind),
            Raw::Symbolic(b"refs/heads/main".to_vec())
        );
    }

    #[test]
    fn names_match_a_prefix_as_paths() {
        assert!(matches_as_path(b"refs/heads/main", b"refs/heads"));
        assert!(matches_as_path(b"refs/heads/main", b"refs/heads/"));
        assert!(matches_as_path(b"refs/heads", b"refs/heads"));
        assert!(!matches_as_path(b"refs/headsx/main", b"refs/heads"));
        assert!(!matches_as_path(b"refs/heads/main", b"refs/hea"));
        assert!(matches_as_path(b"refs/heads/ab", b"refs/heads/"));
    }
}
