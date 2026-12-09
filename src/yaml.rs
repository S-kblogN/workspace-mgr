//! YAML as this program reads and writes it.
//!
//! Three things use it: legacy DVC pointer files are read into a dynamic
//! [`Value`] or into Rust types, some of those files are edited as a `Value`
//! and written back, and reports are printed as YAML.
//!
//! The syntax is parsed by the `granit-parser` crate. Everything above the
//! syntax is in this module and reproduces `serde_yaml` 0.9.34, the library
//! used before: how scalars resolve to null, booleans, numbers and strings,
//! what each Rust type accepts, and the exact text written for a value. That
//! behaviour is pinned by `yaml/tests.rs` against output captured from the
//! old library; change it only on purpose, since written files and reports
//! are read by scripts and by earlier releases. The recorded exceptions are
//! there too. One is in what is written: U+2028 and U+2029 are escaped,
//! because this module refuses them unescaped and must read what it writes.
//!
//! The code above the syntax is adapted from `serde_yaml` and, for the
//! emitter, from libyaml; `yaml/NOTICE` carries their license.

mod de;
mod emitter;
mod error;
mod loader;
mod ser;
#[cfg(test)]
mod tests;
pub(crate) mod value;

pub(crate) use de::from_str;
pub(crate) use error::Error;
pub(crate) use ser::to_string;
pub(crate) use value::{Mapping, Value};
