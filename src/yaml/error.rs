use std::fmt;

/// A position in the input, both counted from one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Mark {
    pub(super) line: usize,
    pub(super) column: usize,
}

/// Why a document could not be read or a value could not be written.
#[derive(Clone, Debug)]
pub(crate) struct Error {
    message: String,
    /// Where in the document, as `outs[0].size`, and at which position.
    place: Option<(String, Mark)>,
}

impl Error {
    pub(super) fn new(message: impl Into<String>) -> Self {
        Error {
            message: message.into(),
            place: None,
        }
    }

    pub(super) fn at(message: impl Into<String>, mark: Mark) -> Self {
        Error {
            message: message.into(),
            place: Some((".".to_owned(), mark)),
        }
    }

    pub(super) fn syntax(error: &granit_parser::ScanError) -> Self {
        Error::at(
            error.info().to_owned(),
            Mark {
                line: error.marker().line(),
                column: error.marker().col() + 1,
            },
        )
    }

    /// Records where an error arose, unless an inner value already did.
    pub(super) fn located(mut self, path: impl fmt::Display, mark: Mark) -> Self {
        if self.place.is_none() {
            self.place = Some((path.to_string(), mark));
        }
        self
    }

    pub(super) fn end_of_stream() -> Self {
        Error::new("EOF while parsing a value")
    }

    pub(super) fn bytes_unsupported() -> Self {
        Error::new("serialization and deserialization of bytes in YAML is not implemented")
    }
}

impl fmt::Display for Error {
    fn fmt(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        match &self.place {
            None => formatter.write_str(&self.message),
            Some((path, mark)) => {
                if path != "." {
                    write!(formatter, "{path}: ")?;
                }
                write!(
                    formatter,
                    "{} at line {} column {}",
                    self.message, mark.line, mark.column
                )
            }
        }
    }
}

impl std::error::Error for Error {}

impl serde::de::Error for Error {
    fn custom<T: fmt::Display>(message: T) -> Self {
        Error::new(message.to_string())
    }
}

impl serde::ser::Error for Error {
    fn custom<T: fmt::Display>(message: T) -> Self {
        Error::new(message.to_string())
    }
}
