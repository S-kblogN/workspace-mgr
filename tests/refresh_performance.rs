mod common;

use common::*;

fn managed_fixture() -> GitFixture {
    let fixture = GitFixture::new();
    workspace(&fixture.seed, ["manage"]);
    fixture.commit_seed("Add workspace policy");
    fixture
}

/// Refreshes the checkout and gives what the command printed and the `git`
/// processes it started itself. No `GIT_` variable and no configuration of
/// whoever runs the tests reaches the command.
fn refresh_traced(checkout: &std::path::Path) -> (serde_json::Value, Vec<Vec<String>>) {
    refresh_traced_as(checkout, "")
}

/// [`refresh_traced`] for a user whose `.gitconfig` holds `settings`.
fn refresh_traced_as(
    checkout: &std::path::Path,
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
        .env("GIT_TRACE2_EVENT", &trace)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    (json(&output), git_started(&trace))
}

#[test]
fn refresh_of_many_literal_paths_keeps_overlays_and_runs_git_for_the_remote_alone() {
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
    for path in &paths {
        std::fs::write(fixture.seed.join(path), "after\n").unwrap();
    }
    fixture.commit_seed("Change many literal paths");
    let checkout = &fixture.shared;
    std::fs::write(checkout.join(&paths[0]), "local overlay\n").unwrap();
    let (refreshed, commands) = refresh_traced(checkout);
    assert_eq!(refreshed["status"], "updated");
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
    // The files are hashed and written, the index is reset and compared
    // with its tree, and refs, objects and the configuration are read in
    // the process: `git` runs to fetch alone.
    assert_remote_only("refresh", &commands);
    assert!(
        commands.iter().any(|argv| git_subcommand(argv) == "fetch"),
        "{commands:?}"
    );
    println!(
        "refresh of {} paths: {} git processes",
        paths.len(),
        commands.len()
    );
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

/// An include in the user's configuration is followed in-process: no
/// `git config` is started for it.
#[test]
fn refresh_reads_a_configuration_with_includes_in_process() {
    let including = [
        "[include]\n\tpath = extra.cfg\n",
        "[includeIf \"gitdir:~/work/\"]\n\tpath = extra.cfg\n",
    ];
    for settings in including {
        let fixture = managed_fixture();
        std::fs::write(fixture.seed.join("file.txt"), "before\n").unwrap();
        fixture.commit_seed("Add a file");
        fixture.clone_shared();
        std::fs::write(fixture.seed.join("file.txt"), "after\n").unwrap();
        fixture.commit_seed("Change the file");

        let (refreshed, commands) = refresh_traced_as(&fixture.shared, settings);
        assert_eq!(refreshed["status"], "updated");
        assert_remote_only(settings, &commands);
    }
}
