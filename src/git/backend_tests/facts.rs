//! `git`'s own listing of its configuration, and every answer taken from
//! it, against what `git` prints or does on the same repository.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use super::environment::{Stage, Variables, staged_in};
use super::*;
use crate::git::facts::{Facts, Reads};

const UNLISTED: &str = "git does not list its configuration";
const INCLUDES: &str = "configuration includes";
const NOT_A_KEY: &str = "not a configuration key git takes as it is";
const NOT_TEXT: &str = "a configuration value is not UTF-8";
const NOT_BOOLEAN: &str = "a boolean git reads in its own way";
const NOT_A_PLAIN_PATH: &str = "a path git would expand or refuse";
const IDENTITY: &str = "a committer identity git would make up, rewrite or refuse";
const HOOKS: &str = "a hooks path git resolves in its own way";
const CONFIGURED_HOOK: &str = "a hook the configuration defines";
const READ_BY_COMMAND: &str = "configuration the command reads";

/// Exit code, standard output and standard error of a `git config`.
type Printed = (i32, String, String);

fn read(repo: &GitRepo, expect: Expect, form: ConfigForm, key: &str) -> Printed {
    agree(repo, expect, |repo| {
        let output = repo.config_read(form, key)?;
        Ok((output.code, output.stdout, output.stderr))
    })
    .unwrap()
}

fn found(value: &str) -> Printed {
    (0, format!("{value}\n"), String::new())
}

fn unset() -> Printed {
    (1, String::new(), String::new())
}

/// The value the library gives for `key` when it has to answer alone.
fn library_reads(repo: &GitRepo, key: &str) -> String {
    let (output, taken) =
        routes(|| with_backend(Choice::Library, || repo.config_read(ConfigForm::Text, key)));
    assert_eq!(taken, [(Helper::ConfigRead, Route::Library)]);
    output.unwrap().stdout
}

fn facts(repo: &GitRepo) -> library::Answer<Arc<Facts>> {
    let opened = library::Repo::open(&repo.root, Purpose::Unreplaced)?;
    repo.facts(&opened)
}

fn reason<T>(answer: library::Answer<T>) -> Option<&'static str> {
    answer.err().map(|doubt| doubt.0)
}

fn fresh(format: &str) -> (tempfile::TempDir, GitRepo) {
    let directory = tempfile::tempdir().unwrap();
    let repo = init(&directory.path().join("repo"), format);
    (directory, repo)
}

fn append_bytes(repo: &GitRepo, settings: &[u8]) {
    let config = repo.root.join(".git/config");
    let mut content = fs::read(&config).unwrap();
    content.extend_from_slice(settings);
    fs::write(&config, content).unwrap();
}

/// A copy of the stage's loose repository for one case to change.
fn scratch(stage: &Stage) -> (tempfile::TempDir, GitRepo) {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap().join("repo");
    copy_tree(&stage.base.join("loose"), &root);
    (directory, GitRepo::at(root))
}

/// Writes `content` to `file` below a home directory of the stage, and
/// gives the directory.
fn home(stage: &Stage, name: &str, file: &str, content: &str) -> String {
    let home = stage.base.join("home").join(name);
    let path = home.join(file);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
    text(&home).to_owned()
}

/// Name, email and zone of the committer as `git` makes them up.
fn ident(repo: &GitRepo) -> (String, String, String) {
    let printed = git(repo, ["var", "GIT_COMMITTER_IDENT"]);
    let (name, rest) = printed.split_once(" <").unwrap();
    let (email, rest) = rest.split_once("> ").unwrap();
    let (_, zone) = rest.split_once(' ').unwrap();
    (name.to_owned(), email.to_owned(), zone.to_owned())
}

// Reads no repository and no environment, so it runs where it is started.
#[test]
fn the_listing_is_read_as_bytes() {
    let root = Path::new("/root");
    let parse = |listing: &[u8]| Facts::parse(listing, root);
    let facts = parse(
        b"local\0file:.git/config\0a.lines\nx\ny\0\
          local\0file:.git/config\0a.bare\0\
          global\0file:/home/u/.gitconfig\0a.empty\n\0\
          unknown\0file:/etc/x\0a.raw\n\xff\0\
          system\0file:/etc/x\0a.Sub.Section.key\n=\n\n\0\
          local\0file:.git/config\0a.lines\nlast\0",
    )
    .ok()
    .unwrap();
    let all: Vec<_> = facts.all("a.lines").collect();
    assert_eq!(all, [Some(&b"x\ny"[..]), Some(&b"last"[..])]);
    assert_eq!(facts.last("a.lines"), Some(Some(&b"last"[..])));
    assert_eq!(facts.last("a.bare"), Some(None));
    assert_eq!(facts.last("a.empty"), Some(Some(&b""[..])));
    assert_eq!(facts.last("a.raw"), Some(Some(&b"\xff"[..])));
    assert_eq!(facts.last("a.Sub.Section.key"), Some(Some(&b"=\n\n"[..])));
    assert_eq!(facts.last("a.absent"), None);
    assert_eq!(facts.last("a.sub.section.key"), None);
    let origins = [
        root.join(".git/config"),
        PathBuf::from("/home/u/.gitconfig"),
        PathBuf::from("/etc/x"),
    ];
    assert_eq!(facts.origins(), origins);
    assert_eq!(facts.text("a.lines").ok(), Some(Some("last".to_owned())));
    assert_eq!(facts.text("A.Bare").ok(), Some(Some(String::new())));
    assert_eq!(facts.text("a.absent").ok(), Some(None));
    assert_eq!(reason(facts.text("a.raw")), Some(NOT_TEXT));
    assert_eq!(facts.boolean("a.bare").ok(), Some(Some(true)));
    assert_eq!(facts.boolean("a.empty").ok(), Some(Some(false)));
    assert_eq!(reason(facts.boolean("a.lines")), Some(NOT_BOOLEAN));
    assert_eq!(reason(facts.path("a.empty")), Some(NOT_A_PLAIN_PATH));
    assert!(parse(b"").ok().unwrap().origins().is_empty());

    let malformed: [&[u8]; 12] = [
        b"local\0file:x\0a.b\nv",
        b"local\0file:x\0",
        b"local\0file:x",
        b"local\0",
        b"local",
        b"local\0file:x\0a.b\nv\0trailing",
        b"local\0file:x\0a.b\nv\0\0",
        b"worktree\0file:x\0a.b\nv\0",
        b"command\0command line:\0a.b\nv\0",
        b"local\0blob:1234\0a.b\nv\0",
        b"local\0file:\0a.b\nv\0",
        b"local\0file:x\0nodot\nv\0",
    ];
    for listing in malformed {
        let at = String::from_utf8_lossy(listing).into_owned();
        assert_eq!(reason(parse(listing)), Some(UNLISTED), "{at:?}");
    }
    assert_eq!(reason(parse(b"local\0file:x\0\nv\0")), Some(UNLISTED));
    assert_eq!(reason(parse(b"local\0file:\xff\0a.b\nv\0")), Some(UNLISTED));
    let including: [&[u8]; 3] = [
        b"local\0file:x\0include.path\n/y\0",
        b"global\0file:x\0a.b\nv\0global\0file:x\0includeif.gitdir:/.path\ny\0",
        b"system\0file:x\0includeif.onbranch:main.path\0",
    ];
    for listing in including {
        assert_eq!(reason(parse(listing)), Some(INCLUDES));
    }
    assert!(parse(b"local\0file:x\0included.path\n/y\0").is_ok());

    let hooked: [&[u8]; 3] = [
        b"global\0file:x\0hook.probe.event\nreference-transaction\0",
        b"local\0file:x\0hook.probe.command\ntrue\0",
        b"system\0file:x\0hook.probe.enabled\0",
    ];
    for listing in hooked {
        let facts = parse(listing).ok().unwrap();
        assert_eq!(reason(facts.no_configured_hooks()), Some(CONFIGURED_HOOK));
    }
    let unhooked =
        parse(b"local\0file:x\0hooks.probe.event\nx\0local\0file:x\0core.hookspath\n/h\0");
    assert!(unhooked.ok().unwrap().no_configured_hooks().is_ok());
}

// Reads no environment either.
/// Which settings send a comparison or a walk to `git`, by command. Reads
/// no repository, so it runs where it is started.
#[test]
fn settings_a_command_reads_are_told_by_section() {
    const ALL: [Reads; 4] = [Reads::RevList, Reads::DiffTree, Reads::Diff, Reads::Log];
    const DIFFS: [Reads; 3] = [Reads::DiffTree, Reads::Diff, Reads::Log];
    let loud_for = |entry: &[u8], scope: &str| -> Vec<Reads> {
        let listing = [scope.as_bytes(), b"\0file:/x\0", entry, b"\0"].concat();
        let facts = Facts::parse(&listing, Path::new("/root")).ok().unwrap();
        let loud = |command: &Reads| match facts.quiet_for(*command) {
            Ok(()) => false,
            Err(doubt) => {
                assert_eq!(doubt.0, READ_BY_COMMAND);
                true
            }
        };
        ALL.into_iter().filter(loud).collect()
    };
    let rows: [(&[u8], &[Reads]); 56] = [
        (b"core.hookspath", &ALL),
        (b"core.hookspath\n/hooks", &[]),
        (b"core.hookspath\n", &[]),
        (b"core.hookspathx", &[]),
        (b"mailmap.file", &[Reads::Log]),
        (b"mailmap.blob", &[Reads::Log]),
        (b"mailmap.file\n/x", &[Reads::Log]),
        (b"mailmap.blob\nHEAD:.mailmap", &[Reads::Log]),
        (b"index.threads\ngarbage", &[Reads::DiffTree]),
        (b"index.threads\n4", &[Reads::DiffTree]),
        (b"index.version", &[Reads::DiffTree]),
        (b"indexes.threads\ngarbage", &[]),
        (b"core.maxtreedepth\n4096", &ALL),
        (b"core.maxtreedepth", &ALL),
        (b"remote.origin.promisor\ntrue", &ALL),
        (b"remote.a.b.promisor\nfalse", &ALL),
        (b"remote.origin.partialclonefilter\nblob:none", &ALL),
        (b"remote.origin.promisor", &ALL),
        (b"remote.origin.url\n/x", &[]),
        (b"remote.promisor.url\n/x", &[]),
        (b"core.maxtreedepthx\n1", &[]),
        (b"core.filemode\ntrue", &[]),
        (b"diff.renames\ntrue", &DIFFS),
        (b"diff.renames", &DIFFS),
        (b"diff.orderfile\n/x", &DIFFS),
        (b"diff.ignoresubmodules\nall", &DIFFS),
        (b"diff.external\nfalse", &DIFFS),
        (b"diff.x.command\nfalse", &DIFFS),
        (b"diff.Tool.binary\ntrue", &DIFFS),
        (b"diff.never-heard-of\n1", &DIFFS),
        (b"diff.tool\nvimdiff", &[]),
        (b"diff.guitool\nmeld", &[]),
        (b"diff.tool", &DIFFS),
        (b"diff.guitool", &DIFFS),
        (b"diff.tool.x\n1", &DIFFS),
        (b"difftool.prompt\nfalse", &[]),
        (b"color.ui\nalways", &[]),
        (b"color.ui\nAuto", &[]),
        (b"color.ui\n0", &[]),
        (b"color.diff\nnever", &[]),
        (b"color.diff\noff", &[]),
        (b"color.ui", &DIFFS),
        (b"color.diff", &DIFFS),
        (b"color.ui\n", &DIFFS),
        (b"color.ui\n2", &DIFFS),
        (b"color.diff\nalways \n", &DIFFS),
        (b"color.diff.new\nred", &DIFFS),
        (b"color.ui.x\nalways", &DIFFS),
        (b"color.status\nalways", &DIFFS),
        (b"color.grep.match\nred", &DIFFS),
        (b"log.showroot\nfalse", &[Reads::Log]),
        (b"log.date", &[Reads::Log]),
        (b"format.pretty\nfuller", &[Reads::Log]),
        (b"grep.column\ntrue", &[Reads::Log]),
        (b"logs.x\n1", &[]),
        (b"submodule.s.ignore\nall", &[]),
    ];
    for (entry, loud) in rows {
        let at = String::from_utf8_lossy(entry).into_owned();
        for scope in ["local", "global", "system", "unknown"] {
            assert_eq!(loud_for(entry, scope), loud, "{at:?} ({scope})");
        }
    }
    // One loud entry among quiet ones decides.
    let listing = b"local\0file:/x\0user.name\nLab\0global\0file:/y\0diff.renames\ncopies\0\
                    local\0file:/x\0color.ui\nauto\0";
    let facts = Facts::parse(listing, Path::new("/root")).ok().unwrap();
    assert!(facts.quiet_for(Reads::RevList).is_ok());
    assert_eq!(reason(facts.quiet_for(Reads::Diff)), Some(READ_BY_COMMAND));
    let none = Facts::parse(b"", Path::new("/root")).ok().unwrap();
    assert!(
        ALL.into_iter()
            .all(|command| none.quiet_for(command).is_ok())
    );
}

#[test]
fn a_zone_is_taken_by_its_name_only() {
    use crate::git::facts::zone_is_named;
    use std::ffi::OsStr;
    let named = |zone: &str| zone_is_named(Some(OsStr::new(zone)), false);
    assert!(zone_is_named(None, false));
    for zone in [
        "UTC",
        "Asia/Kolkata",
        ":Europe/Paris",
        "EST5EDT",
        "Etc/GMT+3",
        "America/Port-au-Prince",
        "America/New_York",
    ] {
        assert!(named(zone), "{zone}");
        assert!(!zone_is_named(Some(OsStr::new(zone)), true), "{zone}");
    }
    assert!(!zone_is_named(None, true));
    for zone in [
        "",
        ":",
        "EST5EDT,M3.2.0,M11.1.0",
        "EST5EDT,M3.2.0/-1,M11.1.0/2",
        "<+03>-3",
        "<-03>3<-02>,M3.5.0/-2,M10.5.0/-1",
        "a b",
        "\u{e9}",
    ] {
        assert!(!named(zone), "{zone:?}");
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        assert!(!zone_is_named(Some(OsStr::from_bytes(b"\xff")), false));
    }
}

#[test]
fn config_reads_are_what_git_prints() {
    use ConfigForm::{Bool, Path, Text};
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let (_directory, repo) = fresh(format);
        append_bytes(
            &repo,
            b"[a]\n\tnov\n\tempty =\n\ttwice = first\n\ttwice = second\n\
              \tyes = YES\n\ton = on\n\ttrue = True\n\tone = 1\n\
              \tzero = 0\n\tno = No\n\toff = OFF\n\tfalse = false\n\
              \ttwo = 2\n\tkilo = 1k\n\tmaybe = maybe\n\
              \tspoiled = maybe\n\tspoiled = true\n\
              \tabsolute = /some/where\n\trelative = some/where\n\thome = ~/x\n\
              \tprefix = %(prefix)/x\n\tother = %(other)/x\n\tpercent = %x/y\n\
              \tlines = \"x\\ny\"\n\tspaced = \"  kept  \"\n\
              [filter \"My Filter\"]\n\tclean = cat %f\n\
              [filter \"a.b.C\"]\n\tprocess = run\n\
              [Upper \"Sub\"]\n\tCase = value\n\
              [a]\n\traw = \xff\n\tnopath\n\tnopath = /later\n",
        );
        let library = Expect::Library;
        let reads = |form, key| read(&repo, library, form, key);

        for (key, value) in [
            ("a.twice", "second"),
            ("A.Twice", "second"),
            ("a.nov", ""),
            ("a.empty", ""),
            ("a.lines", "x\ny"),
            ("a.spaced", "  kept  "),
            ("a.maybe", "maybe"),
            ("a.home", "~/x"),
            ("filter.My Filter.clean", "cat %f"),
            ("FILTER.My Filter.CLEAN", "cat %f"),
            ("filter.a.b.C.process", "run"),
            ("UPPER.Sub.CASE", "value"),
            ("upper.Sub.case", "value"),
            ("user.name", "Lab"),
        ] {
            assert_eq!(reads(Text, key), found(value), "{format} {key}");
        }
        for key in [
            "a.unset",
            "b.unset",
            "filter.my filter.clean",
            "filter.a.b.c.process",
            "upper.sub.case",
            "a..twice",
            "a.b.twice",
            "a.x-y",
            "1a.b",
        ] {
            assert_eq!(reads(Text, key), unset(), "{format} {key}");
            assert_eq!(reads(Bool, key), unset(), "{format} {key}");
            assert_eq!(reads(Path, key), unset(), "{format} {key}");
        }

        for key in ["a.yes", "a.on", "a.true", "a.one", "a.nov", "A.YES"] {
            assert_eq!(reads(Bool, key), found("true"), "{format} {key}");
        }
        for key in ["a.zero", "a.no", "a.off", "a.false", "a.empty"] {
            assert_eq!(reads(Bool, key), found("false"), "{format} {key}");
        }
        let odd = Expect::Git(NOT_BOOLEAN);
        assert_eq!(read(&repo, odd, Bool, "a.two"), found("true"));
        assert_eq!(read(&repo, odd, Bool, "a.kilo"), found("true"));
        for key in ["a.maybe", "a.spoiled", "a.absolute"] {
            let (code, stdout, stderr) = read(&repo, odd, Bool, key);
            assert!(
                code != 0 && stderr.contains("bad boolean config value"),
                "{format} {key}: {code} {stdout:?} {stderr:?}"
            );
        }

        assert_eq!(reads(Path, "a.absolute"), found("/some/where"));
        assert_eq!(reads(Path, "a.relative"), found("some/where"));
        assert_eq!(reads(Path, "A.Relative"), found("some/where"));
        let odd = Expect::Git(NOT_A_PLAIN_PATH);
        let (code, expanded, _) = read(&repo, odd, Path, "a.home");
        assert!(
            code == 0 && expanded.ends_with("/x\n") && !expanded.starts_with('~'),
            "{expanded:?}"
        );
        // The directory `git` is installed below, which only `git` knows.
        let (code, expanded, _) = read(&repo, odd, Path, "a.prefix");
        assert!(
            code == 0 && expanded.ends_with("/x\n") && !expanded.starts_with('%'),
            "{expanded:?}"
        );
        assert_eq!(read(&repo, odd, Path, "a.other"), found("%(other)/x"));
        assert_eq!(reads(Path, "a.percent"), found("%x/y"));
        assert_eq!(read(&repo, odd, Path, "a.empty"), found(""));
        // A key without a value is refused, also when a value follows.
        for key in ["a.nov", "a.nopath"] {
            let (code, stdout, _) = read(&repo, odd, Path, key);
            assert!(code != 0 && stdout.is_empty(), "{format} {key}");
        }

        let (code, lossy, _) = read(&repo, Expect::Git(NOT_TEXT), Text, "a.raw");
        assert_eq!((code, lossy.as_str()), (0, "\u{fffd}\n"));
        let odd = Expect::Git(NOT_A_KEY);
        assert_eq!(read(&repo, odd, Text, "a.\u{e9}.twice"), unset());
        assert_eq!(read(&repo, odd, Text, "a.b\tc.twice"), unset());
        for key in [
            "nodot", "a.", ".a", "a.1x", "a_b.c", "a.k x", "", "-a.x", "a.-x",
        ] {
            for form in [Text, Bool, Path] {
                let (code, stdout, stderr) = read(&repo, odd, form, key);
                assert!(
                    code != 0 && stdout.is_empty() && !stderr.is_empty(),
                    "{format} {key:?}: {code} {stderr:?}"
                );
            }
        }
    }
}

#[test]
fn config_reads_take_the_route_of_the_repository() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let lab = Lab::new(format);
        for shape in lab.shapes() {
            let at = format!("{format} {}", shape.name);
            let (code, stdout, _) =
                read(&shape.repo, shape.unreplaced, ConfigForm::Bool, "gc.auto");
            match shape.name {
                "unknown-extension" => assert_ne!(code, 0, "{at}"),
                // What Git makes of these is not a matter of this query.
                "bare" | "subdirectory" | "reftable" => {}
                _ => assert_eq!((code, stdout.as_str()), (0, "false\n"), "{at}"),
            }
            let name = read(&shape.repo, shape.unreplaced, ConfigForm::Text, "user.name");
            if !["unknown-extension", "bare", "subdirectory", "reftable"].contains(&shape.name) {
                assert_eq!(name, found("Lab"), "{at}");
            }
        }
    }
}

#[test]
fn configuration_outside_the_repository_is_read_from_the_listing() {
    if !alone!() {
        return;
    }
    let name = "configuration_outside_the_repository_is_read_from_the_listing";
    let global = "[outside]\n\tkey = from-home\n\tshared = from-home\n";
    let cases: [(&str, Variables); 9] = [
        ("global", |stage| {
            let global = "[outside]\n\tkey = from-home\n\tshared = from-home\n";
            vec![("HOME", home(stage, "global", ".gitconfig", global))]
        }),
        ("xdg", |stage| {
            let settings = "[outside]\n\tkey = from-xdg\n";
            let base = home(stage, "xdg", "git/config", settings);
            vec![("XDG_CONFIG_HOME", base)]
        }),
        ("both", |stage| {
            let settings = "[outside]\n\tkey = from-xdg\n\tother = from-xdg\n";
            let base = home(stage, "both-xdg", "git/config", settings);
            let global = "[outside]\n\tkey = from-home\n";
            vec![
                ("XDG_CONFIG_HOME", base),
                ("HOME", home(stage, "both", ".gitconfig", global)),
            ]
        }),
        ("changed", |stage| {
            let global = "[outside]\n\tkey = before\n";
            vec![("HOME", home(stage, "changed", ".gitconfig", global))]
        }),
        ("include-global", |stage| {
            let include = format!("[include]\n\tpath = {}\n", stage.path("unreplaced.config"));
            vec![("HOME", home(stage, "include", ".gitconfig", &include))]
        }),
        ("includeif-global", |stage| {
            let included = stage.path("unreplaced.config");
            let include = format!("[includeIf \"gitdir:/\"]\n\tpath = {included}\n");
            vec![("HOME", home(stage, "includeif", ".gitconfig", &include))]
        }),
        ("includeif-idle", |stage| {
            let included = stage.path("unreplaced.config");
            let include = format!("[includeIf \"gitdir:/nowhere/\"]\n\tpath = {included}\n");
            vec![("HOME", home(stage, "idle", ".gitconfig", &include))]
        }),
        ("include-local", |_| Vec::new()),
        ("count", |_| {
            vec![
                ("GIT_CONFIG_COUNT", "1".to_owned()),
                ("GIT_CONFIG_KEY_0", "outside.key".to_owned()),
                ("GIT_CONFIG_VALUE_0", "counted".to_owned()),
            ]
        }),
    ];
    let Some((stage, case)) = staged_in(module_path!(), name, &cases) else {
        return;
    };
    let text = ConfigForm::Text;
    let (_directory, repo) = scratch(&stage);
    let library = Expect::Library;
    match case.as_str() {
        "global" => {
            assert_eq!(
                read(&repo, library, text, "outside.key"),
                found("from-home")
            );
            assert_eq!(read(&repo, library, text, "user.name"), found("Lab"));
            // The repository's own value comes last and wins.
            git(&repo, ["config", "outside.key", "from-here"]);
            git(&repo, ["config", "outside.own", "from-here"]);
            assert_eq!(
                read(&repo, library, text, "outside.key"),
                found("from-here")
            );
            assert_eq!(
                read(&repo, library, text, "outside.shared"),
                found("from-home")
            );
            let own = repo.root.join(".git/config");
            let facts = facts(&repo).ok().unwrap();
            assert!(facts.set_outside("outside.key", &own));
            assert!(facts.set_outside("outside.shared", &own));
            assert!(!facts.set_outside("outside.own", &own));
            assert!(!facts.set_outside("outside.absent", &own));
            assert!(facts.set_outside("outside.own", &repo.root.join("elsewhere")));
            let global = Path::new(&stage.path("home/global")).join(".gitconfig");
            assert!(facts.origins().contains(&global), "{:?}", facts.origins());
            assert!(facts.origins().contains(&repo.root.join(".git/config")));
        }
        "xdg" => assert_eq!(read(&repo, library, text, "outside.key"), found("from-xdg")),
        "both" => {
            assert_eq!(
                read(&repo, library, text, "outside.key"),
                found("from-home")
            );
            assert_eq!(
                read(&repo, library, text, "outside.other"),
                found("from-xdg")
            );
        }
        "changed" => {
            assert_eq!(read(&repo, library, text, "outside.key"), found("before"));
            let file = Path::new(&stage.path("home/changed")).join(".gitconfig");
            fs::write(&file, global).unwrap();
            assert_eq!(library_reads(&repo, "outside.key"), "from-home\n");
            assert_eq!(
                read(&repo, library, text, "outside.key"),
                found("from-home")
            );
            fs::remove_file(&file).unwrap();
            assert_eq!(read(&repo, library, text, "outside.key"), unset());
        }
        "include-global" | "includeif-global" => {
            let includes = Expect::Git(INCLUDES);
            let replace = "core.useReplaceRefs";
            assert_eq!(read(&repo, includes, text, replace), found("false"));
            assert_eq!(read(&repo, includes, text, "user.name"), found("Lab"));
            assert_eq!(reason(facts(&repo)), Some(INCLUDES));
        }
        "includeif-idle" => {
            let includes = Expect::Git(INCLUDES);
            assert_eq!(read(&repo, includes, text, "core.useReplaceRefs"), unset());
            assert_eq!(read(&repo, includes, text, "user.name"), found("Lab"));
        }
        // The library sees this one when it opens the repository.
        "include-local" => {
            let includes = Expect::Git("config include");
            let repo = stage.repo("including");
            let replace = "core.useReplaceRefs";
            assert_eq!(read(&repo, includes, text, replace), found("false"));
        }
        "count" => {
            let environment = Expect::Git("a Git environment variable is set");
            assert_eq!(
                read(&repo, environment, text, "outside.key"),
                found("counted")
            );
        }
        other => panic!("{other}"),
    }
}

#[test]
fn the_committer_is_the_one_git_names() {
    if !alone!() {
        return;
    }
    let name = "the_committer_is_the_one_git_names";
    let cases: [(&str, Variables); 6] = [
        ("local", |_| Vec::new()),
        ("global", |stage| {
            let identity = "[user]\n\tname = Home Body\n\temail = home@example.invalid\n";
            vec![("HOME", home(stage, "identity", ".gitconfig", identity))]
        }),
        ("environment", |_| {
            vec![
                ("GIT_COMMITTER_NAME", "Variable Body".to_owned()),
                ("GIT_COMMITTER_EMAIL", "variable@example.invalid".to_owned()),
            ]
        }),
        ("name-only", |_| {
            vec![("GIT_COMMITTER_NAME", "Variable Body".to_owned())]
        }),
        ("empty-variable", |_| {
            vec![("GIT_COMMITTER_EMAIL", String::new())]
        }),
        ("dated", |_| {
            vec![("GIT_COMMITTER_DATE", "2001-02-03T04:05:06+0700".to_owned())]
        }),
    ];
    let Some((stage, case)) = staged_in(module_path!(), name, &cases) else {
        return;
    };
    let (_directory, repo) = scratch(&stage);
    let committer = || facts(&repo).ok().unwrap().committer();
    let named = |name: &str, email: &str| Some((name.to_owned(), email.to_owned()));
    let agreed = || {
        let (name, email, _) = ident(&repo);
        assert_eq!(committer().ok(), Some((name.clone(), email.clone())));
        (name, email)
    };
    let unset = |key: &str| {
        repo.run_unchecked(["config", "--unset-all", key]).unwrap();
    };
    match case.as_str() {
        "local" => {
            assert_eq!(Some(agreed()), named("Lab", "lab@example.invalid"));
            for name in ["A  B", "O'Neil, Jr", "\u{dc}ml aut", "a.b", "x\"y", "1"] {
                git(&repo, ["config", "user.name", name]);
                assert_eq!(agreed().0, name);
            }
            git(&repo, ["config", "user.email", "a b@c"]);
            assert_eq!(agreed().1, "a b@c");
            git(&repo, ["config", "committer.name", "Committer Body"]);
            assert_eq!(Some(agreed()), named("Committer Body", "a b@c"));
            git(
                &repo,
                ["config", "committer.email", "committer@example.invalid"],
            );
            assert_eq!(agreed().1, "committer@example.invalid");
            unset("committer.name");
            unset("committer.email");

            // Git cleans these, each in its own way.
            for crud in [
                " ", "\t", "\u{1}", ".", ",", ":", ";", "<", ">", "\"", "\\", "'",
            ] {
                for name in [format!("{crud}Lab"), format!("Lab{crud}")] {
                    git(&repo, ["config", "user.name", &name]);
                    assert_eq!(reason(committer()), Some(IDENTITY), "{name:?}");
                }
                let email = format!("{crud}lab@example.invalid");
                git(&repo, ["config", "user.name", "Lab"]);
                git(&repo, ["config", "user.email", &email]);
                assert_eq!(reason(committer()), Some(IDENTITY), "{email:?}");
                git(&repo, ["config", "user.email", "lab@example.invalid"]);
            }
            for name in ["La<b", "La>b", "La\nb", ""] {
                git(&repo, ["config", "user.name", name]);
                assert_eq!(reason(committer()), Some(IDENTITY), "{name:?}");
            }
            git(&repo, ["config", "user.name", "Lab"]);
            agreed();

            let saved = fs::read(repo.root.join(".git/config")).unwrap();
            for key in ["user", "committer"] {
                for variable in ["name", "email"] {
                    append_bytes(&repo, format!("[{key}]\n\t{variable}\n").as_bytes());
                    assert_eq!(reason(committer()), Some(IDENTITY), "{key}.{variable}");
                    fs::write(repo.root.join(".git/config"), &saved).unwrap();
                }
            }
            append_bytes(&repo, b"[user]\n\tname = \xff\n");
            assert_eq!(reason(committer()), Some(IDENTITY));
            fs::write(repo.root.join(".git/config"), &saved).unwrap();
            agreed();

            // Without a setting Git takes the account and the host.
            unset("user.email");
            assert_eq!(reason(committer()), Some(IDENTITY));
            unset("user.name");
            assert_eq!(reason(committer()), Some(IDENTITY));
            git(&repo, ["config", "user.email", "lab@example.invalid"]);
            assert_eq!(reason(committer()), Some(IDENTITY));
        }
        "global" => {
            assert_eq!(Some(agreed()), named("Lab", "lab@example.invalid"));
            unset("user.name");
            assert_eq!(Some(agreed()), named("Home Body", "lab@example.invalid"));
            unset("user.email");
            assert_eq!(Some(agreed()), named("Home Body", "home@example.invalid"));
        }
        "environment" => {
            let variables = named("Variable Body", "variable@example.invalid");
            assert_eq!(Some(agreed()), variables);
            // The variables stand in for settings that are missing.
            unset("user.name");
            unset("user.email");
            assert_eq!(Some(agreed()), variables);
        }
        "name-only" => {
            assert_eq!(
                Some(agreed()),
                named("Variable Body", "lab@example.invalid")
            );
        }
        "empty-variable" => assert_eq!(reason(committer()), Some(IDENTITY)),
        "dated" => {
            let dated = Some("the committer date is set");
            assert_eq!(reason(committer()), dated);
        }
        other => panic!("{other}"),
    }
}

#[test]
fn the_zone_is_the_one_git_writes() {
    if !alone!() {
        return;
    }
    let name = "the_zone_is_the_one_git_writes";
    let cases: [(&str, Variables); 15] = [
        ("", |_| vec![("TZ", UNSET.to_owned())]),
        ("UTC", |_| vec![("TZ", "UTC".to_owned())]),
        ("Asia/Kolkata", |_| vec![("TZ", "Asia/Kolkata".to_owned())]),
        ("America/New_York", |_| {
            vec![("TZ", "America/New_York".to_owned())]
        }),
        ("Australia/Lord_Howe", |_| {
            vec![("TZ", "Australia/Lord_Howe".to_owned())]
        }),
        ("EST5EDT", |_| vec![("TZ", "EST5EDT".to_owned())]),
        ("rule", |_| {
            vec![("TZ", "EST5EDT,M3.2.0,M11.1.0".to_owned())]
        }),
        ("quoted", |_| vec![("TZ", "<+03>-3".to_owned())]),
        ("colon", |_| vec![("TZ", ":Europe/Paris".to_owned())]),
        ("Foo/Bar", |_| vec![("TZ", "Foo/Bar".to_owned())]),
        ("empty", |_| vec![("TZ", String::new())]),
        // macOS refuses a rule with a negative transition time and `git`
        // writes UTC there; elsewhere the rule is read.
        ("negative", |_| {
            vec![("TZ", "<-03>3<-02>,M3.5.0/-2,M10.5.0/-1".to_owned())]
        }),
        ("negative-named", |_| {
            vec![("TZ", "EST5EDT,M3.2.0/-1,M11.1.0/2".to_owned())]
        }),
        // macOS does not look into the directory, other systems do.
        ("directory", |stage| {
            vec![
                ("TZ", "Asia/Tokyo".to_owned()),
                ("TZDIR", other_zones(stage)),
            ]
        }),
        ("directory-unknown", |stage| {
            vec![("TZ", "Fake".to_owned()), ("TZDIR", other_zones(stage))]
        }),
    ];
    let Some((stage, case)) = staged_in(module_path!(), name, &cases) else {
        return;
    };
    let repo = stage.repo("loose");
    let (_, _, written) = ident(&repo);
    let zone = facts(&repo).ok().unwrap().zone();
    let installed = |zone: &str| Path::new("/usr/share/zoneinfo").join(zone).exists();
    let doubt = Some("a time zone the library does not vouch for");
    match (case.as_str(), zone) {
        // A rule written out, or another directory of zones: what `git`
        // writes there depends on the system, and it is `git` that writes.
        (
            "rule" | "quoted" | "negative" | "negative-named" | "directory" | "directory-unknown",
            zone,
        ) => {
            assert_eq!(reason(zone), doubt, "{case}");
            match case.as_str() {
                "quoted" => assert_eq!(written, "+0300"),
                "rule" => assert!(written == "-0500" || written == "-0400", "{written}"),
                _ => {}
            }
        }
        (_, Ok(zone)) => {
            assert_eq!(zone, written, "{case}");
            assert!(!["Foo/Bar", "empty"].contains(&case.as_str()));
            match case.as_str() {
                "UTC" => assert_eq!(zone, "+0000"),
                "Asia/Kolkata" => assert_eq!(zone, "+0530"),
                "America/New_York" | "EST5EDT" => {
                    assert!(zone == "-0500" || zone == "-0400", "{zone}");
                }
                "Australia/Lord_Howe" => assert!(zone == "+1030" || zone == "+1100", "{zone}"),
                "colon" => assert!(zone == "+0100" || zone == "+0200", "{zone}"),
                _ => {}
            }
        }
        // Git falls back to UTC without a word.
        ("Foo/Bar", zone) => {
            assert_eq!(reason(zone), doubt);
            assert_eq!(written, "+0000");
        }
        ("empty", zone) => assert_eq!(reason(zone), doubt),
        // A machine without the zone files, or without a zone of its own.
        (case, zone) => {
            let known = match case {
                "" => Path::new("/etc/localtime").exists(),
                "colon" => installed("Europe/Paris"),
                named => installed(named),
            };
            assert!(!known, "{case}: {:?}", reason(zone));
        }
    }
}

/// A directory of zone files in which `Asia/Tokyo` and `Fake` hold the
/// rules of other zones, where the machine has zone files at all.
pub(super) fn other_zones(stage: &Stage) -> String {
    let zones = PathBuf::from(stage.path("zones"));
    fs::create_dir_all(zones.join("Asia")).unwrap();
    let installed = Path::new("/usr/share/zoneinfo");
    for (from, to) in [("America/New_York", "Asia/Tokyo"), ("Asia/Kolkata", "Fake")] {
        if let Ok(rules) = fs::read(installed.join(from)) {
            fs::write(zones.join(to), rules).unwrap();
        }
    }
    zones.into_os_string().into_string().unwrap()
}

/// The path with its directory made real, for a last component that need
/// not exist.
fn real(path: &Path) -> PathBuf {
    let parent = path.parent().unwrap().canonicalize().unwrap();
    parent.join(path.file_name().unwrap())
}

#[test]
fn hooks_are_looked_for_where_git_looks() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let lab = Lab::new(format);
        let elsewhere = lab.path("hooks elsewhere");
        fs::create_dir(&elsewhere).unwrap();
        for shape in lab.shapes() {
            if !["loose", "linked", "separate-git-dir"].contains(&shape.name) {
                continue;
            }
            let repo = &shape.repo;
            let at = format!("{format} {}", shape.name);
            let common = repo.common_dir().unwrap();
            let hooks = || facts(repo).ok().unwrap().hooks(&common);
            let printed = || {
                let printed = git(repo, ["rev-parse", "--git-path", "hooks"]);
                real(&repo.root.join(printed))
            };
            assert_eq!(real(&hooks().ok().unwrap()), printed(), "{at}");
            assert_eq!(printed(), real(&common.join("hooks")), "{at}");

            git(repo, ["config", "core.hooksPath", text(&elsewhere)]);
            assert_eq!(real(&hooks().ok().unwrap()), printed(), "{at}");
            assert_eq!(printed(), real(&elsewhere), "{at}");

            for value in ["hooks", "./hooks", "../hooks", "~/hooks", "~", ""] {
                git(repo, ["config", "core.hooksPath", value]);
                assert_eq!(reason(hooks()), Some(HOOKS), "{at} {value:?}");
            }
            repo.run(["config", "--unset", "core.hooksPath"]).unwrap();
            assert_eq!(real(&hooks().ok().unwrap()), printed(), "{at}");
        }
    }
}

#[test]
fn settings_that_change_a_write_are_seen() {
    if !alone!() {
        return;
    }
    type Check = fn(&Facts, &Path) -> Option<&'static str>;
    let ref_log: Check = |facts, _| reason(facts.plain_ref_log());
    let unsynced: Check = |facts, _| reason(facts.unsynced());
    let locks: Check = |facts, _| reason(facts.default_locks());
    let store: Check = |facts, own| reason(facts.own_store_settings(own));
    for format in FORMATS {
        let (_directory, repo) = fresh(format);
        let own = repo.root.join(".git/config");
        let asked = |check: Check| check(&facts(&repo).ok().unwrap(), &own);
        for check in [ref_log, unsynced, locks, store] {
            assert_eq!(asked(check), None);
        }
        let doubts: [(&str, &str, Check); 14] = [
            ("core.logAllRefUpdates", "false", ref_log),
            ("core.logAllRefUpdates", "always", ref_log),
            ("core.logAllRefUpdates", "", ref_log),
            ("core.logAllRefUpdates", "2", ref_log),
            ("core.fsync", "all", unsynced),
            ("core.fsync", "none", unsynced),
            ("core.fsyncObjectFiles", "false", unsynced),
            ("core.fsyncMethod", "fsync", unsynced),
            ("core.filesRefLockTimeout", "100", locks),
            ("core.packedRefsTimeout", "1000", locks),
            ("core.bigFileThreshold", "512m", store),
            ("core.preferSymlinkRefs", "false", store),
            ("core.FSYNC", "committed", unsynced),
            ("CORE.packedrefstimeout", "-1", locks),
        ];
        for (key, value, check) in doubts {
            git(&repo, ["config", key, value]);
            assert!(asked(check).is_some(), "{format} {key}={value}");
            repo.run(["config", "--unset-all", key]).unwrap();
            assert_eq!(asked(check), None, "{format} {key}");
        }
        for value in ["true", "TRUE", "yes", "On", "1"] {
            git(&repo, ["config", "core.logAllRefUpdates", value]);
            assert_eq!(asked(ref_log), None, "{format} {value}");
        }
        // An earlier value does not count less than the last.
        append_bytes(&repo, b"[core]\n\tlogAllRefUpdates = false\n");
        git(&repo, ["config", "--add", "core.logAllRefUpdates", "true"]);
        assert!(asked(ref_log).is_some());
        repo.run(["config", "--unset-all", "core.logAllRefUpdates"])
            .unwrap();
        append_bytes(&repo, b"[core]\n\tlogAllRefUpdates\n");
        assert!(asked(ref_log).is_some());

        // Set in the repository's own file, the library reads it there.
        git(&repo, ["config", "core.sharedRepository", "group"]);
        assert_eq!(asked(store), None);
        let facts = facts(&repo).ok().unwrap();
        assert!(facts.own_store_settings(&repo.root.join("config")).is_err());
    }
}

#[test]
fn a_changed_configuration_is_read_again() {
    if !alone!() {
        return;
    }
    let text = ConfigForm::Text;
    for format in FORMATS {
        let (_directory, repo) = fresh(format);
        let library = Expect::Library;
        assert_eq!(read(&repo, library, text, "a.key"), unset());
        git(&repo, ["config", "a.key", "one"]);
        assert_eq!(library_reads(&repo, "a.key"), "one\n");
        git(&repo, ["config", "a.key", "another"]);
        assert_eq!(library_reads(&repo, "a.key"), "another\n");
        assert_eq!(read(&repo, library, text, "a.key"), found("another"));
        repo.run(["config", "--unset", "a.key"]).unwrap();
        assert_eq!(read(&repo, library, text, "a.key"), unset());

        // The same file with the same length and time of writing: the
        // time of its change still tells.
        #[cfg(unix)]
        {
            use std::io::Write;

            git(&repo, ["config", "a.key", "one"]);
            assert_eq!(library_reads(&repo, "a.key"), "one\n");
            let config = repo.root.join(".git/config");
            let before = fs::metadata(&config).unwrap();
            let content = fs::read_to_string(&config).unwrap();
            let changed = content.replace("key = one", "key = two");
            assert_ne!(changed, content);
            std::thread::sleep(std::time::Duration::from_millis(50));
            let mut file = fs::OpenOptions::new().write(true).open(&config).unwrap();
            file.write_all(changed.as_bytes()).unwrap();
            file.set_modified(before.modified().unwrap()).unwrap();
            drop(file);
            let after = fs::metadata(&config).unwrap();
            assert_eq!(after.len(), before.len());
            assert_eq!(after.modified().unwrap(), before.modified().unwrap());
            assert_eq!(library_reads(&repo, "a.key"), "two\n");
            assert_eq!(read(&repo, library, text, "a.key"), found("two"));
        }

        // A second file of the repository appears: Git reads it only with
        // an extension the library leaves to Git.
        git(&repo, ["config", "core.repositoryformatversion", "1"]);
        git(&repo, ["config", "extensions.worktreeConfig", "true"]);
        git(&repo, ["config", "--worktree", "a.key", "three"]);
        let extension = Expect::Git("repository extension");
        assert_eq!(read(&repo, extension, text, "a.key"), found("three"));
    }
}

/// The lines of a trace file that record the start of a listing.
fn listings(trace: &Path) -> usize {
    let content = fs::read_to_string(trace).unwrap_or_default();
    let started = |line: &&str| line.contains("\"event\":\"start\"") && line.contains("\"--list\"");
    content.lines().filter(started).count()
}

fn starts(trace: &Path) -> usize {
    let content = fs::read_to_string(trace).unwrap_or_default();
    let started = |line: &&str| line.contains("\"event\":\"start\"");
    content.lines().filter(started).count()
}

#[test]
fn git_lists_its_configuration_once_per_state() {
    const TRACE: &str = "GIT_TRACE2_EVENT";
    const TRACED: &str = "WORKSPACE_MGR_TEST_TRACED";
    let name = "git_lists_its_configuration_once_per_state";
    if std::env::var_os(TRACED).is_none() {
        let directory = tempfile::tempdir().unwrap();
        let trace = directory.path().canonicalize().unwrap().join("trace");
        let environment: &[(&str, &str)] = &[(TRACE, text(&trace)), (TRACED, "1")];
        assert!(!rerun_apart_with(module_path!(), name, &[environment]));
        assert!(starts(&trace) > 1);
        return;
    }
    assert_eq!(library::environment(), None);
    let trace = PathBuf::from(std::env::var_os(TRACE).unwrap());
    for format in FORMATS {
        let (_directory, repo) = fresh(format);
        let before = (listings(&trace), starts(&trace));
        let since =
            |before: (usize, usize)| (listings(&trace) - before.0, starts(&trace) - before.1);
        assert_eq!(library_reads(&repo, "user.name"), "Lab\n");
        // The listing, and the question whether Git starts at all.
        assert_eq!(since(before), (1, 2), "{format}");
        for key in ["user.name", "user.email", "a.unset", "core.bare"] {
            library_reads(&repo, key);
        }
        let read = |form| {
            with_backend(Choice::Library, || repo.config_read(form, "gc.auto"))
                .unwrap()
                .stdout
        };
        assert_eq!(read(ConfigForm::Bool), "false\n");
        assert_eq!(read(ConfigForm::Path), "0\n");
        // The facts the later writes need come from the same answer.
        let facts = facts(&repo).ok().unwrap();
        assert!(facts.committer().is_ok() && facts.unsynced().is_ok());
        assert_eq!(since(before), (1, 2), "{format}");

        git(&repo, ["config", "user.name", "Changed"]);
        let before = (listings(&trace), starts(&trace));
        assert_eq!(library_reads(&repo, "user.name"), "Changed\n");
        assert_eq!(library_reads(&repo, "user.name"), "Changed\n");
        assert_eq!(since(before), (1, 2), "{format}");

        // What Git has to answer itself costs a process each time.
        let before = (listings(&trace), starts(&trace));
        git(&repo, ["config", "a.number", "2"]);
        for _ in 0..2 {
            let (answer, taken) = routes(|| {
                with_backend(Choice::Library, || {
                    repo.config_read(ConfigForm::Bool, "a.number")
                })
            });
            assert_eq!(answer.unwrap().stdout, "true\n");
            let doubt = Route::Subprocess(NOT_BOOLEAN);
            assert_eq!(taken, [(Helper::ConfigRead, doubt)]);
        }
        assert_eq!(since(before), (1, 4), "{format}");

        // A listing the library does not take is not asked for again
        // either: the first read lists and lets Git answer, the later
        // ones only let Git answer.
        let home = PathBuf::from(std::env::var_os("HOME").unwrap());
        assert!(home.join(TEST_HOME).is_file());
        let user_file = home.join(".gitconfig");
        fs::write(home.join("extra.cfg"), "[a]\n\tincluded = yes\n").unwrap();
        for including in [
            "[include]\n\tpath = extra.cfg\n",
            "[includeIf \"gitdir:~/work/\"]\n\tpath = extra.cfg\n",
            "[includeIf \"gitdir:/\"]\n\tpath = extra.cfg\n[a]\n\tlonger = file\n",
        ] {
            fs::write(&user_file, including).unwrap();
            let before = (listings(&trace), starts(&trace));
            for reads in 1..=3 {
                let (answer, taken) = routes(|| {
                    with_backend(Choice::Library, || {
                        repo.config_read(ConfigForm::Text, "user.name")
                    })
                });
                assert_eq!(answer.unwrap().stdout, "Changed\n");
                let doubt = Route::Subprocess(INCLUDES);
                assert_eq!(taken, [(Helper::ConfigRead, doubt)]);
                assert_eq!(since(before), (1, 1 + reads), "{format} {including}");
            }
        }
        fs::remove_file(&user_file).unwrap();
        let before = (listings(&trace), starts(&trace));
        assert_eq!(library_reads(&repo, "user.name"), "Changed\n");
        assert_eq!(since(before), (1, 2), "{format}");
    }
}

#[test]
fn readers_see_a_value_the_writer_has_set() {
    if !alone!() {
        return;
    }
    for format in FORMATS {
        let (_directory, repo) = fresh(format);
        git(&repo, ["config", "a.key", "one"]);
        let read = || {
            with_backend(Choice::Library, || {
                repo.config_read(ConfigForm::Text, "a.key")
            })
            .unwrap()
        };
        let done = AtomicBool::new(false);
        std::thread::scope(|scope| {
            let readers: Vec<_> = (0..8)
                .map(|_| {
                    scope.spawn(|| {
                        let mut reads = 0;
                        while !done.load(Ordering::Relaxed) {
                            let output = read();
                            assert!(
                                output.code == 0 && ["one\n", "three\n"].contains(&&*output.stdout),
                                "{output:?}"
                            );
                            reads += 1;
                        }
                        reads
                    })
                })
                .collect();
            let rounds = std::panic::AssertUnwindSafe(|| {
                for round in 0..40 {
                    let value = ["three", "one"][round % 2];
                    git(&repo, ["config", "a.key", value]);
                    // The writer reads its own value, whatever the
                    // readers have kept in the meantime.
                    assert_eq!(read().stdout, format!("{value}\n"), "round {round}");
                }
            });
            let written = std::panic::catch_unwind(rounds);
            done.store(true, Ordering::Relaxed);
            for reader in readers {
                assert!(reader.join().unwrap() > 0);
            }
            written.unwrap();
        });
    }
}

/// The settings of an ignore query from listings `git` could print, for
/// the values of `HOME` and `XDG_CONFIG_HOME` it was probed with. Reads no
/// repository and no environment.
#[test]
fn the_settings_of_an_ignore_query_are_read_as_git_reads_them() {
    use crate::git::facts::IgnoreSettings;
    use std::ffi::OsStr;
    const EXCLUDES_FILE: &str = "core.excludesFile is not a plain path";
    const HOME_NOT_TEXT: &str = "the home of the user is not text";
    const EMPTY_HOME: &str = "the home of the user is empty";

    /// One entry for each value; `None` is a key without a value.
    fn listing(key: &str, values: &[Option<&[u8]>]) -> Vec<u8> {
        let mut listing = Vec::new();
        for (index, value) in values.iter().enumerate() {
            // The file of the user first, as `git` lists it.
            let origin: &[u8] = match index + 1 < values.len() {
                true => b"global\0file:/home/u/.gitconfig\0",
                false => b"local\0file:.git/config\0",
            };
            listing.extend_from_slice(origin);
            listing.extend_from_slice(key.as_bytes());
            if let Some(value) = value {
                listing.push(b'\n');
                listing.extend_from_slice(value);
            }
            listing.push(0);
        }
        listing
    }
    let settings = |listing: &[u8], home: Option<&OsStr>, xdg: Option<&OsStr>| {
        let facts = Facts::parse(listing, Path::new("/root")).ok().unwrap();
        facts.ignore_settings(home, xdg).map_err(|doubt| doubt.0)
    };
    let os = |text: &'static str| Some(OsStr::new(text));
    let global = |values: &[Option<&[u8]>], home: Option<&OsStr>, xdg: Option<&OsStr>| {
        settings(&listing("core.excludesfile", values), home, xdg).map(|settings| {
            assert!(!settings.fold);
            settings.global
        })
    };
    let found = |path: &str| Ok(Some(path.to_owned()));

    // Nothing configured: the default below XDG_CONFIG_HOME, else below
    // HOME, joined as text.
    assert_eq!(global(&[], os("/h"), None), found("/h/.config/git/ignore"));
    assert_eq!(
        global(&[], os("/h/"), None),
        found("/h//.config/git/ignore")
    );
    assert_eq!(global(&[], os("/h"), os("/xdg")), found("/xdg/git/ignore"));
    assert_eq!(
        global(&[], os("/h"), os("/xdg/")),
        found("/xdg//git/ignore")
    );
    assert_eq!(global(&[], None, os("../xdg")), found("../xdg/git/ignore"));
    // One leading `./` and the slashes after it are dropped, as `git`
    // drops them from a name it builds.
    for (home, xdg, path) in [
        (None, os("./xdg"), "xdg/git/ignore"),
        (None, os(".//xdg"), "xdg/git/ignore"),
        (None, os("././xdg"), "./xdg/git/ignore"),
        (None, os("xdg/./"), "xdg/.//git/ignore"),
        (None, os("./"), "git/ignore"),
        (None, os("."), "git/ignore"),
        (os("./h"), None, "h/.config/git/ignore"),
        (os("."), None, ".config/git/ignore"),
        (os("./"), None, ".config/git/ignore"),
        (os(".h"), None, ".h/.config/git/ignore"),
    ] {
        assert_eq!(global(&[], home, xdg), found(path), "{home:?} {xdg:?}");
    }
    assert_eq!(
        global(&[], os("/h"), os("")),
        found("/h/.config/git/ignore")
    );
    assert_eq!(global(&[], None, None), Ok(None));
    assert_eq!(global(&[], None, os("")), Ok(None));
    // An empty HOME is joined like any other: `/.config/git/ignore`.
    assert_eq!(global(&[], os(""), None), Err(EMPTY_HOME));
    assert_eq!(global(&[], os(""), os("")), Err(EMPTY_HOME));
    assert_eq!(global(&[], os(""), os("/xdg")), found("/xdg/git/ignore"));

    // A configured path is printed as it stands; `~/` is HOME.
    for plain in [
        "/h/gl",
        "/h/../h/gl",
        "/h//gl",
        "./rel",
        "rel",
        "a ~/b",
        "a:b",
        "caf\u{e9}",
    ] {
        let value = [Some(plain.as_bytes())];
        for home in [None, os(""), os("/h")] {
            assert_eq!(global(&value, home, os("/xdg")), found(plain), "{plain}");
        }
    }
    let tilde = [Some(&b"~/gl"[..])];
    assert_eq!(global(&tilde, os("/h"), os("/xdg")), found("/h/gl"));
    assert_eq!(global(&tilde, os("/h/"), None), found("/h//gl"));
    assert_eq!(global(&tilde, os("/t//home"), None), found("/t//home/gl"));
    assert_eq!(global(&tilde, os("../home"), None), found("../home/gl"));
    assert_eq!(global(&tilde, os("./h"), None), found("./h/gl"));
    assert_eq!(global(&tilde, os("."), None), found("./gl"));
    assert_eq!(global(&[Some(b"~//gl")], os("/h"), None), found("/h//gl"));
    assert_eq!(global(&tilde, None, os("/xdg")), Err(EXCLUDES_FILE));
    assert_eq!(global(&tilde, os(""), os("/xdg")), Err(EXCLUDES_FILE));
    for odd in [
        Some(&b""[..]),
        None,
        Some(b"~"),
        Some(b"~user/gl"),
        Some(b":(optional)/h/gl"),
        Some(b":"),
        Some(b"%(prefix)/gl"),
        Some(b"/h/\xff"),
    ] {
        assert_eq!(
            global(&[odd], os("/h"), os("/xdg")),
            Err(EXCLUDES_FILE),
            "{odd:?}"
        );
        // `git` converts every value, so one it refuses spoils the last.
        let before = [odd, Some(b"/h/gl")];
        assert_eq!(
            global(&before, os("/h"), None),
            Err(EXCLUDES_FILE),
            "{odd:?}"
        );
    }
    let two = [Some(&b"/first"[..]), Some(b"~/last")];
    assert_eq!(global(&two, os("/h"), None), found("/h/last"));
    let two = [Some(&b"~/first"[..]), Some(b"last")];
    assert_eq!(global(&two, None, None), found("last"));

    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let raw = Some(OsStr::from_bytes(b"/h\xff"));
        assert_eq!(global(&[], raw, None), Err(HOME_NOT_TEXT));
        assert_eq!(global(&[], os("/h"), raw), Err(HOME_NOT_TEXT));
        assert_eq!(global(&[], raw, os("/xdg")), found("/xdg/git/ignore"));
        assert_eq!(global(&[], raw, os("")), Err(HOME_NOT_TEXT));
        assert_eq!(global(&tilde, raw, os("/xdg")), Err(EXCLUDES_FILE));
        assert_eq!(global(&[Some(b"/h/gl")], raw, raw), found("/h/gl"));
    }

    let fold = |values: &[Option<&[u8]>]| {
        settings(&listing("core.ignorecase", values), None, None).map(|settings| {
            assert_eq!(settings.global, None);
            settings.fold
        })
    };
    assert_eq!(fold(&[]), Ok(false));
    for yes in [
        Some(&b"true"[..]),
        Some(b"yes"),
        Some(b"on"),
        Some(b"1"),
        Some(b"TRUE"),
        None,
    ] {
        assert_eq!(fold(&[yes]), Ok(true), "{yes:?}");
        assert_eq!(fold(&[yes, Some(b"false")]), Ok(false), "{yes:?}");
    }
    for no in [&b"false"[..], b"no", b"off", b"0", b""] {
        assert_eq!(fold(&[Some(no)]), Ok(false), "{no:?}");
        assert_eq!(fold(&[Some(no), Some(b"true")]), Ok(true), "{no:?}");
    }
    // `git` folds for 2 and -1 and dies on a word it does not know.
    for odd in [&b"2"[..], b"-1", b"maybe"] {
        assert_eq!(fold(&[Some(odd)]), Err(NOT_BOOLEAN), "{odd:?}");
        assert_eq!(
            fold(&[Some(odd), Some(b"true")]),
            Err(NOT_BOOLEAN),
            "{odd:?}"
        );
    }

    let both = b"local\0file:.git/config\0core.ignorecase\ntrue\0\
                 local\0file:.git/config\0core.excludesfile\n~/gl\0";
    assert_eq!(
        settings(both, os("/h"), os("/xdg")),
        Ok(IgnoreSettings {
            fold: true,
            global: Some("/h/gl".to_owned()),
        })
    );
}
