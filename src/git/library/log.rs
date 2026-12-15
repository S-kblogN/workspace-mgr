//! The commits `git log --all [-- <pathspec>]` shows, and what `--raw
//! --no-renames` prints below each: the walk from every ref, `HEAD` and
//! the `HEAD` of every other checkout, latest commit first, with Git's
//! default simplification of history (`try_to_simplify_commit`): a commit
//! that changed none of the selected paths against one of its parents is
//! left out, and the walk goes on through that parent alone.

use std::collections::HashMap;

use super::status::last_boolean;
use super::{
    Changed, Comparison, History, Peeled, Repo, commit_head, failed, of_submodule, unsupported,
};
use crate::error::Result;

/// A commit `git log` shows, with the records `--raw` prints below it:
/// none for a merge.
pub(in crate::git) struct Shown {
    pub(in crate::git) commit: gix::ObjectId,
    pub(in crate::git) records: Vec<super::super::TreeChange>,
    /// The path of each record as stored.
    pub(in crate::git) paths: Vec<Vec<u8>>,
}

/// What the walk knows of a commit once it is read.
struct Known {
    tree: gix::ObjectId,
    /// The parents in their order, as simplification leaves them.
    parents: Vec<gix::ObjectId>,
    time: i64,
    /// Queued once, as `git` flags it `SEEN`.
    seen: bool,
    /// Changed none of the selected paths (`TREESAME`).
    same: bool,
}

struct Walk<'r> {
    history: History<'r>,
    comparison: Comparison<'r>,
    commits: HashMap<gix::ObjectId, Known>,
    /// By time, latest first; of equal times the one queued first.
    queue: Vec<gix::ObjectId>,
}

impl Walk<'_> {
    fn parse(&mut self, commit: gix::ObjectId) -> Result<()> {
        if self.commits.contains_key(&commit) {
            return Ok(());
        }
        let data = self.history.commit(&commit)?;
        let (tree, parents, time) = commit_head(&data, &commit)?;
        self.commits.insert(
            commit,
            Known {
                tree,
                parents,
                time,
                seen: false,
                same: false,
            },
        );
        Ok(())
    }

    fn known(&self, commit: &gix::ObjectId) -> &Known {
        &self.commits[commit]
    }

    /// Queues a commit not queued before, after every queued commit of
    /// its time or a later one (`commit_list_insert_by_date`).
    fn queue(&mut self, commit: gix::ObjectId) {
        let time = self.known(&commit).time;
        let known = self
            .commits
            .get_mut(&commit)
            .expect("read before it is queued");
        if known.seen {
            return;
        }
        known.seen = true;
        let at = self
            .queue
            .partition_point(|queued| self.commits[queued].time >= time);
        self.queue.insert(at, commit);
    }

    /// Whether the selected paths differ between the trees, as `git` asks
    /// it: it stops at the first difference.
    fn differs(&mut self, old: Option<gix::ObjectId>, new: gix::ObjectId) -> Result<bool> {
        if old == Some(new) {
            return Ok(false);
        }
        self.comparison.quick = true;
        let compared = self.comparison.compare(old, Some(new), &mut Vec::new(), 0);
        self.comparison.quick = false;
        compared?;
        Ok(!self.comparison.taken().0.is_empty())
    }

    /// The records of the selected paths between the trees.
    fn records(
        &mut self,
        old: Option<gix::ObjectId>,
        new: gix::ObjectId,
    ) -> Result<(Vec<super::super::TreeChange>, Vec<Vec<u8>>)> {
        self.comparison
            .compare(old, Some(new), &mut Vec::new(), 0)?;
        Ok(self.comparison.taken())
    }

    /// `try_to_simplify_commit` where every commit is wanted: a commit
    /// without parents changed nothing where its tree has no selected
    /// path; another changed nothing where it is the same as a parent,
    /// the first such, which then is its only parent.
    fn simplify(&mut self, commit: gix::ObjectId) -> Result<()> {
        let Known { tree, parents, .. } = self.known(&commit);
        let (tree, parents) = (*tree, parents.clone());
        if parents.is_empty() {
            let same = !self.differs(None, tree)?;
            self.commits.get_mut(&commit).expect("read").same = same;
            return Ok(());
        }
        for parent in parents {
            if let Err(error) = self.parse(parent) {
                return failed(format!(
                    "cannot simplify commit {commit} (because of {parent}): {error}"
                ));
            }
            let old = self.known(&parent).tree;
            if !self.differs(Some(old), tree)? {
                let known = self.commits.get_mut(&commit).expect("read");
                known.parents = vec![parent];
                known.same = true;
                return Ok(());
            }
        }
        Ok(())
    }
}

/// How many pathspecs `git` is given for a selection.
fn pathspecs(keep: Changed<'_>) -> usize {
    match keep {
        Changed::All => 0,
        Changed::Ending(suffixes) => suffixes.len(),
        Changed::Named(_) | Changed::Literal(_) => 1,
    }
}

impl Repo {
    /// Whether `git log` follows the renames of the one path it is given
    /// for `keep` (`log.follow`): it does for a single pathspec without
    /// magic other than `literal`, which `Named` has (`glob`).
    pub(super) fn follows(&self, keep: Changed<'_>) -> Result<bool> {
        let single = pathspecs(keep) == 1 && !matches!(keep, Changed::Named(_));
        Ok(single && last_boolean(self, "log.follow", false)?)
    }

    /// The commits `git log --all --raw --no-renames -- <keep>` shows,
    /// latest first, each with what it prints below it: none for a merge,
    /// and for a commit without parents the records against the empty
    /// tree unless `log.showRoot` is false. With `first` the walk ends at
    /// the first commit shown, as `-1` ends it.
    ///
    /// Where `log.follow` holds for `keep`, `git` simplifies nothing and
    /// shows the commits whose own records are not empty, following
    /// renames of the path; only the first of them is answered here.
    pub(in crate::git) fn logged(&self, keep: Changed<'_>, first: bool) -> Result<Vec<Shown>> {
        self.history_as_stored()?;
        let follows = self.follows(keep)?;
        if follows && !first {
            return unsupported(
                "log.follow, with which `git log` follows the renames of the one path it is \
                 given",
            );
        }
        let show_root = last_boolean(self, "log.showRoot", true)?;
        let pruned = pathspecs(keep) > 0 && !follows;
        let mut walk = Walk {
            history: History::of(self),
            comparison: Comparison::new(self, keep)?,
            commits: HashMap::new(),
            queue: Vec::new(),
        };
        // `prepare_revision_walk`: the tips in the order they were read,
        // each once, then by time, of equal times in that order.
        let mut tips = Vec::new();
        for (name, tip) in self.all_tips()? {
            let commit = match self.peeled(tip, false)? {
                Peeled::Object(id, gix::objs::Kind::Commit) => id,
                // A tree or a blob is no commit to walk from.
                Peeled::Object(..) | Peeled::NoTree => continue,
                Peeled::Missing(id) => return failed(format!("bad object {id} of {name}")),
            };
            walk.parse(commit)?;
            let known = walk.commits.get_mut(&commit).expect("read above");
            if !known.seen {
                known.seen = true;
                tips.push(commit);
            }
        }
        tips.sort_by_key(|commit| std::cmp::Reverse(walk.known(commit).time));
        walk.queue = tips;

        let mut shown = Vec::new();
        while !walk.queue.is_empty() {
            let commit = walk.queue.remove(0);
            // `process_parents`: simplified first, then each parent left
            // is read and queued.
            if pruned {
                walk.simplify(commit)?;
            }
            for parent in walk.known(&commit).parents.clone() {
                if let Err(error) = walk.parse(parent) {
                    return failed(format!(
                        "Failed to traverse parents of commit {commit}: {error}"
                    ));
                }
                walk.queue(parent);
            }
            let Known {
                tree,
                parents,
                same,
                ..
            } = walk.known(&commit);
            if pruned && *same {
                continue;
            }
            let (tree, parents) = (*tree, parents.clone());
            // Where only whether a commit is shown counts, and the records
            // do not decide it, they are not made.
            let wanted = !first || follows;
            let (records, paths) = match parents[..] {
                _ if !wanted => (Vec::new(), Vec::new()),
                [] if show_root => walk.records(None, tree)?,
                [parent] => {
                    let old = walk.known(&parent).tree;
                    walk.records(Some(old), tree)?
                }
                _ => (Vec::new(), Vec::new()),
            };
            if records.iter().any(of_submodule) {
                self.refuse_submodule_settings(&self.index_path())?;
            }
            // Following renames, `git` shows only a commit it prints
            // records for.
            if follows && records.is_empty() {
                continue;
            }
            shown.push(Shown {
                commit,
                records,
                paths,
            });
            if first {
                break;
            }
        }
        Ok(shown)
    }
}
