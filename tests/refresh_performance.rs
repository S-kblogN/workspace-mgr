mod common;

use common::*;

fn managed_fixture() -> GitFixture {
    let fixture = GitFixture::new();
    workspace(&fixture.seed, ["manage"]);
    fixture.commit_seed("Add workspace policy");
    fixture
}

/// The arguments of every `git` process a command started, from the trace
/// Git writes for it.
fn started(trace: &std::path::Path) -> Vec<Vec<String>> {
    std::fs::read_to_string(trace)
        .unwrap()
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter(|event| event["event"] == "start")
        .map(|event| {
            event["argv"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|arg| arg.as_str().map(str::to_owned))
                .collect::<Vec<_>>()
        })
        .collect()
}

fn count(commands: &[Vec<String>], name: &str) -> usize {
    commands
        .iter()
        .filter(|argv| argv.iter().any(|arg| arg == name))
        .count()
}

/// Refreshes the checkout with the given backend choice and gives what the
/// command printed and the `git` processes it started. No `GIT_` variable
/// and no configuration of whoever runs the tests reaches the command: with
/// some of them every read or every write goes to `git`, and the two runs
/// could not differ.
fn refresh_traced(
    checkout: &std::path::Path,
    backend: &str,
) -> (serde_json::Value, Vec<Vec<String>>) {
    refresh_traced_as(checkout, backend, "")
}

/// [`refresh_traced`] for a user whose `.gitconfig` holds `settings`.
fn refresh_traced_as(
    checkout: &std::path::Path,
    backend: &str,
    settings: &str,
) -> (serde_json::Value, Vec<Vec<String>>) {
    let trace = checkout.with_extension("trace.jsonl");
    let home = checkout.with_extension("home");
    std::fs::create_dir_all(&home).unwrap();
    if !settings.is_empty() {
        std::fs::write(home.join(".gitconfig"), settings).unwrap();
        std::fs::write(home.join("extra.cfg"), "[extra]\n\tkey = value\n").unwrap();
    }
    let mut command = binary_command();
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().starts_with("GIT_") {
            command.env_remove(name);
        }
    }
    let output = command
        .arg("refresh")
        .current_dir(checkout)
        .env("XDG_CONFIG_HOME", home.join("none"))
        .env("HOME", home)
        .env("TZ", "UTC")
        .env("WORKSPACE_MGR_FORMAT", "json")
        .env("WORKSPACE_MGR_GIT_BACKEND", backend)
        .env("GIT_TRACE2_EVENT", &trace)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    (json(&output), started(&trace))
}

#[test]
fn refresh_batches_large_literal_path_sets_and_keeps_overlays() {
    let fixture = managed_fixture();
    let mut paths = (0..1_200)
        .map(|index| format!("{}-{index:04}.txt", "long-name-".repeat(10)))
        .collect::<Vec<_>>();
    paths.extend(
        [
            "line\nbreak",
            "tab\tfile",
            "literal[?]*",
            "quote\"file",
            "back\\slash",
        ]
        .map(str::to_owned),
    );
    for path in &paths {
        std::fs::write(fixture.seed.join(path), "before\n").unwrap();
    }
    fixture.commit_seed("Add many literal paths");
    fixture.clone_shared();
    // A second checkout of the same commit, refreshed with every read
    // answered by `git`.
    let forced = fixture.root.join("forced");
    let clone = [
        "clone",
        fixture.remote.to_str().unwrap(),
        forced.to_str().unwrap(),
    ];
    command(&fixture.root, "git", clone);
    configure_git(&forced);
    for path in &paths {
        std::fs::write(fixture.seed.join(path), "after\n").unwrap();
    }
    fixture.commit_seed("Change many literal paths");
    for checkout in [&fixture.shared, &forced] {
        std::fs::write(checkout.join(&paths[0]), "local overlay\n").unwrap();
    }
    let (mut refreshed, commands) = refresh_traced(&fixture.shared, "auto");
    let (mut by_git, commands_of_git) = refresh_traced(&forced, "git");
    assert_eq!(refreshed["status"], "updated");
    // Each output names its own checkout.
    for (output, checkout) in [(&mut refreshed, &fixture.shared), (&mut by_git, &forced)] {
        let named = output.as_object_mut().unwrap().remove("repo").unwrap();
        let named = std::path::PathBuf::from(named.as_str().unwrap());
        assert_eq!(named, checkout.canonicalize().unwrap());
    }
    assert_eq!(refreshed, by_git);
    for checkout in [&fixture.shared, &forced] {
        assert_eq!(
            std::fs::read_to_string(checkout.join(&paths[0])).unwrap(),
            "local overlay\n"
        );
        for path in &paths[1..] {
            assert_eq!(
                std::fs::read_to_string(checkout.join(path)).unwrap(),
                "after\n",
                "{path:?}"
            );
        }
        assert!(
            git(checkout, ["diff", "--cached", "--name-only"])
                .stdout
                .is_empty()
        );
    }
    for commands in [&commands, &commands_of_git] {
        assert!(
            (2..=3).contains(&count(commands, "hash-object")),
            "hashes must use bounded batches: {commands:?}"
        );
        assert_eq!(
            count(commands, "checkout-index"),
            1,
            "materialization must use NUL stdin"
        );
        assert!(
            count(commands, "ls-tree") < 20,
            "tree lookups must not spawn once per file"
        );
    }
    // The reads the library answers start no `git` process.
    let reads = |commands: &[Vec<String>]| {
        ["ls-tree", "cat-file", "rev-parse"].map(|name| count(commands, name))
    };
    let (library, subprocess) = (reads(&commands), reads(&commands_of_git));
    assert!(
        library
            .iter()
            .zip(subprocess)
            .all(|(library, git)| *library <= git)
            && library.iter().sum::<usize>() < subprocess.iter().sum(),
        "the library answered no read: {library:?} against {subprocess:?}\n{commands:?}"
    );
    // The configuration is listed once and no value is asked for after
    // that; `git` is asked for the one value the refresh reads.
    let asked = |commands: &[Vec<String>], form: &str| {
        let form = |argv: &&Vec<String>| argv.iter().any(|arg| arg == form);
        let config = |argv: &&Vec<String>| argv.iter().any(|arg| arg == "config");
        commands.iter().filter(config).filter(form).count()
    };
    assert_eq!(count(&commands, "config"), 1, "{commands:?}");
    assert_eq!(asked(&commands, "--list"), 1, "{commands:?}");
    assert_eq!(count(&commands_of_git, "config"), 1, "{commands_of_git:?}");
    assert_eq!(asked(&commands_of_git, "--bool"), 1, "{commands_of_git:?}");
    // The branch is moved once, by `git` only when it is asked to.
    let moves = [&commands, &commands_of_git].map(|commands| count(commands, "update-ref"));
    assert_eq!(moves, [0, 1]);
    // The paths that changed are named by one `git diff` only when `git`
    // is asked to; the two others compare the index.
    let diffs = [&commands, &commands_of_git].map(|commands| count(commands, "diff"));
    assert_eq!(diffs, [2, 3]);
    let named = |commands: &[Vec<String>]| {
        let names = |argv: &&Vec<String>| {
            count(std::slice::from_ref(*argv), "diff") == 1
                && count(std::slice::from_ref(*argv), "--cached") == 0
        };
        commands.iter().filter(names).count()
    };
    assert_eq!([named(&commands), named(&commands_of_git)], [0, 1]);
    // A refresh asks for no ignore rule, whoever answers.
    let rules = [&commands, &commands_of_git].map(|commands| count(commands, "check-ignore"));
    assert_eq!(rules, [0, 0]);
    println!(
        "refresh of {} paths: {} git processes by default, {} with git",
        paths.len(),
        commands.len(),
        commands_of_git.len()
    );
    assert!(commands.len() < commands_of_git.len());
}

#[cfg(unix)]
#[test]
fn refresh_preserves_filtered_bytes_executable_and_symlink_overlays() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let fixture = managed_fixture();
    git(
        &fixture.seed,
        ["config", "filter.upper.clean", "tr A-Z a-z"],
    );
    git(
        &fixture.seed,
        ["config", "filter.upper.smudge", "tr a-z A-Z"],
    );
    std::fs::write(fixture.seed.join(".gitattributes"), "*.flt filter=upper\n").unwrap();
    for path in [
        "clean.flt",
        "overlay.flt",
        "mode.txt",
        "link.txt",
        "plain.txt",
        "executable.sh",
    ] {
        std::fs::write(fixture.seed.join(path), "BEFORE\n").unwrap();
    }
    std::fs::set_permissions(
        fixture.seed.join("executable.sh"),
        std::fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    std::fs::create_dir(fixture.seed.join("directory")).unwrap();
    std::fs::write(fixture.seed.join("directory/file.txt"), "BEFORE\n").unwrap();
    fixture.commit_seed("Add filter and overlay fixtures");
    fixture.clone_shared();
    git(
        &fixture.shared,
        ["config", "filter.upper.clean", "tr A-Z a-z"],
    );
    git(
        &fixture.shared,
        ["config", "filter.upper.smudge", "tr a-z A-Z"],
    );
    git(&fixture.shared, ["checkout-index", "--force", "--all"]);
    std::fs::write(fixture.shared.join("overlay.flt"), "LOCAL OVERLAY\n").unwrap();
    std::fs::set_permissions(
        fixture.shared.join("mode.txt"),
        std::fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    std::fs::remove_file(fixture.shared.join("link.txt")).unwrap();
    symlink("plain.txt", fixture.shared.join("link.txt")).unwrap();
    let outside = fixture.root.join("outside");
    std::fs::create_dir(&outside).unwrap();
    std::fs::write(outside.join("file.txt"), "BEFORE\n").unwrap();
    std::fs::remove_dir_all(fixture.shared.join("directory")).unwrap();
    symlink(&outside, fixture.shared.join("directory")).unwrap();
    for path in [
        "clean.flt",
        "overlay.flt",
        "mode.txt",
        "link.txt",
        "plain.txt",
        "executable.sh",
        "directory/file.txt",
    ] {
        std::fs::write(fixture.seed.join(path), "AFTER\n").unwrap();
    }
    std::fs::set_permissions(
        fixture.seed.join("executable.sh"),
        std::fs::Permissions::from_mode(0o644),
    )
    .unwrap();
    fixture.commit_seed("Update filtered and overlaid files");
    let refreshed = workspace(&fixture.shared, ["refresh"]);
    assert_eq!(json(&refreshed)["status"], "updated");
    assert_eq!(
        std::fs::read_to_string(fixture.shared.join("clean.flt")).unwrap(),
        "AFTER\n"
    );
    assert_eq!(
        std::fs::read_to_string(fixture.shared.join("overlay.flt")).unwrap(),
        "LOCAL OVERLAY\n"
    );
    assert_eq!(
        std::fs::read_to_string(fixture.shared.join("mode.txt")).unwrap(),
        "BEFORE\n"
    );
    assert_ne!(
        std::fs::metadata(fixture.shared.join("mode.txt"))
            .unwrap()
            .permissions()
            .mode()
            & 0o100,
        0
    );
    assert_eq!(
        std::fs::read_link(fixture.shared.join("link.txt")).unwrap(),
        std::path::Path::new("plain.txt")
    );
    assert_eq!(
        std::fs::read_to_string(outside.join("file.txt")).unwrap(),
        "BEFORE\n"
    );
    assert_eq!(
        std::fs::metadata(fixture.shared.join("executable.sh"))
            .unwrap()
            .permissions()
            .mode()
            & 0o100,
        0
    );
    assert_eq!(
        std::fs::read_to_string(fixture.shared.join("executable.sh")).unwrap(),
        "AFTER\n"
    );
    assert!(
        git(&fixture.shared, ["diff", "--cached", "--name-only"])
            .stdout
            .is_empty()
    );
}

#[cfg(unix)]
#[test]
fn refresh_obeys_the_repositories_disabled_filemode_check() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = managed_fixture();
    std::fs::write(fixture.seed.join("file.txt"), "before\n").unwrap();
    fixture.commit_seed("Add ordinary file");
    fixture.clone_shared();
    git(&fixture.shared, ["config", "core.filemode", "false"]);
    std::fs::set_permissions(
        fixture.shared.join("file.txt"),
        std::fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    std::fs::write(fixture.seed.join("file.txt"), "after\n").unwrap();
    fixture.commit_seed("Update ordinary file");
    workspace(&fixture.shared, ["refresh"]);
    assert_eq!(
        std::fs::read_to_string(fixture.shared.join("file.txt")).unwrap(),
        "after\n"
    );
}

/// With an include in the user's configuration the library takes no
/// listing, and `git` answers what would be read from it. The listing is
/// still asked for once and not before every such answer.
#[test]
fn refresh_asks_once_for_a_configuration_listing_it_cannot_use() {
    let including = [
        "[include]\n\tpath = extra.cfg\n",
        "[includeIf \"gitdir:~/work/\"]\n\tpath = extra.cfg\n",
    ];
    for settings in including {
        let fixture = managed_fixture();
        std::fs::write(fixture.seed.join("file.txt"), "before\n").unwrap();
        fixture.commit_seed("Add a file");
        fixture.clone_shared();
        let forced = fixture.root.join("forced");
        let clone = [
            "clone",
            fixture.remote.to_str().unwrap(),
            forced.to_str().unwrap(),
        ];
        command(&fixture.root, "git", clone);
        configure_git(&forced);
        std::fs::write(fixture.seed.join("file.txt"), "after\n").unwrap();
        fixture.commit_seed("Change the file");

        let (refreshed, commands) = refresh_traced_as(&fixture.shared, "auto", settings);
        let (_, commands_of_git) = refresh_traced_as(&forced, "git", settings);
        assert_eq!(refreshed["status"], "updated");
        let listings = |commands: &[Vec<String>]| {
            let listing = |argv: &&Vec<String>| argv.iter().any(|arg| arg == "--list");
            commands.iter().filter(listing).count()
        };
        assert_eq!(listings(&commands), 1, "{settings}: {commands:?}");
        assert_eq!(listings(&commands_of_git), 0, "{settings}");
        // Reads that need no configuration are still made in the process.
        assert!(
            commands.len() <= commands_of_git.len() + 1,
            "{settings}: {} against {}: {commands:?}",
            commands.len(),
            commands_of_git.len()
        );
        // More than one answer came from `git` for want of the listing.
        let answered = ["config", "remote"].map(|name| count(&commands, name));
        assert!(answered[0] >= 2 && answered[1] >= 1, "{commands:?}");
    }
}
