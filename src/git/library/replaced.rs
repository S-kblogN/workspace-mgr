//! Replace refs as `git` follows them. The library looks up one replacement
//! for an object it reads, where `git` follows a replacement that is replaced
//! again, up to a limit (`do_lookup_replace_object`). Where a repository has
//! such a chain, its object database is opened anew, as the library opened
//! it, with each object replaced by the end of its chain; an object whose
//! chain goes on past the limit, as one that comes back to itself does, is
//! replaced by an object no repository stores, so that a read of it fails as
//! it does in `git`.

use std::collections::{HashMap, HashSet};

use super::{Lib, failed};
use crate::error::Result;

/// How many lookups `git` makes for the replacements of one object
/// (`MAXREPLACEDEPTH`): the last has to find none, so four replacements in a
/// row are the most it follows.
const DEPTH: usize = 5;

/// The object `git` reads for `id` through `replacements`; `None` where it
/// gives up.
pub(super) fn end_of(
    id: gix::ObjectId,
    replacements: &HashMap<gix::ObjectId, gix::ObjectId>,
) -> Option<gix::ObjectId> {
    let mut current = id;
    for _ in 0..DEPTH {
        match replacements.get(&current) {
            Some(next) => current = *next,
            None => return Some(current),
        }
    }
    None
}

/// The refusal of `git` to read `id` through replace refs that go on past
/// its limit.
pub(super) fn too_deep<T>(id: &gix::oid) -> Result<T> {
    failed(format!("replace depth too high for object {id}"))
}

/// Makes the reads of `repo` through replace refs end where `git` ends
/// them, and gives the objects `git` does not read through them.
pub(super) fn follow(repo: &mut gix::Repository) -> Result<HashSet<gix::ObjectId>> {
    let store = repo.objects.store_ref();
    let replacements: HashMap<gix::ObjectId, gix::ObjectId> = store.replacements().collect();
    if !replacements
        .values()
        .any(|next| replacements.contains_key(next))
    {
        // `git` makes one lookup for each of them too.
        return Ok(HashSet::new());
    }
    let (path, hash) = (store.path().to_owned(), store.object_hash());
    let use_multi_pack_index = store.use_multi_pack_index();
    let never_stored = gix::ObjectId::null(hash);
    let mut refused = HashSet::new();
    let ends: Vec<(gix::ObjectId, gix::ObjectId)> = replacements
        .keys()
        .map(|id| match end_of(*id, &replacements) {
            Some(end) => (*id, end),
            None => {
                refused.insert(*id);
                (*id, never_stored)
            }
        })
        .collect();
    let options = gix::odb::store::init::Options {
        // Where `opening` leaves it.
        slots: Default::default(),
        use_multi_pack_index,
        alloc_limit_bytes: alloc_limit(repo),
        current_dir: Some(repo.current_dir().to_owned()),
        loose_compression: repo.objects.loose_compression,
        shared_repository_permissions: repo.objects.shared_repository_permissions,
    };
    let mut handle = gix::odb::at_opts(path, hash, ends, options)
        .lib()?
        .into_inner();
    handle.refresh = repo.objects.refresh;
    handle.max_recursion_depth = repo.objects.max_recursion_depth;
    handle.ignore_replacements = repo.objects.ignore_replacements;
    // As `gix::Repository::make_paths_absolute` opens a store anew: the
    // caches of the handle start empty.
    let mut objects = repo.objects.clone();
    **objects = handle;
    repo.objects = objects;
    Ok(refused)
}

/// The limit gix set, and keeps to itself, on the allocations of the store
/// it opened for `repo`: `gitoxide.objects.allocLimit`, which
/// `GIT_ALLOC_LIMIT` sets; else, where gix trusts the repository less (one
/// the user does not own), `gitoxide.objects.allocLimitIfReducedTrust` or
/// its default, 0 for none.
fn alloc_limit(repo: &gix::Repository) -> Option<usize> {
    use gix::config::tree::gitoxide::Objects;
    let snapshot = repo.config_snapshot();
    let config = snapshot.plumbing();
    // A value that is no such number counts as none, as gix reads it.
    let limit = |key: &str| {
        let value = config
            .integer_filter(key, gix::config::section::is_trusted)
            .ok()??;
        usize::try_from(value).ok()
    };
    if let Some(limit) = limit("gitoxide.objects.allocLimit") {
        return Some(limit);
    }
    if repo.git_dir_trust() != gix::sec::Trust::Reduced {
        return None;
    }
    let limit = limit("gitoxide.objects.allocLimitIfReducedTrust")
        .unwrap_or(Objects::ALLOC_LIMIT_IF_REDUCED_TRUST_DEFAULT);
    (limit != 0).then_some(limit)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::GitRepo;
    use crate::git::library::{Purpose, Repo};

    fn id(n: u8) -> gix::ObjectId {
        gix::ObjectId::from_bytes_or_panic(&[n; 20])
    }

    /// Four replacements in a row end at the object the last names; a
    /// fifth, a chain that comes back to itself and an object that
    /// replaces itself are past what `git` follows.
    #[test]
    fn a_chain_ends_where_git_ends_it() {
        let chain = |links: &[(u8, u8)]| {
            links
                .iter()
                .map(|(from, to)| (id(*from), id(*to)))
                .collect::<HashMap<_, _>>()
        };
        let four = chain(&[(1, 2), (2, 3), (3, 4), (4, 5)]);
        assert_eq!(end_of(id(1), &four), Some(id(5)));
        assert_eq!(end_of(id(4), &four), Some(id(5)));
        assert_eq!(end_of(id(5), &four), Some(id(5)));
        assert_eq!(end_of(id(9), &four), Some(id(9)));
        let five = chain(&[(1, 2), (2, 3), (3, 4), (4, 5), (5, 6)]);
        assert_eq!(end_of(id(1), &five), None);
        assert_eq!(end_of(id(2), &five), Some(id(6)));
        let round = chain(&[(1, 2), (2, 1)]);
        assert_eq!((end_of(id(1), &round), end_of(id(2), &round)), (None, None));
        assert_eq!(end_of(id(1), &chain(&[(1, 1)])), None);
    }

    /// Opened anew for a chain, the object database keeps the limit that
    /// `gitoxide.objects.allocLimit` (or `GIT_ALLOC_LIMIT`, which `git`
    /// itself would apply to its own allocations here) set on the
    /// allocations of the one gix opened: a packed blob above it is not read
    /// either way.
    #[test]
    fn a_store_opened_for_a_chain_keeps_the_limit_on_allocations() {
        let limit = "'gitoxide.objects.alloclimit'='4096'";
        if !crate::git::backend_tests::alone!(&[("GIT_CONFIG_PARAMETERS", limit)]) {
            return;
        }
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let git = GitRepo::init_with_ref_files(root);
        let write = |content: &[u8]| {
            let output = git
                .run_bytes(["hash-object", "-w", "--stdin"], Some(content))
                .unwrap();
            String::from_utf8(output.stdout).unwrap().trim().to_owned()
        };
        let big = write(&[b'x'; 10_000]);
        let small: Vec<String> = (0..3).map(|n| write(format!("{n}\n").as_bytes())).collect();
        let names = format!("{big}\n{}\n", small.join("\n"));
        let pack = ["pack-objects", "-q", ".git/objects/pack/pack"];
        git.run_bytes(pack, Some(names.as_bytes())).unwrap();
        git.run(["prune-packed"]).unwrap();
        let big = gix::ObjectId::from_hex(big.as_bytes()).unwrap();
        let first = gix::ObjectId::from_hex(small[0].as_bytes()).unwrap();
        let read = || {
            let repo = Repo::open(root, Purpose::Replaced).unwrap();
            (repo.try_read(big).is_err(), repo.read(first).unwrap().1)
        };
        assert_eq!(read(), (true, b"0\n".to_vec()));
        git.run(["replace", &small[0], &small[1]]).unwrap();
        git.run(["replace", &small[1], &small[2]]).unwrap();
        assert_eq!(read(), (true, b"2\n".to_vec()));
    }

    /// An object whose replacements come back to it is refused with the
    /// error of `git` by a read of it or of its header, while it is stored
    /// as `git` looks for one before it writes it or lists it, without
    /// replace refs.
    #[test]
    fn an_object_past_the_limit_is_refused_with_the_error_of_git() {
        if !crate::git::backend_tests::alone!() {
            return;
        }
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let git = GitRepo::init_with_ref_files(root);
        let write = |content: &[u8]| {
            let output = git
                .run_bytes(["hash-object", "-w", "--stdin"], Some(content))
                .unwrap();
            let hex = String::from_utf8(output.stdout).unwrap();
            gix::ObjectId::from_hex(hex.trim().as_bytes()).unwrap()
        };
        let (one, two, other) = (write(b"one\n"), write(b"two\n"), write(b"other\n"));
        for (from, to) in [(one, two), (two, one)] {
            let name = format!("refs/replace/{from}");
            git.run(["update-ref", &name, &to.to_string()]).unwrap();
        }
        let repo = Repo::open(root, Purpose::Replaced).unwrap();
        let refusal = format!("replace depth too high for object {one}");
        let refused = |error: crate::error::Error| error.to_string().contains(&refusal);
        assert!(repo.try_read(one).is_err_and(refused));
        assert!(repo.header(one).is_err_and(refused));
        assert!(repo.stored(one).unwrap());
        assert_eq!(repo.read(other).unwrap().1, b"other\n");
    }
}
