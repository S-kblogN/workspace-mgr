//! Writes compared: the same write is made by `git` in one repository and
//! by the program in a copy of it, and then the two have to hold the same
//! refs, reflogs and objects, and no lock or temporary file.

use std::time::SystemTime;

use super::*;

/// How a pair of repositories is laid out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Form {
    /// Loose objects and loose refs.
    Loose,
    /// One pack and a `packed-refs` file.
    Packed,
    /// A linked work tree with a detached `HEAD`; the writes run there.
    Linked,
    /// The main work tree of a repository that has a linked one.
    MainOfLinked,
    /// `HEAD` holds an id.
    Detached,
    /// `.git` is a file that names the repository.
    SeparateGitDir,
    /// Every object is in a store the repository borrows.
    Alternates,
}

/// Two repositories of the same bytes: `git` writes into one, the program
/// into the other.
pub(super) struct Twin {
    pub(super) git: GitRepo,
    pub(super) library: GitRepo,
}

impl Twin {
    pub(super) fn of(lab: &Lab, name: &str, form: Form) -> Self {
        Self::copy(&lab.repo.root, &lab.path(name), form)
    }

    /// Copies the repository at `source` twice into `directory`, which
    /// must not exist yet, and gives both copies the same form.
    pub(super) fn copy(source: &Path, directory: &Path, form: Form) -> Self {
        assert!(!directory.exists(), "{} is taken", directory.display());
        let side = |name: &str| {
            let base = directory.join(name);
            let repo = GitRepo::at(base.join("repo"));
            copy_tree(source, &repo.root);
            match form {
                Form::Loose => repo,
                Form::Packed => {
                    git(&repo, ["gc", "-q", "--prune=now"]);
                    git(&repo, ["pack-refs", "--all"]);
                    repo
                }
                Form::Linked | Form::MainOfLinked => {
                    let linked = base.join("linked");
                    let add = ["worktree", "add", "-q", "--no-checkout", "--detach"];
                    repo.run(add.into_iter().chain([text(&linked), "main"]))
                        .unwrap();
                    if form == Form::Linked {
                        GitRepo::at(linked)
                    } else {
                        repo
                    }
                }
                Form::Detached => {
                    let tip = git(&repo, ["rev-parse", "refs/heads/main"]);
                    git(&repo, ["update-ref", "--no-deref", "HEAD", &tip]);
                    repo
                }
                Form::SeparateGitDir => {
                    let moved = base.join("separate.git");
                    fs::rename(repo.root.join(".git"), &moved).unwrap();
                    let pointer = format!("gitdir: {}\n", text(&moved));
                    fs::write(repo.root.join(".git"), pointer).unwrap();
                    repo
                }
                Form::Alternates => {
                    let lender = base.join("lender.objects");
                    let objects = repo.root.join(".git/objects");
                    fs::rename(&objects, &lender).unwrap();
                    fs::create_dir_all(objects.join("info")).unwrap();
                    let alternates = format!("{}\n", text(&lender));
                    fs::write(objects.join("info/alternates"), alternates).unwrap();
                    repo
                }
            }
        };
        Self {
            git: side("by-git"),
            library: side("by-library"),
        }
    }

    pub(super) fn both(&self) -> [&GitRepo; 2] {
        [&self.git, &self.library]
    }
}

/// What a write may change in a repository, without the moment it did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Snapshot {
    /// Files and directories by a name that does not hold the root, each
    /// with its mode and, for a file that is compared whole, its content.
    pub(super) state: BTreeMap<String, String>,
}

/// The seconds of the reflog lines of each file, in the order of the lines.
type Stamps = BTreeMap<String, Vec<u64>>;

fn mode(entry: &fs::Metadata) -> String {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        format!("{:04o}", entry.permissions().mode() & 0o7777)
    }
    #[cfg(not(unix))]
    {
        let read_only = entry.permissions().readonly();
        (if read_only { "read-only" } else { "writable" }).to_owned()
    }
}

/// A reflog with the seconds of each line replaced by `T`, and the seconds.
pub(super) fn masked(log: &[u8]) -> (String, Vec<u64>) {
    let log = String::from_utf8_lossy(log);
    let mut seconds = Vec::new();
    let mut text = String::new();
    for line in log.split_inclusive('\n') {
        let (head, message) = match line.split_once('\t') {
            Some((head, message)) => (head, format!("\t{message}")),
            None => (line.trim_end_matches('\n'), "\n".to_owned()),
        };
        let fields: Vec<&str> = head.rsplitn(3, ' ').collect();
        match fields.as_slice() {
            [zone, stamp, rest] if stamp.parse::<u64>().is_ok() => {
                seconds.push(stamp.parse().unwrap());
                text.push_str(&format!("{rest} T {zone}{message}"));
            }
            _ => text.push_str(line),
        }
    }
    (text, seconds)
}

struct Walk<'a> {
    label: &'a str,
    base: &'a Path,
    state: &'a mut BTreeMap<String, String>,
    stamps: &'a mut Stamps,
}

impl Walk<'_> {
    /// Notes the file or the tree at `relative` whole.
    fn whole(&mut self, relative: &str) {
        let path = self.base.join(relative);
        let Ok(entry) = path.symlink_metadata() else {
            return;
        };
        let name = format!("{}/{relative}", self.label);
        if entry.is_dir() {
            self.state.insert(format!("{name}/"), mode(&entry));
            let mut children: Vec<String> = fs::read_dir(&path)
                .unwrap()
                .map(|child| child.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            children.sort();
            for child in children {
                self.whole(&format!("{relative}/{child}"));
            }
        } else if entry.is_file() {
            let Ok(content) = fs::read(&path) else {
                let unreadable = format!("{} unreadable", mode(&entry));
                self.state.insert(name, unreadable);
                return;
            };
            let logged = relative.starts_with("logs/") || relative.contains("/logs/");
            let content = if logged {
                let (content, seconds) = masked(&content);
                self.stamps.insert(name.clone(), seconds);
                content
            } else {
                String::from_utf8_lossy(&content).into_owned()
            };
            self.state
                .insert(name, format!("{} {content:?}", mode(&entry)));
        } else {
            self.state.insert(name, "neither file nor directory".into());
        }
    }

    /// Notes every lock and every temporary object file below `relative`,
    /// and the mode of each loose object and of its directory.
    fn leftovers(&mut self, relative: &str) {
        let path = self.base.join(relative);
        let Ok(children) = fs::read_dir(&path) else {
            return;
        };
        for child in children {
            let child = child.unwrap();
            let file_name = child.file_name().to_string_lossy().into_owned();
            let below = match relative {
                "" => file_name.clone(),
                _ => format!("{relative}/{file_name}"),
            };
            let entry = child.metadata().unwrap();
            let name = format!("{}/{below}", self.label);
            let in_objects = below.starts_with("objects/");
            let temporary =
                in_objects && (file_name.starts_with(".tmp") || file_name.starts_with("tmp_"));
            let fan_out =
                |name: &str| name.len() == 2 && name.bytes().all(|byte| byte.is_ascii_hexdigit());
            let loose = match below.split('/').collect::<Vec<_>>().as_slice() {
                ["objects", directory] => fan_out(directory) && entry.is_dir(),
                ["objects", directory, _] => fan_out(directory) && !temporary,
                _ => false,
            };
            if file_name.ends_with(".lock") || temporary {
                self.state.insert(name, "left over".to_owned());
            } else if loose {
                let slash = if entry.is_dir() { "/" } else { "" };
                self.state.insert(format!("{name}{slash}"), mode(&entry));
            }
            if entry.is_dir() {
                self.leftovers(&below);
            }
        }
    }
}

fn observe(repo: &GitRepo) -> (Snapshot, Stamps) {
    let absolute = |which: &str| {
        let printed = git(repo, ["rev-parse", "--path-format=absolute", which]);
        PathBuf::from(printed).canonicalize().unwrap()
    };
    let own = absolute("--git-dir");
    let common = absolute("--git-common-dir");
    let mut state = BTreeMap::new();
    let mut stamps = Stamps::new();
    let mut directories = vec![("common", &common)];
    if own != common {
        directories.push(("own", &own));
    }
    for (label, base) in directories {
        let mut walk = Walk {
            label,
            base,
            state: &mut state,
            stamps: &mut stamps,
        };
        for relative in ["HEAD", "packed-refs", "refs", "logs"] {
            walk.whole(relative);
        }
        let linked: Vec<_> = fs::read_dir(base.join("worktrees"))
            .map(|entries| entries.map(|entry| entry.unwrap().file_name()).collect())
            .unwrap_or_default();
        for name in linked {
            let name = name.to_string_lossy();
            for relative in ["HEAD", "logs", "refs"] {
                walk.whole(&format!("worktrees/{name}/{relative}"));
            }
        }
        walk.leftovers("");
    }
    let listed = repo
        .run(["cat-file", "--batch-all-objects", "--batch-check"])
        .unwrap();
    state.insert("objects".to_owned(), listed.stdout);
    (Snapshot { state }, stamps)
}

impl Snapshot {
    /// The entries that are not the same in `other`, for a failure to show.
    pub(super) fn differences(&self, other: &Self) -> String {
        let mut lines = String::new();
        let names: std::collections::BTreeSet<&String> =
            self.state.keys().chain(other.state.keys()).collect();
        for name in names {
            let (here, there) = (self.state.get(name), other.state.get(name));
            if here != there {
                lines.push_str(&format!("\n{name}\n   here: {here:?}\n  there: {there:?}"));
            }
        }
        lines
    }
}

/// Fails with the entries in which the two differ.
#[track_caller]
pub(super) fn assert_same(here: &Snapshot, there: &Snapshot, what: &str) {
    // `git` leaves the directories it made for a lock it gave up, and the
    // library removes its own: an empty directory tells nothing.
    let files = |snapshot: &Snapshot| {
        let mut files = snapshot.clone();
        files.state.retain(|name, _| !name.ends_with('/'));
        files
    };
    let (here, there) = (files(here), files(there));
    assert!(here == there, "{what}:{}", here.differences(&there));
}

pub(super) fn snapshot(repo: &GitRepo) -> Snapshot {
    observe(repo).0
}

/// `text` with the root of `repo` replaced, in the forms `git` prints it.
pub(super) fn rootless(text: &str, repo: &GitRepo) -> String {
    let mut text = untraced(text);
    let real = repo.root.canonicalize().ok();
    for root in real.iter().chain([&repo.root]) {
        text = text.replace(&*root.to_string_lossy(), "<root>");
    }
    text
}

/// What one write gave in both twins, which were found equal before it.
pub(super) struct Written<T> {
    /// What the program gave.
    pub(super) result: std::result::Result<T, String>,
    /// What `git` gave in its twin.
    by_git: std::result::Result<T, String>,
    /// The two twins after the write.
    after: (Snapshot, Snapshot),
    /// Whether the write left the twin of the program as it was.
    untouched: bool,
    /// The seconds of each reflog line that appeared, with its file.
    stamps: Vec<(String, u64)>,
    /// The seconds at which the write began and ended.
    ran: (u64, u64),
    at: String,
}

impl<T: PartialEq + Debug> Written<T> {
    /// Judges the write as [`agree`] judges a query: with the same result
    /// the two repositories have to be equal afterwards, but for the
    /// seconds in their reflogs.
    #[track_caller]
    pub(super) fn routed(self, expect: Expect) -> Self {
        let at = &self.at;
        let (library, git) = &self.after;
        let same = match (&self.result, &self.by_git) {
            (Err(_), Err(_)) => true,
            (found, git) => found == git,
        };
        match expect {
            Expect::Own => {}
            Expect::Unsupported => {
                let refusal = self.result.as_ref().err().map(String::as_str);
                assert!(
                    refusal.is_some_and(|refusal| refusal.contains(UNSUPPORTED)),
                    "at {at}: {:?}",
                    self.result
                );
                assert!(self.untouched, "a refused write changed {at}");
            }
            Expect::Same => {
                assert!(
                    same,
                    "the program and git disagree at {at}: {:?} and {:?}",
                    self.result, self.by_git
                );
                assert_same(
                    library,
                    git,
                    &format!("after the write the program's twin differs from git's at {at}"),
                );
            }
            Expect::Refused => {
                assert!(self.result.is_err(), "at {at}: {:?}", self.result);
                assert!(self.untouched, "a refused write changed {at}");
            }
        }
        self
    }

    /// Every reflog line that appeared carries a time at which the write
    /// ran. Git takes that time from `time()`, which on Linux reads a
    /// coarse clock that may still be in the second before the one this
    /// test read from the precise clock at the start.
    pub(super) fn timed(self) -> Self {
        let (started, ended) = self.ran;
        let started = started.saturating_sub(1);
        for (log, stamp) in &self.stamps {
            assert!(
                (started..=ended).contains(stamp),
                "{log} at {}: {stamp} is not within {started}..={ended}",
                self.at
            );
        }
        self
    }
}

/// Runs `write` with `git` on one twin and in the program on the other.
pub(super) fn compare_written<T: PartialEq + Debug>(
    twin: &Twin,
    write: impl Fn(&dyn Queries) -> Result<T>,
) -> Written<T> {
    let at = twin.library.root.display().to_string();
    let seconds = |moment: SystemTime| {
        let since = moment.duration_since(SystemTime::UNIX_EPOCH).unwrap();
        since.as_secs()
    };
    let (git_before, git_stamps) = observe(&twin.git);
    let (library_before, library_stamps) = observe(&twin.library);
    assert_same(
        &library_before,
        &git_before,
        &format!("the program's twin differs from git's at {at}"),
    );
    let started = seconds(SystemTime::now());
    let by_git = write(&Oracle(&twin.git)).map_err(|error| rootless(&error.to_string(), &twin.git));
    let result = write(&twin.library).map_err(|error| rootless(&error.to_string(), &twin.library));
    let ended = seconds(SystemTime::now());
    let (git_after, git_now) = observe(&twin.git);
    let (library_after, library_now) = observe(&twin.library);
    let untouched = library_after == library_before;
    let mut stamps = Vec::new();
    for (before, now) in [(git_stamps, git_now), (library_stamps, library_now)] {
        for (log, found) in now {
            let known = before.get(&log).map_or(0, Vec::len);
            stamps.extend(found.iter().skip(known).map(|stamp| (log.clone(), *stamp)));
        }
    }
    Written {
        result,
        by_git,
        after: (library_after, git_after),
        untouched,
        stamps,
        ran: (started, ended),
        at,
    }
}

/// [`compare_written`], judged, with the reflog times checked.
#[track_caller]
pub(super) fn agree_written<T: PartialEq + Debug>(
    twin: &Twin,
    expect: Expect,
    write: impl Fn(&dyn Queries) -> Result<T>,
) -> std::result::Result<T, String> {
    compare_written(twin, write).routed(expect).timed().result
}
