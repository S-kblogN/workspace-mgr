//! What one cleanup run asks once and shares between its groups.
//!
//! Deletion is permanent, so nothing here decides anything. The run only
//! avoids repeating a question whose answer cannot differ (a Git object named
//! by its full identity), opens one storage client instead of one per group,
//! and lets groups that need the remote's refs at the same moment share one
//! answer, provided that answer was requested after each of them began to
//! need it. Everything is behind a `Mutex`: groups may run on several threads.
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::thread;
use std::time::Duration;

use serde_json::json;
use sha2::{Digest, Sha256};

use crate::archive_git_control::ControlOids;
use crate::config::Config;
use crate::error::{Error, Result};
use crate::git::GitRepo;
use crate::hex::encode_lower;
use crate::native_s3::S3Client;

/// Every archive registry binding is a tag below this namespace.
pub(crate) const BINDING_NAMESPACE: &str = "refs/tags/workspace-mgr/archive-registry/";
/// Repeats of a Git network call (fetch, ls-remote) that Git could not
/// complete. Failing to reach the remote says nothing about its refs.
const GIT_NETWORK_RETRIES: usize = 3;
/// How long one ref listing may take before it is stopped. A listing of a
/// cleanup run takes a few seconds; a connection that hangs otherwise returns
/// only when the operating system gives up on it, while every group that
/// needs the same answer waits.
const GIT_LISTING_LIMIT: Duration = Duration::from_secs(60);
/// How long one fetch may take before it is stopped. A fetch that has much to
/// transfer can run for minutes, and one that is stopped starts again from
/// nothing, so its limit only ends a connection that hangs.
const GIT_FETCH_LIMIT: Duration = Duration::from_secs(600);
/// How long a question to the remote may go unanswered before the run says
/// that it is waiting.
const GIT_NETWORK_NOTICE: Duration = Duration::from_secs(10);

#[cfg(test)]
thread_local! {
    /// (listing limit, fetch limit, notice) for the network calls this
    /// thread makes.
    static TEST_NETWORK_TIMES: std::cell::Cell<(Duration, Duration, Duration)> = const {
        std::cell::Cell::new((GIT_LISTING_LIMIT, GIT_FETCH_LIMIT, GIT_NETWORK_NOTICE))
    };
}

/// The time limit of one ref listing (`git ls-remote`) of cleanup, and of
/// the one that confirms the binding of a retained archive destination.
pub(crate) fn listing_limit() -> Duration {
    if cfg!(test) {
        #[cfg(test)]
        return TEST_NETWORK_TIMES.get().0;
    }
    GIT_LISTING_LIMIT
}

/// The time limit of one fetch of a cleanup run.
pub(crate) fn fetch_limit() -> Duration {
    if cfg!(test) {
        #[cfg(test)]
        return TEST_NETWORK_TIMES.get().1;
    }
    GIT_FETCH_LIMIT
}

fn network_notice() -> Duration {
    if cfg!(test) {
        #[cfg(test)]
        return TEST_NETWORK_TIMES.get().2;
    }
    GIT_NETWORK_NOTICE
}

/// The shared branch and every registry binding, by exact ref name.
pub(crate) type RemoteRefs = BTreeMap<String, String>;

struct Answer {
    /// The run's clock when this answer was requested.
    asked: u64,
    refs: Arc<RemoteRefs>,
}

pub(crate) struct PurgeRun {
    remote: String,
    branch: String,
    client: OnceLock<S3Client>,
    connecting: Mutex<()>,
    remote_named: OnceLock<()>,
    /// Orders "began to need an answer" against "requested an answer".
    clock: AtomicU64,
    answer: Mutex<Option<Answer>>,
    base: Mutex<Option<String>>,
    bodies: Mutex<BTreeMap<String, String>>,
    controls: Mutex<BTreeMap<String, ControlOids>>,
    shown: Mutex<BTreeMap<(String, String), String>>,
    unmapped: Mutex<BTreeSet<String>>,
    /// Held while the registry claims are fetched into their local
    /// namespace and listed from it.
    protection: Mutex<()>,
    listings: AtomicUsize,
    fetches: AtomicUsize,
    notices: AtomicUsize,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    // No guarded value is left half-updated by a panic: each is replaced whole.
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The failure texts of a publication read keep the form `git show` gave
/// them, which users and the registry's refusals already quote.
pub(crate) fn show_absent(revision: &str, path: &str) -> String {
    format!("git show {revision}:{path} failed: path '{path}' does not exist in '{revision}'")
}

pub(crate) fn show_failed(revision: &str, path: &str, error: &Error) -> String {
    format!("git show {revision}:{path} failed: {error}")
}

fn valid_oid(oid: &str) -> bool {
    [40, 64].contains(&oid.len()) && oid.bytes().all(|byte| byte.is_ascii_hexdigit())
}

impl PurgeRun {
    pub(crate) fn new(repo: &GitRepo) -> Result<Self> {
        let config = Config::load(repo)?;
        Ok(Self {
            remote: config.git.remote,
            branch: config.git.branch,
            client: OnceLock::new(),
            connecting: Mutex::new(()),
            remote_named: OnceLock::new(),
            clock: AtomicU64::new(0),
            answer: Mutex::new(None),
            base: Mutex::new(None),
            bodies: Mutex::new(BTreeMap::new()),
            controls: Mutex::new(BTreeMap::new()),
            shown: Mutex::new(BTreeMap::new()),
            unmapped: Mutex::new(BTreeSet::new()),
            protection: Mutex::new(()),
            listings: AtomicUsize::new(0),
            fetches: AtomicUsize::new(0),
            notices: AtomicUsize::new(0),
        })
    }

    pub(crate) fn remote(&self) -> &str {
        &self.remote
    }

    pub(crate) fn branch(&self) -> &str {
        &self.branch
    }

    pub(crate) fn branch_ref(&self) -> String {
        format!("refs/heads/{}", self.branch)
    }

    /// The run's one storage client. Opening it checks, once, that the bucket
    /// keeps object versions.
    pub(crate) fn client(&self, repo: &GitRepo) -> Result<&S3Client> {
        if let Some(client) = self.client.get() {
            return Ok(client);
        }
        let _connecting = lock(&self.connecting);
        if let Some(client) = self.client.get() {
            return Ok(client);
        }
        let client = S3Client::from_repo(repo)?;
        let versioning = client
            .call_s3(
                "get_bucket_versioning",
                &json!({"Bucket":client.bucket}),
                None,
            )?
            .value;
        if versioning["Status"] != "Enabled" {
            return Err(Error::message(format!(
                "S3 bucket {:?} does not have object versioning enabled",
                client.bucket
            )));
        }
        Ok(self.client.get_or_init(|| client))
    }

    pub(crate) fn validate_remote(&self, repo: &GitRepo) -> Result<()> {
        if self.remote_named.get().is_none() {
            repo.validate_remote_name(&self.remote)?;
            let _ = self.remote_named.set(());
        }
        Ok(())
    }

    /// One question to the remote, `question` being what the run is waiting
    /// for and `limit` the time `call` gives one attempt. A call that Git
    /// could not complete, that was stopped at its time limit, or whose
    /// output did not end is repeated, and so is a listing answered without
    /// the shared branch ([`crate::git::no_shared_branch`]). A fetch that
    /// could not lock a local ref is not: the remote answered, and the lock
    /// is still there when the fetch is repeated. The question is asked
    /// under a lock of the run, so the groups that wait for the lock wait
    /// for this answer too: one line, once per question, says so when it
    /// takes long.
    fn network<T>(
        &self,
        question: &str,
        limit: Duration,
        mut call: impl FnMut() -> Result<T>,
    ) -> Result<T> {
        let notice = network_notice();
        thread::scope(|scope| {
            let (answered, waiting) = mpsc::channel::<()>();
            scope.spawn(move || {
                if waiting.recv_timeout(notice) == Err(RecvTimeoutError::Timeout) {
                    self.notices.fetch_add(1, Ordering::SeqCst);
                    eprintln!(
                        "workspace-mgr: S3 cleanup: still waiting for Git remote {:?} to answer {question} after {} s; an attempt is stopped after {} s and repeated up to {GIT_NETWORK_RETRIES} times",
                        self.remote,
                        notice.as_secs(),
                        limit.as_secs(),
                    );
                }
            });
            // Dropped when the question is settled, which ends the wait above.
            let _answered = answered;
            let mut failed = 0;
            loop {
                match call() {
                    Err(
                        ref error @ (Error::Command { .. }
                        | Error::Stopped { .. }
                        | Error::Unfinished { .. }
                        | Error::Transient { .. }),
                    ) if failed < GIT_NETWORK_RETRIES && !error.is_local_ref_lock() => {
                        failed += 1;
                        thread::sleep(crate::native_s3::retry_delay(
                            failed,
                            Duration::from_secs(1),
                            Duration::from_secs(8),
                        ));
                    }
                    // The last failure is returned in Git's words, and as what
                    // it is: a remote that could not be reached, not a refusal,
                    // or a ref of this repository that is locked.
                    other => return other.map_err(Error::remote_unreachable),
                }
            }
        })
    }

    /// Fetches the registry claims into their local namespace and lists
    /// them, one caller at a time. Every caller still gets its own fetch and
    /// listing; only two fetches that write the same local refs never run
    /// together, because Git fails the one that finds a ref locked. A fetch
    /// that cannot reach the remote is repeated like every other network
    /// call of the run, so `fetch` must not outlast [`fetch_limit`].
    pub(crate) fn protection_refs<T>(
        &self,
        fetch: impl FnMut() -> Result<()>,
        list: impl FnOnce() -> Result<T>,
    ) -> Result<T> {
        let _one_at_a_time = lock(&self.protection);
        self.network(
            "a fetch of the archive registry bindings",
            fetch_limit(),
            fetch,
        )?;
        list()
    }

    fn tick(&self) -> u64 {
        self.clock.fetch_add(1, Ordering::SeqCst)
    }

    /// One remote answer for the shared branch and every binding. The fetch
    /// and push destination is checked with each question, so an answer never
    /// comes from a remote that pushes would not reach. An answer without the
    /// shared branch is none: it would show no binding at all.
    fn ask(&self, repo: &GitRepo) -> Result<RemoteRefs> {
        self.validate_remote(repo)?;
        let fetch = repo.remote_urls(&self.remote, false, true)?;
        let push = repo.remote_urls(&self.remote, true, true)?;
        if fetch.stdout.lines().count() != 1 || fetch.stdout != push.stdout {
            return Err(Error::message(
                "archive coordination requires one identical verified Git fetch and push destination",
            ));
        }
        let bindings = format!("{BINDING_NAMESPACE}*");
        self.listings.fetch_add(1, Ordering::SeqCst);
        let limit = listing_limit();
        let listing = self.network("a listing of its refs", limit, || {
            repo.remote_refs_with_shared(Some(limit), &self.remote, &self.branch, &[&bindings])
        })?;
        let mut refs = RemoteRefs::from([(self.branch_ref(), listing.tip)]);
        for row in GitRepo::ref_rows(&listing.rows, "invalid archive coordination ref response") {
            let (oid, name) = row?;
            // Git also answers for a ref that merely ends in a pattern. Such
            // a ref, a malformed identity or a repeated name is not an answer.
            if !valid_oid(oid)
                || !name.starts_with(BINDING_NAMESPACE)
                || refs.insert(name.to_owned(), oid.to_owned()).is_some()
            {
                return Err(Error::message(
                    "ambiguous archive coordination ref response",
                ));
            }
        }
        Ok(refs)
    }

    fn refs_since(&self, repo: &GitRepo, need: Option<u64>) -> Result<Arc<RemoteRefs>> {
        let mut answer = lock(&self.answer);
        if let Some(known) = answer.as_ref()
            && need.is_none_or(|need| known.asked > need)
        {
            return Ok(known.refs.clone());
        }
        // A failed question leaves no answer behind.
        *answer = None;
        // The answer is stamped with the moment its question is sent, so the
        // clock is read before asking: a caller whose need began while the
        // question was in flight must not be served this answer.
        let asked = self.tick();
        let refs = Arc::new(self.ask(repo)?);
        *answer = Some(Answer {
            asked,
            refs: refs.clone(),
        });
        Ok(refs)
    }

    /// The remote's refs as answered to a question sent after this call
    /// began. Callers that arrive while another question is in flight wait
    /// for it and then share the next one: none is served an older answer.
    pub(crate) fn fresh_refs(&self, repo: &GitRepo) -> Result<Arc<RemoteRefs>> {
        let need = self.tick();
        self.refs_since(repo, Some(need))
    }

    /// Any answer of this run. Never the last word before a deletion.
    pub(crate) fn known_refs(&self, repo: &GitRepo) -> Result<Arc<RemoteRefs>> {
        self.refs_since(repo, None)
    }

    /// A refused confirmation must not leave its answer to a later reader.
    pub(crate) fn forget_refs(&self) {
        *lock(&self.answer) = None;
    }

    /// The registry bindings of an answer in the remote's own line format.
    pub(crate) fn binding_lines(refs: &RemoteRefs) -> String {
        refs.iter()
            .filter(|(name, _)| name.starts_with(BINDING_NAMESPACE))
            .map(|(name, oid)| format!("{oid}\t{name}\n"))
            .collect()
    }

    /// The shared branch as fetched once in this run, or as last advanced.
    pub(crate) fn base(&self, repo: &GitRepo) -> Result<String> {
        let mut base = lock(&self.base);
        if let Some(known) = base.as_ref() {
            return Ok(known.clone());
        }
        self.validate_remote(repo)?;
        self.fetches.fetch_add(1, Ordering::SeqCst);
        let fetched = self.fetch_base(repo)?;
        *base = Some(fetched.clone());
        Ok(fetched)
    }

    fn fetch_base(&self, repo: &GitRepo) -> Result<String> {
        let limit = fetch_limit();
        self.network("a fetch of the shared branch", limit, || {
            repo.fetch_branch_within(Some(limit), &self.remote, &self.branch)
        })
    }

    /// The remote answered that the shared branch is at `tip`. Fetch again
    /// only if this revision is not the one already held.
    pub(crate) fn advance(&self, repo: &GitRepo, tip: &str) -> Result<()> {
        if !valid_oid(tip) {
            return Err(Error::message("invalid shared branch revision"));
        }
        let mut base = lock(&self.base);
        if base.as_deref() == Some(tip) {
            return Ok(());
        }
        if !repo.has_commit(tip)? {
            self.fetches.fetch_add(1, Ordering::SeqCst);
            self.fetch_base(repo)?;
            if !repo.has_commit(tip)? {
                return Err(Error::message(format!(
                    "{}/{} changed while it was being inspected; retry",
                    self.remote, self.branch
                )));
            }
        }
        *base = Some(tip.to_owned());
        Ok(())
    }

    /// The file at `<revision>:<path>`. The revision is a full object identity,
    /// so a file once read never changes; an absent path or a failure is
    /// never remembered and is returned as text.
    pub(crate) fn shown(
        &self,
        repo: &GitRepo,
        revision: &str,
        path: &str,
    ) -> Result<std::result::Result<String, String>> {
        if !valid_oid(revision) {
            return Err(Error::message("invalid shared branch revision"));
        }
        let key = (revision.to_owned(), path.to_owned());
        if let Some(known) = lock(&self.shown).get(&key) {
            return Ok(Ok(known.clone()));
        }
        let text = match repo.file_text_at(revision, path) {
            Ok(Some(text)) => text,
            Ok(None) => return Ok(Err(show_absent(revision, path))),
            Err(error) => return Ok(Err(show_failed(revision, path, &error))),
        };
        lock(&self.shown).insert(key, text.clone());
        Ok(Ok(text))
    }

    /// The control body a full Git object identity names.
    pub(crate) fn body(&self, repo: &GitRepo, oid: &str) -> Result<String> {
        if let Some(known) = lock(&self.bodies).get(oid) {
            return Ok(known.clone());
        }
        let body = crate::archive_git_control::read_body(&repo.root, oid)?;
        lock(&self.bodies).insert(oid.to_owned(), body.clone());
        Ok(body)
    }

    /// The control identities of a complete receipt body, written to the
    /// local object store so that a bound identity can be read back.
    pub(crate) fn control_ids(&self, repo: &GitRepo, body: &str) -> Result<ControlOids> {
        let key = encode_lower(Sha256::digest(body.as_bytes()));
        if let Some(known) = lock(&self.controls).get(&key) {
            return Ok(known.clone());
        }
        let ids = crate::archive_git_control::object_ids(&repo.root, body, true)?;
        lock(&self.controls).insert(key, ids.clone());
        Ok(ids)
    }

    /// A directory above a retired object that had no registry when this run
    /// looked. This only saves attaching a proof: the deletion itself still
    /// reads the registry and refuses a mapping that has no proof.
    pub(crate) fn is_unmapped(&self, source: &str) -> bool {
        lock(&self.unmapped).contains(source)
    }

    pub(crate) fn mark_unmapped(&self, source: &str) {
        lock(&self.unmapped).insert(source.to_owned());
    }

    /// Lines this run printed about waiting for the remote.
    #[cfg(test)]
    fn notices(&self) -> usize {
        self.notices.load(Ordering::SeqCst)
    }

    #[cfg(test)]
    fn clock_now(&self) -> u64 {
        self.clock.load(Ordering::SeqCst)
    }

    /// Git network calls this run made: (ref listings, branch fetches).
    #[cfg(test)]
    pub(crate) fn round_trips(&self) -> (usize, usize) {
        (
            self.listings.load(Ordering::SeqCst),
            self.fetches.load(Ordering::SeqCst),
        )
    }
}

#[cfg(all(test, unix))]
pub(crate) mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};

    /// Routes every fetch and ref listing of `origin` through a script that
    /// records the call, whatever code path asked. While a file named
    /// `refuse.<n>` exists beside the log, a call removes one and fails.
    pub(crate) fn count_round_trips(repo: &GitRepo, directory: &Path) -> PathBuf {
        let log = directory.join("upload-pack.log");
        let script = directory.join("counting-upload-pack");
        fs::write(
            &script,
            format!(
                "#!/bin/sh\necho call >> '{log}'\nfor refusal in '{directory}'/refuse.*; do\n  if [ -e \"$refusal\" ]; then rm \"$refusal\"; echo 'fixture remote is unavailable' >&2; exit 1; fi\ndone\nexec git upload-pack \"$@\"\n",
                log = log.display(),
                directory = directory.display(),
            ),
        )
        .unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        repo.run([
            "config",
            "remote.origin.uploadpack",
            script.to_str().unwrap(),
        ])
        .unwrap();
        log
    }

    pub(crate) fn round_trips(log: &Path) -> usize {
        fs::read_to_string(log)
            .map(|calls| calls.lines().count())
            .unwrap_or(0)
    }

    fn fixture() -> (tempfile::TempDir, GitRepo, PathBuf) {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("repo");
        let remote = temp.path().join("remote.git");
        fs::create_dir(&root).unwrap();
        // One test locks a ref by writing its lock file.
        let repo = GitRepo::init_with_ref_files(&root);
        repo.run(["config", "user.name", "Fixture"]).unwrap();
        repo.run(["config", "user.email", "fixture@example.invalid"])
            .unwrap();
        repo.run([
            "init",
            "-q",
            "--bare",
            "--object-format=sha1",
            remote.to_str().unwrap(),
        ])
        .unwrap();
        repo.run(["remote", "add", "origin", remote.to_str().unwrap()])
            .unwrap();
        fs::write(
            repo.root.join(".workspace-mgr.toml"),
            "[git]\nremote='origin'\nbranch='main'\n",
        )
        .unwrap();
        repo.run(["add", "."]).unwrap();
        repo.run(["commit", "-q", "-m", "fixture"]).unwrap();
        repo.run(["push", "-q", "origin", "main"]).unwrap();
        let log = count_round_trips(&repo, temp.path());
        (temp, repo, log)
    }

    fn head(repo: &GitRepo) -> String {
        repo.run(["rev-parse", "HEAD"])
            .unwrap()
            .stdout
            .trim()
            .to_owned()
    }

    #[test]
    fn run_is_shared_between_group_threads() {
        fn shared<T: Sync + Send>() {}
        shared::<PurgeRun>();
    }

    #[test]
    fn one_answer_covers_the_branch_and_every_binding_and_is_reused_only_when_requested_later() {
        let (_temp, repo, log) = fixture();
        let tip = head(&repo);
        let tag = format!("{BINDING_NAMESPACE}fixture");
        repo.run(["push", "-q", "origin", &format!("{tip}:{tag}")])
            .unwrap();
        repo.run([
            "push",
            "-q",
            "origin",
            &format!("{tip}:refs/tags/unrelated"),
        ])
        .unwrap();
        let run = PurgeRun::new(&repo).unwrap();
        let need_before_any_answer = run.tick();
        let first = run.fresh_refs(&repo).unwrap();
        assert_eq!(
            *first,
            RemoteRefs::from([("refs/heads/main".to_owned(), tip.clone()), (tag, tip)])
        );
        assert_eq!(round_trips(&log), 1);
        // A reader that only wants an answer of this run does not ask.
        run.known_refs(&repo).unwrap();
        assert_eq!(round_trips(&log), 1);
        // A caller that began to need an answer before that question was sent
        // shares it: this is how groups running together ask once.
        run.refs_since(&repo, Some(need_before_any_answer)).unwrap();
        assert_eq!(round_trips(&log), 1);
        // A caller that arrives after the question was sent asks again.
        run.fresh_refs(&repo).unwrap();
        assert_eq!(round_trips(&log), 2);
        assert_eq!(run.round_trips(), (2, 0));
        run.forget_refs();
        run.known_refs(&repo).unwrap();
        assert_eq!(round_trips(&log), 3);
    }

    #[test]
    fn unreachable_remote_is_asked_again_and_a_final_failure_keeps_gits_answer() {
        let (temp, repo, log) = fixture();
        let run = PurgeRun::new(&repo).unwrap();
        fs::write(temp.path().join("refuse.1"), "").unwrap();
        run.fresh_refs(&repo).unwrap();
        assert_eq!(round_trips(&log), 2, "one refusal, then the answer");
        fs::write(temp.path().join("refuse.1"), "").unwrap();
        run.base(&repo).unwrap();
        assert_eq!(round_trips(&log), 4, "a refused fetch is repeated too");
        for refusal in 0..=GIT_NETWORK_RETRIES {
            fs::write(temp.path().join(format!("refuse.{refusal}")), "").unwrap();
        }
        let error = run.fresh_refs(&repo).unwrap_err();
        // A remote that could not be reached is not a refusal.
        assert!(error.is_transient());
        let error = error.to_string();
        assert!(error.starts_with("git failed with exit code "), "{error}");
        assert!(
            error.contains("fixture remote is unavailable")
                || error.contains("Could not read from remote repository"),
            "{error}"
        );
        assert_eq!(round_trips(&log), 4 + GIT_NETWORK_RETRIES + 1);
        // The failed question left no answer behind for a later reader.
        run.known_refs(&repo).unwrap();
        assert_eq!(round_trips(&log), 4 + GIT_NETWORK_RETRIES + 2);
    }

    /// Like [`count_round_trips`], but a call never answers: once recorded
    /// it waits for as long as its log exists, and for about a minute at
    /// most, so that it ends even when the test process is killed before it
    /// removes the fixture directory. Git starts it through a shell, so it
    /// survives Git and keeps Git's error output open, as `ssh` does on a
    /// connection that hangs.
    pub(crate) fn hang_round_trips(repo: &GitRepo, directory: &Path) -> PathBuf {
        let log = directory.join("hung-upload-pack.log");
        let script = directory.join("hung-upload-pack");
        fs::write(
            &script,
            format!(
                "#!/bin/sh\necho call >> '{log}'\nwaited=0\nwhile [ -e '{log}' ] && [ $waited -lt 1200 ]; do sleep 0.05; waited=$((waited+1)); done\n",
                log = log.display(),
            ),
        )
        .unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        repo.run([
            "config",
            "remote.origin.uploadpack",
            script.to_str().unwrap(),
        ])
        .unwrap();
        log
    }

    /// Shortens, for the calls of this thread, the limit of a ref listing,
    /// the limit of a fetch, and the time after which a run says that it is
    /// waiting.
    pub(crate) fn set_network_times(listing: Duration, fetch: Duration, notice: Duration) {
        TEST_NETWORK_TIMES.set((listing, fetch, notice));
    }

    /// The times no answer of a fixture remote exceeds, however loaded the
    /// machine is.
    pub(crate) fn reset_network_times() {
        set_network_times(GIT_LISTING_LIMIT, GIT_FETCH_LIMIT, GIT_NETWORK_NOTICE);
    }

    /// Attempts of one question to a remote that never answers.
    pub(crate) const ATTEMPTS: usize = GIT_NETWORK_RETRIES + 1;

    #[test]
    fn listings_and_fetches_have_their_own_limits() {
        assert_eq!(listing_limit(), Duration::from_secs(60));
        assert_eq!(fetch_limit(), Duration::from_secs(600));
    }

    #[test]
    fn remote_that_never_answers_is_stopped_at_the_limit_and_fails_as_unreachable() {
        let (temp, repo, log) = fixture();
        let hung = hang_round_trips(&repo, temp.path());
        // A fetch gets its own, longer limit.
        set_network_times(
            Duration::from_secs(1),
            Duration::from_secs(2),
            Duration::from_millis(300),
        );
        let run = PurgeRun::new(&repo).unwrap();
        // Far below the time an unlimited call would take: about a minute
        // for each attempt, which is how long the remote stays silent.
        let bound = Duration::from_secs(45);
        for (asked, (subcommand, limit, question)) in [
            (
                "ls-remote",
                1,
                Box::new(|| run.fresh_refs(&repo).map(drop)) as Box<dyn Fn() -> Result<()>>,
            ),
            ("fetch", 2, Box::new(|| run.base(&repo).map(drop))),
            (
                // Only what `protection_refs` does with a fetch it is given.
                // The fetch cleanup gives it is tested where it is built, in
                // `native_versions_tests`.
                "fetch",
                2,
                Box::new(|| {
                    run.protection_refs(
                        || {
                            repo.run_within(
                                fetch_limit(),
                                [
                                    "fetch",
                                    "--quiet",
                                    "--no-write-fetch-head",
                                    "origin",
                                    "main",
                                ],
                            )
                            .map(drop)
                        },
                        || -> Result<()> { panic!("nothing was fetched") },
                    )
                }),
            ),
        ]
        .into_iter()
        .enumerate()
        {
            let started = std::time::Instant::now();
            let error = question().unwrap_err();
            let elapsed = started.elapsed();
            assert!(elapsed < bound, "{subcommand} took {elapsed:?}");
            assert!(elapsed >= Duration::from_secs(limit), "{elapsed:?}");
            assert!(error.is_transient(), "{error}");
            let error = error.to_string();
            assert!(
                error.starts_with(&format!("git {subcommand} was stopped after {limit} s")),
                "{error}"
            );
            // Every attempt reached the remote, and the run said once per
            // question that it was waiting.
            assert_eq!(round_trips(&hung), (asked + 1) * ATTEMPTS);
            assert_eq!(run.notices(), asked + 1);
        }
        // The remote answers again: nothing is left locked or remembered as
        // unreachable, and a prompt answer is not announced. These answers
        // are real, so they get the times of a real run, and the calls that
        // still hang are let go instead of loading the machine.
        reset_network_times();
        fs::remove_file(&hung).unwrap();
        repo.run([
            "config",
            "remote.origin.uploadpack",
            temp.path().join("counting-upload-pack").to_str().unwrap(),
        ])
        .unwrap();
        let answered = run.fresh_refs(&repo).unwrap();
        assert_eq!(answered.get("refs/heads/main"), Some(&head(&repo)));
        assert_eq!(run.base(&repo).unwrap(), head(&repo));
        assert_eq!(round_trips(&log), 2);
        assert_eq!(run.notices(), 3);
    }

    #[test]
    fn locked_local_ref_is_not_an_unreachable_remote_and_is_neither_repeated_nor_unlocked() {
        let (_temp, repo, log) = fixture();
        let run = PurgeRun::new(&repo).unwrap();
        // The fetch has a ref to write, and finds it locked.
        repo.run(["update-ref", "-d", "refs/remotes/origin/main"])
            .unwrap();
        let lock = repo.root.join(".git/refs/remotes/origin/main.lock");
        fs::create_dir_all(lock.parent().unwrap()).unwrap();
        fs::write(&lock, "").unwrap();
        let error = run.base(&repo).unwrap_err();
        assert!(!error.is_transient(), "{error}");
        let error = error.to_string();
        assert!(error.starts_with("git failed with exit code "), "{error}");
        assert!(error.contains("main.lock"), "{error}");
        assert!(
            error.contains("another Git process may be running")
                && error.contains("remove it and retry"),
            "{error}"
        );
        // The remote answered the one fetch; repeating it changes nothing.
        assert_eq!(round_trips(&log), 1);
        assert!(lock.exists());
        // With the lock gone the same run fetches.
        fs::remove_file(&lock).unwrap();
        assert_eq!(run.base(&repo).unwrap(), head(&repo));
        assert_eq!(round_trips(&log), 2);
    }

    /// Like [`count_round_trips`], and every call waits, after it was
    /// recorded, until a file named `release` exists beside the log.
    fn hold_round_trips(repo: &GitRepo, directory: &Path) -> PathBuf {
        let log = directory.join("held-upload-pack.log");
        let script = directory.join("held-upload-pack");
        fs::write(
            &script,
            format!(
                "#!/bin/sh\necho call >> '{log}'\nwhile [ ! -e '{release}' ]; do sleep 0.02; done\nexec git upload-pack \"$@\"\n",
                log = log.display(),
                release = directory.join("release").display(),
            ),
        )
        .unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        repo.run([
            "config",
            "remote.origin.uploadpack",
            script.to_str().unwrap(),
        ])
        .unwrap();
        log
    }

    fn wait_until(what: &str, done: impl Fn() -> bool) {
        let started = std::time::Instant::now();
        while !done() {
            assert!(
                started.elapsed() < Duration::from_secs(30),
                "timed out waiting until {what}"
            );
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn an_answer_asked_before_a_caller_began_to_need_one_is_never_served_to_it() {
        let (temp, repo, _) = fixture();
        let tip = head(&repo);
        let tag = format!("{BINDING_NAMESPACE}fixture");
        repo.run(["push", "-q", "origin", &format!("{tip}:{tag}")])
            .unwrap();
        let log = hold_round_trips(&repo, temp.path());
        let run = PurgeRun::new(&repo).unwrap();
        let (first, second) = thread::scope(|scope| {
            // The first caller's question is on its way: the remote was
            // reached and still has the binding.
            let first = scope.spawn(|| run.fresh_refs(&repo).unwrap());
            wait_until("the first question is sent", || round_trips(&log) == 1);
            let sent = run.clock_now();
            // The binding is removed in the remote itself, and only then
            // does a second caller begin to need an answer.
            crate::process::run(
                "git",
                [
                    "--git-dir",
                    temp.path().join("remote.git").to_str().unwrap(),
                    "update-ref",
                    "-d",
                    &tag,
                ],
                temp.path(),
            )
            .unwrap();
            let second = scope.spawn(|| run.fresh_refs(&repo).unwrap());
            wait_until("the second caller needs an answer", || {
                run.clock_now() > sent
            });
            fs::write(temp.path().join("release"), "").unwrap();
            (first.join().unwrap(), second.join().unwrap())
        });
        // Whatever the first question was answered, it was asked before the
        // second caller arrived, so the remote is asked again for that one.
        assert!(!second.contains_key(&tag), "{second:?}");
        assert!(first.contains_key(&run.branch_ref()));
        assert_eq!(round_trips(&log), 2);
        assert_eq!(run.round_trips().0, 2);
    }

    #[test]
    fn claim_fetches_of_one_run_never_overlap_and_a_refused_one_is_repeated() {
        let run_fixture = fixture();
        let (temp, repo, log) = (&run_fixture.0, &run_fixture.1, &run_fixture.2);
        let run = PurgeRun::new(repo).unwrap();
        let inside = AtomicUsize::new(0);
        let overlaps = AtomicUsize::new(0);
        thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    run.protection_refs(
                        || {
                            if inside.fetch_add(1, Ordering::SeqCst) > 0 {
                                overlaps.fetch_add(1, Ordering::SeqCst);
                            }
                            thread::sleep(Duration::from_millis(20));
                            Ok(())
                        },
                        || {
                            // The listing belongs to the same turn.
                            thread::sleep(Duration::from_millis(5));
                            inside.fetch_sub(1, Ordering::SeqCst);
                            Ok(())
                        },
                    )
                    .unwrap();
                });
            }
        });
        assert_eq!(overlaps.load(Ordering::SeqCst), 0);
        // A fetch the remote refused is sent again; the last failure is
        // Git's own and says that the remote could not be reached.
        let fetch = || {
            repo.run([
                "fetch",
                "--quiet",
                "--no-write-fetch-head",
                "origin",
                "main",
            ])
            .map(drop)
        };
        fs::write(temp.path().join("refuse.1"), "").unwrap();
        run.protection_refs(fetch, || Ok(())).unwrap();
        assert_eq!(round_trips(log), 2);
        for refusal in 0..=GIT_NETWORK_RETRIES {
            fs::write(temp.path().join(format!("refuse.{refusal}")), "").unwrap();
        }
        let error = run
            .protection_refs(fetch, || -> Result<()> { panic!("nothing was fetched") })
            .unwrap_err();
        assert!(error.is_transient(), "{error}");
        assert_eq!(round_trips(log), 2 + GIT_NETWORK_RETRIES + 1);
    }

    // Git lists a ref whose name merely ends in the shared branch's as
    // well. It is not the shared branch, whose tip comes from its own row,
    // and it is left out of the answer; its versions are protected as those
    // of any live branch, by the fetch of the live branches and tags.
    #[test]
    fn a_ref_that_only_ends_in_the_branch_is_not_it_and_another_push_destination_is_refused() {
        let (temp, repo, log) = fixture();
        let run = PurgeRun::new(&repo).unwrap();
        let tip = head(&repo);
        let other = repo
            .run(["commit-tree", "-m", "other", &format!("{tip}^{{tree}}")])
            .unwrap()
            .stdout
            .trim()
            .to_owned();
        repo.run([
            "push",
            "-q",
            "origin",
            &format!("{other}:refs/heads/x/refs/heads/main"),
        ])
        .unwrap();
        assert_eq!(
            *run.fresh_refs(&repo).unwrap(),
            RemoteRefs::from([("refs/heads/main".to_owned(), tip.clone())])
        );
        repo.run(["push", "-q", "origin", ":refs/heads/x/refs/heads/main"])
            .unwrap();
        run.fresh_refs(&repo).unwrap();
        let asked = round_trips(&log);
        let foreign = temp.path().join("foreign.git");
        repo.run([
            "init",
            "-q",
            "--bare",
            "--object-format=sha1",
            foreign.to_str().unwrap(),
        ])
        .unwrap();
        repo.run([
            "remote",
            "set-url",
            "--push",
            "origin",
            foreign.to_str().unwrap(),
        ])
        .unwrap();
        let error = run.fresh_refs(&repo).unwrap_err().to_string();
        assert!(error.contains("identical verified"), "{error}");
        assert_eq!(round_trips(&log), asked, "the remote was not asked");
    }

    #[test]
    fn shared_branch_is_fetched_once_and_again_only_for_a_revision_not_held() {
        let (temp, repo, log) = fixture();
        let run = PurgeRun::new(&repo).unwrap();
        let first = run.base(&repo).unwrap();
        assert_eq!(first, head(&repo));
        assert_eq!(run.base(&repo).unwrap(), first);
        assert_eq!(round_trips(&log), 1);
        run.advance(&repo, &first).unwrap();
        assert_eq!(round_trips(&log), 1);
        // Another checkout publishes a revision this one has never seen.
        let other = GitRepo::at(temp.path().join("other"));
        repo.run([
            "clone",
            "-q",
            // The remote's HEAD may name another default branch.
            "--branch",
            "main",
            temp.path().join("remote.git").to_str().unwrap(),
            other.root.to_str().unwrap(),
        ])
        .unwrap();
        fs::write(other.root.join("later.txt"), "later").unwrap();
        other.run(["add", "."]).unwrap();
        other
            .run([
                "-c",
                "user.name=Other",
                "-c",
                "user.email=other@example.invalid",
                "commit",
                "-q",
                "-m",
                "later",
            ])
            .unwrap();
        other.run(["push", "-q", "origin", "main"]).unwrap();
        let later = head(&other);
        assert!(run.shown(&repo, &later, "later.txt").unwrap().is_err());
        run.advance(&repo, &later).unwrap();
        assert_eq!(round_trips(&log), 2);
        assert_eq!(run.base(&repo).unwrap(), later);
        // A file that could not be read was not remembered as unreadable.
        assert_eq!(
            run.shown(&repo, &later, "later.txt").unwrap().unwrap(),
            "later"
        );
        let missing = run.shown(&repo, &later, "absent.txt").unwrap().unwrap_err();
        assert!(missing.contains("absent.txt"), "{missing}");
        assert!(missing.contains("does not exist"), "{missing}");
        // A revision the remote does not have fails instead of being trusted.
        let unknown = "0".repeat(later.len());
        assert!(run.advance(&repo, &unknown).is_err());
        assert_eq!(run.base(&repo).unwrap(), later);
        assert_eq!(run.round_trips(), (0, 3));
    }

    // An HTTP `200` without a body, which Git reads as a remote without
    // refs, is no answer to the run: it does not hold the shared branch,
    // which the remote has, and it would hold no binding either. It is asked
    // again as a remote that could not be reached would be, and then
    // refused. The fetch of the shared branch fails. The test runs in a
    // process of its own.
    #[test]
    fn an_empty_http_answer_is_no_answer_and_fails_the_fetch_of_the_shared_branch() {
        use crate::git::empty_answer::{Remote, apart};

        if !apart!() {
            return;
        }
        let (_temp, repo, _log) = fixture();
        let run = PurgeRun::new(&repo).unwrap();
        assert_eq!(run.fresh_refs(&repo).unwrap().len(), 1);
        let Some(empty) = Remote::empty(&repo) else {
            return;
        };
        empty.answer_for(&repo, "origin");
        let refused = |error: Error| {
            assert!(error.is_transient(), "{error:?}");
            let error = error.to_string();
            assert!(
                error.contains(
                    "Git remote \"origin\" answered a listing of its refs without the shared branch \"main\""
                ),
                "{error}"
            );
        };
        refused(run.fresh_refs(&repo).unwrap_err());
        assert_eq!(run.round_trips(), (2, 0));
        let served = empty.served();
        assert!(served > GIT_NETWORK_RETRIES, "{served}");
        // The refusal left no answer behind for a later reader.
        refused(run.known_refs(&repo).unwrap_err());
        assert_eq!(run.round_trips(), (3, 0));
        let error = run.base(&repo).unwrap_err();
        assert!(error.is_transient());
        assert!(
            error.to_string().contains("couldn't find remote ref"),
            "{error}"
        );
        assert_eq!(run.round_trips(), (3, 1));
    }
}
