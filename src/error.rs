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
        source: serde_yaml::Error,
    },

    #[error("required command is not available: {0}")]
    MissingCommand(String),

    #[error("{command} failed with exit code {code}: {detail}")]
    Command {
        command: String,
        code: i32,
        detail: String,
    },

    /// A child that a signal ended has no exit code, and its partial output
    /// answers nothing, so no caller may read it as a result.
    #[error("{command} did not exit normally ({status}): {detail}")]
    Terminated {
        command: String,
        status: String,
        detail: String,
    },

    /// A child that had not finished when its time limit ran out and was
    /// stopped. Whatever it had written answers nothing.
    #[error("{command} was stopped after {seconds} s without finishing: {detail}")]
    Stopped {
        command: String,
        seconds: u64,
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
    pub fn remote_unreachable(self) -> Self {
        match self {
            Self::Command { .. } | Self::Stopped { .. } => Self::Transient {
                detail: self.to_string(),
                unanswered: false,
            },
            other => other,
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
