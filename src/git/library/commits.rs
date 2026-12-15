//! Commits as `git commit-tree` writes them, the identities `git var`
//! gives for them, and their messages as `git show -s --format=%B` prints
//! them.
//!
//! An identity is read as `git` reads it: `GIT_AUTHOR_*` and
//! `GIT_COMMITTER_*`, then `author.*` and `committer.*`, then `user.*`, then
//! `EMAIL`. Where none of them names one, `git` makes one up from the
//! account and the host of the machine; that one is refused here.

use super::super::Role;
use super::{Repo, failed, kind_name, unsupported};
use crate::error::Result;

/// What `git var` says when it gives no identity, in its words.
type Refusal = String;

impl Role {
    fn variable(self, what: &str) -> String {
        match self {
            Role::Author => format!("GIT_AUTHOR_{what}"),
            Role::Committer => format!("GIT_COMMITTER_{what}"),
        }
    }

    fn section(self) -> &'static str {
        match self {
            Role::Author => "author",
            Role::Committer => "committer",
        }
    }
}

/// The bytes `git` drops from the ends of a name and an address.
fn crud(byte: u8) -> bool {
    byte <= 32
        || matches!(
            byte,
            b',' | b':' | b';' | b'<' | b'>' | b'"' | b'\\' | b'\''
        )
}

/// `text` as `git` writes it into an identity: without crud at the ends,
/// and without the delimiters of an identity line anywhere.
fn without_crud(text: &[u8]) -> Vec<u8> {
    let start = text
        .iter()
        .position(|byte| !crud(*byte))
        .unwrap_or(text.len());
    let end = text
        .iter()
        .rposition(|byte| !crud(*byte))
        .map_or(start, |last| last + 1);
    text[start..end]
        .iter()
        .copied()
        .filter(|byte| !matches!(byte, b'\n' | b'<' | b'>'))
        .collect()
}

fn variable(name: &str) -> Option<Vec<u8>> {
    std::env::var_os(name).map(std::ffi::OsString::into_encoded_bytes)
}

/// A date of `GIT_AUTHOR_DATE` or `GIT_COMMITTER_DATE` as `git` writes it,
/// for the forms that are read without a calendar or a zone of the
/// machine: `@<seconds> <zone>` and `<seconds> <zone>`, with a zone of
/// `+hhmm` or `-hhmm`. `None` for any other form.
pub(in crate::git) fn raw_date(value: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(value).ok()?;
    let (stamped, rest) = match text.strip_prefix('@') {
        Some(rest) => (true, rest),
        None => (false, text),
    };
    let (seconds, zone) = rest.split_once(' ')?;
    if seconds.is_empty() || !seconds.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let seconds: u64 = seconds.parse().ok()?;
    let (sign, digits) = (zone.as_bytes().first()?, zone.get(1..)?);
    if !matches!(sign, b'+' | b'-')
        || digits.len() != 4
        || !digits.bytes().all(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    let number: u64 = digits.parse().ok()?;
    let (hours, minutes) = (number / 100, number % 100);
    if !stamped {
        // Read as a date, a number of seconds is taken from 1973 on, and
        // a zone only within a day; the calendar of `git` ends with 2099.
        if hours >= 24 || minutes >= 60 || !(100_000_000..4_102_444_800).contains(&seconds) {
            return None;
        }
    }
    let offset = hours * 60 + minutes;
    let sign = if *sign == b'-' && offset != 0 {
        '-'
    } else {
        '+'
    };
    Some(format!(
        "{seconds} {sign}{:02}{:02}",
        offset / 60,
        offset % 60
    ))
}

/// The moment of now as `git` writes it into an identity.
fn now() -> String {
    let seconds = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs());
    let zone = super::super::facts::Facts::zone_at(i64::try_from(seconds).unwrap_or(i64::MAX));
    format!("{seconds} {zone}")
}

/// The offset of the first byte `git` does not take for UTF-8, which is
/// stricter than Rust: it also refuses the noncharacters, such as U+FFFE.
fn invalid_utf8(bytes: &[u8]) -> Option<usize> {
    const MOST: [u32; 4] = [0x7f, 0x7ff, 0xffff, 0x10_ffff];
    let mut at = 0;
    while at < bytes.len() {
        let mut lead = bytes[at];
        if lead < 0x80 {
            at += 1;
            continue;
        }
        let bad = at;
        let mut more = 0;
        while lead & 0x40 != 0 {
            lead <<= 1;
            more += 1;
        }
        if !(1..=3).contains(&more) || bytes.len() - (at + 1) < more {
            return Some(bad);
        }
        let mut codepoint = u32::from((lead & 0x7f) >> more);
        for byte in &bytes[at + 1..=at + more] {
            if byte & 0xc0 != 0x80 {
                return Some(bad);
            }
            codepoint = (codepoint << 6) | u32::from(byte & 0x3f);
        }
        if codepoint <= MOST[more - 1]
            || codepoint > MOST[more]
            || codepoint & 0x1f_f800 == 0xd800
            || codepoint & 0xfffe == 0xfffe
            || (0xfdd0..=0xfdef).contains(&codepoint)
        {
            return Some(bad);
        }
        at += 1 + more;
    }
    None
}

/// `bytes` as `git commit-tree` stores a commit it writes in UTF-8: each
/// byte it does not take for UTF-8 is read as Latin-1 and written in
/// UTF-8.
fn as_utf8(bytes: &mut Vec<u8>) {
    let mut at = 0;
    while let Some(bad) = invalid_utf8(&bytes[at..]) {
        let position = at + bad;
        let byte = bytes[position];
        bytes.splice(
            position..=position,
            [0xc0 + (byte >> 6), 0x80 + (byte & 0x3f)],
        );
        at = position + 2;
    }
}

/// Whether `git` takes an encoding of this name for UTF-8.
fn utf8_named(name: &[u8]) -> bool {
    same_utf(b"utf-8", name)
}

fn same_utf(one: &[u8], two: &[u8]) -> bool {
    let rest = |name: &[u8]| -> Option<Vec<u8>> {
        let prefix = name.get(..3)?;
        if !prefix.eq_ignore_ascii_case(b"utf") {
            return None;
        }
        let rest = &name[3..];
        Some(rest.strip_prefix(b"-").unwrap_or(rest).to_ascii_lowercase())
    };
    matches!((rest(one), rest(two)), (Some(one), Some(two)) if one == two)
}

/// Whether `git` converts nothing between encodings of these names.
fn same_encoding(one: &[u8], two: &[u8]) -> bool {
    same_utf(one, two) || one.eq_ignore_ascii_case(two)
}

impl Repo {
    /// A value of the configuration that `git` reads as a string, which
    /// has to have one.
    fn configured(&self, key: &str) -> Result<Option<Vec<u8>>> {
        match self.facts().bytes(key) {
            None => Ok(None),
            Some(None) => failed(format!("missing value for '{key}'")),
            Some(Some(value)) => Ok(Some(value.to_vec())),
        }
    }

    /// The identity `git var GIT_AUTHOR_IDENT` or `GIT_COMMITTER_IDENT`
    /// prints, without its line end, dated `date` unless the environment
    /// dates it; `Ok(Err(..))` is `git`'s reason to give none. An identity
    /// that `git` would make up from the account and the host is refused
    /// as a setup not handled.
    pub(in crate::git) fn identity(
        &self,
        role: Role,
        date: &str,
    ) -> Result<std::result::Result<Vec<u8>, Refusal>> {
        let facts = self.facts();
        // `git` reads all six, and fails on one without a value.
        let mut values = std::collections::BTreeMap::new();
        for section in ["author", "committer", "user"] {
            for variable in ["name", "email"] {
                let key = format!("{section}.{variable}");
                let value = self.configured(&key)?;
                values.insert((section, variable), value);
            }
        }
        let own_name = values[&(role.section(), "name")].clone();
        let own_email = values[&(role.section(), "email")].clone();
        let user_name = values[&("user", "name")].clone();
        let user_email = values[&("user", "email")].clone();
        // Any of these, empty or not, keeps `git` from guessing.
        let given = |variable: &str| {
            ["author", "committer", "user"]
                .iter()
                .any(|section| values[&(*section, variable)].is_some())
        };
        let name_given = given("name");
        let email_given = given("email");
        let only_configured = facts
            .boolean("user.useConfigOnly")
            .or_else(failed)?
            .unwrap_or(false);

        let email = match variable(&role.variable("EMAIL")) {
            Some(email) => email,
            None => match own_email.filter(|email| !email.is_empty()) {
                Some(email) => email,
                None if only_configured && !email_given => {
                    return Ok(Err(
                        "no email was given and auto-detection is disabled".to_owned()
                    ));
                }
                None if email_given => user_email.unwrap_or_default(),
                None => match variable("EMAIL").filter(|email| !email.is_empty()) {
                    Some(email) => email,
                    None => {
                        return unsupported(format!(
                            "no {} email is configured, so `git` would make one up from the \
                             account and the host; set user.email",
                            role.section()
                        ));
                    }
                },
            },
        };
        let name = match variable(&role.variable("NAME")) {
            Some(name) => name,
            None => match own_name.filter(|name| !name.is_empty()) {
                Some(name) => name,
                None if only_configured && !name_given => {
                    return Ok(Err(
                        "no name was given and auto-detection is disabled".to_owned()
                    ));
                }
                None if name_given => user_name.unwrap_or_default(),
                None => {
                    return unsupported(format!(
                        "no {} name is configured, so `git` would take the one of the \
                         account; set user.name",
                        role.section()
                    ));
                }
            },
        };
        if name.is_empty() {
            return Ok(Err(format!(
                "empty ident name (for <{}>) not allowed",
                String::from_utf8_lossy(&email)
            )));
        }
        if name.iter().all(|byte| crud(*byte)) {
            return Ok(Err(format!(
                "name consists only of disallowed characters: {}",
                String::from_utf8_lossy(&name)
            )));
        }
        let date = match variable(&role.variable("DATE")).filter(|date| !date.is_empty()) {
            Some(written) => match raw_date(&written) {
                Some(date) => date,
                None => {
                    return unsupported(format!(
                        "{} is {:?}, a date in a form other than `@<seconds> <+hhmm>` or \
                         `<seconds> <+hhmm>`",
                        role.variable("DATE"),
                        String::from_utf8_lossy(&written)
                    ));
                }
            },
            None => date.to_owned(),
        };
        let mut identity = without_crud(&name);
        identity.extend_from_slice(b" <");
        identity.extend(without_crud(&email));
        identity.extend_from_slice(b"> ");
        identity.extend_from_slice(date.as_bytes());
        Ok(Ok(identity))
    }

    /// [`Self::identity`] dated now.
    pub(in crate::git) fn identity_now(
        &self,
        role: Role,
    ) -> Result<std::result::Result<Vec<u8>, Refusal>> {
        self.identity(role, &now())
    }

    /// The object a full id names, which has to be stored as an object of
    /// `kind`, as `git commit-tree` checks its tree and its parents.
    fn of_kind(&self, hex: &str, kind: gix::objs::Kind) -> Result<gix::ObjectId> {
        let Some(id) = self.resolve(hex)? else {
            return failed(format!("not a valid object name {hex}"));
        };
        match self.header(id)? {
            Some(header) if header.kind() == kind => Ok(id),
            Some(_) => failed(format!("{id} is not a valid '{}' object", kind_name(kind))),
            None => self.missing(id),
        }
    }

    /// Writes the commit `git commit-tree <tree> -p <parent>...` writes,
    /// with `message` as given on its input, and gives its id. The author
    /// and the committer are the identities of [`Self::identity`];
    /// `i18n.commitEncoding` adds its header. `commit.gpgSign` does not
    /// sign it: `git commit-tree` reads that setting no more than this.
    pub(in crate::git) fn commit_tree(
        &self,
        tree: &str,
        parents: &[&str],
        message: &[u8],
    ) -> Result<String> {
        use gix::objs::Kind;
        if message.contains(&0) {
            return failed("a NUL byte in commit log message not allowed.");
        }
        let tree = self.of_kind(tree, Kind::Tree)?;
        let mut ids: Vec<gix::ObjectId> = Vec::new();
        for parent in parents {
            let id = self.of_kind(parent, Kind::Commit)?;
            // `git` names a parent once and says so.
            if !ids.contains(&id) {
                ids.push(id);
            }
        }
        // One moment for both, as `git` takes it once.
        let date = now();
        let person = |role: Role| -> Result<Vec<u8>> {
            match self.identity(role, &date)? {
                Ok(identity) => Ok(identity),
                Err(refusal) => failed(format!("cannot commit: {refusal}")),
            }
        };
        let author = person(Role::Author)?;
        let committer = person(Role::Committer)?;
        let encoding = self
            .configured("i18n.commitEncoding")?
            .filter(|encoding| !utf8_named(encoding));
        let in_utf8 = encoding.is_none();

        let mut body = format!("tree {tree}\n").into_bytes();
        for parent in &ids {
            body.extend_from_slice(format!("parent {parent}\n").as_bytes());
        }
        for (field, identity) in [(&b"author "[..], &author), (b"committer ", &committer)] {
            body.extend_from_slice(field);
            body.extend_from_slice(identity);
            body.push(b'\n');
        }
        if let Some(encoding) = encoding {
            body.extend_from_slice(b"encoding ");
            body.extend(encoding);
            body.push(b'\n');
        }
        body.push(b'\n');
        body.extend_from_slice(message);
        if in_utf8 {
            as_utf8(&mut body);
        }
        self.write_object("commit", &body)
    }

    /// What `git show -s --format=%B <commit>` prints: the message of a
    /// commit, cut at a NUL as `git` cuts it, and a line end. `git` reads
    /// a message in UTF-8, from the encoding its commit names, and prints
    /// it in the one `i18n.logOutputEncoding` or `i18n.commitEncoding`
    /// names; where either is not UTF-8 it would convert, and the commit is
    /// refused as a setup not handled, as is one whose signature
    /// `log.showSignature` would print.
    pub(in crate::git) fn commit_message(&self, revision: &str) -> Result<Vec<u8>> {
        let id = self.commitish(revision)?;
        let (kind, data) = self.read(id)?;
        if kind != gix::objs::Kind::Commit {
            return failed(format!(
                "Git object {id} is a {}, not a commit",
                kind_name(kind)
            ));
        }
        let Some(blank) = data.windows(2).position(|pair| pair == b"\n\n") else {
            return failed(format!("Git commit {id} has no message"));
        };
        let (header, message) = (&data[..=blank], &data[blank + 2..]);
        let field = |name: &[u8]| {
            header.split(|byte| *byte == b'\n').find_map(|line| {
                line.strip_prefix(name)
                    .and_then(|rest| rest.strip_prefix(b" "))
                    .map(<[u8]>::to_vec)
            })
        };
        // A signature, and a signed tag a merge took in, whose checks
        // `log.showSignature` prints before the message.
        let signed = header.split(|byte| *byte == b'\n').any(|line| {
            [&b"gpgsig "[..], b"gpgsig-sha256 ", b"mergetag "]
                .iter()
                .any(|field| line.starts_with(field))
        });
        let facts = self.facts();
        if signed && facts.boolean("log.showSignature").or_else(failed)? == Some(true) {
            return unsupported(format!(
                "log.showSignature, with which `git show` prints the check of the \
                 signatures of commit {id} with its message"
            ));
        }
        let output = match self.configured("i18n.logOutputEncoding")? {
            Some(encoding) => encoding,
            None => self
                .configured("i18n.commitEncoding")?
                .unwrap_or_else(|| b"UTF-8".to_vec()),
        };
        let stored = field(b"encoding").unwrap_or_else(|| b"UTF-8".to_vec());
        for (what, encoding) in [("written", &stored), ("printed", &output)] {
            if !same_encoding(encoding, b"UTF-8") {
                return unsupported(format!(
                    "the message of commit {id} {what} in {:?}, which `git` would \
                     convert from or to UTF-8",
                    String::from_utf8_lossy(encoding)
                ));
            }
        }
        let end = message
            .iter()
            .position(|byte| *byte == 0)
            .unwrap_or(message.len());
        let mut printed = message[..end].to_vec();
        printed.push(b'\n');
        Ok(printed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crud_is_cut_from_the_ends_only() {
        assert_eq!(without_crud(b"  ,A B;\t"), b"A B");
        assert_eq!(without_crud(b"<a@x>"), b"a@x");
        assert_eq!(without_crud(b"a<b>c\nd"), b"abcd");
        assert_eq!(without_crud(b" \t"), b"");
        assert_eq!(
            without_crud("\u{a0}A\u{a0}".as_bytes()),
            "\u{a0}A\u{a0}".as_bytes()
        );
    }

    #[test]
    fn dates_are_written_as_git_writes_them() {
        assert_eq!(
            raw_date(b"@1600000000 +0100").as_deref(),
            Some("1600000000 +0100")
        );
        assert_eq!(raw_date(b"@0 -0000").as_deref(), Some("0 +0000"));
        assert_eq!(raw_date(b"@5 +0099").as_deref(), Some("5 +0139"));
        assert_eq!(
            raw_date(b"1600000000 -0230").as_deref(),
            Some("1600000000 -0230")
        );
        assert_eq!(raw_date(b"99999999 +0000"), None);
        assert_eq!(raw_date(b"1600000000 +2400"), None);
        assert_eq!(raw_date(b"@1600000000"), None);
        assert_eq!(raw_date(b"2005-04-07T22:13:13 +0200"), None);
        assert_eq!(raw_date(b"@1600000000 +01:00"), None);
    }

    #[test]
    fn bytes_git_does_not_take_for_utf8_are_read_as_latin1() {
        let mut text = "a\u{e9}b".as_bytes().to_vec();
        as_utf8(&mut text);
        assert_eq!(text, "a\u{e9}b".as_bytes());
        let mut latin = b"caf\xe9 \xff".to_vec();
        as_utf8(&mut latin);
        assert_eq!(latin, "caf\u{e9} \u{ff}".as_bytes());
        // A noncharacter, valid for Rust, is three bytes of Latin-1.
        let mut odd = "\u{fffe}".as_bytes().to_vec();
        as_utf8(&mut odd);
        assert_eq!(odd, "\u{ef}\u{bf}\u{be}".as_bytes());
        for bad in [
            &b"\xc0\x80"[..],
            b"\xed\xa0\x80",
            b"\xf4\x90\x80\x80",
            b"\xef\xb7\x90",
        ] {
            assert_eq!(invalid_utf8(bad), Some(0), "{bad:?}");
        }
        assert_eq!(invalid_utf8("\u{10ffff}".as_bytes()), Some(0));
        assert_eq!(invalid_utf8("\u{10fffd}\u{e9}".as_bytes()), None);
    }

    #[test]
    fn encodings_are_compared_as_git_compares_them() {
        for name in [&b"UTF-8"[..], b"utf8", b"Utf-8", b"UTF8"] {
            assert!(utf8_named(name), "{name:?}");
        }
        for name in [&b""[..], b"latin1", b"utf-16", b"ut"] {
            assert!(!utf8_named(name), "{name:?}");
        }
        assert!(same_encoding(b"ISO-8859-1", b"iso-8859-1"));
        assert!(!same_encoding(b"latin1", b"ISO-8859-1"));
    }
}
