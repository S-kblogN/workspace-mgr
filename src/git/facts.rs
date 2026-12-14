//! The configuration of a repository as the Git library reads it: the
//! files of the system, of the user and of the repository, what they
//! include, and what the environment adds. Everything here is derived from
//! that one reading; `git` is never asked.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use crate::error::{Error, Result};

struct Entry {
    /// Whether the entry stands in a file of the repository itself.
    local: bool,
    /// Section and variable in lower case, the subsection as it is.
    key: Vec<u8>,
    /// `None` for a key that stands without `=`.
    value: Option<Vec<u8>>,
}

pub(super) struct Facts {
    entries: Vec<Entry>,
}

/// What `git` makes of a boolean value; `None` for one it refuses.
fn boolean_of(value: Option<&[u8]>) -> Option<bool> {
    let Some(value) = value else {
        return Some(true);
    };
    let is = |word: &str| value.eq_ignore_ascii_case(word.as_bytes());
    if is("true") || is("yes") || is("on") {
        return Some(true);
    }
    if is("false") || is("no") || is("off") || value.is_empty() {
        return Some(false);
    }
    // A number, with an optional unit, is true unless it is zero.
    let text = std::str::from_utf8(value).ok()?;
    let digits = text.trim_end_matches(['k', 'K', 'm', 'M', 'g', 'G']);
    if text.len() - digits.len() > 1 {
        return None;
    }
    digits.parse::<i64>().ok().map(|number| number != 0)
}

/// `url` with the longest prefix a rule names replaced by the base of the
/// rule, once; `None` when no rule matches. Of two rules with prefixes of
/// one length the first wins.
fn alias(url: &str, rules: &[(String, String)]) -> Option<String> {
    let mut best: Option<&(String, String)> = None;
    for rule in rules {
        if !rule.0.is_empty()
            && url.starts_with(rule.0.as_str())
            && best.is_none_or(|best| best.0.len() < rule.0.len())
        {
            best = Some(rule);
        }
    }
    best.map(|(prefix, base)| format!("{base}{}", &url[prefix.len()..]))
}

/// The key as the entries spell it: section and variable in lower case,
/// the subsection as it is. `None` for a key `git config` refuses.
fn canonical(key: &str) -> Option<Vec<u8>> {
    let (first, last) = (key.find('.')?, key.rfind('.')?);
    let (section, variable) = (&key[..first], &key[last + 1..]);
    let word = |text: &str| {
        !text.is_empty()
            && text
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    };
    if !word(section) || !word(variable) || !variable.as_bytes()[0].is_ascii_alphabetic() {
        return None;
    }
    let mut canonical = section.to_ascii_lowercase().into_bytes();
    canonical.extend_from_slice(&key.as_bytes()[first..=last]);
    canonical.extend_from_slice(variable.to_ascii_lowercase().as_bytes());
    Some(canonical)
}

/// A configured path with a leading `~` replaced by the home of the user,
/// as `git` reads a path value.
fn expanded(path: &str, home: Option<&OsStr>) -> PathBuf {
    let rest = match path.strip_prefix('~') {
        Some(rest) if rest.is_empty() || rest.starts_with('/') => rest,
        _ => return PathBuf::from(path),
    };
    match home.filter(|home| !home.is_empty()) {
        Some(home) => {
            let mut expanded = home.to_owned();
            expanded.push(rest);
            PathBuf::from(expanded)
        }
        None => PathBuf::from(path),
    }
}

impl Facts {
    /// Every value of the configuration the library loaded for `repo`, in
    /// the order in which the files are read.
    pub(super) fn of(repo: &gix::Repository) -> Self {
        use gix::config::Source;

        let snapshot = repo.config_snapshot();
        let mut entries = Vec::new();
        for section in snapshot.plumbing().sections() {
            let header = section.header();
            let mut prefix = header.name().to_ascii_lowercase();
            prefix.push(b'.');
            if let Some(subsection) = header.subsection_name() {
                prefix.extend_from_slice(subsection);
                prefix.push(b'.');
            }
            let local = matches!(section.meta().source, Source::Local | Source::Worktree);
            let mut seen: Vec<String> = Vec::new();
            for name in section.value_names() {
                let lower = name.to_ascii_lowercase();
                if seen.contains(&lower) {
                    continue;
                }
                let mut key = prefix.clone();
                key.extend_from_slice(lower.as_bytes());
                let mut values: Vec<Option<Vec<u8>>> = section
                    .values(&name)
                    .into_iter()
                    .map(|value| Some(value.to_vec()))
                    .collect();
                // A name without `=` has no value, which is not an empty
                // one: `git` reads it as true.
                if section.value_implicit(&name) == Some(None) {
                    values.pop();
                    values.push(None);
                }
                for value in values {
                    entries.push(Entry {
                        local,
                        key: key.clone(),
                        value,
                    });
                }
                seen.push(lower);
            }
        }
        Self { entries }
    }

    /// Every value of `key` in the order they were read. The key is spelt
    /// as the entries spell it.
    fn all<'a>(&'a self, key: &str) -> impl Iterator<Item = Option<&'a [u8]>> + 'a {
        let key = key.as_bytes().to_vec();
        self.entries
            .iter()
            .filter(move |entry| entry.key == key)
            .map(|entry| entry.value.as_deref())
    }

    /// The value in force for `key`; the inner `None` is a key without a
    /// value.
    fn last(&self, key: &str) -> Option<Option<&[u8]>> {
        self.all(key).last()
    }

    /// The value in force for `key`, which is spelt as a user spells it.
    /// The outer `None` is a key that is no key at all.
    fn found(&self, key: &str) -> Option<Option<Option<&[u8]>>> {
        let key = canonical(key)?;
        let matching = self.entries.iter().filter(|entry| entry.key == key);
        Some(matching.map(|entry| entry.value.as_deref()).next_back())
    }

    /// The value of `key` as text; `Err` for a name that is no key.
    pub(super) fn text(&self, key: &str) -> std::result::Result<Option<String>, String> {
        let found = self.found(key).ok_or_else(|| invalid_key(key))?;
        Ok(found.map(|value| String::from_utf8_lossy(value.unwrap_or_default()).into_owned()))
    }

    /// The value of `key` as a boolean; `Err` for a value that is none.
    pub(super) fn boolean(&self, key: &str) -> std::result::Result<Option<bool>, String> {
        let Some(value) = self.found(key).ok_or_else(|| invalid_key(key))? else {
            return Ok(None);
        };
        match boolean_of(value) {
            Some(read) => Ok(Some(read)),
            None => Err(format!(
                "fatal: bad boolean config value '{}' for '{key}'",
                String::from_utf8_lossy(value.unwrap_or_default())
            )),
        }
    }

    /// The value of `key` as a path, a leading `~` expanded.
    pub(super) fn path(&self, key: &str) -> std::result::Result<Option<String>, String> {
        let Some(value) = self.found(key).ok_or_else(|| invalid_key(key))? else {
            return Ok(None);
        };
        let Some(value) = value else {
            return Err(format!("fatal: missing value for '{key}'"));
        };
        let text = String::from_utf8_lossy(value);
        let home = std::env::var_os("HOME");
        Ok(Some(
            expanded(&text, home.as_deref())
                .to_string_lossy()
                .into_owned(),
        ))
    }
}

fn invalid_key(key: &str) -> String {
    format!("error: invalid key: {key}")
}

/// What an update of a ref depends on.
impl Facts {
    /// The local zone at this moment as `git` writes it, `+hhmm` or
    /// `-hhmm`; UTC where the zone of the machine cannot be told.
    pub(super) fn zone() -> String {
        let seconds = jiff::tz::TimeZone::try_system()
            .map(|zone| zone.to_offset(jiff::Timestamp::now()).seconds())
            .unwrap_or(0);
        let (sign, minutes) = (if seconds < 0 { '-' } else { '+' }, seconds.abs() / 60);
        format!("{sign}{:02}{:02}", minutes / 60, minutes % 60)
    }

    /// The hook of this name that `git` would run for the checkout at
    /// `root`: an executable file in the hooks directory, or a hook the
    /// configuration defines for the event.
    pub(super) fn hook(&self, name: &str, root: &Path, common_dir: &Path) -> Option<String> {
        let configured = self.entries.iter().any(|entry| {
            entry.key.starts_with(b"hook.")
                && entry.key.ends_with(b".event")
                && entry.value.as_deref() == Some(name.as_bytes())
        });
        if configured {
            return Some(format!("a `hook.<name>.event = {name}` setting"));
        }
        let directory = match self.last("core.hookspath").flatten() {
            Some(value) => {
                let home = std::env::var_os("HOME");
                let path = expanded(&String::from_utf8_lossy(value), home.as_deref());
                root.join(path)
            }
            None => common_dir.join("hooks"),
        };
        let file = directory.join(name);
        let found = std::fs::metadata(&file).ok()?;
        #[cfg(unix)]
        let runs = {
            use std::os::unix::fs::PermissionsExt;
            found.is_file() && found.permissions().mode() & 0o111 != 0
        };
        #[cfg(not(unix))]
        let runs = found.is_file();
        runs.then(|| file.display().to_string())
    }

    /// How long to wait for a lock, from a setting in milliseconds: a
    /// negative one waits without end, zero does not wait.
    pub(super) fn lock_timeout(&self, key: &str, default: u64) -> gix::lock::acquire::Fail {
        use gix::lock::acquire::Fail;
        let configured = self
            .last(key)
            .flatten()
            .and_then(|value| std::str::from_utf8(value).ok()?.trim().parse::<i64>().ok());
        let after = |milliseconds| {
            Fail::AfterDurationWithBackoff(std::time::Duration::from_millis(milliseconds))
        };
        match configured {
            None => after(default),
            Some(0) => Fail::Immediately,
            // Long enough to be without end for a command that a person
            // waits for.
            Some(milliseconds) if milliseconds < 0 => after(24 * 60 * 60 * 1000),
            Some(milliseconds) => after(milliseconds.unsigned_abs()),
        }
    }

    /// The variables set in `section`, which has no subsection, in lower
    /// case.
    pub(super) fn variables(&self, section: &str) -> Vec<String> {
        let prefix = format!("{section}.");
        let mut names = Vec::new();
        for entry in &self.entries {
            if let Some(name) = entry.key.strip_prefix(prefix.as_bytes())
                && !name.contains(&b'.')
            {
                names.push(String::from_utf8_lossy(name).into_owned());
            }
        }
        names
    }

    /// Whether a remote of the configuration is a promisor, so that the
    /// repository may lack objects on purpose.
    pub(super) fn has_promisor(&self) -> bool {
        self.entries.iter().any(|entry| {
            entry.key == b"extensions.partialclone"
                || (entry.key.starts_with(b"remote.")
                    && (entry.key.ends_with(b".promisor")
                        || entry.key.ends_with(b".partialclonefilter")))
        })
    }
}

/// What `git` reads beside the ignore files themselves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct IgnoreSettings {
    /// `core.ignoreCase`.
    pub fold: bool,
    /// The exclude file of the user; read below the root when it is
    /// relative.
    pub global: Option<String>,
}

impl Facts {
    /// The settings of an ignore query, with `HOME` and `XDG_CONFIG_HOME`
    /// as the caller found them.
    pub(super) fn ignore_settings(
        &self,
        home: Option<&OsStr>,
        xdg: Option<&OsStr>,
    ) -> IgnoreSettings {
        let fold = boolean_of(self.last("core.ignorecase").unwrap_or(Some(b"false")));
        let fold = fold.unwrap_or(false);
        let text = |name: &OsStr| name.to_str().map(str::to_owned);
        let global = match self.last("core.excludesfile") {
            // An empty value disables the file.
            Some(None | Some([])) => None,
            Some(Some(value)) => Some(
                expanded(&String::from_utf8_lossy(value), home)
                    .to_string_lossy()
                    .into_owned(),
            ),
            None => match (xdg.filter(|value| !value.is_empty()), home) {
                (Some(base), _) => text(base).map(|base| format!("{base}/git/ignore")),
                (None, Some(base)) if !base.is_empty() => {
                    text(base).map(|base| format!("{base}/.config/git/ignore"))
                }
                _ => None,
            }
            // `git` drops one leading `./` and the slashes after it from
            // the name it builds, and none from a name that is configured.
            .map(|joined| match joined.strip_prefix("./") {
                Some(cleaned) => cleaned.trim_start_matches('/').to_owned(),
                None => joined,
            }),
        };
        IgnoreSettings { fold, global }
    }
}

/// The URLs of a remote.
impl Facts {
    /// What `git remote get-url --all [--push] <remote>` prints, a line
    /// each, by the rules of `git`'s `remote.c`: the URLs of the remote
    /// with the `url.<base>.insteadOf` rewrites applied, for a push the
    /// push URLs or the `pushInsteadOf` rewrites. The URLs are never
    /// parsed.
    pub(super) fn remote_urls(
        &self,
        remote: &str,
        push: bool,
        common_dir: &Path,
    ) -> Result<Vec<String>> {
        let no_such_remote = || Error::Command {
            command: "git".to_owned(),
            code: 2,
            detail: format!("error: No such remote '{remote}'"),
        };
        // For each kind of rule the bases in the order in which a rule of
        // that kind first names them, as `git` keeps and walks them.
        let mut rules: [Vec<(String, String)>; 2] = [Vec::new(), Vec::new()];
        for (kind, suffix) in [b".insteadof".as_slice(), b".pushinsteadof"]
            .into_iter()
            .enumerate()
        {
            let based = |entry: &Entry| -> Option<Vec<u8>> {
                let rest = entry.key.strip_prefix(b"url.")?;
                rest.strip_suffix(suffix).map(<[u8]>::to_vec)
            };
            let mut bases: Vec<Vec<u8>> = Vec::new();
            for base in self.entries.iter().filter_map(based) {
                if !bases.contains(&base) {
                    bases.push(base);
                }
            }
            for base in bases {
                for entry in &self.entries {
                    if based(entry).as_ref() != Some(&base) {
                        continue;
                    }
                    let prefix =
                        String::from_utf8_lossy(entry.value.as_deref().unwrap_or_default());
                    let base = String::from_utf8_lossy(&base);
                    rules[kind].push((prefix.into_owned(), base.into_owned()));
                }
            }
        }
        let [fetch_rules, push_rules] = rules;

        // An empty value clears the list read so far.
        let own = |variable: &str| -> Vec<String> {
            let mut urls = Vec::new();
            for value in self.all(&format!("remote.{remote}.{variable}")) {
                match value {
                    None | Some([]) => urls.clear(),
                    Some(url) => urls.push(String::from_utf8_lossy(url).into_owned()),
                }
            }
            urls
        };
        let (mut urls, push_urls) = (own("url"), own("pushurl"));
        // A remote that only a file of the user or of the system names is
        // none to `git remote`.
        let section = format!("remote.{remote}.");
        let of_remote = |entry: &&Entry| {
            let variable = entry.key.strip_prefix(section.as_bytes());
            variable.is_some_and(|variable| !variable.contains(&b'.'))
        };
        let own_remote = self
            .entries
            .iter()
            .filter(of_remote)
            .any(|entry| entry.local);
        if urls.is_empty() || !own_remote {
            // `git` still reads a remote from these files; the library
            // does not.
            for legacy in ["remotes", "branches"] {
                let file = common_dir.join(legacy).join(remote);
                if !remote.is_empty() && file.is_file() {
                    return super::library::unsupported(format!(
                        "the remote {remote:?} is defined by the legacy file {}",
                        file.display()
                    ));
                }
            }
            if !own_remote {
                return Err(no_such_remote());
            }
            // A remote without a URL is fetched from its name.
            urls = vec![remote.to_owned()];
        }
        let fetched = |url: &String| alias(url, &fetch_rules).unwrap_or_else(|| url.clone());
        let pushed: Vec<String> = match push_urls.is_empty() {
            true => urls
                .iter()
                .filter_map(|url| alias(url, &push_rules))
                .collect(),
            false => push_urls.iter().map(fetched).collect(),
        };
        match push && !pushed.is_empty() {
            true => Ok(pushed),
            false => Ok(urls.iter().map(fetched).collect()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn booleans_are_read_as_git_reads_them() {
        for (value, expected) in [
            (None, Some(true)),
            (Some("true"), Some(true)),
            (Some("YES"), Some(true)),
            (Some("on"), Some(true)),
            (Some("1"), Some(true)),
            (Some("2k"), Some(true)),
            (Some("false"), Some(false)),
            (Some("No"), Some(false)),
            (Some("off"), Some(false)),
            (Some("0"), Some(false)),
            (Some(""), Some(false)),
            (Some("maybe"), None),
            (Some("1kk"), None),
        ] {
            assert_eq!(boolean_of(value.map(str::as_bytes)), expected, "{value:?}");
        }
    }

    #[test]
    fn a_key_is_spelt_in_lower_case_around_its_subsection() {
        assert_eq!(
            canonical("Core.IgnoreCase"),
            Some(b"core.ignorecase".to_vec())
        );
        assert_eq!(
            canonical("Remote.Origin.URL"),
            Some(b"remote.Origin.url".to_vec())
        );
        assert_eq!(
            canonical("url.https://a.b/.insteadOf"),
            Some(b"url.https://a.b/.insteadof".to_vec())
        );
        for key in ["nodot", ".x", "a.", "a.1b", "a b.c"] {
            assert_eq!(canonical(key), None, "{key}");
        }
    }

    #[test]
    fn the_longest_prefix_rewrites_a_url_and_the_first_of_equals_wins() {
        let rules = [
            ("https://a/".to_owned(), "one:".to_owned()),
            ("https://a/b/".to_owned(), "two:".to_owned()),
            ("https://a/b/".to_owned(), "three:".to_owned()),
        ];
        assert_eq!(alias("https://a/b/c", &rules), Some("two:c".to_owned()));
        assert_eq!(alias("https://a/x", &rules), Some("one:x".to_owned()));
        assert_eq!(alias("ssh://a/x", &rules), None);
    }

    #[test]
    fn a_leading_tilde_is_the_home_of_the_user() {
        let home = Some(OsStr::new("/home/u"));
        assert_eq!(expanded("~/x", home), PathBuf::from("/home/u/x"));
        assert_eq!(expanded("~", home), PathBuf::from("/home/u"));
        assert_eq!(expanded("~other/x", home), PathBuf::from("~other/x"));
        assert_eq!(expanded("rel/x", home), PathBuf::from("rel/x"));
        assert_eq!(expanded("~/x", None), PathBuf::from("~/x"));
    }
}
