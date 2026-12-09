//! Local read-only queries answered by the Git library instead of a `git`
//! process. A body here returns a value only when it is the one `git` would
//! print; everything else is a [`Doubt`], and the caller then runs `git`.
//!
//! A repository is opened for one call and dropped with it, as a `git`
//! process would be: no handle is kept, so nothing read here can be stale and
//! nothing is shared between threads.

// Most of this is first called by the queries that move here next.
#![allow(dead_code)]

use std::borrow::Cow;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// Why the library does not answer. It is never shown to the user: the answer
/// and any error then come from `git`.
#[derive(Debug)]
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
        // Without it `git` searches upwards, or is in a bare repository
        // where `safe.bareRepository` decides.
        let entry = root.join(".git");
        let Ok(entry_kind) = entry.metadata() else {
            return doubt("no .git entry in the root");
        };
        let Ok(mut inner) = gix::open::Options::isolated()
            .strict_config(true)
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
        let common = inner.common_dir();
        if !matches!(common.join("reftable").try_exists(), Ok(false)) {
            return doubt("reftable directory");
        }
        if !matches!(common.join("info/grafts").try_exists(), Ok(false)) {
            return doubt("grafts file");
        }
        match purpose {
            // Without a replace ref `core.useReplaceRefs`, wherever it is
            // set, changes nothing.
            Purpose::Replaced => {
                let references = inner.references()?;
                if references.prefixed("refs/replace/")?.next().is_some() {
                    return doubt("replace refs");
                }
            }
            Purpose::Unreplaced => inner.objects.ignore_replacements = true,
        }
        Ok(Self {
            inner,
            root: root.to_path_buf(),
        })
    }

    pub(super) fn object_format(&self) -> Answer<&'static str> {
        match self.inner.object_hash() {
            gix::hash::Kind::Sha1 => Ok("sha1"),
            gix::hash::Kind::Sha256 => Ok("sha256"),
            _ => doubt("object format"),
        }
    }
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
                        (_, "noop" | "preciousobjects" | "worktreeconfig") => true,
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

#[cfg(test)]
mod tests {
    use super::*;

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

    #[test]
    fn arguments_git_would_recompose_are_not_plain() {
        for argument in ["", "refs/heads/main", "\u{e4}", "\u{4e2d}\u{6587}"] {
            assert!(plain(argument).is_ok(), "{argument:?}");
        }
        assert!(plain("refs/heads/a\u{308}").is_err());
    }
}
