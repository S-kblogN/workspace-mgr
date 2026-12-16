use std::path::PathBuf;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{0}")]
    Message(String),

    /// A provider or connection failure that may succeed when repeated. It
    /// prints exactly like a message; only a caller that owns a recovery
    /// protocol for the failed operation may act on the distinction.
    /// `unanswered` says the request may have reached the provider without a
    /// usable answer coming back, so a write may still take effect later.
    #[error("{detail}")]
    Transient { detail: String, unanswered: bool },

    #[error("failed to read or write {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("invalid TOML in {path}: {source}")]
    Toml {
        path: PathBuf,
        #[source]
        source: toml::de::Error,
    },

    #[error("invalid YAML in {path}: {source}")]
    Yaml {
        path: PathBuf,
        #[source]
        source: Box<crate::yaml::Error>,
    },

    #[error("required command is not available: {0}")]
    MissingCommand(String),

    #[error("{command} failed with exit code {code}: {detail}")]
    Command {
        command: String,
        code: i32,
        detail: String,
    },

    /// An update of a ref that the program made in-process and that was
    /// refused. `locked` says that another writer held the ref or that the
    /// ref did not hold the value expected: the cases `git` words as
    /// "cannot lock ref".
    #[error("cannot update the ref {name}: {detail}")]
    RefUpdate {
        name: String,
        detail: String,
        locked: bool,
    },

    /// An index file that another process wrote between the program's read
    /// of it and its write under the lock: the write would lose what that
    /// process wrote, and the update is made again from a new read.
    #[error(
        "the Git index {path} was written by another process while this command updated it; run the command again"
    )]
    IndexChanged { path: PathBuf },

    /// A child that a signal ended has no exit code, and its partial output
    /// answers nothing, so no caller may read it as a result.
    #[error("{command} did not exit normally ({status}): {detail}")]
    Terminated {
        command: String,
        status: String,
        detail: String,
    },

    /// A command that talks to a remote, stopped at its bound: it had not
    /// finished within its time, or had reported nothing for as long.
    /// Whatever it had written answers nothing, and asked again it may
    /// answer.
    #[error(
        "{command} was stopped {bound}: {detail}\nThe Git remote did not answer in time; retry when it can be reached."
    )]
    Stopped {
        command: String,
        bound: crate::process::Bound,
        detail: String,
    },

    /// A child that exited within its time limit while a process it had
    /// started kept its output open. Output that did not end is no complete
    /// answer, whatever the exit status says.
    #[error(
        "{command} exited ({status}) but its output did not end, a process it started still holds it open: {detail}"
    )]
    Unfinished {
        command: String,
        status: String,
        detail: String,
    },
}

pub type Result<T> = std::result::Result<T, Error>;

impl Error {
    pub fn message(message: impl Into<String>) -> Self {
        Self::Message(message.into())
    }

    pub fn is_transient(&self) -> bool {
        matches!(self, Self::Transient { .. })
    }

    /// The same failure, known to have come from a request that cannot leave
    /// a write pending, such as a read.
    pub fn settled(self) -> Self {
        match self {
            Self::Transient { detail, .. } => Self::Transient {
                detail,
                unanswered: false,
            },
            other => other,
        }
    }

    /// The failure of a Git command that only asks the remote (a fetch or a
    /// ref listing), after its repeats: the remote could not be reached,
    /// which may differ when repeated and leaves nothing pending. It prints
    /// as Git reported it.
    ///
    /// A fetch that could not lock a ref of this repository did reach the
    /// remote, and repeating it changes nothing while the lock file exists:
    /// that failure stays a plain one and says what to look at.
    pub fn remote_unreachable(self) -> Self {
        match self {
            _ if self.is_local_ref_lock() => Self::Message(format!(
                "{self}\nA ref of this repository is locked, so this is not a failure to reach the Git remote: another Git process may be running in the repository. If none is, the lock file Git names is stale; remove it and retry. workspace-mgr never removes it."
            )),
            Self::Command { .. } | Self::Stopped { .. } | Self::Unfinished { .. } => {
                Self::Transient {
                    detail: self.to_string(),
                    unanswered: false,
                }
            }
            other => other,
        }
    }

    /// Git, or an update of a ref in-process, failed because it could not
    /// take the lock file of a ref or of another file of the local
    /// repository.
    pub fn is_local_ref_lock(&self) -> bool {
        match self {
            Self::RefUpdate { locked, .. } => *locked,
            Self::Command { detail, .. } => {
                detail.contains("cannot lock ref")
                    || detail
                        .lines()
                        .any(|line| line.contains("Unable to create '") && line.contains(".lock'"))
            }
            _ => false,
        }
    }

    /// A transient failure after which the outcome of a write is unknown.
    pub fn is_unanswered(&self) -> bool {
        matches!(
            self,
            Self::Transient {
                unanswered: true,
                ..
            }
        )
    }
}

pub trait IoContext<T> {
    fn at(self, path: impl Into<PathBuf>) -> Result<T>;
}

impl<T> IoContext<T> for std::io::Result<T> {
    fn at(self, path: impl Into<PathBuf>) -> Result<T> {
        let path = path.into();
        self.map_err(|source| Error::Io { path, source })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git(detail: &str) -> Error {
        Error::Command {
            command: "git".into(),
            code: 1,
            detail: detail.into(),
        }
    }

    #[test]
    fn a_locked_local_ref_is_told_apart_from_a_remote_that_cannot_be_reached() {
        for detail in [
            "error: cannot lock ref 'refs/remotes/origin/main': Unable to create '/r/.git/refs/remotes/origin/main.lock': File exists.",
            "fatal: Unable to create '/r/.git/packed-refs.lock': File exists.\n\nAnother git process seems to be running in this repository",
            "error: cannot lock ref 'refs/workspace-mgr/x/y': is at 1 but expected 2",
        ] {
            let error = git(detail);
            assert!(error.is_local_ref_lock(), "{detail}");
            let error = error.remote_unreachable();
            assert!(!error.is_transient(), "{detail}");
            let text = error.to_string();
            assert!(text.starts_with("git failed with exit code 1: "), "{text}");
            assert!(text.contains(detail), "{text}");
            assert!(text.contains("stale; remove it and retry"), "{text}");
        }
        for detail in [
            "fatal: Could not read from remote repository.",
            "fatal: unable to access 'https://example.invalid/': Could not resolve host",
            "fatal: Unable to create temporary file",
            "remote: main.lock",
        ] {
            let error = git(detail);
            assert!(!error.is_local_ref_lock(), "{detail}");
            assert!(error.remote_unreachable().is_transient(), "{detail}");
        }
        // Only Git's own failure is read this way.
        let stopped = Error::Stopped {
            command: "git fetch".into(),
            bound: crate::process::Bound::Quiet(std::time::Duration::from_secs(60)),
            detail: "cannot lock ref".into(),
        };
        assert!(!stopped.is_local_ref_lock());
        assert_eq!(
            stopped.to_string(),
            "git fetch was stopped after 60 s without progress: cannot lock ref\nThe Git remote did not answer in time; retry when it can be reached."
        );
        assert!(stopped.remote_unreachable().is_transient());
        let unfinished = Error::Unfinished {
            command: "git ls-remote".into(),
            status: "exit status: 0".into(),
            detail: "no diagnostic output".into(),
        };
        assert!(unfinished.remote_unreachable().is_transient());
        // An update of a ref in-process is never a remote that could not
        // be reached; a lock is told as one.
        let update = |locked| Error::RefUpdate {
            name: "refs/heads/main".into(),
            detail: "cannot lock ref 'refs/heads/main': is at 1 but expected 2".into(),
            locked,
        };
        assert!(update(true).is_local_ref_lock());
        let told = update(true).remote_unreachable();
        assert!(!told.is_transient());
        assert!(told.to_string().contains("stale; remove it and retry"));
        assert!(!update(false).is_local_ref_lock());
        assert!(!update(false).remote_unreachable().is_transient());
    }
}
