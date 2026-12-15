//! Pathspecs as `git` reads them from the root of a checkout and matches
//! them where it walks the work tree and compares the index with it: the
//! magic of each is parsed as `pathspec.c` parses it, the path is
//! normalized as `prefix_path` normalizes it, and paths are matched as
//! `dir.c` matches them, including whether a directory merely leads to
//! what a pathspec names. The patterns are matched by the library's
//! `wildmatch`, which is Git's.

use super::{failed, unsupported};
use crate::error::Result;

/// How a path matched, as `dir.c` ranks it: a higher value is a closer
/// match.
pub(super) const MATCHED_RECURSIVELY: u8 = 1;
/// A directory that only leads to what a pathspec names.
pub(super) const MATCHED_LEADING: u8 = 2;
pub(super) const MATCHED_FNMATCH: u8 = 3;
pub(super) const MATCHED_EXACTLY: u8 = 4;

#[derive(Debug, Clone)]
struct Item {
    /// As it was given.
    original: Vec<u8>,
    /// The normalized path, `item->match`.
    matched: Vec<u8>,
    /// How many leading bytes hold no wildcard.
    plain: usize,
    glob: bool,
    icase: bool,
    exclude: bool,
    /// A pattern whose only wildcard is one `*` with plain bytes after it.
    one_star: bool,
}

/// The pathspecs of one command.
#[derive(Debug, Clone, Default)]
pub(in crate::git) struct Pathspec {
    items: Vec<Item>,
    exclude: bool,
}

/// What a match is asked for.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct Asked {
    /// The path is a directory: a pathspec `dir/` names it exactly.
    pub(super) directory: bool,
    /// The path is a directory that may only lead to what is named.
    pub(super) leading: bool,
}

fn is_glob_special(byte: u8) -> bool {
    matches!(byte, b'*' | b'?' | b'[' | b'\\')
}

fn simple_length(text: &[u8]) -> usize {
    text.iter()
        .position(|byte| is_glob_special(*byte))
        .unwrap_or(text.len())
}

/// `normalize_path_copy_len` for a path below the root: no `.` names, no
/// repeated slashes, `..` taken back; `None` where it leaves the root.
pub(super) fn normalized(path: &[u8]) -> Option<Vec<u8>> {
    let mut out: Vec<u8> = Vec::with_capacity(path.len());
    let mut at = 0;
    while at < path.len() && path[at] == b'/' {
        at += 1;
    }
    loop {
        if at < path.len() && path[at] == b'.' {
            let next = path.get(at + 1).copied();
            if next.is_none() {
                break;
            }
            if next == Some(b'/') {
                at += 2;
                while at < path.len() && path[at] == b'/' {
                    at += 1;
                }
                continue;
            }
            if next == Some(b'.') {
                let after = path.get(at + 2).copied();
                if after.is_none() || after == Some(b'/') {
                    at += if after.is_none() { 2 } else { 3 };
                    while at < path.len() && path[at] == b'/' {
                        at += 1;
                    }
                    // Up one: drop the last name and its slash.
                    if out.is_empty() {
                        return None;
                    }
                    out.pop();
                    while out.last().is_some_and(|byte| *byte != b'/') {
                        out.pop();
                    }
                    if at >= path.len() {
                        break;
                    }
                    continue;
                }
            }
        }
        while at < path.len() && path[at] != b'/' {
            out.push(path[at]);
            at += 1;
        }
        if at < path.len() {
            out.push(b'/');
            while at < path.len() && path[at] == b'/' {
                at += 1;
            }
            if at >= path.len() {
                break;
            }
            continue;
        }
        break;
    }
    Some(out)
}

impl Item {
    fn parse(element: &[u8], root: &std::path::Path) -> Result<Self> {
        let shown = String::from_utf8_lossy(element);
        let (mut literal, mut glob, mut icase, mut exclude, mut top) =
            (false, false, false, false, false);
        let mut rest = element;
        if let Some(after) = element.strip_prefix(b":") {
            if let Some(long) = after.strip_prefix(b"(") {
                let Some(end) = long.iter().position(|byte| *byte == b')') else {
                    return failed(format!(
                        "Missing ')' at the end of pathspec magic in '{shown}'"
                    ));
                };
                let words: Vec<&[u8]> = long[..end].split(|byte| *byte == b',').collect();
                for (at, word) in words.iter().enumerate() {
                    match *word {
                        // `git` passes over a comma at the end only.
                        b"" if at + 1 == words.len() => {}
                        b"top" => top = true,
                        b"literal" => literal = true,
                        b"glob" => glob = true,
                        b"icase" => icase = true,
                        b"exclude" => exclude = true,
                        _ if word.starts_with(b"attr:") => {
                            return unsupported(format!(
                                "the pathspec '{shown}', which selects by attributes"
                            ));
                        }
                        _ if word.starts_with(b"prefix:") => {
                            return unsupported(format!(
                                "the pathspec '{shown}', which names a prefix of its own"
                            ));
                        }
                        _ => {
                            return failed(format!(
                                "Invalid pathspec magic '{}' in '{shown}'",
                                String::from_utf8_lossy(word)
                            ));
                        }
                    }
                }
                rest = &long[end + 1..];
            } else {
                let mut at = 0;
                while at < after.len() && after[at] != b':' {
                    match after[at] {
                        b'/' => top = true,
                        b'!' | b'^' => exclude = true,
                        // The other bytes `git` takes for magic, which it
                        // has no meaning for.
                        byte if b"\"#%&',-;<=>@_`~".contains(&byte) => {
                            return failed(format!(
                                "Unimplemented pathspec magic '{}' in '{shown}'",
                                byte as char
                            ));
                        }
                        _ => break,
                    }
                    at += 1;
                }
                if after.get(at) == Some(&b':') {
                    at += 1;
                }
                rest = &after[at..];
            }
        }
        let _ = top;
        if literal && glob {
            return failed(format!("{shown}: 'literal' and 'glob' are incompatible"));
        }
        if rest.starts_with(b"/") {
            return unsupported(format!(
                "the pathspec '{shown}', which names an absolute path"
            ));
        }
        let Some(matched) = normalized(rest) else {
            return failed(format!(
                "{shown}: '{}' is outside repository at '{}'",
                String::from_utf8_lossy(rest),
                root.display()
            ));
        };
        let plain = match literal {
            true => matched.len(),
            false => simple_length(&matched),
        };
        let one_star = !glob
            && plain < matched.len()
            && matched[plain] == b'*'
            && simple_length(&matched[plain + 1..]) == matched.len() - plain - 1;
        Ok(Item {
            original: element.to_vec(),
            matched,
            plain,
            glob,
            icase,
            exclude,
            one_star,
        })
    }

    /// `ps_strncmp`: the first `count` bytes of both are equal, where a
    /// shorter `name` ends before them.
    fn same(&self, one: &[u8], two: &[u8], count: usize) -> bool {
        if one.len() < count || two.len() < count {
            return false;
        }
        match self.icase {
            true => one[..count].eq_ignore_ascii_case(&two[..count]),
            false => one[..count] == two[..count],
        }
    }

    /// `git_fnmatch`: whether `name` matches the pattern, the first
    /// `prefix` bytes compared as they are.
    fn fnmatch(&self, name: &[u8], prefix: usize) -> bool {
        let (mut pattern, mut name) = (&self.matched[..], name);
        if prefix > 0 {
            if !self.same(pattern, name, prefix) {
                return false;
            }
            pattern = &pattern[prefix..];
            name = &name[prefix..];
        }
        if self.one_star {
            let tail = &pattern[1..];
            return name.len() >= tail.len()
                && self.same(tail, &name[name.len() - tail.len()..], tail.len());
        }
        let mut mode = gix::glob::wildmatch::Mode::empty();
        if self.glob {
            mode |= gix::glob::wildmatch::Mode::NO_MATCH_SLASH_LITERAL;
        }
        if self.icase {
            mode |= gix::glob::wildmatch::Mode::IGNORE_CASE;
        }
        gix::glob::wildmatch(pattern.into(), name.into(), mode)
    }

    /// `match_pathspec_item`.
    fn how(&self, name: &[u8], asked: Asked) -> u8 {
        let matched = &self.matched;
        let length = matched.len();
        if matched.is_empty() {
            return MATCHED_RECURSIVELY;
        }
        if length <= name.len() && self.same(matched, name, length) {
            if length == name.len() {
                return MATCHED_EXACTLY;
            }
            if matched[length - 1] == b'/' || name[length] == b'/' {
                return MATCHED_RECURSIVELY;
            }
        } else if asked.directory
            && matched[length - 1] == b'/'
            && name.len() == length - 1
            && self.same(matched, name, name.len())
        {
            return MATCHED_EXACTLY;
        }
        if self.plain < length && self.fnmatch(name, self.plain) {
            return MATCHED_FNMATCH;
        }
        if asked.leading && !self.exclude && !name.is_empty() {
            let offset = usize::from(name.last() == Some(&b'/'));
            if name.len() < length
                && matched[name.len() - offset] == b'/'
                && self.same(matched, name, name.len())
            {
                return MATCHED_LEADING;
            }
            if self.plain < length && !self.same(matched, name, self.plain) {
                return 0;
            }
            if self.plain == length {
                return 0;
            }
            return MATCHED_LEADING;
        }
        0
    }
}

impl Pathspec {
    /// The pathspecs `elements` as `git` reads them at the root of the
    /// checkout at `root`. None selects everything.
    pub(in crate::git) fn parse<T: AsRef<[u8]>>(
        elements: &[T],
        root: &std::path::Path,
    ) -> Result<Self> {
        let mut items = Vec::with_capacity(elements.len() + 1);
        for element in elements {
            let element = element.as_ref();
            if element.is_empty() {
                return failed(
                    "empty string is not a valid pathspec. please use . instead if you meant \
                     to match all paths",
                );
            }
            items.push(Item::parse(element, root)?);
        }
        let exclude = items.iter().any(|item| item.exclude);
        // Where every pathspec excludes, one that takes in everything
        // stands beside them.
        if !items.is_empty() && items.iter().all(|item| item.exclude) {
            items.push(Item {
                original: Vec::new(),
                matched: Vec::new(),
                plain: 0,
                glob: false,
                icase: false,
                exclude: false,
                one_star: false,
            });
        }
        Ok(Pathspec { items, exclude })
    }

    pub(super) fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// How many pathspecs there are, the one added beside exclusions
    /// counted.
    pub(super) fn len(&self) -> usize {
        self.items.len()
    }

    /// The pathspec at `at` as it was given.
    pub(super) fn original(&self, at: usize) -> &[u8] {
        &self.items[at].original
    }

    /// The normalized path of the pathspec at `at`.
    pub(super) fn path(&self, at: usize) -> &[u8] {
        &self.items[at].matched
    }

    pub(super) fn excludes(&self, at: usize) -> bool {
        self.items[at].exclude
    }

    /// Whether the pathspec at `at` holds magic or wildcards that make
    /// `git add` look for no file of that name.
    pub(super) fn is_pattern(&self, at: usize) -> bool {
        self.items[at].glob || self.items[at].icase
    }

    /// `do_match_pathspec`.
    fn best(&self, name: &[u8], asked: Asked, exclude: bool, seen: Option<&mut [u8]>) -> u8 {
        let mut best = 0;
        let mut seen = seen;
        for (at, item) in self.items.iter().enumerate().rev() {
            if item.exclude != exclude {
                continue;
            }
            if let Some(seen) = seen.as_deref_mut() {
                if seen[at] == MATCHED_EXACTLY {
                    continue;
                }
                if item.exclude {
                    seen[at] = MATCHED_FNMATCH;
                }
            }
            let how = item.how(name, asked);
            if how > 0 {
                best = best.max(how);
                if let Some(seen) = seen.as_deref_mut()
                    && seen[at] < how
                {
                    seen[at] = how;
                }
            }
        }
        best
    }

    /// `match_pathspec_with_flags`: how `name` matches, 0 for not at all.
    /// No pathspec matches everything.
    pub(super) fn matches_with(&self, name: &[u8], asked: Asked, seen: Option<&mut [u8]>) -> u8 {
        if self.items.is_empty() {
            return MATCHED_RECURSIVELY;
        }
        let mut seen = seen;
        let positive = self.best(name, asked, false, seen.as_deref_mut());
        if !self.exclude || positive == 0 {
            return positive;
        }
        let negative = self.best(name, asked, true, seen);
        if negative > 0 { 0 } else { positive }
    }

    /// `match_pathspec`: how `name` matches, a directory where
    /// `is_directory`.
    pub(super) fn matches(&self, name: &[u8], is_directory: bool) -> u8 {
        self.matches_with(
            name,
            Asked {
                directory: is_directory,
                leading: false,
            },
            None,
        )
    }

    /// `common_prefix_len`: the leading directories every pathspec that
    /// does not exclude shares, with the slash after them.
    pub(super) fn common_prefix(&self) -> &[u8] {
        let Some(first) = self.items.first() else {
            return b"";
        };
        let mut most = 0;
        for (number, item) in self.items.iter().enumerate() {
            if item.exclude {
                continue;
            }
            let length = if item.icase { 0 } else { item.plain };
            let (mut at, mut end) = (0, 0);
            while at < length && (number == 0 || at < most) {
                let byte = item.matched[at];
                if first.matched.get(at) != Some(&byte) {
                    break;
                }
                if byte == b'/' {
                    end = at + 1;
                }
                at += 1;
            }
            if number == 0 || end < most {
                most = end;
                if most == 0 {
                    break;
                }
            }
        }
        &first.matched[..most]
    }

    /// `simplify_away`: whether no pathspec can name `path` or what lies
    /// below it.
    pub(super) fn simplify_away(&self, path: &[u8]) -> bool {
        if self.items.is_empty() {
            return false;
        }
        !self.items.iter().any(|item| {
            let length = item.plain.min(path.len());
            item.same(&item.matched, path, length)
        })
    }

    /// `exclude_matches_pathspec`: whether a pathspec names the ignored
    /// `path` itself, or a path below it, without wildcards.
    pub(super) fn names(&self, path: &[u8]) -> bool {
        self.items.iter().any(|item| {
            let length = item.plain;
            (length == path.len() && item.same(&item.matched, path, path.len()))
                || (length > path.len()
                    && item.matched.get(path.len()) == Some(&b'/')
                    && item.same(&item.matched, path, path.len()))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_are_normalized_as_git_normalizes_them() {
        for (given, expected) in [
            (&b"a"[..], Some(&b"a"[..])),
            (b"./a", Some(b"a")),
            (b"a//b", Some(b"a/b")),
            (b"a/./b/", Some(b"a/b/")),
            (b"a/../b", Some(b"b")),
            (b".", Some(b"")),
            (b"a/..", Some(b"")),
            (b"..", None),
            (b"a/../..", None),
        ] {
            assert_eq!(
                normalized(given).as_deref(),
                expected,
                "{}",
                String::from_utf8_lossy(given)
            );
        }
    }

    #[test]
    fn directories_lead_to_what_is_named() {
        let root = std::path::Path::new("/r");
        let spec = Pathspec::parse(&["d/sub/file", "x*.c"], root).unwrap();
        let leading = Asked {
            directory: true,
            leading: true,
        };
        assert_eq!(spec.matches_with(b"d/", leading, None), MATCHED_LEADING);
        assert_eq!(spec.matches_with(b"d/sub/", leading, None), MATCHED_LEADING);
        assert_eq!(spec.matches_with(b"e/", leading, None), 0);
        assert_eq!(spec.matches(b"d/sub/file", false), MATCHED_EXACTLY);
        assert_eq!(spec.matches(b"xy/z.c", false), MATCHED_FNMATCH);
        assert_eq!(spec.common_prefix(), b"");
        let one = Pathspec::parse(&["d/sub/a", "d/sub/b"], root).unwrap();
        assert_eq!(one.common_prefix(), b"d/sub/");
    }
}
