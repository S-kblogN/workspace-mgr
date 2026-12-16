//! Generated work trees against `git hash-object --filters` and `git
//! check-attr filter`, and generated indexes against `git checkout-index`:
//! files with every kind of line end, `$Id$`, text and binary content,
//! under attributes that ask for line ends, idents and the filter drivers
//! of the configuration. The drivers are local: commands run once per file
//! that convert, fail, stop reading early, write nothing or cannot be
//! started, and a long-running process that speaks Git's protocol,
//! converts, refuses a file, gives up, ends in the middle of a file,
//! offers too little or too much, or breaks the protocol.

use std::fs;
use std::os::unix::fs::PermissionsExt;

use super::generated::seeds;
use super::index_writes::{Bench, chance, pick, same_or_refused};
use super::trees::Random;
use super::*;
use crate::process::run_bytes;

const SEEDS_OWN: [u64; 2] = [6, 1031];
const CASES: usize = 40;

/// A long-running filter of Git's protocol, version 2. Its argument is
/// what it does: the capabilities it offers, separated by commas, or one
/// way of failing. A file that begins with `ERR` it refuses, with `ABORT`
/// it gives up on, with `DIE` it ends at; one that begins with `LATE` it
/// refuses after it has sent the content.
const PROCESS_FILTER: &str = r#"use strict;
use warnings;
binmode STDIN;
binmode STDOUT;
my $mode = $ARGV[0];
sub read_exact {
    my ($n) = @_;
    my $buf = '';
    while (length($buf) < $n) {
        my $r = sysread(STDIN, $buf, $n - length($buf), length($buf));
        exit 0 unless $r;
    }
    return $buf;
}
sub read_packet {
    my $n = hex(read_exact(4));
    return undef if $n == 0;
    return read_exact($n - 4);
}
sub put { syswrite(STDOUT, sprintf("%04x", length($_[0]) + 4) . $_[0]); }
sub flush { syswrite(STDOUT, "0000"); }
read_packet() eq "git-filter-client\n" or die "no client";
while (defined(read_packet())) {}
put("git-filter-server\n");
put($mode eq 'badversion' ? "version=3\n" : "version=2\n");
flush();
while (defined(read_packet())) {}
my @offered = $mode eq 'badcap' ? ('clean', 'frobnicate')
    : grep { $_ ne 'badversion' && $_ ne 'garbage' } split(/,/, $mode);
@offered = ('clean', 'smudge') if $mode eq 'garbage';
put("capability=$_\n") for @offered;
flush();
while (1) {
    my %meta;
    while (defined(my $line = read_packet())) {
        chomp $line;
        my ($key, $value) = split(/=/, $line, 2);
        $meta{$key} = $value;
    }
    my $content = '';
    while (defined(my $data = read_packet())) { $content .= $data; }
    if ($mode eq 'garbage') { syswrite(STDOUT, "zzzz"); exit 0; }
    if ($content =~ /^ERR/) { put("status=error\n"); flush(); next; }
    if ($content =~ /^ABORT/) { put("status=abort\n"); flush(); next; }
    exit 1 if $content =~ /^DIE/;
    put("status=success\n");
    flush();
    my $out = $content;
    if ($meta{command} eq 'clean') {
        $out =~ tr/a-z/A-Z/;
        $out .= "[$meta{pathname}]";
    }
    if ($meta{command} eq 'smudge') {
        $out =~ tr/A-Z/a-z/;
        $out .= "<$meta{pathname} " . ($meta{blob} // 'no blob') . ">";
    }
    for (my $at = 0; $at < length($out); $at += 1000) { put(substr($out, $at, 1000)); }
    flush();
    put("status=error\n") if $content =~ /^LATE/;
    flush();
}
"#;

/// A filter that runs once per file, found by its path from the root.
const SCRIPT_FILTER: &str = "#!/bin/sh\nexec sed s/a/b/g\n";

/// The files of the work tree; their extensions choose the attributes.
const NAMES: [&str; 22] = [
    "a.txt",
    "b.bin",
    "c.c",
    "d.id",
    "e.up",
    "f.x",
    "g.p",
    "h.n",
    "i.h",
    "j.e",
    "k.m",
    "l.s",
    "m.u",
    "n.w",
    "o.t",
    "plain",
    "sub/a.txt",
    "sub/b.up",
    "sub/deep/c.p",
    "x y.n",
    "it's.n",
    "!bang.n",
];

/// The pieces of the content of a file.
const PIECES: [&[u8]; 16] = [
    b"line\n",
    b"crlf\r\n",
    b"lone\r",
    b"\0",
    b"$Id$",
    b"$Id: 1234 $",
    b"$Id: a b c $\n",
    b"$Id: open\nline\n",
    b"text without end",
    b"\x1a",
    b"\x7f\x01\x02",
    b"\t\x08\x1b\x0c",
    "caf\u{e9} na\u{ef}ve\n".as_bytes(),
    b"\r\n\r\n",
    b"\n\n",
    b"word ",
];

/// The beginnings that steer the long-running filter.
const STARTS: [&[u8]; 6] = [b"", b"", b"ERR ", b"ABORT ", b"DIE ", b"LATE "];

/// The lines of the attribute files.
const LINES: [&str; 40] = [
    "* text",
    "* -text",
    "* text=auto",
    "* !text",
    "*.txt text",
    "*.txt eol=crlf",
    "*.txt eol=lf",
    "* eol=crlf",
    "* eol=lf",
    "*.bin -text",
    "*.c crlf",
    "*.c -crlf",
    "*.c crlf=input",
    "* ident",
    "*.id ident",
    "*.up filter=up",
    "*.x filter=fail",
    "* filter=proc",
    "*.p filter=proc",
    "*.n filter=name",
    "*.h filter=head",
    "*.e filter=empty",
    "*.m filter=missing",
    "*.s filter=script",
    "*.u filter=bare",
    "*.u filter=undefined",
    "* -filter",
    "*.w working-tree-encoding=UTF-8",
    "*.w working-tree-encoding=utf8",
    "*.w working-tree-encoding=UTF-16",
    "*.w working-tree-encoding",
    "*.t text=auto eol=crlf",
    "*.t text=auto eol=lf",
    "*.t text eol=crlf",
    "sub/* text",
    "sub/** filter=up",
    "[ab]* -text",
    "*.n text eol=crlf",
    "*.p text=auto",
    "*.e ident",
];

/// The drivers of the configuration: a name, a variable and its value.
const DRIVERS: [(&str, &str, &str); 12] = [
    ("up", "clean", "tr a-z A-Z"),
    ("fail", "clean", "false"),
    ("name", "clean", "sed s,^,%f%%:,"),
    ("head", "clean", "head -c 3"),
    ("empty", "clean", "cat >/dev/null"),
    ("missing", "clean", "./no-such-filter"),
    ("script", "clean", ".git/filters/script.sh"),
    ("up", "smudge", "tr A-Z a-z"),
    ("proc", "process", "perl .git/filters/process.pl"),
    ("proc", "clean", "cat"),
    ("bare", "required", "true"),
    ("name", "process", ""),
];

/// The drivers of the configuration for writing files out.
const SMUDGE_DRIVERS: [(&str, &str, &str); 11] = [
    ("up", "smudge", "tr a-z A-Z"),
    ("fail", "smudge", "false"),
    ("name", "smudge", "sed s,^,%f%%:,"),
    ("head", "smudge", "head -c 3"),
    ("empty", "smudge", "cat >/dev/null"),
    ("missing", "smudge", "./no-such-filter"),
    ("script", "smudge", ".git/filters/script.sh"),
    ("up", "clean", "tr A-Z a-z"),
    ("proc", "process", "perl .git/filters/process.pl"),
    ("bare", "required", "true"),
    ("name", "process", ""),
];

/// The targets of symbolic links.
const TARGETS: [&str; 5] = ["a.txt", "sub", "../outside", "no/such/file", "sub/deep/c.p"];

/// What the long-running filter is asked to do.
const MODES: [&str; 9] = [
    "clean,smudge",
    "clean,smudge",
    "clean,smudge",
    "clean",
    "smudge",
    "clean,smudge,delay",
    "badversion",
    "badcap",
    "garbage",
];

/// Empties the work tree of everything but `.git`.
fn cleared(root: &Path) {
    for entry in fs::read_dir(root).unwrap() {
        let entry = entry.unwrap();
        if entry.file_name() == ".git" {
            continue;
        }
        let path = entry.path();
        match entry.file_type().unwrap().is_dir() {
            true => fs::remove_dir_all(path).unwrap(),
            false => fs::remove_file(path).unwrap(),
        }
    }
}

/// Random lines of an attribute file.
fn attribute_lines(random: &mut Random) -> String {
    let mut text = String::new();
    for _ in 0..random.below(7) {
        text += pick(random, &LINES);
        text.push('\n');
    }
    text
}

/// The settings of a case: line ends, drivers and whether they are
/// required.
fn settings(random: &mut Random) -> Vec<(String, String)> {
    let mut extra = Vec::new();
    for (key, values) in [
        ("core.autocrlf", ["true", "false", "input", "true"]),
        ("core.eol", ["lf", "crlf", "native", "crlf"]),
        ("core.safecrlf", ["true", "false", "warn", "true"]),
    ] {
        if chance(random, 50) {
            extra.push((key.to_owned(), pick(random, &values).to_owned()));
        }
    }
    for (name, variable, value) in DRIVERS {
        if !chance(random, 70) {
            continue;
        }
        let value = match variable {
            "process" if !value.is_empty() => format!("{value} {}", pick(random, &MODES)),
            _ => value.to_owned(),
        };
        extra.push((format!("filter.{name}.{variable}"), value));
    }
    for name in [
        "up", "fail", "name", "head", "empty", "missing", "script", "proc",
    ] {
        if chance(random, 25) {
            extra.push((format!("filter.{name}.required"), "true".to_owned()));
        }
    }
    extra
}

/// Random content of a file.
fn content(random: &mut Random) -> Vec<u8> {
    let mut content = pick(random, &STARTS).to_vec();
    for _ in 0..random.below(8) {
        content.extend_from_slice(pick(random, &PIECES));
    }
    // Now and then a file of more than one packet.
    if chance(random, 5) {
        let line = pick(random, &PIECES);
        while content.len() < 70_000 {
            content.extend_from_slice(line);
        }
    }
    content
}

/// Random work trees hashed by the program and by `git hash-object
/// --filters`, and the attribute `filter` read by both.
#[test]
fn random_work_trees_are_filtered_as_git_filters_them() {
    if !alone!() {
        return;
    }
    let (seeds, own) = seeds(&SEEDS_OWN);
    for seed in seeds {
        eprintln!("seed {seed}");
        let mut random = Random(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
        let directory = tempfile::tempdir().unwrap();
        let format = if seed % 2 == 0 { "sha1" } else { "sha256" };
        let repo = init(&directory.path().canonicalize().unwrap(), format);
        let root = repo.root.clone();
        let filters = root.join(".git/filters");
        fs::create_dir_all(&filters).unwrap();
        fs::write(filters.join("process.pl"), PROCESS_FILTER).unwrap();
        let script = filters.join("script.sh");
        fs::write(&script, SCRIPT_FILTER).unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        let bench = Bench::new(&repo);
        let (mut refused, mut hashed, mut converted, mut failed) = (0, 0, 0, 0);
        for number in 0..CASES {
            let extra = settings(&mut random);
            bench.settings(&extra);
            cleared(&root);
            let top = attribute_lines(&mut random);
            fs::write(root.join(".gitattributes"), &top).unwrap();
            let below = attribute_lines(&mut random);
            fs::create_dir_all(root.join("sub/deep")).unwrap();
            if chance(&mut random, 50) {
                fs::write(root.join("sub/.gitattributes"), &below).unwrap();
            }
            let mut paths = Vec::new();
            let mut contents = Vec::new();
            for name in NAMES {
                if chance(&mut random, 60) {
                    let content = content(&mut random);
                    let shown = content[..content.len().min(80)].escape_ascii().to_string();
                    contents.push(format!("{name}: {shown}"));
                    fs::write(root.join(name), content).unwrap();
                    paths.push(name.to_owned());
                }
            }
            if paths.is_empty() {
                continue;
            }
            // In another order, one perhaps twice.
            for at in (1..paths.len()).rev() {
                paths.swap(at, random.below(at + 1));
            }
            if chance(&mut random, 20) {
                let again = paths[random.below(paths.len())].clone();
                paths.push(again);
            }
            eprintln!(
                "case {number}: settings {extra:?} attributes {top:?} below {below:?} paths \
                 {paths:?} contents {contents:?}"
            );
            let query = |side: &dyn Queries| side.worktree_hashes(&paths);
            if same_or_refused(&bench.repo, query) {
                refused += 1;
            } else {
                match agree(&bench.repo, Expect::Own, query) {
                    Ok(found) => {
                        hashed += found.len();
                        let mut args = vec!["hash-object", "--no-filters", "--"];
                        args.extend(paths.iter().map(String::as_str));
                        let plain = run_bytes("git", args, &root, &BTreeMap::new(), None, true)
                            .unwrap()
                            .stdout;
                        let plain = String::from_utf8(plain).unwrap();
                        converted += found
                            .iter()
                            .zip(plain.lines())
                            .filter(|(filtered, plain)| filtered != plain)
                            .count();
                    }
                    Err(_) => failed += 1,
                }
            }
            for path in [
                pick(&mut random, &NAMES),
                pick(
                    &mut random,
                    &[
                        "./a.txt",
                        "sub/../e.up",
                        "sub//b.up",
                        "../out.p",
                        "nothing.x",
                    ],
                ),
            ] {
                let query = |side: &dyn Queries| side.filter_attribute(path);
                same_or_refused(&bench.repo, query);
            }
        }
        eprintln!("refused {refused}, hashed {hashed}, converted {converted}, failed {failed}");
        if own {
            assert!(refused < CASES / 4, "{refused}");
            assert!(hashed > CASES * 3, "{hashed}");
            assert!(converted > CASES, "{converted}");
            assert!(failed > 0, "{failed}");
        }
    }
}

/// The settings of a case of writing files out: line ends, drivers and
/// whether they are required, links, and what the stat data compare.
fn smudge_settings(random: &mut Random) -> Vec<(String, String)> {
    let mut extra = Vec::new();
    for (key, values) in [
        ("core.autocrlf", ["true", "false", "input", "true"]),
        ("core.eol", ["lf", "crlf", "native", "crlf"]),
        (
            "core.checkStat",
            ["minimal", "minimal", "default", "minimal"],
        ),
        ("core.trustctime", ["false", "true", "false", "false"]),
    ] {
        if chance(random, 50) {
            extra.push((key.to_owned(), pick(random, &values).to_owned()));
        }
    }
    for (key, value) in [("core.symlinks", "false"), ("core.fileMode", "false")] {
        if chance(random, 10) {
            extra.push((key.to_owned(), value.to_owned()));
        }
    }
    for (name, variable, value) in SMUDGE_DRIVERS {
        if !chance(random, 70) {
            continue;
        }
        let value = match variable {
            "process" if !value.is_empty() => format!("{value} {}", pick(random, &MODES)),
            _ => value.to_owned(),
        };
        extra.push((format!("filter.{name}.{variable}"), value));
    }
    for name in [
        "up", "fail", "name", "head", "empty", "missing", "script", "proc",
    ] {
        if chance(random, 15) {
            extra.push((format!("filter.{name}.required"), "true".to_owned()));
        }
    }
    extra
}

/// Changes the work tree at `name` one way or another.
fn disturbed(random: &mut Random, root: &Path, name: &str) -> String {
    let place = root.join(name);
    let _ = fs::create_dir_all(place.parent().unwrap());
    match random.below(7) {
        0 => {
            let _ = fs::remove_file(&place).or_else(|_| fs::remove_dir_all(&place));
            format!("removed {name}")
        }
        1 => {
            let _ = fs::remove_file(&place);
            let _ = fs::create_dir_all(place.join("inner"));
            let _ = fs::write(place.join("inner/file"), b"in the way\n");
            format!("directory at {name}")
        }
        2 => {
            let mode = if chance(random, 50) { 0o755 } else { 0o644 };
            // A directory without its search bit is no setup to compare.
            if fs::symlink_metadata(&place).is_ok_and(|found| found.is_file()) {
                let _ = fs::set_permissions(&place, fs::Permissions::from_mode(mode));
            }
            format!("mode {mode:o} of {name}")
        }
        3 => {
            let _ = fs::remove_dir_all(root.join("sub"));
            let _ = fs::remove_file(root.join("sub"));
            if chance(random, 50) {
                let _ = fs::create_dir_all(root.join("elsewhere/deep"));
                let _ = std::os::unix::fs::symlink("elsewhere", root.join("sub"));
                "sub a link".to_owned()
            } else {
                let _ = fs::write(root.join("sub"), b"a file\n");
                "sub a file".to_owned()
            }
        }
        _ => {
            let content = content(random);
            let _ = fs::remove_file(&place);
            let _ = fs::write(&place, &content);
            format!(
                "{name} now {}",
                content[..content.len().min(40)].escape_ascii()
            )
        }
    }
}

/// Random indexes written out by the program and by `git checkout-index
/// --force --stdin -z`, over work trees with what was written before,
/// changed, removed or in the way.
#[test]
fn random_indexes_are_checked_out_as_git_checks_them_out() {
    if !alone!() {
        return;
    }
    let (seeds, own) = seeds(&SEEDS_OWN);
    for seed in seeds {
        eprintln!("seed {seed}");
        let mut random = Random(seed.wrapping_mul(0x2545_f491_4f6c_dd1d) | 1);
        let directory = tempfile::tempdir().unwrap();
        let format = if seed % 2 == 0 { "sha1" } else { "sha256" };
        let repo = init(
            &directory.path().canonicalize().unwrap().join("repo"),
            format,
        );
        let root = repo.root.clone();
        let filters = root.join(".git/filters");
        fs::create_dir_all(&filters).unwrap();
        fs::write(filters.join("process.pl"), PROCESS_FILTER).unwrap();
        let script = filters.join("script.sh");
        fs::write(&script, SCRIPT_FILTER).unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        let mut bench = Bench::new(&repo);
        let (mut refused, mut failed, mut written, mut kept) = (0, 0, 0, 0);
        for number in 0..CASES {
            let extra = smudge_settings(&mut random);
            bench.settings(&extra);
            cleared(&root);
            let top = attribute_lines(&mut random);
            let below = attribute_lines(&mut random);
            let mut files: Vec<(&str, Vec<u8>, Vec<u8>)> = Vec::new();
            files.push((
                "100644",
                b".gitattributes".to_vec(),
                top.clone().into_bytes(),
            ));
            if chance(&mut random, 50) {
                files.push((
                    "100644",
                    b"sub/.gitattributes".to_vec(),
                    below.clone().into_bytes(),
                ));
            }
            for name in NAMES {
                if !chance(&mut random, 60) {
                    continue;
                }
                let (mode, content) = match random.below(10) {
                    0 => ("120000", pick(&mut random, &TARGETS).as_bytes().to_vec()),
                    1 | 2 => ("100755", content(&mut random)),
                    _ => ("100644", content(&mut random)),
                };
                files.push((mode, name.as_bytes().to_vec(), content));
            }
            files.sort_by(|left, right| left.1.cmp(&right.1));
            bench.staged(".git/index", &files);
            // The attribute files of the work tree: the index's, others,
            // or none.
            for (name, lines) in [(".gitattributes", &top), ("sub/.gitattributes", &below)] {
                let _ = fs::create_dir_all(root.join("sub"));
                match random.below(3) {
                    0 => {}
                    1 => fs::write(root.join(name), lines).unwrap(),
                    _ => fs::write(root.join(name), attribute_lines(&mut random)).unwrap(),
                }
            }
            let names: Vec<String> = files
                .iter()
                .map(|(_, name, _)| String::from_utf8(name.clone()).unwrap())
                .collect();
            // What `git` wrote before, with the index knowing it.
            if chance(&mut random, 60) {
                let mut args = vec!["checkout-index", "-f", "-u", "--"];
                args.extend(
                    names
                        .iter()
                        .filter(|_| chance(&mut random, 70))
                        .map(String::as_str),
                );
                let _ = run_bytes("git", args, &root, &BTreeMap::new(), None, false);
            }
            let mut changes = Vec::new();
            for _ in 0..random.below(5) {
                let name = match chance(&mut random, 80) && !names.is_empty() {
                    true => names[random.below(names.len())].clone(),
                    false => pick(&mut random, &NAMES).to_owned(),
                };
                changes.push(disturbed(&mut random, &root, &name));
            }
            if chance(&mut random, 15) && !names.is_empty() {
                let name = names[random.below(names.len())].clone();
                let args = ["update-index", "--skip-worktree", "--", &name];
                let _ = run_bytes("git", args, &root, &BTreeMap::new(), None, false);
                changes.push(format!("skip {name}"));
            }
            // Files written in the second of the index, or long before.
            if chance(&mut random, 50) {
                let later = std::time::SystemTime::now() + std::time::Duration::from_secs(5);
                let index = fs::File::options()
                    .write(true)
                    .open(root.join(".git/index"));
                index.unwrap().set_modified(later).unwrap();
                changes.push("index later".to_owned());
            }
            let mut paths: Vec<Vec<u8>> = names
                .iter()
                .filter(|_| chance(&mut random, 70))
                .map(|name| name.as_bytes().to_vec())
                .collect();
            for at in (1..paths.len()).rev() {
                paths.swap(at, random.below(at + 1));
            }
            if chance(&mut random, 20) {
                paths.push(pick(&mut random, &NAMES).as_bytes().to_vec());
            }
            if chance(&mut random, 10) && !paths.is_empty() {
                let again = paths[random.below(paths.len())].clone();
                paths.push(again);
            }
            let prefix = chance(&mut random, 15).then(|| Path::new("out"));
            let ignore_skip_worktree = chance(&mut random, 50);
            let shown: Vec<String> = files
                .iter()
                .map(|(mode, name, content)| {
                    let content = &content[..content.len().min(60)];
                    format!("{mode} {} {}", name.escape_ascii(), content.escape_ascii())
                })
                .collect();
            eprintln!(
                "case {number}: settings {extra:?} top {top:?} below {below:?} index {shown:?} \
                 changes {changes:?} paths {:?} prefix {prefix:?} ignore {ignore_skip_worktree}",
                paths
                    .iter()
                    .map(|path| path.escape_ascii().to_string())
                    .collect::<Vec<_>>()
            );
            let query = |side: &dyn Queries| {
                side.checkout_index(None, &paths, prefix, ignore_skip_worktree)
            };
            if same_or_refused(&bench.repo, query) {
                refused += 1;
                continue;
            }
            let (lines, fails) = agree(&bench.repo, Expect::Own, query).unwrap();
            failed += usize::from(fails);
            written += lines
                .iter()
                .filter(|line| line.contains(" written "))
                .count();
            kept += lines.iter().filter(|line| line.contains(" kept ")).count();
        }
        eprintln!("refused {refused}, failed {failed}, written {written}, kept {kept}");
        if own {
            assert!(refused < CASES / 4, "{refused}");
            assert!(failed > 0 && failed < CASES, "{failed}");
            assert!(written > CASES * 2, "{written}");
            assert!(kept > CASES, "{kept}");
        }
    }
}
