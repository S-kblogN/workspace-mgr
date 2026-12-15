//! Git's attributes of the paths of a checkout, as `git check-attr` gives
//! them when it reads them for a change that is checked in: the lines of
//! each file are read as `attr.c` reads them, the files are stacked in
//! Git's order, and macros are expanded as Git expands them. The patterns
//! are matched by the library, which matches them as it matches the
//! patterns of ignore files; a pattern it would match otherwise than `git`
//! is refused, as it is in an ignore file.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;

use super::{Repo, UTF8_MARK, failed, in_tree, odd_asterisks, pattern_refusal, unsupported};
use crate::error::{Error, Result};

/// What an attribute is for a path, as `git check-attr` names it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::git) enum Value {
    Set,
    Unset,
    Unspecified,
    Text(Vec<u8>),
}

/// What a line says of an attribute.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Setting {
    True,
    False,
    /// `!name`: as if no line had said anything, which still keeps the
    /// lines below from saying something.
    Unspecified,
    Text(Vec<u8>),
}

/// One line of a file: a pattern and what it says, or the definition of
/// a macro.
struct Rule {
    /// `None` for a macro.
    pattern: Option<gix::glob::Pattern>,
    /// The attribute a macro stands for.
    defines: Vec<u8>,
    states: Vec<(Vec<u8>, Setting)>,
}

/// The rules of one file, and the directory its patterns count from, with
/// a slash at its end, or empty.
#[derive(Default)]
struct Frame {
    base: Vec<u8>,
    rules: Vec<Rule>,
}

/// The bytes `git` takes for blanks between the words of a line.
const BLANK: &[u8] = b" \t\r\n";

/// A line of this length or more is passed over by `git` since 2.39.1 and
/// read by earlier releases.
const LONGEST_LINE: usize = 2048;

/// A file of this size or more is passed over by `git` since 2.39.1 and
/// read by earlier releases.
const LARGEST_FILE: u64 = 100 * 1024 * 1024;

/// The macro `git` defines below every file.
const BUILTIN: &[u8] = b"[attr]binary -diff -merge -text";

fn spanned(bytes: &[u8], set: &[u8]) -> usize {
    bytes.iter().take_while(|byte| set.contains(byte)).count()
}

fn unspanned(bytes: &[u8], set: &[u8]) -> usize {
    bytes.iter().take_while(|byte| !set.contains(byte)).count()
}

/// `attr_name_valid`.
fn valid_name(name: &[u8]) -> bool {
    !name.is_empty()
        && name[0] != b'-'
        && name
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_'))
}

/// `unquote_c_style`: the text between the quote that starts `quoted` and
/// the next one that is not escaped, and what follows that; `None` where
/// `git` finds no such text.
pub(super) fn unquoted(quoted: &[u8]) -> Option<(Vec<u8>, &[u8])> {
    let mut at = 1;
    let mut text = Vec::new();
    loop {
        let byte = *quoted.get(at)?;
        at += 1;
        match byte {
            b'"' => return Some((text, &quoted[at..])),
            b'\\' => {
                let escaped = *quoted.get(at)?;
                at += 1;
                let byte = match escaped {
                    b'a' => 7,
                    b'b' => 8,
                    b'f' => 12,
                    b'n' => b'\n',
                    b'r' => b'\r',
                    b't' => b'\t',
                    b'v' => 11,
                    b'\\' | b'"' => escaped,
                    b'0'..=b'3' => {
                        let octal = |byte: Option<&u8>| {
                            byte.copied()
                                .filter(u8::is_ascii_digit)
                                .filter(|byte| *byte < b'8')
                        };
                        let second = octal(quoted.get(at))?;
                        let third = octal(quoted.get(at + 1))?;
                        at += 2;
                        ((escaped - b'0') << 6) | ((second - b'0') << 3) | (third - b'0')
                    }
                    _ => return None,
                };
                text.push(byte);
            }
            other => text.push(other),
        }
    }
}

/// What `parse_attr_line` makes of `line`: `None` for a line that says
/// nothing and for one `git` passes over. `macros` says whether the file
/// may define macros; `fold` is `core.ignoreCase`.
fn parsed_line(line: &[u8], macros: bool, fold: bool, shown: &str) -> Result<Option<Rule>> {
    let start = &line[spanned(line, BLANK)..];
    if start.is_empty() || start[0] == b'#' {
        return Ok(None);
    }
    if line.len() >= LONGEST_LINE {
        return unsupported(format!(
            "the attributes file {shown} with a line of {LONGEST_LINE} bytes or more, which Git \
             releases read differently"
        ));
    }
    let (name, states) = match start[0] {
        b'"' => match unquoted(start) {
            Some((name, rest)) => (name, rest),
            None => {
                let length = unspanned(start, BLANK);
                (start[..length].to_vec(), &start[length..])
            }
        },
        _ => {
            let length = unspanned(start, BLANK);
            (start[..length].to_vec(), &start[length..])
        }
    };
    let mut defines = Vec::new();
    let is_macro = name.len() > b"[attr]".len() && name.starts_with(b"[attr]");
    if is_macro {
        // `git` says that the file may not define it and goes on.
        if !macros {
            return Ok(None);
        }
        let rest = &name[b"[attr]".len()..];
        let rest = &rest[spanned(rest, BLANK)..];
        defines = rest[..unspanned(rest, BLANK)].to_vec();
        if !valid_name(&defines) {
            return Ok(None);
        }
    }
    let mut rest = &states[spanned(states, BLANK)..];
    let mut said = Vec::new();
    while !rest.is_empty() {
        let end = unspanned(rest, BLANK);
        let equals = rest
            .iter()
            .position(|byte| *byte == b'=')
            .filter(|at| *at < end);
        let token = &rest[..equals.unwrap_or(end)];
        let (setting, attribute) = match token.first() {
            Some(b'-') => (Setting::False, &token[1..]),
            Some(b'!') => (Setting::Unspecified, &token[1..]),
            _ => match equals {
                None => (Setting::True, token),
                Some(at) => (Setting::Text(rest[at + 1..end].to_vec()), token),
            },
        };
        // A name that is not valid makes `git` pass over the line.
        if !valid_name(attribute) {
            return Ok(None);
        }
        if attribute.starts_with(b"builtin_") {
            return unsupported(format!(
                "the attributes file {shown} with an attribute named builtin_*, which Git \
                 releases read differently"
            ));
        }
        said.push((attribute.to_vec(), setting));
        rest = &rest[end..];
        rest = &rest[spanned(rest, BLANK)..];
    }
    if is_macro {
        return Ok(Some(Rule {
            pattern: None,
            defines,
            states: said,
        }));
    }
    // `git` passes over a negated pattern, and an empty one matches
    // nothing.
    if name.first() == Some(&b'!') || name.is_empty() {
        return Ok(None);
    }
    if name.contains(&0) {
        return unsupported(format!(
            "the attributes file {shown} with a quoted pattern that holds a NUL byte"
        ));
    }
    if odd_asterisks(&name) {
        return unsupported(format!(
            "the attributes file {shown} with a pattern of {}",
            super::ASTERISKS
        ));
    }
    if let Some(reason) = pattern_refusal(&name, fold) {
        return unsupported(format!(
            "the attributes file {shown} with a pattern of {reason}"
        ));
    }
    match gix::glob::Pattern::from_bytes(&name) {
        Some(pattern) => Ok(Some(Rule {
            pattern: Some(pattern),
            defines,
            states: said,
        })),
        None => unsupported(format!(
            "the attributes file {shown} with a pattern the library does not read"
        )),
    }
}

/// The rules of the lines of `bytes`, which `git` cut as it cuts a file
/// (`from_file`) or as it cuts a blob.
fn parsed(bytes: &[u8], from_file: bool, macros: bool, fold: bool, shown: &str) -> Result<Frame> {
    if bytes.len() as u64 >= LARGEST_FILE {
        return unsupported(format!(
            "the attributes file {shown} of 100 MiB or more, which Git releases read differently"
        ));
    }
    if bytes.contains(&0) {
        return unsupported(format!("the attributes file {shown} with a NUL byte"));
    }
    // A file loses a byte order mark at its start; a blob keeps it in its
    // first line.
    let mut text = bytes;
    if from_file {
        text = text.strip_prefix(UTF8_MARK).unwrap_or(text);
    }
    let mut frame = Frame::default();
    let mut pieces = text.split(|byte| *byte == b'\n').peekable();
    while let Some(piece) = pieces.next() {
        let last = pieces.peek().is_none();
        if last && piece.is_empty() {
            break;
        }
        // A file is read line by line with a carriage return before the
        // line feed taken away; a blob is cut at line feeds alone.
        let line = match (from_file, last) {
            (true, false) => piece.strip_suffix(b"\r").unwrap_or(piece),
            _ => piece,
        };
        if let Some(rule) = parsed_line(line, macros, fold, shown)? {
            frame.rules.push(rule);
        }
    }
    Ok(frame)
}

/// The attributes of the paths of a checkout, read for a change that is
/// checked in from the index file it was made for: a `.gitattributes` of
/// the work tree first, the index's where the work tree has none.
pub(in crate::git) struct Attributes<'r> {
    repo: &'r Repo,
    index: Option<Arc<gix::index::File>>,
    fold: bool,
    /// The built-in macro, the file of the system, that of the user and
    /// that of the root.
    bottom: Vec<Rc<Frame>>,
    /// `info/attributes`, above all others.
    info: Rc<Frame>,
    /// Whether the file of the root was read into `bottom`, which `git`
    /// does when it first looks up a path.
    rooted: bool,
    directories: HashMap<Vec<u8>, Rc<Frame>>,
    /// Whether the files of directories are kept as `git` keeps its stack
    /// of them: those of the directories that do not lead to the path
    /// looked up go, and are read again when a path below them is looked
    /// up, for a command that changes the index it reads them from.
    stacked: bool,
    /// The attribute files the command took out of the index, which the
    /// index no longer gives where the work tree has none.
    forgotten: HashSet<Vec<u8>>,
}

impl Repo {
    /// The attributes of the paths of the checkout as `git` reads them
    /// along with the index file at `index`.
    pub(in crate::git) fn attributes(&self, index: &Path) -> Result<Attributes<'_>> {
        self.attributes_from(Some(index))
    }

    /// [`Self::attributes`] along with the index file at `index`, or
    /// along with none, as a `git` command that does not read the index
    /// reads them: from the files of the work tree alone.
    pub(super) fn attributes_from(&self, index: Option<&Path>) -> Result<Attributes<'_>> {
        let index = match index {
            Some(index) => self.read_index(index)?,
            None => None,
        };
        self.attributes_along(index)
    }

    /// [`Self::attributes_from`] along with the index file `index` as it
    /// was read, none for no index.
    pub(super) fn attributes_along(
        &self,
        index: Option<std::sync::Arc<gix::index::File>>,
    ) -> Result<Attributes<'_>> {
        let facts = self.facts();
        if facts.bytes("attr.tree").is_some() || std::env::var_os("GIT_ATTR_SOURCE").is_some() {
            return unsupported(
                "attributes read from a tree (attr.tree or GIT_ATTR_SOURCE), which only later \
                 Git releases know",
            );
        }
        let (home, xdg) = (
            std::env::var_os("HOME"),
            std::env::var_os("XDG_CONFIG_HOME"),
        );
        let fold = facts.ignore_settings(home.as_deref(), xdg.as_deref())?.fold;
        let character_type = crate::process::git_character_type();
        let character_type = character_type
            .as_deref()
            .map(std::ffi::OsStr::as_encoded_bytes);
        super::character_type_refusal(fold, character_type)?;
        if index
            .as_ref()
            .is_some_and(|index| index.entries().iter().any(|entry| entry.mode.is_sparse()))
        {
            return unsupported("attributes read along with a sparse index");
        }
        let builtin = parsed(BUILTIN, true, true, fold, "of Git")?;
        let mut bottom = vec![Rc::new(builtin)];
        let system = std::env::var_os("GIT_ATTR_NOSYSTEM")
            .map(|value| {
                super::super::facts::boolean_of(Some(value.as_encoded_bytes())).ok_or_else(|| {
                    Error::message(format!(
                        "bad boolean environment value '{}' for 'GIT_ATTR_NOSYSTEM'",
                        value.to_string_lossy()
                    ))
                })
            })
            .transpose()?
            != Some(true);
        if system {
            bottom.push(Rc::new(shared_file(Path::new("/etc/gitattributes"), fold)?));
        }
        if let Some(file) = facts.attributes_file(home.as_deref(), xdg.as_deref())? {
            bottom.push(Rc::new(shared_file(&self.root.join(file), fold)?));
        }
        let info = Rc::new(shared_file(
            &self.common_dir().join("info/attributes"),
            fold,
        )?);
        Ok(Attributes {
            repo: self,
            index,
            fold,
            bottom,
            info,
            rooted: false,
            directories: HashMap::new(),
            stacked: false,
            forgotten: HashSet::new(),
        })
    }
}

/// The rules of a file outside the work tree, which `git` reads through
/// symbolic links: none where there is no file, and none for a directory.
fn shared_file(file: &Path, fold: bool) -> Result<Frame> {
    let shown = file.display().to_string();
    match file.metadata() {
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(Frame::default())
        }
        Err(error) => failed(format!("cannot read the attributes file {shown}: {error}")),
        Ok(found) if found.is_dir() => Ok(Frame::default()),
        Ok(found) if found.is_file() => {
            let bytes = std::fs::read(file)
                .map_err(|error| Error::message(format!("cannot read {shown}: {error}")))?;
            parsed(&bytes, true, true, fold, &shown)
        }
        Ok(_) => unsupported(format!("the attributes file {shown}, which is no file")),
    }
}

impl Attributes<'_> {
    /// The index the attributes are read along with.
    pub(super) fn index(&self) -> Option<&Arc<gix::index::File>> {
        self.index.as_ref()
    }

    /// Keeps the files of directories as `git` keeps its stack of them.
    pub(super) fn stack(&mut self) {
        self.stacked = true;
    }

    /// Takes the attribute file `name` out of the index the files are read
    /// from where the work tree has none.
    pub(super) fn forget(&mut self, name: &[u8]) {
        self.forgotten.insert(name.to_vec());
    }

    /// The rules of the `.gitattributes` of `directory` (empty for the
    /// root): the file of the work tree, which `git` does not reach
    /// through a symbolic link, and the index's where the work tree has
    /// none.
    fn own_file(&self, directory: &[u8], root: bool) -> Result<Frame> {
        let mut name = directory.to_vec();
        if !name.is_empty() {
            name.push(b'/');
        }
        let base = name.clone();
        name.extend_from_slice(b".gitattributes");
        let shown = String::from_utf8_lossy(&name).into_owned();
        let file = in_tree(&self.repo.root, &name)?;
        // `warn_on_fopen_errors`: a file `git` cannot open is warned of,
        // and the index's is read in its place.
        let unreadable = |error: &std::io::Error| {
            // `strerror` alone, as `git` prints it.
            let text = error.to_string();
            let text = text.split(" (os error").next().unwrap_or_default();
            eprintln!("warning: unable to access '{shown}': {text}");
            None
        };
        let mut frame = match file.symlink_metadata() {
            Ok(found) if found.is_dir() => Some(Frame::default()),
            Ok(found) if found.is_file() => match std::fs::read(&file) {
                Ok(bytes) => Some(parsed(&bytes, true, root, self.fold, &shown)?),
                Err(error) => unreadable(&error),
            },
            // `git` opens it without following the link, which fails.
            Ok(found) if found.file_type().is_symlink() => {
                eprintln!("warning: unable to access '{shown}': Too many levels of symbolic links");
                None
            }
            Ok(_) => return unsupported(format!("the attributes file {shown}, which is no file")),
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) =>
            {
                None
            }
            Err(error) => unreadable(&error),
        };
        if frame.is_none() {
            frame = Some(self.indexed_file(&name, root, &shown)?);
        }
        let mut frame = frame.expect("read above");
        frame.base = base;
        Ok(frame)
    }

    /// The rules of the blob the index holds at `name`: at stage 0, or at
    /// stage 2 of an unresolved merge.
    fn indexed_file(&self, name: &[u8], root: bool, shown: &str) -> Result<Frame> {
        let Some(index) = &self.index else {
            return Ok(Frame::default());
        };
        if self.forgotten.contains(name) {
            return Ok(Frame::default());
        }
        use gix::bstr::ByteSlice;
        use gix::index::entry::Stage;
        let found = index
            .entry_by_path_and_stage(name.as_bstr(), Stage::Unconflicted)
            .or_else(|| index.entry_by_path_and_stage(name.as_bstr(), Stage::Ours));
        let Some(entry) = found else {
            return Ok(Frame::default());
        };
        if entry.mode == gix::index::entry::Mode::SYMLINK {
            return unsupported(format!(
                "the attributes file {shown}, which the index holds as a symbolic link"
            ));
        }
        let Some(header) = self.repo.header(entry.id)? else {
            return Ok(Frame::default());
        };
        if header.kind() != gix::object::Kind::Blob {
            return Ok(Frame::default());
        }
        let bytes = self.repo.read(entry.id)?.1;
        parsed(&bytes, false, root, self.fold, shown)
    }

    fn directory(&mut self, directory: &[u8]) -> Result<Rc<Frame>> {
        if let Some(frame) = self.directories.get(directory) {
            return Ok(frame.clone());
        }
        let frame = Rc::new(self.own_file(directory, false)?);
        self.directories.insert(directory.to_vec(), frame.clone());
        Ok(frame)
    }

    /// The values of the attributes `names` for `path`, a path of a file
    /// below the root.
    pub(in crate::git) fn of(&mut self, path: &[u8], names: &[&[u8]]) -> Result<Vec<Value>> {
        if !self.rooted {
            let root = self.own_file(b"", true)?;
            self.bottom.push(Rc::new(root));
            self.rooted = true;
        }
        if self.stacked {
            self.directories.retain(|directory, _| {
                path.len() > directory.len()
                    && path.starts_with(directory)
                    && path[directory.len()] == b'/'
            });
        }
        // The files from the top of `git`'s stack down.
        let mut stack = vec![self.info.clone()];
        let mut directories = Vec::new();
        for (at, byte) in path.iter().enumerate() {
            if *byte == b'/' {
                directories.push(&path[..at]);
            }
        }
        for directory in directories.into_iter().rev() {
            stack.push(self.directory(directory)?);
        }
        stack.extend(self.bottom.iter().rev().cloned());
        let mut macros: HashMap<&[u8], &Rule> = HashMap::new();
        for frame in &stack {
            for rule in frame.rules.iter().rev() {
                if rule.pattern.is_none() {
                    macros.entry(&rule.defines).or_insert(rule);
                }
            }
        }
        let case = match self.fold {
            true => gix::glob::pattern::Case::Fold,
            false => gix::glob::pattern::Case::Sensitive,
        };
        let mut values: HashMap<Vec<u8>, Setting> = HashMap::new();
        for frame in &stack {
            let Some(relative) = relative_to(&frame.base, path, case) else {
                continue;
            };
            let name = relative
                .iter()
                .rposition(|byte| *byte == b'/')
                .map(|at| at + 1);
            for rule in frame.rules.iter().rev() {
                let Some(pattern) = &rule.pattern else {
                    continue;
                };
                let matched = pattern.matches_repo_relative_path(
                    relative.into(),
                    name,
                    Some(false),
                    case,
                    gix::glob::wildmatch::Mode::NO_MATCH_SLASH_LITERAL,
                );
                if matched {
                    fill(&mut values, &macros, &rule.states);
                }
            }
        }
        Ok(names
            .iter()
            .map(|name| match values.get(*name) {
                Some(Setting::True) => Value::Set,
                Some(Setting::False) => Value::Unset,
                Some(Setting::Text(text)) => Value::Text(text.clone()),
                Some(Setting::Unspecified) | None => Value::Unspecified,
            })
            .collect())
    }
}

/// `path` relative to `base`, a directory with a slash at its end or
/// empty, as `git` compares them.
fn relative_to<'p>(
    base: &[u8],
    path: &'p [u8],
    case: gix::glob::pattern::Case,
) -> Option<&'p [u8]> {
    let head = path.get(..base.len())?;
    let same = match case {
        gix::glob::pattern::Case::Fold => head.eq_ignore_ascii_case(base),
        gix::glob::pattern::Case::Sensitive => head == base,
    };
    same.then(|| &path[base.len()..])
}

/// `fill_one`: what a matching line says, from its last word to its first,
/// for each attribute nothing above has said anything about yet; a macro
/// that is set says what it stands for in the same way.
fn fill(
    values: &mut HashMap<Vec<u8>, Setting>,
    macros: &HashMap<&[u8], &Rule>,
    states: &[(Vec<u8>, Setting)],
) {
    for (name, setting) in states.iter().rev() {
        if values.contains_key(name) {
            continue;
        }
        values.insert(name.clone(), setting.clone());
        if *setting == Setting::True
            && let Some(rule) = macros.get(name.as_slice())
        {
            fill(values, macros, &rule.states);
        }
    }
}
