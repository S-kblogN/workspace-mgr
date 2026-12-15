use super::*;
use std::cell::RefCell;
use std::path::PathBuf;

#[derive(Clone)]
struct Version {
    value: Value,
    body: Vec<u8>,
}
#[derive(Default)]
struct State {
    versions: Vec<Version>,
    uploads: BTreeMap<String, Value>,
    calls: Vec<(String, Value)>,
    counts: BTreeMap<String, usize>,
    fail: BTreeMap<String, usize>,
    lose: BTreeMap<String, usize>,
    reject: BTreeMap<String, String>,
    /// In-invocation copy retries. Zero, the default here, leaves a failed
    /// copy interrupted so a test can cancel it or resume it in a later call.
    copy_retries: usize,
    /// Versions copied at once; one keeps every copy on the sequential path.
    copy_workers: usize,
    /// These calls of `copy_object` are applied and then get no answer.
    lose_copies: BTreeSet<usize>,
    /// This call of `copy_object` is refused for good and not applied.
    refuse_copy: Option<usize>,
    /// Every call of this operation is answered 503 and not applied.
    busy_always: Option<String>,
    /// Every `copy_object` must find its version journaled as started.
    require_started: Option<PathBuf>,
    /// How many requests each `copy_objects` call carried.
    batches: Vec<usize>,
    /// Every call of this operation fails before it is applied.
    fail_always: Option<String>,
    /// The nth call of the operation is answered 503 and not applied.
    busy: BTreeMap<String, usize>,
    /// The nth call of the operation gets no answer, and the provider applies
    /// it only when the given number of later version listings has begun.
    late: BTreeMap<String, (usize, usize)>,
    landing: Option<(usize, String, Value)>,
    page: usize,
    conditional_error: Option<String>,
    rejected_header: Option<String>,
    versioning: Option<String>,
    remove_claim_after: Option<(String, String, String)>,
    require_fenced_journal: Option<PathBuf>,
}
struct Memory {
    state: RefCell<State>,
    b2: bool,
}
fn provider(code: &str) -> S3Error {
    S3Error {
        status: None,
        code: code.to_owned(),
        message: "isolated fixture".to_owned(),
        header: None,
        details: Value::Null,
        request: None,
        undelivered: false,
    }
}
impl Memory {
    fn new() -> Self {
        Self {
            state: RefCell::new(State {
                page: 1000,
                ..State::default()
            }),
            b2: false,
        }
    }
    fn add(
        &self,
        object: &str,
        version: &str,
        body: &[u8],
        marker: bool,
        size: Option<u64>,
        properties: Value,
    ) {
        let mut state = self.state.borrow_mut();
        for row in &mut state.versions {
            if row.value["Key"] == object {
                row.value["IsLatest"] = false.into();
            }
        }
        let mut value = json!({"Key":object,"VersionId":version,"IsLatest":true,"delete_marker":marker,
            "LastModified":format!("2026-07-02T00:00:{:02}+00:00",state.versions.len()+1),"Size":size.unwrap_or(body.len() as u64),
            "ETag":format!("\"{}\"",encode_lower(Md5::digest(body))),"Metadata":{},"TagSet":[]});
        if let Some(properties) = properties.as_object() {
            for (name, property) in properties {
                value[name] = property.clone();
            }
        }
        state.versions.push(Version {
            value,
            body: body.to_vec(),
        });
    }
    fn source(&self, object: &str, version: &str, body: &[u8], marker: bool) {
        self.add(
            &format!("storage/task/{object}"),
            version,
            body,
            marker,
            None,
            Value::Null,
        );
    }
    fn versions(&self, prefix: &str) -> Vec<Version> {
        self.state
            .borrow()
            .versions
            .iter()
            .filter(|row| row.value["Key"].as_str().unwrap().starts_with(prefix))
            .cloned()
            .collect()
    }
    fn count(&self, method: &str) -> usize {
        *self.state.borrow().counts.get(method).unwrap_or(&0)
    }
    fn copy_properties(&self, args: &Value) -> std::result::Result<Value, S3Error> {
        let mut properties = args.clone();
        if self.b2 {
            let mut metadata = Map::new();
            for (name, value) in args["Metadata"].as_object().into_iter().flatten() {
                if name.len() > 50 {
                    let mut error = provider("InvalidRequest");
                    error.status = Some(400);
                    error.message = format!("File info name too long: {name}");
                    return Err(error);
                }
                metadata.insert(name.to_ascii_lowercase(), value.clone());
            }
            properties["Metadata"] = metadata.into();
        }
        Ok(properties)
    }
    fn response(
        &self,
        method: &str,
        args: &Value,
        body: Option<&[u8]>,
    ) -> std::result::Result<S3Response, S3Error> {
        let value = match method {
            "get_bucket_versioning" => {
                json!({"Status":self.state.borrow().versioning.as_deref().unwrap_or("Enabled")})
            }
            "list_object_versions" => {
                let mut versions = self.versions(args["Prefix"].as_str().unwrap());
                versions.sort_by(|left, right| {
                    left.value["Key"]
                        .as_str()
                        .cmp(&right.value["Key"].as_str())
                        .then_with(|| {
                            right.value["LastModified"]
                                .as_str()
                                .cmp(&left.value["LastModified"].as_str())
                        })
                });
                let start = if args["KeyMarker"].is_string() {
                    versions
                        .iter()
                        .position(|row| {
                            row.value["Key"] == args["KeyMarker"]
                                && row.value["VersionId"] == args["VersionIdMarker"]
                        })
                        .unwrap()
                        + 1
                } else {
                    0
                };
                let end = (start + self.state.borrow().page).min(versions.len());
                let mut result =
                    json!({"Versions":[],"DeleteMarkers":[],"IsTruncated":end<versions.len()});
                for row in &versions[start..end] {
                    let section = if row.value["delete_marker"] == true {
                        "DeleteMarkers"
                    } else {
                        "Versions"
                    };
                    result[section]
                        .as_array_mut()
                        .unwrap()
                        .push(row.value.clone());
                }
                if end < versions.len() {
                    result["NextKeyMarker"] = versions[end - 1].value["Key"].clone();
                    result["NextVersionIdMarker"] = versions[end - 1].value["VersionId"].clone();
                }
                result
            }
            "list_multipart_uploads" => {
                let state = self.state.borrow();
                let uploads = state
                    .uploads
                    .iter()
                    .filter(|(_, row)| {
                        row["Key"]
                            .as_str()
                            .unwrap()
                            .starts_with(args["Prefix"].as_str().unwrap())
                    })
                    .map(|(id, row)| json!({"Key":row["Key"],"UploadId":id}))
                    .collect::<Vec<_>>();
                let start = if args["KeyMarker"].is_string() {
                    uploads
                        .iter()
                        .position(|row| {
                            row["Key"] == args["KeyMarker"]
                                && row["UploadId"] == args["UploadIdMarker"]
                        })
                        .unwrap()
                        + 1
                } else {
                    0
                };
                let end = (start + state.page).min(uploads.len());
                let mut result =
                    json!({"Uploads":uploads[start..end],"IsTruncated":end<uploads.len()});
                if end < uploads.len() {
                    result["NextKeyMarker"] = uploads[end - 1]["Key"].clone();
                    result["NextUploadIdMarker"] = uploads[end - 1]["UploadId"].clone();
                }
                result
            }
            "head_object" | "get_object" | "get_object_tagging" => {
                let state = self.state.borrow();
                let row = state
                    .versions
                    .iter()
                    .find(|row| {
                        row.value["Key"] == args["Key"]
                            && row.value["VersionId"] == args["VersionId"]
                            && row.value["delete_marker"] != true
                    })
                    .ok_or_else(|| provider("NoSuchVersion"))?;
                if method == "get_object" {
                    return Ok(S3Response {
                        value: row.value.clone(),
                        body: row.body.clone(),
                    });
                }
                if method == "get_object_tagging" {
                    json!({"TagSet":row.value["TagSet"]})
                } else {
                    let mut value = row.value.clone();
                    value["ContentLength"] = value["Size"].clone();
                    value
                }
            }
            "copy_object" => {
                let source = {
                    let state = self.state.borrow();
                    state
                        .versions
                        .iter()
                        .find(|row| {
                            row.value["Key"] == args["CopySource"]["Key"]
                                && row.value["VersionId"] == args["CopySource"]["VersionId"]
                        })
                        .cloned()
                        .unwrap()
                };
                assert_eq!(source.value["ETag"], args["CopySourceIfMatch"]);
                let version = format!("copied-{}", self.state.borrow().versions.len());
                let mut properties = self.copy_properties(args)?;
                properties["TagSet"] = source.value["TagSet"].clone();
                self.add(
                    args["Key"].as_str().unwrap(),
                    &version,
                    &source.body,
                    false,
                    source.value["Size"].as_u64(),
                    properties,
                );
                let row = self.state.borrow().versions.last().unwrap().value.clone();
                json!({"VersionId":version,"CopyObjectResult":{"ETag":row["ETag"],"LastModified":row["LastModified"]}})
            }
            "delete_object" => {
                if let Some(version) = args["VersionId"].as_str() {
                    assert!(!args["Key"].as_str().unwrap().starts_with("storage/task/"));
                    let mut state = self.state.borrow_mut();
                    state.versions.retain(|row| {
                        row.value["Key"] != args["Key"] || row.value["VersionId"] != version
                    });
                    if let Some(row) = state
                        .versions
                        .iter_mut()
                        .rev()
                        .find(|row| row.value["Key"] == args["Key"])
                    {
                        row.value["IsLatest"] = true.into();
                    }
                    json!({"VersionId":version})
                } else {
                    let version = format!("marker-{}", self.state.borrow().versions.len());
                    self.add(
                        args["Key"].as_str().unwrap(),
                        &version,
                        b"",
                        true,
                        None,
                        Value::Null,
                    );
                    json!({"VersionId":version,"DeleteMarker":true})
                }
            }
            "put_object" => {
                if args["IfNoneMatch"] == "*" {
                    let state = self.state.borrow();
                    if let Some(code) = &state.conditional_error {
                        let mut error = provider(code);
                        error.header = state.rejected_header.as_deref().map(Box::from);
                        return Err(error);
                    }
                    if state.versions.iter().any(|row| {
                        row.value["Key"] == args["Key"]
                            && row.value["IsLatest"] == true
                            && row.value["delete_marker"] != true
                    }) {
                        return Err(provider("PreconditionFailed"));
                    }
                }
                let body = body.unwrap();
                assert_eq!(
                    args["ContentMD5"],
                    base64::engine::general_purpose::STANDARD.encode(Md5::digest(body))
                );
                let version = format!("registry-{}", self.state.borrow().versions.len());
                self.add(
                    args["Key"].as_str().unwrap(),
                    &version,
                    body,
                    false,
                    None,
                    args.clone(),
                );
                json!({"VersionId":version})
            }
            "create_multipart_upload" => {
                let upload = format!("upload-{}", self.count(method));
                let properties = self.copy_properties(args)?;
                self.state
                    .borrow_mut()
                    .uploads
                    .insert(upload.clone(), properties);
                json!({"UploadId":upload})
            }
            "upload_part_copy" => {
                let mut state = self.state.borrow_mut();
                let row = state
                    .uploads
                    .get_mut(args["UploadId"].as_str().unwrap())
                    .unwrap();
                row["CopySource"] = args["CopySource"].clone();
                json!({"CopyPartResult":{"ETag":format!("\"part-{}\"",args["PartNumber"])}})
            }
            "complete_multipart_upload" => {
                let upload = self
                    .state
                    .borrow_mut()
                    .uploads
                    .remove(args["UploadId"].as_str().unwrap())
                    .ok_or_else(|| provider("NoSuchUpload"))?;
                let source = {
                    let state = self.state.borrow();
                    state
                        .versions
                        .iter()
                        .find(|row| {
                            row.value["Key"] == upload["CopySource"]["Key"]
                                && row.value["VersionId"] == upload["CopySource"]["VersionId"]
                        })
                        .cloned()
                        .unwrap()
                };
                let mut properties = upload.clone();
                let tags = url::form_urlencoded::parse(
                    upload["Tagging"].as_str().unwrap_or("").as_bytes(),
                )
                .map(|(name, value)| json!({"Key":name,"Value":value}))
                .collect::<Vec<_>>();
                properties["TagSet"] = tags.into();
                properties["ETag"] = "\"multipart-etag\"".into();
                let version = format!("copied-{}", self.state.borrow().versions.len());
                self.add(
                    args["Key"].as_str().unwrap(),
                    &version,
                    &source.body,
                    false,
                    source.value["Size"].as_u64(),
                    properties,
                );
                json!({"VersionId":version,"ETag":"\"multipart-etag\""})
            }
            "abort_multipart_upload" => {
                if self
                    .state
                    .borrow_mut()
                    .uploads
                    .remove(args["UploadId"].as_str().unwrap())
                    .is_none()
                {
                    return Err(provider("NoSuchUpload"));
                }
                json!({})
            }
            _ => panic!("unsupported isolated fixture operation {method}"),
        };
        Ok(S3Response {
            value,
            body: Vec::new(),
        })
    }
}
impl Storage for Memory {
    fn call(
        &self,
        method: &str,
        args: &Value,
        body: Option<&[u8]>,
    ) -> std::result::Result<S3Response, S3Error> {
        assert_eq!(args["Bucket"], "fixture");
        if matches!(
            method,
            "copy_object"
                | "create_multipart_upload"
                | "upload_part_copy"
                | "complete_multipart_upload"
                | "abort_multipart_upload"
                | "delete_object"
                | "put_object"
                | "put_object_tagging"
        ) && let Some(path) = &self.state.borrow().require_fenced_journal
        {
            let private: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
            assert_eq!(
                private["schema_version"], 2,
                "private fence must precede {method}"
            );
        }
        {
            let mut state = self.state.borrow_mut();
            state.calls.push((method.to_owned(), args.clone()));
            let count = state.counts.entry(method.to_owned()).or_default();
            *count += 1;
        }
        if method == "list_object_versions" {
            let due = {
                let mut state = self.state.borrow_mut();
                match &mut state.landing {
                    Some((listings, _, _)) if *listings > 1 => {
                        *listings -= 1;
                        None
                    }
                    Some(_) => state.landing.take(),
                    None => None,
                }
            };
            if let Some((_, operation, arguments)) = due {
                self.response(&operation, &arguments, None)?;
            }
        }
        if self.state.borrow().fail.get(method) == Some(&self.count(method))
            || self.state.borrow().fail_always.as_deref() == Some(method)
        {
            return Err(provider("TransportError"));
        }
        if self.state.borrow().busy.get(method) == Some(&self.count(method))
            || self.state.borrow().busy_always.as_deref() == Some(method)
        {
            let mut error = provider("ServiceUnavailable");
            error.status = Some(503);
            return Err(error);
        }
        let late = self.state.borrow().late.get(method).copied();
        if let Some((call, listings)) = late
            && call == self.count(method)
        {
            self.state.borrow_mut().landing = Some((listings, method.to_owned(), args.clone()));
            return Err(provider("TransportError"));
        }
        if let Some(code) = self.state.borrow().reject.get(method) {
            let mut error = provider(code);
            error.status = Some(404);
            return Err(error);
        }
        if method == "copy_object"
            && let Some(path) = &self.state.borrow().require_started
        {
            let private: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
            let row = private["versions"]
                .as_array()
                .unwrap()
                .iter()
                .find(|row| {
                    args["Key"]
                        .as_str()
                        .unwrap()
                        .ends_with(row["destination_object"].as_str().unwrap())
                        && row["source_version_id"] == args["CopySource"]["VersionId"]
                })
                .expect("a copy must be of a journaled version");
            assert_eq!(
                row["started"], true,
                "a copy must be journaled before it is sent"
            );
            assert!(row["destination_version_id"].is_null());
        }
        if method == "copy_object" && self.state.borrow().refuse_copy == Some(self.count(method)) {
            let mut error = provider("AccessDenied");
            error.status = Some(403);
            return Err(error);
        }
        let result = self.response(method, args, body)?;
        if method == "copy_object"
            && self
                .state
                .borrow()
                .lose_copies
                .contains(&self.count(method))
        {
            return Err(provider("TransportError"));
        }
        if let Some((after, remote, reference)) = self
            .state
            .borrow()
            .remove_claim_after
            .as_ref()
            .filter(|(after, _, _)| after == method)
        {
            let _ = after;
            process::run(
                "git",
                ["--git-dir", remote, "update-ref", "-d", reference],
                Path::new("/"),
            )
            .unwrap();
        }
        if self.state.borrow().lose.get(method) == Some(&self.count(method)) {
            return Err(provider("TransportError"));
        }
        Ok(result)
    }
    fn bucket(&self) -> &str {
        "fixture"
    }
    fn prefix(&self) -> &str {
        "storage"
    }
    fn b2(&self) -> bool {
        self.b2
    }
    fn copy_retries(&self) -> usize {
        self.state.borrow().copy_retries
    }
    fn copy_workers(&self) -> usize {
        self.state.borrow().copy_workers.max(1)
    }
    fn copy_objects(
        &self,
        requests: &[(Value, Duration)],
    ) -> Result<Vec<std::result::Result<S3Response, S3Error>>> {
        self.state.borrow_mut().batches.push(requests.len());
        Ok(requests
            .iter()
            .map(|(args, bound)| self.call_within("copy_object", args, None, *bound))
            .collect())
    }
}

#[test]
fn immutable_archive_reads_overlap_with_a_bounded_worker_count_and_keep_request_order() {
    use std::sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    };
    struct ConcurrentReads {
        memory: Mutex<Memory>,
        active: AtomicUsize,
        peak: AtomicUsize,
    }
    impl Storage for ConcurrentReads {
        fn call(
            &self,
            operation: &str,
            args: &Value,
            body: Option<&[u8]>,
        ) -> std::result::Result<S3Response, S3Error> {
            let active = self.active.fetch_add(1, Ordering::SeqCst) + 1;
            self.peak.fetch_max(active, Ordering::SeqCst);
            thread::sleep(Duration::from_millis(3));
            let result = self.memory.lock().unwrap().call(operation, args, body);
            self.active.fetch_sub(1, Ordering::SeqCst);
            result
        }
        fn bucket(&self) -> &str {
            "fixture"
        }
        fn prefix(&self) -> &str {
            "storage"
        }
        fn b2(&self) -> bool {
            false
        }
    }
    let memory = Memory::new();
    let requests = (0..33)
        .map(|index| {
            let object = format!("storage/archive/object-{index}");
            let version = format!("version-{index}");
            memory.add(
                &object,
                &version,
                format!("{{\"receipt\":{index}}}").as_bytes(),
                false,
                None,
                Value::Null,
            );
            json!({"Bucket":"fixture","Key":object,"VersionId":version})
        })
        .collect::<Vec<_>>();
    let store = ConcurrentReads {
        memory: Mutex::new(memory),
        active: AtomicUsize::new(0),
        peak: AtomicUsize::new(0),
    };
    let heads = parallel_heads(&store, &requests).unwrap();
    for (request, head) in requests.iter().zip(heads) {
        assert_eq!(head["VersionId"], request["VersionId"]);
    }
    assert!((2..=HEAD_WORKERS).contains(&store.peak.load(Ordering::SeqCst)));
    store.peak.store(0, Ordering::SeqCst);
    let receipts = parallel_registries(&store, &requests, READ_WORKERS).unwrap();
    for (index, receipt) in receipts.into_iter().enumerate() {
        assert_eq!(receipt["receipt"], index);
    }
    assert!((2..=READ_WORKERS).contains(&store.peak.load(Ordering::SeqCst)));
    store.peak.store(0, Ordering::SeqCst);
    parallel_registries(&store, &requests, 2).unwrap();
    assert_eq!(store.peak.load(Ordering::SeqCst), 2);
    store
        .memory
        .lock()
        .unwrap()
        .state
        .borrow_mut()
        .fail
        .insert("head_object".to_owned(), 38);
    assert!(parallel_heads(&store, &requests).is_err());
    assert_eq!(store.active.load(Ordering::SeqCst), 0);
    assert!(store.memory.lock().unwrap().count("head_object") <= 66);
    // A failed HEAD ends a long inventory: the requests in flight finish and
    // no worker takes another one.
    let long = requests
        .iter()
        .cycle()
        .take(330)
        .cloned()
        .collect::<Vec<_>>();
    let before = store.memory.lock().unwrap().count("head_object");
    store
        .memory
        .lock()
        .unwrap()
        .state
        .borrow_mut()
        .fail
        .insert("head_object".to_owned(), before + 5);
    assert!(parallel_heads(&store, &long).is_err());
    assert_eq!(store.active.load(Ordering::SeqCst), 0);
    let sent = store.memory.lock().unwrap().count("head_object") - before;
    assert!(
        (5..=5 + 2 * HEAD_WORKERS).contains(&sent),
        "{sent} of {} requests were sent after the fifth failed",
        long.len()
    );
    // Several inventories verified at once share one bound.
    store
        .memory
        .lock()
        .unwrap()
        .state
        .borrow_mut()
        .fail
        .remove("head_object");
    store.peak.store(0, Ordering::SeqCst);
    thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| parallel_heads(&store, &requests).unwrap());
        }
    });
    assert!((2..=HEAD_WORKERS).contains(&store.peak.load(Ordering::SeqCst)));
}

struct Fixture {
    _temp: tempfile::TempDir,
    repo: GitRepo,
    remote: String,
    store: Memory,
    payload: Value,
    legacy_controls: bool,
}
impl Fixture {
    fn new() -> Self {
        Self::with_transport(false)
    }
    fn with_transport(legacy_controls: bool) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("checkout");
        fs::create_dir(&root).unwrap();
        let repo = GitRepo::at(root);
        repo.run(["init", "-q", "-b", "main"]).unwrap();
        let remote = temp.path().join("remote.git").to_str().unwrap().to_owned();
        repo.run(["init", "-q", "--bare", &remote]).unwrap();
        repo.run(["remote", "add", "origin", &remote]).unwrap();
        repo.push_shared_branch();
        fs::write(
            repo.root.join(".workspace-mgr.toml"),
            "[git]\nremote='origin'\nbranch='main'\n",
        )
        .unwrap();
        let state = crate::archive_cancel::copy_journal(&repo, "task", "2026/07/task").unwrap();
        let payload = json!({"source":"task","destination":"2026/07/task","state_path":state,"repo_path":repo.root.canonicalize().unwrap()});
        Self {
            _temp: temp,
            repo,
            remote,
            store: Memory::new(),
            payload,
            legacy_controls,
        }
    }
    fn run(&self, operation: &str) -> Result<Value> {
        execute_with(&self.store, &self.repo, operation, &self.payload)
    }
    fn reserve(&mut self) {
        let planned = self.run("plan").unwrap();
        self.payload["reservation"] = self
            .transport_proof(crate::archive_reservation::reserve(&self.repo, &planned).unwrap());
        self.payload["planned"] = planned;
    }
    fn transport_proof(&self, mut proof: Value) -> Value {
        if self.legacy_controls {
            let old = proof["oid"].as_str().unwrap();
            let body = crate::archive_git_control::read_body(&self.repo.root, old).unwrap();
            let oid = crate::archive_git_control::object_ids(&self.repo.root, &body, true)
                .unwrap()
                .legacy_blob;
            proof = self.bind_control(proof, &oid);
        }
        proof
    }
    fn bind_control(&self, mut proof: Value, oid: &str) -> Value {
        let old = proof["oid"].as_str().unwrap();
        let reference = proof["ref"].as_str().unwrap();
        let lease = format!("--force-with-lease={reference}:{old}");
        let refspec = format!("{oid}:{reference}");
        self.repo
            .run(["push", "--porcelain", &lease, "origin", &refspec])
            .unwrap();
        proof["oid"] = oid.into();
        proof
    }
    fn journal(&self) -> Value {
        load_journal(Path::new(self.payload["state_path"].as_str().unwrap()))
            .unwrap()
            .unwrap()
    }
    fn claim_registry(&self, receipt: &Value) -> Value {
        self.transport_proof(
            crate::archive_registry::coordinate(&self.repo, receipt, true).unwrap(),
        )
    }
    fn registry(&self, operation: &str, receipt: &Value, proof: &Value) -> Result<Value> {
        registry_with(
            &self.store,
            &self.repo,
            operation,
            &json!({"receipt":receipt,"coordination":proof}),
        )
    }
}

#[test]
fn legacy_and_commit_controls_keep_copy_retry_registry_idempotence_and_cancel() {
    for legacy in [false, true] {
        let mut fixture = Fixture::with_transport(legacy);
        fixture.store.source("data", "source", b"payload", false);
        fixture.store.source("data", "marker", b"", true);
        fixture.reserve();
        let proof = &fixture.payload["reservation"];
        let oid = proof["oid"].as_str().unwrap();
        assert_eq!(
            fixture
                .repo
                .run(["cat-file", "-t", oid])
                .unwrap()
                .stdout
                .trim(),
            if legacy { "blob" } else { "commit" }
        );
        let body = crate::archive_git_control::read_body(&fixture.repo.root, oid).unwrap();
        assert_eq!(digest(body.as_bytes()), proof["descriptor_sha256"]);
        let receipt = fixture.run("copy").unwrap();
        let copies = fixture.store.count("copy_object");
        assert_eq!(fixture.run("copy").unwrap(), receipt);
        assert_eq!(fixture.store.count("copy_object"), copies);
        let proof = fixture.claim_registry(&receipt);
        let oid = proof["oid"].as_str().unwrap();
        assert_eq!(
            fixture
                .repo
                .run(["cat-file", "-t", oid])
                .unwrap()
                .stdout
                .trim(),
            if legacy { "blob" } else { "commit" }
        );
        assert_eq!(
            crate::archive_git_control::read_body(&fixture.repo.root, oid)
                .unwrap()
                .as_bytes(),
            canonical(&receipt).unwrap()
        );
        assert_eq!(
            fixture.registry("publish", &receipt, &proof).unwrap()["status"],
            "published"
        );
        assert_eq!(
            fixture.registry("publish", &receipt, &proof).unwrap()["status"],
            "unchanged"
        );
        assert_eq!(fixture.store.count("put_object"), 1);
        fixture.registry("cancel", &receipt, &proof).unwrap();
        fixture.run("cancel").unwrap();
        assert!(fixture.store.versions("storage/2026/07/task/").is_empty());
        assert_eq!(fixture.store.versions("storage/task/").len(), 2);
    }
}

fn malformed_control(repo: &GitRepo, body: &str, shape: &str) -> String {
    let objects = crate::archive_git_control::object_ids(&repo.root, body, true).unwrap();
    let mut commit = repo
        .run(["cat-file", "commit", &objects.commit])
        .unwrap()
        .stdout;
    let tree = commit
        .lines()
        .next()
        .unwrap()
        .strip_prefix("tree ")
        .unwrap()
        .to_owned();
    match shape {
        "parent" => {
            commit = commit.replacen('\n', &format!("\nparent {}\n", objects.commit), 1);
        }
        "metadata" => {
            commit = commit.replacen("author ", "author Another owner ", 1);
        }
        "message" => commit.push('\n'),
        "extra-path" | "mode" | "path" => {
            let mut entries = repo.run(["ls-tree", &tree]).unwrap().stdout;
            match shape {
                "extra-path" => entries.push_str(&format!(
                    "100644 blob {}\tother-control.json\n",
                    objects.legacy_blob
                )),
                "mode" => entries = entries.replacen("100644", "100755", 1),
                "path" => {
                    entries = entries.replace(
                        crate::archive_git_control::FILE_NAME,
                        "another-control.json",
                    )
                }
                _ => unreachable!(),
            }
            let written = process::run_with(
                "git",
                ["mktree"],
                &repo.root,
                &BTreeMap::new(),
                Some(&entries),
                true,
            )
            .unwrap();
            commit = commit.replacen(
                &format!("tree {tree}"),
                &format!("tree {}", written.stdout.trim()),
                1,
            );
        }
        _ => unreachable!(),
    }
    process::run_with(
        "git",
        ["hash-object", "-w", "-t", "commit", "--stdin"],
        &repo.root,
        &BTreeMap::new(),
        Some(&commit),
        true,
    )
    .unwrap()
    .stdout
    .trim()
    .to_owned()
}

#[test]
fn noncanonical_control_commits_cannot_authorize_copy_publish_or_cancel() {
    for shape in [
        "parent",
        "metadata",
        "message",
        "extra-path",
        "mode",
        "path",
    ] {
        let mut fixture = Fixture::new();
        fixture.store.source("data", "source", b"payload", false);
        fixture.reserve();
        let proof = fixture.payload["reservation"].clone();
        let body = crate::archive_git_control::read_body(
            &fixture.repo.root,
            proof["oid"].as_str().unwrap(),
        )
        .unwrap();
        let oid = malformed_control(&fixture.repo, &body, shape);
        fixture.payload["reservation"] = fixture.bind_control(proof, &oid);
        assert!(fixture.run("copy").is_err(), "copy accepted {shape}");
        assert_eq!(fixture.store.count("copy_object"), 0, "{shape}");
        assert_eq!(fixture.store.count("put_object"), 0, "{shape}");
        assert_eq!(fixture.store.count("delete_object"), 0, "{shape}");

        let mut fixture = Fixture::new();
        fixture.store.source("data", "source", b"payload", false);
        fixture.reserve();
        let receipt = fixture.run("copy").unwrap();
        let proof = fixture.claim_registry(&receipt);
        let body = String::from_utf8(canonical(&receipt).unwrap()).unwrap();
        let oid = malformed_control(&fixture.repo, &body, shape);
        let proof = fixture.bind_control(proof, &oid);
        assert!(
            fixture.registry("publish", &receipt, &proof).is_err(),
            "publish accepted {shape}"
        );
        assert!(
            fixture.registry("cancel", &receipt, &proof).is_err(),
            "cancel accepted {shape}"
        );
        assert_eq!(fixture.store.count("put_object"), 0, "{shape}");
        assert_eq!(fixture.store.count("delete_object"), 0, "{shape}");
    }
}

#[test]
fn both_control_transports_require_original_raw_body_and_private_journal() {
    for legacy in [false, true] {
        let mut fixture = Fixture::with_transport(legacy);
        fixture.store.source("data/雪", "source", b"payload", false);
        fixture.reserve();
        let proof = fixture.payload["reservation"].clone();
        let state_path = Path::new(proof["state_path"].as_str().unwrap());
        let original = fs::read(state_path).unwrap();
        let mut state: Value = serde_json::from_slice(&original).unwrap();
        state["attempt_nonce"] = "foreign private owner".into();
        fs::write(state_path, serde_json::to_vec(&state).unwrap()).unwrap();
        assert!(
            fixture
                .run("copy")
                .unwrap_err()
                .to_string()
                .contains("private journal")
        );
        fs::write(state_path, original).unwrap();
        let body = crate::archive_git_control::read_body(
            &fixture.repo.root,
            proof["oid"].as_str().unwrap(),
        )
        .unwrap();
        let formatted =
            serde_json::to_string_pretty(&serde_json::from_str::<Value>(&body).unwrap()).unwrap();
        let objects =
            crate::archive_git_control::object_ids(&fixture.repo.root, &formatted, true).unwrap();
        let oid = if legacy {
            objects.legacy_blob
        } else {
            objects.commit
        };
        fixture.payload["reservation"] = fixture.bind_control(proof, &oid);
        assert!(
            fixture
                .run("copy")
                .unwrap_err()
                .to_string()
                .contains("differs from its descriptor")
        );
        assert_eq!(fixture.store.count("copy_object"), 0);

        let mut fixture = Fixture::with_transport(legacy);
        fixture.store.source("data/雪", "source", b"payload", false);
        fixture.reserve();
        let receipt = fixture.run("copy").unwrap();
        let proof = fixture.claim_registry(&receipt);
        let mut other_owner = proof.clone();
        other_owner["transaction_id"] = "another-private-owner".into();
        assert!(
            fixture
                .registry("publish", &receipt, &other_owner)
                .unwrap_err()
                .to_string()
                .contains("private copy transaction")
        );
        let formatted = serde_json::to_string_pretty(&receipt).unwrap();
        let objects =
            crate::archive_git_control::object_ids(&fixture.repo.root, &formatted, true).unwrap();
        let oid = if legacy {
            objects.legacy_blob
        } else {
            objects.commit
        };
        let proof = fixture.bind_control(proof, &oid);
        assert!(
            fixture
                .registry("publish", &receipt, &proof)
                .unwrap_err()
                .to_string()
                .contains("differs from its receipt")
        );
        assert!(fixture.registry("cancel", &receipt, &proof).is_err());
        assert_eq!(fixture.store.count("put_object"), 0);
        assert_eq!(fixture.store.count("delete_object"), 0);
    }
}

#[test]
fn complete_history_preserves_null_versions_retired_keys_markers_and_flat_suffixes() {
    let mut fixture = Fixture::new();
    fixture.store.state.borrow_mut().page = 1;
    fixture
        .store
        .source("data//literal/./file", "null", b"first", false);
    fixture
        .store
        .source("data//literal/./file", "gone", b"", true);
    fixture
        .store
        .source("data//literal/./file", "latest", b"last", false);
    fixture.store.source("retired", "retired", b"", true);
    fixture.reserve();
    let receipt = fixture.run("copy").unwrap();
    assert_eq!(rows(&receipt).unwrap().len(), 4);
    assert_eq!(receipt["status"], "copied");
    assert_eq!(receipt["schema_version"], 1);
    assert_eq!(fixture.journal()["schema_version"], 2);
    assert_eq!(public_receipt(&fixture.journal(), None).unwrap(), receipt);
    assert_eq!(
        crate::archive_reservation::normalized_receipt(&fixture.journal()).unwrap()["schema_version"],
        1
    );
    assert_eq!(fixture.store.versions("storage/task/").len(), 4);
    assert_eq!(fixture.store.versions("storage/2026/07/task/").len(), 4);
    fixture.run("verify").unwrap();
    let preview = fixture.run("cancel-preview").unwrap();
    assert_eq!(preview["delete_versions"].as_array().unwrap().len(), 4);
    fixture.run("cancel").unwrap();
    assert!(fixture.store.versions("storage/2026/07/task/").is_empty());
    assert_eq!(fixture.store.versions("storage/task/").len(), 4);
}

#[test]
fn renamed_task_history_verification_keeps_exact_copies_after_later_publications() {
    let (mut fixture, receipt) = renamed_history_fixture();
    fixture.store.add(
        "storage/20260702-123456-renamed/data",
        "later",
        b"updated payload",
        false,
        None,
        Value::Null,
    );
    fixture.store.add(
        "storage/20260702-123456-renamed/new",
        "new-file",
        b"new payload",
        false,
        None,
        Value::Null,
    );
    let context = receipt_context(&receipt);
    assert!(verify_history_with(&fixture.store, &context, &mut receipt.clone()).is_err());
    verify_receipt_history_with(&fixture.store, &context, &mut receipt.clone()).unwrap();
    fixture.payload["receipt"] = receipt.clone();
    let verified = fixture.run("verify").unwrap();
    assert_eq!(verified["migration_kind"], "task-rename");
    assert_eq!(rows(&verified).unwrap().len(), 2);
    // Private copy retries retain strict complete destination ownership.
    assert!(fixture.run("copy").is_err());
}

#[test]
fn renamed_task_subset_verification_still_requires_every_copied_version_and_marker() {
    for marker in [false, true] {
        let (fixture, receipt) = renamed_history_fixture();
        let removed = rows(&receipt)
            .unwrap()
            .iter()
            .find(|row| row["delete_marker"] == marker)
            .unwrap()["destination_version_id"]
            .clone();
        fixture.store.state.borrow_mut().versions.retain(|row| {
            !(row.value["Key"]
                .as_str()
                .unwrap()
                .starts_with("storage/20260702-123456-renamed/")
                && row.value["VersionId"] == removed)
        });
        assert!(
            verify_receipt_history_with(
                &fixture.store,
                &receipt_context(&receipt),
                &mut receipt.clone()
            )
            .unwrap_err()
            .to_string()
            .contains("lost a previously copied")
        );
    }
}

fn renamed_history_fixture() -> (Fixture, Value) {
    let mut fixture = Fixture::new();
    let source = "20260702-123456-original";
    let destination = "20260702-123456-renamed";
    fixture.payload["source"] = source.into();
    fixture.payload["destination"] = destination.into();
    fixture.payload["state_path"] =
        crate::archive_cancel::copy_journal(&fixture.repo, source, destination)
            .unwrap()
            .to_string_lossy()
            .to_string()
            .into();
    fixture.store.add(
        &format!("storage/{source}/data"),
        "original",
        b"payload",
        false,
        None,
        Value::Null,
    );
    fixture.store.add(
        &format!("storage/{source}/retired"),
        "marker",
        b"",
        true,
        None,
        Value::Null,
    );
    fixture.reserve();
    let mut receipt = fixture.run("copy").unwrap();
    receipt["migration_kind"] = "task-rename".into();
    receipt["task_id"] = source.into();
    (fixture, receipt)
}

#[test]
fn raw_rename_discriminator_cannot_relax_invalid_migration_identity() {
    let (fixture, receipt) = renamed_history_fixture();
    for (field, value) in [
        ("migration_kind", "unknown-migration"),
        ("task_id", "20260703-123456-foreign"),
        ("task_id", "not-a-task-id"),
    ] {
        let mut invalid = receipt.clone();
        invalid[field] = value.into();
        assert!(
            verify_receipt_history_with(
                &fixture.store,
                &receipt_context(&invalid),
                &mut invalid.clone()
            )
            .is_err()
        );
        assert!(validate_registry_receipt(&fixture.store, &invalid).is_err());
    }
    let mut unrelated_archive = fixture.journal();
    unrelated_archive["source"] = "task".into();
    unrelated_archive["destination"] = "2026/07/task".into();
    unrelated_archive["migration_kind"] = "task-rename".into();
    unrelated_archive["task_id"] = "task".into();
    assert!(validated_rename_receipt(&unrelated_archive).is_err());
}

#[test]
fn legacy_copy_retry_and_cancel_fence_0_6_without_changing_the_public_receipt() {
    let mut fixture = Fixture::new();
    fixture
        .store
        .source("data", "payload-version", b"payload", false);
    fixture.store.source("data", "marker-version", b"", true);
    fixture.reserve();
    let receipt = fixture.run("copy").unwrap();
    let mut legacy = fixture.journal();
    legacy["schema_version"] = 1.into();
    let state = Path::new(fixture.payload["state_path"].as_str().unwrap());
    fs::write(state, canonical(&legacy).unwrap()).unwrap();
    let before = fs::read(state).unwrap();
    fixture.run("cancel-preview").unwrap();
    assert_eq!(fs::read(state).unwrap(), before);
    let copies = fixture.store.count("copy_object");
    assert_eq!(fixture.run("copy").unwrap(), receipt);
    assert_eq!(fixture.store.count("copy_object"), copies);
    let private = fixture.journal();
    assert_eq!(private["schema_version"], 2);
    // Released 0.6.0 assets/dvc_version_archive.py validates the complete
    // context, including schema_version == 1, before resuming copy.
    let mut old_context = receipt_context(&private);
    old_context["schema_version"] = private["schema_version"].clone();
    assert_ne!(
        old_context,
        context(&fixture.store, &fixture.payload).unwrap()
    );
    let proof = fixture.claim_registry(&receipt);
    fixture.registry("publish", &receipt, &proof).unwrap();
    fixture.registry("cancel", &receipt, &proof).unwrap();
    fixture.run("cancel").unwrap();
    assert!(fixture.store.versions("storage/2026/07/task/").is_empty());
    assert_eq!(fixture.store.versions("storage/task/").len(), 2);
    assert_eq!(fixture.journal()["schema_version"], 2);
}

#[test]
fn registry_withdrawal_fences_a_legacy_journal_before_deleting_exact_versions() {
    let mut fixture = Fixture::new();
    fixture.store.source("data", "source", b"payload", false);
    fixture.reserve();
    let receipt = fixture.run("copy").unwrap();
    let proof = fixture.claim_registry(&receipt);
    fixture.registry("publish", &receipt, &proof).unwrap();
    let mut legacy = fixture.journal();
    legacy["schema_version"] = 1.into();
    let state = Path::new(fixture.payload["state_path"].as_str().unwrap());
    fs::write(state, canonical(&legacy).unwrap()).unwrap();
    let preview_before = fs::read(state).unwrap();
    fixture
        .registry("cancel-preview", &receipt, &proof)
        .unwrap();
    assert_eq!(fs::read(state).unwrap(), preview_before);
    fixture.store.state.borrow_mut().require_fenced_journal = Some(state.to_owned());
    fixture.registry("cancel", &receipt, &proof).unwrap();
    assert_eq!(fixture.journal()["schema_version"], 2);
    assert!(
        registry_read_with(&fixture.store, "task")
            .unwrap()
            .is_none()
    );
    assert_eq!(fixture.store.versions("storage/task/").len(), 1);
}

#[test]
fn partial_legacy_copy_cancel_is_fenced_before_payload_and_marker_deletion() {
    let mut fixture = Fixture::new();
    fixture.store.source("data", "payload", b"payload", false);
    fixture.store.source("data", "marker", b"", true);
    fixture.reserve();
    fixture
        .store
        .state
        .borrow_mut()
        .fail
        .insert("delete_object".into(), 1);
    assert!(fixture.run("copy").is_err());
    let mut journal = fixture.journal();
    assert_eq!(journal["status"], "copying");
    journal["schema_version"] = 1.into();
    let state = Path::new(fixture.payload["state_path"].as_str().unwrap());
    fs::write(state, canonical(&journal).unwrap()).unwrap();
    fixture.store.state.borrow_mut().require_fenced_journal = Some(state.to_owned());
    fixture.run("cancel").unwrap();
    assert_eq!(fixture.journal()["schema_version"], 2);
    assert_eq!(fixture.journal()["status"], "cancelled");
    assert!(fixture.store.versions("storage/2026/07/task/").is_empty());
    assert_eq!(fixture.store.versions("storage/task/").len(), 2);
}

#[test]
fn future_private_copy_journal_fails_before_remote_copy_or_delete() {
    let mut fixture = Fixture::new();
    fixture.store.source("data", "source", b"payload", false);
    fixture.reserve();
    fixture.run("copy").unwrap();
    let mut journal = fixture.journal();
    journal["schema_version"] = 3.into();
    let state = Path::new(fixture.payload["state_path"].as_str().unwrap());
    fs::write(state, canonical(&journal).unwrap()).unwrap();
    let before = fs::read(state).unwrap();
    let copies = fixture.store.count("copy_object");
    let deletes = fixture.store.count("delete_object");
    for operation in ["copy", "cancel", "cancel-preview"] {
        assert!(
            fixture
                .run(operation)
                .unwrap_err()
                .to_string()
                .contains("unsupported schema")
        );
    }
    assert_eq!(fixture.store.count("copy_object"), copies);
    assert_eq!(fixture.store.count("delete_object"), deletes);
    assert_eq!(fs::read(state).unwrap(), before);
}

#[test]
fn copy_keeps_metadata_tags_and_all_supported_properties() {
    let mut fixture = Fixture::new();
    let mut properties =
        json!({"Metadata":{"original":"kept"},"TagSet":[{"Key":"a b","Value":"x&y"}]});
    for field in COPY_HEADERS {
        properties[field] = format!("fixture-{field}").into();
    }
    fixture.store.add(
        "storage/task/data",
        "source",
        b"payload",
        false,
        None,
        properties.clone(),
    );
    fixture.reserve();
    let receipt = fixture.run("copy").unwrap();
    let copied = fixture
        .store
        .versions("storage/2026/07/task/")
        .pop()
        .unwrap();
    for field in COPY_HEADERS {
        assert_eq!(copied.value[field], properties[field]);
    }
    assert_eq!(copied.value["Metadata"]["original"], "kept");
    assert_eq!(copied.value["TagSet"], properties["TagSet"]);
    assert_eq!(
        receipt["versions"][0]["destination_etag"],
        etag(&copied.value["ETag"]).unwrap()
    );
}

#[test]
fn b2_copy_marker_fits_file_info_limit_and_survives_response_loss_and_cancel() {
    let mut fixture = Fixture::new();
    fixture.store.b2 = true;
    let mut properties =
        json!({"Metadata":{"Original":"kept"},"TagSet":[{"Key":"a b","Value":"x&y"}]});
    for field in COPY_HEADERS {
        properties[field] = format!("fixture-{field}").into();
    }
    fixture.store.add(
        "storage/task/data",
        "source",
        b"payload",
        false,
        None,
        properties.clone(),
    );
    fixture.reserve();
    fixture
        .store
        .state
        .borrow_mut()
        .lose
        .insert("copy_object".to_owned(), 1);
    assert!(fixture.run("copy").is_err());
    let receipt = fixture.run("copy").unwrap();
    assert_eq!(fixture.store.count("copy_object"), 1);
    let copied = fixture
        .store
        .versions("storage/2026/07/task/")
        .pop()
        .unwrap();
    for field in COPY_HEADERS {
        assert_eq!(copied.value[field], properties[field]);
    }
    assert_eq!(copied.value["Metadata"]["original"], "kept");
    assert_eq!(copied.value["TagSet"], properties["TagSet"]);
    assert_eq!(copied.body, b"payload");
    let journal = fixture.journal();
    let marker = metadata_key(&journal).unwrap();
    assert_eq!(marker.len(), 50);
    assert!(marker.starts_with("wm-ac-"));
    assert!(
        marker
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
    );
    let ownership = token(&journal, &journal["versions"][0]).unwrap();
    assert_eq!(ownership.len(), 64);
    assert_eq!(copied.value["Metadata"][&marker], ownership);
    assert_eq!(copied.value["Metadata"].as_object().unwrap().len(), 2);
    assert_eq!(receipt, public_receipt(&journal, None).unwrap());
    assert!(receipt.get("metadata_key").is_none());
    let mut expected_fields = fixture.payload["planned"]
        .as_object()
        .unwrap()
        .keys()
        .cloned()
        .collect::<BTreeSet<_>>();
    expected_fields.insert("transaction_id".to_owned());
    assert_eq!(
        receipt
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect::<BTreeSet<_>>(),
        expected_fields
    );
    assert_eq!(
        fixture.run("cancel-preview").unwrap()["delete_versions"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    fixture.run("cancel").unwrap();
    assert!(fixture.store.versions("storage/2026/07/task/").is_empty());
    assert_eq!(fixture.store.versions("storage/task/").len(), 1);
}

#[test]
fn b2_metadata_fixture_rejects_legacy_names_for_copy_and_multipart_and_folds_legal_keys() {
    let mut store = Memory::new();
    store.b2 = true;
    store.source("data", "source", b"payload", false);
    let source_etag = store.versions("storage/task/")[0].value["ETag"].clone();
    for transaction in [
        "d8345e27-699d-4b8f-b2f5-b7d96367c031".to_owned(),
        "a".repeat(64),
    ] {
        let old_key = format!("workspace-mgr-archive-copy-{transaction}");
        assert!(old_key.len() > 50);
        for method in ["copy_object", "create_multipart_upload"] {
            let request = json!({"Bucket":"fixture","Key":"storage/2026/07/task/data",
                "CopySource":{"Key":"storage/task/data","VersionId":"source"},
                "CopySourceIfMatch":source_etag,"Metadata":{old_key.clone():"full-token"}});
            let error = store.call(method, &request, None).unwrap_err();
            assert_eq!(error.status, Some(400));
            assert_eq!(error.code, "InvalidRequest");
            assert_eq!(error.message, format!("File info name too long: {old_key}"));
        }
    }
    assert!(store.versions("storage/2026/07/task/").is_empty());
    assert!(store.state.borrow().uploads.is_empty());
    let metadata = json!({"Metadata":{"UPPERCASE":"full-token","x".repeat(50):"kept"}});
    let properties = store.copy_properties(&metadata).unwrap();
    assert_eq!(properties["Metadata"]["uppercase"], "full-token");
    assert!(properties["Metadata"].get("UPPERCASE").is_none());
    assert_eq!(properties["Metadata"]["x".repeat(50)], "kept");
    store.b2 = false;
    let unrestricted = json!({"Metadata":{"UPPERCASE":"full-token","x".repeat(51):"kept"}});
    assert_eq!(store.copy_properties(&unrestricted).unwrap(), unrestricted);
}

#[test]
fn compact_metadata_selector_uses_utf8_hash_and_requires_full_row_token_for_every_candidate() {
    for (transaction, expected) in [
        (
            "attempt",
            "wm-ac-c7ce66d0fb14e3c2d4d920918cc6cc7e488668b08ddd",
        ),
        (
            "研究🧬",
            "wm-ac-86c1a57711e7eb76ed22c8f6ab3dfa09be74e29666d7",
        ),
    ] {
        assert_eq!(
            metadata_key(&json!({"transaction_id":transaction})).unwrap(),
            expected
        );
        assert_eq!(expected.len(), 50);
    }
    let compact = "wm-ac-c7ce66d0fb14e3c2d4d920918cc6cc7e488668b08ddd";
    let legacy = "workspace-mgr-archive-copy-attempt";
    let owned = "a".repeat(64);
    let foreign = "b".repeat(64);
    for metadata in [
        json!({compact:owned}),
        json!({compact.to_uppercase():owned}),
        json!({legacy:owned}),
        json!({legacy.to_uppercase():owned}),
        json!({compact:owned,legacy:owned}),
        json!({compact:owned,compact.to_uppercase():owned,legacy:owned}),
    ] {
        assert!(metadata_owned(
            &json!({"Metadata":metadata}),
            compact,
            legacy,
            &owned
        ));
    }
    for metadata in [
        json!({}),
        json!({"unrelated":owned}),
        json!({compact:foreign}),
        json!({legacy:foreign}),
        json!({compact:owned,legacy:foreign}),
        json!({compact:foreign,legacy:owned}),
        json!({compact:owned,compact.to_uppercase():foreign}),
        json!({legacy:owned,legacy.to_uppercase():foreign}),
        json!({compact:owned[..44]}),
        json!({compact:1}),
    ] {
        assert!(!metadata_owned(
            &json!({"Metadata":metadata}),
            compact,
            legacy,
            &owned
        ));
    }
}

#[test]
fn source_metadata_collision_is_case_insensitive_for_both_compact_and_legacy_names() {
    let transaction = "a".repeat(64);
    let binding = json!({"transaction_id":transaction});
    for marker in [
        metadata_key(&binding).unwrap(),
        legacy_metadata_key(&binding).unwrap(),
    ] {
        for name in [marker.clone(), marker.to_uppercase()] {
            let mut fixture = Fixture::new();
            fixture.store.add(
                "storage/task/data",
                "source",
                b"payload",
                false,
                None,
                json!({"Metadata":{name.clone():"opaque source metadata"}}),
            );
            fixture.reserve();
            let mut journal = fixture.payload["planned"].clone();
            journal["status"] = "copying".into();
            journal["transaction_id"] = transaction.clone().into();
            save_journal(
                Path::new(fixture.payload["state_path"].as_str().unwrap()),
                &journal,
            )
            .unwrap();
            assert!(
                fixture
                    .run("copy")
                    .unwrap_err()
                    .to_string()
                    .contains("replace existing source metadata")
            );
            for method in ["copy_object", "create_multipart_upload", "delete_object"] {
                assert_eq!(fixture.store.count(method), 0, "source marker {name:?}");
            }
            assert!(fixture.store.versions("storage/2026/07/task/").is_empty());
            assert_eq!(
                fixture.store.versions("storage/task/")[0].value["Metadata"][&name],
                "opaque source metadata"
            );
        }
    }
}

#[test]
fn b2_multipart_marker_preserves_properties_and_recovers_lost_completion_for_cancel() {
    let mut fixture = Fixture::new();
    fixture.store.b2 = true;
    let mut properties =
        json!({"Metadata":{"Original":"kept"},"TagSet":[{"Key":"a b","Value":"x&y"}]});
    for field in COPY_HEADERS {
        properties[field] = format!("fixture-{field}").into();
    }
    fixture.store.add(
        "storage/task/large",
        "source",
        b"large",
        false,
        Some(COPY_LIMIT + 1),
        properties.clone(),
    );
    fixture.reserve();
    fixture
        .store
        .state
        .borrow_mut()
        .lose
        .insert("complete_multipart_upload".to_owned(), 1);
    assert!(fixture.run("copy").is_err());
    let receipt = fixture.run("copy").unwrap();
    assert_eq!(fixture.store.count("create_multipart_upload"), 1);
    assert_eq!(fixture.store.count("complete_multipart_upload"), 1);
    let copied = fixture
        .store
        .versions("storage/2026/07/task/")
        .pop()
        .unwrap();
    for field in COPY_HEADERS {
        assert_eq!(copied.value[field], properties[field]);
    }
    assert_eq!(copied.value["Metadata"]["original"], "kept");
    assert_eq!(copied.value["TagSet"], properties["TagSet"]);
    let journal = fixture.journal();
    let marker = metadata_key(&journal).unwrap();
    assert_eq!(marker.len(), 50);
    assert_eq!(
        copied.value["Metadata"][&marker],
        token(&journal, &journal["versions"][0]).unwrap()
    );
    assert_eq!(receipt["versions"][0]["destination_etag"], "multipart-etag");
    assert_eq!(receipt, public_receipt(&journal, None).unwrap());
    fixture.run("cancel").unwrap();
    assert!(fixture.store.versions("storage/2026/07/task/").is_empty());
    assert_eq!(fixture.store.versions("storage/task/").len(), 1);
}

#[test]
fn b2_failed_old_journal_with_no_mapped_versions_resumes_using_bounded_marker() {
    for transaction in [
        "d8345e27-699d-4b8f-b2f5-b7d96367c031".to_owned(),
        "a".repeat(64),
    ] {
        let mut fixture = Fixture::new();
        fixture.store.b2 = true;
        fixture.store.source("data", "source", b"payload", false);
        fixture.reserve();
        let mut journal = fixture.payload["planned"].clone();
        journal["status"] = "copying".into();
        journal["transaction_id"] = transaction.clone().into();
        journal["versions"][0]["started"] = true.into();
        save_journal(
            Path::new(fixture.payload["state_path"].as_str().unwrap()),
            &journal,
        )
        .unwrap();
        let receipt = fixture.run("copy").unwrap();
        assert_eq!(receipt["transaction_id"], transaction);
        assert_eq!(receipt["status"], "copied");
        assert_eq!(fixture.store.count("copy_object"), 1);
        assert_eq!(fixture.run("copy").unwrap(), receipt);
        assert_eq!(fixture.store.count("copy_object"), 1);
        let copied = fixture
            .store
            .versions("storage/2026/07/task/")
            .pop()
            .unwrap();
        assert_eq!(copied.value["Metadata"].as_object().unwrap().len(), 1);
        assert_eq!(
            copied.value["Metadata"][metadata_key(&journal).unwrap()],
            token(&journal, &journal["versions"][0]).unwrap()
        );
        assert!(
            copied.value["Metadata"]
                .get(legacy_metadata_key(&journal).unwrap())
                .is_none()
        );
        fixture.run("cancel").unwrap();
        assert!(fixture.store.versions("storage/2026/07/task/").is_empty());
    }
}

#[test]
fn native_long_legacy_marker_recovers_case_folded_copy_and_cancels_without_recopy() {
    let mut fixture = Fixture::new();
    fixture.store.source("data", "source", b"payload", false);
    fixture.reserve();
    let mut journal = fixture.payload["planned"].clone();
    journal["status"] = "copying".into();
    journal["transaction_id"] = "a".repeat(64).into();
    journal["versions"][0]["started"] = true.into();
    save_journal(
        Path::new(fixture.payload["state_path"].as_str().unwrap()),
        &journal,
    )
    .unwrap();
    fixture.store.add("storage/2026/07/task/data", "old-native-copy", b"payload", false, None,
        json!({"Metadata":{legacy_metadata_key(&journal).unwrap().to_uppercase():token(&journal, &journal["versions"][0]).unwrap()}}));
    let receipt = fixture.run("copy").unwrap();
    assert_eq!(
        receipt["versions"][0]["destination_version_id"],
        "old-native-copy"
    );
    assert_eq!(fixture.store.count("copy_object"), 0);
    assert_eq!(fixture.run("copy").unwrap(), receipt);
    fixture.run("cancel").unwrap();
    assert!(fixture.store.versions("storage/2026/07/task/").is_empty());
    assert_eq!(fixture.store.versions("storage/task/").len(), 1);
    assert_eq!(fixture.store.count("delete_object"), 1);
}

#[test]
fn mixed_mapped_legacy_and_lost_compact_copy_resume_and_cancel_both_exact_versions() {
    let mut fixture = Fixture::new();
    fixture.store.source("old", "source-old", b"old", false);
    fixture.store.source("new", "source-new", b"new", false);
    fixture.reserve();
    let mut journal = fixture.payload["planned"].clone();
    journal["status"] = "copying".into();
    journal["transaction_id"] = "a".repeat(64).into();
    let old = journal["versions"]
        .as_array()
        .unwrap()
        .iter()
        .position(|row| row["source_object"] == "task/old")
        .unwrap();
    let new = 1 - old;
    let legacy_token = token(&journal, &journal["versions"][old]).unwrap();
    let original_etag = journal["versions"][old]["source_etag"].clone();
    record_destination(
        &mut journal["versions"][old],
        &"old-native-copy".into(),
        &original_etag,
        &Value::Null,
    )
    .unwrap();
    fixture.store.add(
        "storage/2026/07/task/old",
        "old-native-copy",
        b"old",
        false,
        None,
        json!({"Metadata":{legacy_metadata_key(&journal).unwrap():legacy_token}}),
    );
    save_journal(
        Path::new(fixture.payload["state_path"].as_str().unwrap()),
        &journal,
    )
    .unwrap();
    fixture
        .store
        .state
        .borrow_mut()
        .lose
        .insert("copy_object".to_owned(), 1);
    assert!(fixture.run("copy").is_err());
    let interrupted = fixture.journal();
    assert_eq!(
        interrupted["versions"][old]["destination_version_id"],
        "old-native-copy"
    );
    assert!(interrupted["versions"][new]["destination_version_id"].is_null());
    assert_eq!(interrupted["versions"][new]["started"], true);
    let receipt = fixture.run("copy").unwrap();
    assert_eq!(fixture.store.count("copy_object"), 1);
    assert_eq!(
        receipt["versions"][old]["destination_version_id"],
        "old-native-copy"
    );
    assert!(receipt["versions"][new]["destination_version_id"].is_string());
    assert_eq!(fixture.run("copy").unwrap(), receipt);
    assert_eq!(fixture.store.count("copy_object"), 1);
    assert_eq!(
        fixture.run("cancel-preview").unwrap()["delete_versions"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    let cancelled = fixture.run("cancel").unwrap();
    assert_eq!(cancelled["deleted_versions"].as_array().unwrap().len(), 2);
    assert!(fixture.store.versions("storage/2026/07/task/").is_empty());
    assert_eq!(fixture.store.versions("storage/task/").len(), 2);
    assert_eq!(
        public_receipt(&fixture.journal(), Some("copied")).unwrap(),
        receipt
    );
}

#[test]
fn matching_selector_with_foreign_token_or_conflicting_legacy_token_never_authorizes_copy_or_cancel()
 {
    for conflicting_legacy in [false, true] {
        let mut fixture = Fixture::new();
        fixture.store.source("data", "source", b"payload", false);
        fixture.reserve();
        let mut journal = fixture.payload["planned"].clone();
        journal["status"] = "copying".into();
        journal["transaction_id"] = "a".repeat(64).into();
        journal["versions"][0]["started"] = true.into();
        save_journal(
            Path::new(fixture.payload["state_path"].as_str().unwrap()),
            &journal,
        )
        .unwrap();
        let compact = metadata_key(&journal).unwrap();
        let legacy = legacy_metadata_key(&journal).unwrap();
        let metadata = if conflicting_legacy {
            json!({compact:token(&journal, &journal["versions"][0]).unwrap(),legacy:"foreign-attempt-token"})
        } else {
            json!({compact:"foreign-attempt-token"})
        };
        fixture.store.add(
            "storage/2026/07/task/data",
            "foreign-copy",
            b"payload",
            false,
            None,
            json!({"Metadata":metadata}),
        );
        assert!(
            fixture
                .run("copy")
                .unwrap_err()
                .to_string()
                .contains("unrelated or ambiguous")
        );
        assert_eq!(fixture.store.count("copy_object"), 0);
        let cancelled = fixture.run("cancel").unwrap();
        assert_eq!(cancelled["status"], "cancelled_with_unrelated_history");
        assert_eq!(fixture.store.count("delete_object"), 0);
        assert_eq!(
            fixture.store.versions("storage/2026/07/task/")[0].value["VersionId"],
            "foreign-copy"
        );
    }
}

#[test]
fn mapped_copy_with_conflicting_marker_values_cannot_authorize_cancel_deletion() {
    for matching_compact in [false, true] {
        let mut fixture = Fixture::new();
        fixture.store.source("data", "source", b"payload", false);
        fixture.reserve();
        let mut journal = fixture.payload["planned"].clone();
        journal["status"] = "copied".into();
        journal["transaction_id"] = "a".repeat(64).into();
        let ownership = token(&journal, &journal["versions"][0]).unwrap();
        let compact = metadata_key(&journal).unwrap();
        let legacy = legacy_metadata_key(&journal).unwrap();
        let metadata = if matching_compact {
            json!({compact:ownership,legacy:"foreign-attempt-token"})
        } else {
            json!({compact:"foreign-attempt-token",legacy:ownership})
        };
        let original_etag = journal["versions"][0]["source_etag"].clone();
        record_destination(
            &mut journal["versions"][0],
            &"ambiguous-copy".into(),
            &original_etag,
            &Value::Null,
        )
        .unwrap();
        save_journal(
            Path::new(fixture.payload["state_path"].as_str().unwrap()),
            &journal,
        )
        .unwrap();
        fixture.store.add(
            "storage/2026/07/task/data",
            "ambiguous-copy",
            b"payload",
            false,
            None,
            json!({"Metadata":metadata}),
        );
        for operation in ["cancel-preview", "cancel"] {
            assert!(
                fixture
                    .run(operation)
                    .unwrap_err()
                    .to_string()
                    .contains("cannot verify copied version ownership")
            );
        }
        assert_eq!(fixture.store.count("delete_object"), 0);
        assert_eq!(
            fixture.store.versions("storage/2026/07/task/")[0].value["VersionId"],
            "ambiguous-copy"
        );
    }
}

#[test]
fn reservation_requires_nonce_private_ownership_and_fresh_remote_claim() {
    for legacy in [false, true] {
        check_reservation_requires_nonce_private_ownership_and_fresh_remote_claim(legacy);
    }
}

fn check_reservation_requires_nonce_private_ownership_and_fresh_remote_claim(legacy: bool) {
    let mut fixture = Fixture::with_transport(legacy);
    fixture.store.source("data", "source", b"payload", false);
    fixture.reserve();
    fixture.payload["reservation"]["attempt_nonce"] = "another-attempt".into();
    assert!(fixture.run("copy").is_err());
    assert_eq!(fixture.store.count("copy_object"), 0);
    fixture.payload["reservation"] =
        crate::archive_reservation::reserve(&fixture.repo, &fixture.payload["planned"]).unwrap();
    fixture
        .repo
        .run([
            "--git-dir",
            &fixture.remote,
            "update-ref",
            "-d",
            fixture.payload["reservation"]["ref"].as_str().unwrap(),
        ])
        .unwrap();
    assert!(
        fixture
            .run("copy")
            .unwrap_err()
            .to_string()
            .contains("removed or replaced")
    );
    assert_eq!(fixture.store.count("copy_object"), 0);
}

#[test]
fn claim_loss_after_last_copy_blocks_completion() {
    for legacy in [false, true] {
        check_claim_loss_after_last_copy_blocks_completion(legacy);
    }
}

fn check_claim_loss_after_last_copy_blocks_completion(legacy: bool) {
    let mut fixture = Fixture::with_transport(legacy);
    fixture.store.source("data", "source", b"payload", false);
    fixture.reserve();
    fixture.store.state.borrow_mut().remove_claim_after = Some((
        "copy_object".to_owned(),
        fixture.remote.clone(),
        fixture.payload["reservation"]["ref"]
            .as_str()
            .unwrap()
            .to_owned(),
    ));
    assert!(
        fixture
            .run("copy")
            .unwrap_err()
            .to_string()
            .contains("removed or replaced")
    );
    assert_eq!(fixture.journal()["status"], "copying");
    assert_eq!(fixture.store.count("copy_object"), 1);
}

#[test]
fn source_change_after_plan_and_foreign_multipart_before_copy_fail_before_writes() {
    for legacy in [false, true] {
        check_source_change_after_plan_and_foreign_multipart_before_copy_fail_before_writes(legacy);
    }
}

fn check_source_change_after_plan_and_foreign_multipart_before_copy_fail_before_writes(
    legacy: bool,
) {
    let mut fixture = Fixture::with_transport(legacy);
    fixture.store.source("data", "source", b"payload", false);
    fixture.reserve();
    fixture.store.source("data", "next", b"next", false);
    assert!(
        fixture
            .run("copy")
            .unwrap_err()
            .to_string()
            .contains("changed after planning")
    );
    assert_eq!(fixture.store.count("copy_object"), 0);
    let mut fixture = Fixture::with_transport(legacy);
    fixture.store.source("data", "source", b"payload", false);
    fixture.reserve();
    fixture.store.state.borrow_mut().uploads.insert(
        "foreign".to_owned(),
        json!({"Key":"storage/2026/07/task/data"}),
    );
    assert!(
        fixture
            .run("copy")
            .unwrap_err()
            .to_string()
            .contains("multipart uploads")
    );
    assert!(fixture.run("plan").is_err());
    assert_eq!(fixture.store.count("copy_object"), 0);
}

#[test]
fn lost_copy_response_is_recovered_without_another_copy() {
    let mut fixture = Fixture::new();
    fixture.store.source("data", "source", b"payload", false);
    fixture.reserve();
    fixture
        .store
        .state
        .borrow_mut()
        .lose
        .insert("copy_object".to_owned(), 1);
    assert!(fixture.run("copy").is_err());
    assert_eq!(fixture.run("copy").unwrap()["status"], "copied");
    assert_eq!(fixture.store.count("copy_object"), 1);
}

#[test]
fn cancel_inventory_reads_each_exact_version_once_and_keeps_same_key_ownership_separate() {
    let store = Memory::new();
    let context = json!({"source":"task","destination":"2026/07/task"});
    let mut journal = json!({"transaction_id":"attempt","versions":[]});
    for (source_version, destination, body) in [
        ("old", "2026/07/task/data", b"a".as_slice()),
        ("middle", "2026/07/task/data", b"bb".as_slice()),
        ("latest", "2026/07/task/data", b"ccc".as_slice()),
        ("different-key", "2026/07/task/other", b"dddd".as_slice()),
    ] {
        let row = json!({"source_object":"task/data","source_version_id":source_version,
            "destination_object":destination,"destination_version_id":null,"destination_etag":null,
            "delete_marker":false,"size":body.len(),"started":true});
        let ownership = token(&journal, &row).unwrap();
        // The latest data and other key deliberately share a VersionId.
        let copied_version = if source_version == "different-key" {
            "latest"
        } else {
            source_version
        };
        store.add(
            &format!("storage/{destination}"),
            copied_version,
            body,
            false,
            None,
            json!({"Metadata":{metadata_key(&journal).unwrap():ownership}}),
        );
        journal["versions"].as_array_mut().unwrap().push(row);
    }
    store.add(
        "storage/2026/07/task/data",
        "foreign",
        b"new unrelated payload",
        false,
        None,
        Value::Null,
    );
    store.add(
        "storage/2026/07/task/data",
        "foreign-marker",
        b"",
        true,
        None,
        Value::Null,
    );
    let (owned, unrelated) = cancel_inventory(&store, &context, &mut journal, false).unwrap();
    assert_eq!(owned.len(), 4);
    assert_eq!(unrelated.len(), 2);
    assert_eq!(store.count("head_object"), 5);
    for version in &owned {
        let row = &journal["versions"][version.row];
        let record = &row["cancel_owned_versions"][version.record];
        assert_eq!(record["version_id"], version.version);
        assert_eq!(
            key(&store, text(row, "destination_object").unwrap()),
            version.key
        );
    }
    let before = store.count("head_object");
    cancel_inventory(&store, &context, &mut journal, false).unwrap();
    assert_eq!(store.count("head_object"), before + 5);
    store.add(
        "storage/2026/07/task/data",
        "null",
        b"mutable legacy generation",
        false,
        None,
        Value::Null,
    );
    let before = store.count("head_object");
    let (_, unrelated) = cancel_inventory(&store, &context, &mut journal, false).unwrap();
    assert_eq!(unrelated.len(), 3);
    assert_eq!(
        store.count("head_object"),
        before + 8,
        "null versions are rechecked for each of the three source rows"
    );
    let mut mismatched = journal.clone();
    mismatched["versions"][1]["size"] = 99.into();
    assert!(
        cancel_inventory(&store, &context, &mut mismatched, false)
            .err()
            .unwrap()
            .to_string()
            .contains("payload version is missing or mismatched")
    );
    store.state.borrow_mut().versions[0].value["Metadata"] = json!({});
    assert!(
        cancel_inventory(&store, &context, &mut journal, false)
            .err()
            .unwrap()
            .to_string()
            .contains("cannot verify copied version ownership")
    );
    assert_eq!(store.count("delete_object"), 0);
}

#[test]
fn sdk_duplicates_and_delete_response_loss_cancel_all_owned_ids_only() {
    let mut fixture = Fixture::new();
    fixture.store.source("data", "source", b"payload", false);
    fixture.reserve();
    let receipt = fixture.run("copy").unwrap();
    let copied = fixture
        .store
        .versions("storage/2026/07/task/")
        .pop()
        .unwrap();
    fixture.store.add(
        "storage/2026/07/task/data",
        "sdk-retry-1",
        &copied.body,
        false,
        None,
        json!({"Metadata":copied.value["Metadata"]}),
    );
    fixture.store.add(
        "storage/2026/07/task/data",
        "sdk-retry-2",
        &copied.body,
        false,
        None,
        json!({"Metadata":copied.value["Metadata"]}),
    );
    fixture.store.add(
        "storage/2026/07/task/data",
        "foreign",
        b"independent",
        false,
        None,
        Value::Null,
    );
    let snapshot = fs::read(fixture.payload["state_path"].as_str().unwrap()).unwrap();
    assert_eq!(
        fixture.run("cancel-preview").unwrap()["delete_versions"]
            .as_array()
            .unwrap()
            .len(),
        3
    );
    assert_eq!(
        snapshot,
        fs::read(fixture.payload["state_path"].as_str().unwrap()).unwrap()
    );
    fixture
        .store
        .state
        .borrow_mut()
        .lose
        .insert("delete_object".to_owned(), 2);
    assert!(fixture.run("cancel").is_err());
    let cancelled = fixture.run("cancel").unwrap();
    assert_eq!(cancelled["status"], "cancelled_with_unrelated_history");
    assert_eq!(fixture.store.count("delete_object"), 3);
    assert_eq!(fixture.store.versions("storage/2026/07/task/").len(), 1);
    assert_eq!(
        fixture.store.versions("storage/2026/07/task/")[0].value["VersionId"],
        "foreign"
    );
    assert_eq!(
        public_receipt(&fixture.journal(), Some("copied")).unwrap(),
        receipt
    );
}

#[test]
fn pending_duplicate_payloads_cancel_without_rewriting_public_mapping() {
    let mut fixture = Fixture::new();
    fixture.store.source("data", "source", b"payload", false);
    fixture.reserve();
    fixture
        .store
        .state
        .borrow_mut()
        .lose
        .insert("copy_object".to_owned(), 1);
    assert!(fixture.run("copy").is_err());
    let copied = fixture
        .store
        .versions("storage/2026/07/task/")
        .pop()
        .unwrap();
    fixture.store.add(
        "storage/2026/07/task/data",
        "sdk-retry",
        &copied.body,
        false,
        None,
        json!({"Metadata":copied.value["Metadata"]}),
    );
    assert!(fixture.run("copy").is_err());
    assert_eq!(
        fixture.run("cancel").unwrap()["deleted_versions"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert!(fixture.journal()["versions"][0]["destination_version_id"].is_null());
    assert!(fixture.store.versions("storage/2026/07/task/").is_empty());
}

#[test]
fn cancellation_requires_unchanged_originals_but_preserves_new_source_work() {
    let mut fixture = Fixture::new();
    fixture.store.source("data", "source", b"payload", false);
    fixture.reserve();
    fixture.run("copy").unwrap();
    fixture.store.source("data", "new-source", b"new", false);
    fixture.run("cancel").unwrap();
    assert_eq!(fixture.store.versions("storage/task/").len(), 2);
    let mut fixture = Fixture::new();
    fixture.store.source("data", "source", b"payload", false);
    fixture.reserve();
    fixture.run("copy").unwrap();
    fixture
        .store
        .state
        .borrow_mut()
        .versions
        .retain(|row| row.value["VersionId"] != "source");
    assert!(
        fixture
            .run("cancel")
            .unwrap_err()
            .to_string()
            .contains("every unchanged original")
    );
    assert_eq!(fixture.store.count("delete_object"), 0);
}

#[test]
fn terminal_cancel_resumes_after_source_retirement_and_preserves_new_owner_history() {
    let mut fixture = Fixture::new();
    fixture.store.source("data", "source", b"payload", false);
    fixture.reserve();
    fixture.run("copy").unwrap();
    fixture.run("cancel").unwrap();
    fixture.store.state.borrow_mut().versions.clear();
    fixture.store.add(
        "storage/2026/07/task/data",
        "foreign",
        b"new owner",
        false,
        None,
        Value::Null,
    );
    fixture.store.state.borrow_mut().uploads.insert(
        "foreign".to_owned(),
        json!({"Key":"storage/2026/07/task/data"}),
    );
    let before = fixture.store.count("head_object");
    let journal = fs::read(fixture.payload["state_path"].as_str().unwrap()).unwrap();
    let result = fixture.run("cancel").unwrap();
    assert_eq!(result["already_cancelled"], true);
    assert_eq!(result["status"], "cancelled");
    assert_eq!(fixture.store.count("head_object"), before + 1);
    assert_eq!(
        journal,
        fs::read(fixture.payload["state_path"].as_str().unwrap()).unwrap()
    );
    assert_eq!(fixture.store.count("delete_object"), 1);
}

#[test]
fn terminal_legacy_cancel_upgrades_only_on_apply_without_source_access() {
    let mut fixture = Fixture::new();
    fixture.store.source("data", "source", b"payload", false);
    fixture.reserve();
    fixture.run("copy").unwrap();
    fixture.run("cancel").unwrap();
    let mut journal = fixture.journal();
    journal["schema_version"] = 1.into();
    let state = Path::new(fixture.payload["state_path"].as_str().unwrap());
    fs::write(state, canonical(&journal).unwrap()).unwrap();
    fixture.store.state.borrow_mut().versions.clear();
    let before = fs::read(state).unwrap();
    let heads = fixture.store.count("head_object");
    let deletes = fixture.store.count("delete_object");
    fixture.run("cancel-preview").unwrap();
    assert_eq!(fs::read(state).unwrap(), before);
    fixture.run("cancel").unwrap();
    assert_eq!(fixture.journal()["schema_version"], 2);
    assert_eq!(fixture.store.count("head_object"), heads);
    assert_eq!(fixture.store.count("delete_object"), deletes);
}

#[test]
fn unrecorded_markers_never_become_owned_during_cancel() {
    let mut fixture = Fixture::new();
    fixture.store.source("data", "source", b"", true);
    fixture.reserve();
    fixture
        .store
        .state
        .borrow_mut()
        .lose
        .insert("delete_object".to_owned(), 1);
    assert!(fixture.run("copy").is_err());
    assert!(
        fixture
            .run("cancel")
            .unwrap_err()
            .to_string()
            .contains("unrecorded delete marker")
    );
    assert_eq!(fixture.store.count("delete_object"), 1);
}

#[test]
fn multipart_preserves_properties_tags_and_recovers_lost_completion() {
    let mut fixture = Fixture::new();
    fixture.store.add("storage/task/large","source",b"large",false,Some(COPY_LIMIT+1),json!({"Metadata":{"original":"kept"},"ContentType":"application/test","TagSet":[{"Key":"a b","Value":"x&y"}]}));
    fixture.reserve();
    fixture
        .store
        .state
        .borrow_mut()
        .lose
        .insert("complete_multipart_upload".to_owned(), 1);
    assert!(fixture.run("copy").is_err());
    let receipt = fixture.run("copy").unwrap();
    assert_eq!(fixture.store.count("complete_multipart_upload"), 1);
    assert_eq!(receipt["versions"][0]["destination_etag"], "multipart-etag");
    let copied = fixture
        .store
        .versions("storage/2026/07/task/")
        .pop()
        .unwrap();
    assert_eq!(copied.value["ContentType"], "application/test");
    assert_eq!(copied.value["Metadata"]["original"], "kept");
    assert_eq!(copied.value["TagSet"], json!([{"Key":"a b","Value":"x&y"}]));
}

#[test]
fn registry_publish_and_cancel_preserve_explicit_historical_record_metadata() {
    for legacy in [false, true] {
        check_registry_publish_and_cancel_preserve_explicit_historical_record_metadata(legacy);
    }
}

fn check_registry_publish_and_cancel_preserve_explicit_historical_record_metadata(legacy: bool) {
    let mut fixture = Fixture::with_transport(legacy);
    fixture.store.source("data", "source", b"payload", false);
    fixture.store.source("data", "marker", b"", true);
    let mut planned = fixture.run("plan").unwrap();
    planned["task_id"] = "task".into();
    planned["closed_pull_request"] = Value::Null;
    planned["historical_records"] = json!([{
        "path":"task/logs/history.log", "sha256":"reviewed-original-record",
        "unix_mode":33060, "role":"historical-record"
    }]);
    fixture.payload["reservation"] =
        crate::archive_reservation::reserve(&fixture.repo, &planned).unwrap();
    fixture.payload["planned"] = planned.clone();
    let mut receipt = fixture.run("copy").unwrap();
    for key in crate::archive_migration::RECEIPT_METADATA_FIELDS {
        if let Some(value) = planned.get(key) {
            receipt[key] = value.clone();
        }
    }
    let proof = fixture.claim_registry(&receipt);
    assert_eq!(
        fixture.registry("publish", &receipt, &proof).unwrap()["status"],
        "published"
    );
    let stored = registry_read_with(&fixture.store, "task").unwrap().unwrap();
    assert_eq!(stored["historical_records"], receipt["historical_records"]);
    assert_eq!(stored.get("closed_pull_request"), Some(&Value::Null));
    assert_eq!(
        fixture.registry("publish", &receipt, &proof).unwrap()["status"],
        "unchanged"
    );
    fixture.registry("cancel", &receipt, &proof).unwrap();
    fixture.run("cancel").unwrap();
    assert!(fixture.store.versions("storage/2026/07/task/").is_empty());
    assert_eq!(fixture.store.versions("storage/task/").len(), 2);
}

#[test]
fn b2_publish_keeps_condition_first_and_falls_back_only_with_live_git_binding() {
    let mut fixture = Fixture::new();
    fixture.store.b2 = true;
    fixture.store.source("data", "source", b"payload", false);
    fixture.reserve();
    let receipt = fixture.run("copy").unwrap();
    let proof = fixture.claim_registry(&receipt);
    fixture.store.state.borrow_mut().conditional_error = Some("NotImplemented".to_owned());
    fixture.store.state.borrow_mut().rejected_header = Some("If-None-Match".to_owned());
    assert_eq!(
        fixture.registry("publish", &receipt, &proof).unwrap()["status"],
        "published"
    );
    let writes = fixture
        .store
        .state
        .borrow()
        .calls
        .iter()
        .filter(|(method, _)| method == "put_object")
        .cloned()
        .collect::<Vec<_>>();
    assert_eq!(writes.len(), 2);
    assert_eq!(writes[0].1["IfNoneMatch"], "*");
    assert!(writes[1].1["IfNoneMatch"].is_null());
    assert_eq!(
        fixture.registry("publish", &receipt, &proof).unwrap()["status"],
        "unchanged"
    );
    assert_eq!(fixture.store.count("put_object"), 2);
}

#[test]
fn generic_provider_and_other_b2_header_never_allow_unconditional_publication() {
    for b2 in [false, true] {
        let mut fixture = Fixture::new();
        fixture.store.b2 = b2;
        fixture.store.source("data", "source", b"payload", false);
        fixture.reserve();
        let receipt = fixture.run("copy").unwrap();
        let proof = fixture.claim_registry(&receipt);
        fixture.store.state.borrow_mut().conditional_error = Some("NotImplemented".to_owned());
        fixture.store.state.borrow_mut().rejected_header = Some("x-amz-trailer".to_owned());
        assert!(fixture.registry("publish", &receipt, &proof).is_err());
        assert_eq!(fixture.store.count("put_object"), 1);
    }
}

#[test]
fn registry_lost_put_and_delete_responses_keep_idempotence_and_full_history() {
    for legacy in [false, true] {
        check_registry_lost_put_and_delete_responses_keep_idempotence_and_full_history(legacy);
    }
}

fn check_registry_lost_put_and_delete_responses_keep_idempotence_and_full_history(legacy: bool) {
    let mut fixture = Fixture::with_transport(legacy);
    fixture.store.source("data", "source", b"payload", false);
    fixture.reserve();
    let receipt = fixture.run("copy").unwrap();
    let proof = fixture.claim_registry(&receipt);
    fixture
        .store
        .state
        .borrow_mut()
        .lose
        .insert("put_object".to_owned(), 1);
    assert_eq!(
        fixture.registry("publish", &receipt, &proof).unwrap()["status"],
        "unchanged"
    );
    let object = registry_key(&fixture.store, "task").unwrap();
    fixture.store.add(
        &object,
        "same-receipt-second-version",
        &canonical(&receipt).unwrap(),
        false,
        None,
        Value::Null,
    );
    fixture.store.state.borrow_mut().page = 1;
    assert_eq!(
        registry_lookup_with(&fixture.store, "storage/task/data", "source")
            .unwrap()
            .unwrap()["destination_key"],
        "storage/2026/07/task/data"
    );
    fixture
        .store
        .state
        .borrow_mut()
        .lose
        .insert("delete_object".to_owned(), 1);
    let cancelled = fixture.registry("cancel", &receipt, &proof).unwrap();
    assert_eq!(cancelled["already_absent"].as_array().unwrap().len(), 1);
    assert_eq!(fixture.store.versions(&object).len(), 0);
}

#[test]
fn hidden_registry_markers_and_conflicting_older_receipts_fail_closed() {
    let mut fixture = Fixture::new();
    fixture.store.source("data", "source", b"payload", false);
    fixture.reserve();
    let receipt = fixture.run("copy").unwrap();
    let proof = fixture.claim_registry(&receipt);
    fixture.registry("publish", &receipt, &proof).unwrap();
    let object = registry_key(&fixture.store, "task").unwrap();
    let mut conflicting = receipt.clone();
    conflicting["transaction_id"] = "another".into();
    fixture.store.add(
        &object,
        "conflicting",
        &canonical(&conflicting).unwrap(),
        false,
        None,
        Value::Null,
    );
    assert!(
        registry_read_with(&fixture.store, "task")
            .unwrap_err()
            .to_string()
            .contains("conflicting")
    );
    assert!(fixture.registry("cancel", &receipt, &proof).is_err());
    assert_eq!(fixture.store.count("delete_object"), 0);
    fixture
        .store
        .state
        .borrow_mut()
        .versions
        .retain(|row| row.value["VersionId"] != "conflicting");
    fixture
        .store
        .add(&object, "hidden", b"", true, None, Value::Null);
    assert!(
        registry_read_with(&fixture.store, "task")
            .unwrap_err()
            .to_string()
            .contains("delete marker")
    );
}

#[test]
fn registry_claim_loss_refuses_publication_and_withdrawal_before_any_mutation() {
    for legacy in [false, true] {
        check_registry_claim_loss_refuses_publication_and_withdrawal_before_any_mutation(legacy);
    }
}

fn check_registry_claim_loss_refuses_publication_and_withdrawal_before_any_mutation(legacy: bool) {
    let mut fixture = Fixture::with_transport(legacy);
    fixture.store.source("data", "source", b"payload", false);
    fixture.reserve();
    let receipt = fixture.run("copy").unwrap();
    let proof = fixture.claim_registry(&receipt);
    fixture
        .repo
        .run([
            "--git-dir",
            &fixture.remote,
            "update-ref",
            "-d",
            proof["ref"].as_str().unwrap(),
        ])
        .unwrap();
    assert!(fixture.registry("publish", &receipt, &proof).is_err());
    assert!(fixture.registry("cancel", &receipt, &proof).is_err());
    assert_eq!(fixture.store.count("put_object"), 0);
    assert_eq!(fixture.store.count("delete_object"), 0);
}

#[test]
fn suspended_bucket_cannot_begin_archival() {
    let fixture = Fixture::new();
    require_versioning(&fixture.store).unwrap();
    fixture.store.state.borrow_mut().versioning = Some("Suspended".to_owned());
    assert!(
        require_versioning(&fixture.store)
            .unwrap_err()
            .to_string()
            .contains("enabled versioned bucket")
    );
    assert_eq!(fixture.store.count("copy_object"), 0);
}

#[test]
fn cancellation_recovers_lost_abort_response_and_retains_unjournaled_uploads() {
    let mut fixture = Fixture::new();
    fixture.store.source("data", "source", b"payload", false);
    fixture.reserve();
    let mut journal = fixture.payload["planned"].clone();
    journal["status"] = "copying".into();
    journal["transaction_id"] = "fixture-attempt".into();
    journal["versions"][0]["started"] = true.into();
    journal["versions"][0]["multipart_upload_id"] = "owned".into();
    save_journal(
        Path::new(fixture.payload["state_path"].as_str().unwrap()),
        &journal,
    )
    .unwrap();
    fixture.store.state.borrow_mut().uploads.insert(
        "owned".to_owned(),
        json!({"Key":"storage/2026/07/task/data"}),
    );
    fixture.store.state.borrow_mut().uploads.insert(
        "foreign".to_owned(),
        json!({"Key":"storage/2026/07/task/other"}),
    );
    fixture
        .store
        .state
        .borrow_mut()
        .lose
        .insert("abort_multipart_upload".to_owned(), 1);
    assert!(fixture.run("cancel").is_err());
    let result = fixture.run("cancel").unwrap();
    assert_eq!(result["status"], "cancelled_with_unrelated_history");
    assert_eq!(
        result["retained_uploads"],
        json!([{"key":"storage/2026/07/task/other","upload_id":"foreign"}])
    );
    assert_eq!(fixture.store.state.borrow().uploads.len(), 1);
    assert!(fixture.journal()["versions"][0]["multipart_upload_id"].is_null());
}

#[test]
fn cancelled_attempt_refuses_late_token_owned_sdk_generation_without_source_reads() {
    let mut fixture = Fixture::new();
    fixture.store.source("data", "source", b"payload", false);
    fixture.reserve();
    fixture.run("copy").unwrap();
    let copied = fixture
        .store
        .versions("storage/2026/07/task/")
        .pop()
        .unwrap();
    fixture.run("cancel").unwrap();
    fixture.store.state.borrow_mut().versions.clear();
    fixture.store.add(
        "storage/2026/07/task/data",
        "late-sdk-retry",
        &copied.body,
        false,
        None,
        json!({"Metadata":copied.value["Metadata"]}),
    );
    let before = fixture.store.state.borrow().calls.len();
    let journal = fs::read(fixture.payload["state_path"].as_str().unwrap()).unwrap();
    assert!(
        fixture
            .run("cancel")
            .unwrap_err()
            .to_string()
            .contains("unexpectedly contains owned")
    );
    assert_eq!(fixture.store.count("delete_object"), 1);
    assert_eq!(
        journal,
        fs::read(fixture.payload["state_path"].as_str().unwrap()).unwrap()
    );
    assert!(
        fixture.store.state.borrow().calls[before..]
            .iter()
            .all(|(_, request)| !request["Key"]
                .as_str()
                .unwrap_or("")
                .starts_with("storage/task/")
                && !request["Prefix"]
                    .as_str()
                    .unwrap_or("")
                    .starts_with("storage/task/"))
    );
}

#[test]
fn old_python_copy_tokens_keep_ascii_escapes_and_utf16_surrogate_pairs() {
    let journal = json!({"transaction_id":"d8345e27-699d-4b8f-b2f5-b7d96367c031"});
    for (object, expected) in [
        (
            "task/研究🧬.bin",
            "6a0e254a258a170470c6838f3132bd8051e9d094b078f3c7a9a92f1429400c5d",
        ),
        (
            "task/control\u{7f}/é𝄞.bin",
            "6d2409371db4c9f3a2589a4b2dd11cdc7d9fb5954e17a83381bf643ab1456bca",
        ),
        (
            "task/quote\"\\\n.bin",
            "44e7d31547080454246a8d6bcea14fcec2c9858e86ee1b0c2769e0d608e62624",
        ),
    ] {
        let row = json!({"source_object":object,"source_version_id":"source-version"});
        assert_eq!(token(&journal, &row).unwrap(), expected);
    }
}

#[test]
fn old_unicode_journal_recovers_lost_copy_response_and_cancels_exact_version() {
    let mut fixture = Fixture::new();
    fixture
        .store
        .source("研究🧬.bin", "source-version", b"payload", false);
    fixture.reserve();
    let mut journal = fixture.payload["planned"].clone();
    journal["status"] = "copying".into();
    journal["transaction_id"] = "d8345e27-699d-4b8f-b2f5-b7d96367c031".into();
    journal["versions"][0]["started"] = true.into();
    save_journal(
        Path::new(fixture.payload["state_path"].as_str().unwrap()),
        &journal,
    )
    .unwrap();
    // Literal metadata produced by the old Python adapter, independent of
    // the Rust token implementation, after a lost CopyObject response.
    fixture.store.add(
        "storage/2026/07/task/研究🧬.bin",
        "old-python-copy",
        b"payload",
        false,
        None,
        json!({"Metadata":{"workspace-mgr-archive-copy-d8345e27-699d-4b8f-b2f5-b7d96367c031":"6a0e254a258a170470c6838f3132bd8051e9d094b078f3c7a9a92f1429400c5d"}}),
    );
    let copied = fixture.run("copy").unwrap();
    assert_eq!(copied["status"], "copied");
    assert_eq!(
        copied["versions"][0]["destination_version_id"],
        "old-python-copy"
    );
    assert_eq!(copied["versions"][0]["source_object"], "task/研究🧬.bin");
    assert_eq!(fixture.store.count("copy_object"), 0);
    assert_eq!(
        fixture.run("cancel-preview").unwrap()["delete_versions"][0]["version_id"],
        "old-python-copy"
    );
    let cancelled = fixture.run("cancel").unwrap();
    assert_eq!(cancelled["status"], "cancelled");
    assert_eq!(fixture.store.count("delete_object"), 1);
    assert!(fixture.store.versions("storage/2026/07/task/").is_empty());
    assert_eq!(fixture.store.versions("storage/task/").len(), 1);
    assert_eq!(
        public_receipt(&fixture.journal(), Some("copied")).unwrap(),
        copied
    );
    assert_eq!(fixture.run("cancel").unwrap()["already_cancelled"], true);
    assert_eq!(fixture.store.count("delete_object"), 1);
}

#[test]
fn old_python_timestamp_and_journal_bindings_remain_byte_compatible_with_cas() {
    let mut fixture = Fixture::new();
    fixture.store.add(
        "storage/task/data",
        "source",
        b"payload",
        false,
        None,
        json!({"LastModified":"2026-07-02T03:04:05.123Z"}),
    );
    fixture.reserve();
    assert_eq!(
        fixture.payload["planned"]["versions"][0]["source_last_modified"],
        "2026-07-02T03:04:05.123000+00:00"
    );
    let receipt = fixture.run("copy").unwrap();
    let proof = fixture.claim_registry(&receipt);
    let original = canonical(&receipt).unwrap();
    fixture.registry("publish", &receipt, &proof).unwrap();
    let stored = registry_read_with(&fixture.store, "task").unwrap().unwrap();
    assert_eq!(canonical(&stored).unwrap(), original);
    assert_eq!(
        stored["versions"][0]["source_last_modified"],
        "2026-07-02T03:04:05.123000+00:00"
    );
}

#[test]
fn exact_published_receipt_can_publish_but_cannot_cancel_another_attempt() {
    for legacy in [false, true] {
        check_exact_published_receipt_can_publish_but_cannot_cancel_another_attempt(legacy);
    }
}

fn check_exact_published_receipt_can_publish_but_cannot_cancel_another_attempt(legacy: bool) {
    let mut fixture = Fixture::with_transport(legacy);
    fixture.store.source("data", "source", b"payload", false);
    fixture.reserve();
    let receipt = fixture.run("copy").unwrap();
    let mut proof = fixture.claim_registry(&receipt);
    fixture
        .repo
        .run(["config", "user.name", "Native archive fixture"])
        .unwrap();
    fixture
        .repo
        .run(["config", "user.email", "fixture@example.invalid"])
        .unwrap();
    let path = fixture
        .repo
        .root
        .join("2026/07/task/.workspace-mgr-archive.json");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, canonical(&receipt).unwrap()).unwrap();
    fs::write(
        fixture.repo.root.join("receipt-copy.json"),
        canonical(&receipt).unwrap(),
    )
    .unwrap();
    fixture
        .repo
        .run([
            "add",
            "2026/07/task/.workspace-mgr-archive.json",
            "receipt-copy.json",
        ])
        .unwrap();
    fixture
        .repo
        .run(["commit", "-q", "-m", "Record exact published receipt"])
        .unwrap();
    object_mut(&mut proof).unwrap().remove("state_path");
    proof["publication_oid"] = fixture
        .repo
        .run(["rev-parse", "HEAD"])
        .unwrap()
        .stdout
        .trim()
        .into();
    proof["receipt_path"] = "2026/07/task/.workspace-mgr-archive.json".into();
    let unmerged = fixture.registry("publish", &receipt, &proof).unwrap_err();
    assert!(unmerged.to_string().contains("configured shared branch"));
    assert_eq!(fixture.store.count("put_object"), 0);
    fixture.repo.run(["push", "origin", "main"]).unwrap();
    assert_eq!(
        fixture.registry("publish", &receipt, &proof).unwrap()["status"],
        "published"
    );
    let mut pasted = proof.clone();
    pasted["receipt_path"] = "receipt-copy.json".into();
    assert!(
        fixture
            .registry("publish", &receipt, &pasted)
            .unwrap_err()
            .to_string()
            .contains("canonical archived receipt path")
    );
    let mut wrong_branch = proof.clone();
    wrong_branch["base_branch"] = "another".into();
    assert!(
        fixture
            .registry("publish", &receipt, &wrong_branch)
            .unwrap_err()
            .to_string()
            .contains("configured shared branch")
    );
    assert_eq!(fixture.store.count("put_object"), 1);
    assert!(
        fixture
            .registry("cancel", &receipt, &proof)
            .unwrap_err()
            .to_string()
            .contains("cannot withdraw")
    );
    assert_eq!(fixture.store.count("delete_object"), 0);
    fs::write(
        fixture.repo.root.join("independent-task.txt"),
        b"other work",
    )
    .unwrap();
    fixture.repo.run(["add", "independent-task.txt"]).unwrap();
    fixture
        .repo
        .run(["commit", "-q", "-m", "Advance shared branch"])
        .unwrap();
    fixture.repo.run(["push", "origin", "main"]).unwrap();
    let advanced = fixture.registry("publish", &receipt, &proof).unwrap_err();
    assert!(advanced.to_string().contains("configured shared branch"));
    assert_eq!(fixture.store.count("put_object"), 1);
}

#[test]
fn missing_bucket_error_does_not_erase_owned_multipart_upload_journal() {
    let store = Memory::new();
    store.state.borrow_mut().reject.insert(
        "abort_multipart_upload".to_owned(),
        "NoSuchBucket".to_owned(),
    );
    let mut row = json!({"destination_object":"2026/07/task/large","multipart_upload_id":"owned"});
    let error = abort_upload(&store, &mut row, || Ok(())).unwrap_err();
    assert!(error.to_string().contains("NoSuchBucket"));
    assert_eq!(row["multipart_upload_id"], "owned");
}

#[test]
fn registry_streaming_reads_over_64mib_and_compares_formatted_history_semantically() {
    large_registry_read(false);
}

#[test]
fn registry_streaming_replays_same_version_after_request_sent_header_interruption() {
    large_registry_read(true);
}

fn large_registry_read(interrupt: bool) {
    use crate::native_s3::tests::{Reply, interrupt_response_once, replayable_read_fixture};
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
        mpsc,
    };
    let mut task = Fixture::new();
    task.store.source("data", "source", b"payload", false);
    task.reserve();
    let mut receipt = task.run("copy").unwrap();
    receipt["bucket"] = "fixture-bucket".into();
    receipt["remote_prefix"] = "root".into();
    let compact = canonical(&receipt).unwrap();
    // Large leading whitespace exercises streaming without allocating a huge
    // decoded field. The old generic in-memory GET cap would reject this body.
    let mut formatted = vec![b' '; 64 * 1024 * 1024 + 1];
    formatted.extend(serde_json::to_vec_pretty(&receipt).unwrap());
    let object = format!("root/.workspace-mgr/archive/{}.json", digest(b"task"));
    let listing = format!(
        "<ListVersionsResult><Version><Key>{object}</Key><VersionId>r1</VersionId><Size>{}</Size><ETag>&quot;r1&quot;</ETag><LastModified>2026-07-02T00:00:00Z</LastModified><IsLatest>false</IsLatest></Version><Version><Key>{object}</Key><VersionId>r2</VersionId><Size>{}</Size><ETag>&quot;r2&quot;</ETag><LastModified>2026-07-02T00:00:01Z</LastModified><IsLatest>true</IsLatest></Version><IsTruncated>false</IsTruncated></ListVersionsResult>",
        formatted.len(),
        compact.len()
    );
    let listing_reply = Arc::new(Reply::xml(&listing));
    let first_reply = Arc::new(Reply {
        status: 200,
        headers: vec![("x-amz-version-id", "r1".into())],
        body: formatted,
    });
    let second_reply = Arc::new(Reply {
        status: 200,
        headers: vec![("x-amz-version-id", "r2".into())],
        body: compact.clone(),
    });
    let first_target = format!("/fixture-bucket/{object}?versionId=r1");
    let second_target = format!("/fixture-bucket/{object}?versionId=r2");
    let first_requests = Arc::new(AtomicUsize::new(0));
    let received = first_requests.clone();
    let (request_sent, request_received) = mpsc::channel();
    let (client, worker) = replayable_read_fixture(move |request| {
        assert_eq!(request.method, "GET");
        assert!(request.body.is_empty());
        let url = url::Url::parse(&format!("http://fixture{}", request.target)).unwrap();
        let query = url.query_pairs().into_owned().collect::<BTreeMap<_, _>>();
        if query.contains_key("versions") {
            assert_eq!(url.path(), "/fixture-bucket");
            assert_eq!(query["prefix"], object);
            assert_eq!(query["max-keys"], "1000");
            assert_eq!(query.len(), 3);
            return listing_reply.clone();
        }
        assert_eq!(url.path(), format!("/fixture-bucket/{object}"));
        assert_eq!(query.len(), 1);
        match query["versionId"].as_str() {
            "r1" => {
                if interrupt && received.fetch_add(1, Ordering::SeqCst) == 0 {
                    request_sent.send(()).unwrap();
                }
                first_reply.clone()
            }
            "r2" => second_reply.clone(),
            version => panic!("unexpected registry version {version}"),
        }
    });
    let (client, injected) = if interrupt {
        interrupt_response_once(client, first_target.clone(), request_received)
    } else {
        (client, Arc::new(AtomicUsize::new(0)))
    };
    let read = registry_read(&client, &task.repo, "task").unwrap().unwrap();
    assert_eq!(canonical(&read).unwrap(), compact);
    let attempts = worker.finish();
    let listing_target = attempts[0].request.target.as_str();
    assert!(listing_target.contains("versions="));
    assert_eq!(attempts.last().unwrap().request.target, listing_target);
    // Immutable versions may interleave, including retries of r1. Both reads
    // remain bounded by the same before/after inventory, and r2 is read once.
    let reads = &attempts[1..attempts.len() - 1];
    assert!(reads.iter().all(|attempt| {
        attempt.request.target == first_target || attempt.request.target == second_target
    }));
    assert_eq!(
        reads
            .iter()
            .filter(|attempt| attempt.request.target == second_target)
            .count(),
        1
    );
    assert!(
        reads
            .iter()
            .any(|attempt| attempt.request.target == first_target)
    );
    let successful = attempts
        .iter()
        .filter(|attempt| attempt.response_sent)
        .collect::<Vec<_>>();
    assert!(successful.len() >= 4);
    let first = attempts
        .iter()
        .filter(|attempt| attempt.request.target == first_target)
        .collect::<Vec<_>>();
    assert!(first.iter().any(|attempt| attempt.response_sent));
    assert_eq!(injected.load(Ordering::SeqCst), usize::from(interrupt));
    if interrupt {
        // A real r1 request was already parsed by the server before its header
        // read failed. The abandoned response must not consume r2's reply.
        assert!(first.len() >= 2);
        assert!(first.iter().any(|attempt| !attempt.response_sent));
        assert!(
            first
                .iter()
                .all(|attempt| attempt.request.headers["authorization"].contains("SignedHeaders="))
        );
    }
}

#[test]
fn registry_get_requires_exact_payload_version_and_complete_body_count() {
    let request = json!({"VersionId":"registry-version"});
    let valid = json!({"VersionId":"registry-version","ContentLength":3});
    validate_registry_get(&valid, &request, 3).unwrap();
    for invalid in [
        json!({"VersionId":"another","ContentLength":3}),
        json!({"VersionId":"registry-version","ContentLength":3,"DeleteMarker":true}),
        json!({"VersionId":"registry-version","ContentLength":4}),
        json!({"VersionId":"registry-version"}),
        json!({"VersionId":"registry-version","ContentLength":3,"Size":4}),
    ] {
        assert!(validate_registry_get(&invalid, &request, 3).is_err());
    }
}

fn retrying_fixture() -> Fixture {
    let fixture = Fixture::new();
    fixture.store.state.borrow_mut().copy_retries = 5;
    fixture
}

#[test]
fn lost_copy_response_is_adopted_in_the_same_invocation_without_another_copy() {
    let mut fixture = retrying_fixture();
    fixture.store.source("data", "one", b"first", false);
    fixture.store.source("data", "two", b"second", false);
    fixture.reserve();
    fixture
        .store
        .state
        .borrow_mut()
        .lose
        .insert("copy_object".to_owned(), 1);
    let receipt = fixture.run("copy").unwrap();
    assert_eq!(receipt["status"], "copied");
    // The first copy landed although its response was lost; reconciliation
    // adopted that version, so each source version was copied exactly once.
    assert_eq!(fixture.store.count("copy_object"), 2);
    let versions = receipt["versions"].as_array().unwrap();
    assert_eq!(versions.len(), 2);
    assert_ne!(
        versions[0]["destination_version_id"],
        versions[1]["destination_version_id"]
    );
    fixture.run("verify").unwrap();
}

fn positions(fixture: &Fixture, method: &str) -> Vec<usize> {
    fixture
        .store
        .state
        .borrow()
        .calls
        .iter()
        .enumerate()
        .filter(|(_, call)| call.0 == method)
        .map(|(index, _)| index)
        .collect()
}

fn destination_versions(fixture: &Fixture) -> usize {
    fixture.store.versions("storage/2026/07/task/").len()
}

#[test]
fn busy_copy_is_sent_again_after_one_reconciliation() {
    let mut fixture = retrying_fixture();
    fixture.store.source("data", "source", b"payload", false);
    fixture.reserve();
    fixture
        .store
        .state
        .borrow_mut()
        .busy
        .insert("copy_object".to_owned(), 1);
    assert_eq!(fixture.run("copy").unwrap()["status"], "copied");
    let copies = positions(&fixture, "copy_object");
    assert_eq!(copies.len(), 2);
    // The provider refused before starting, so one look is enough.
    let between = positions(&fixture, "list_object_versions")
        .into_iter()
        .filter(|list| copies[0] < *list && *list < copies[1])
        .count();
    assert_eq!(between, 1);
    assert_eq!(destination_versions(&fixture), 1);
    fixture.run("verify").unwrap();
}

#[test]
fn unanswered_copy_is_sent_again_only_after_a_second_look_finds_it_absent() {
    let mut fixture = retrying_fixture();
    fixture.store.source("data", "source", b"payload", false);
    fixture.reserve();
    fixture
        .store
        .state
        .borrow_mut()
        .fail
        .insert("copy_object".to_owned(), 1);
    assert_eq!(fixture.run("copy").unwrap()["status"], "copied");
    let copies = positions(&fixture, "copy_object");
    assert_eq!(copies.len(), 2);
    let between = positions(&fixture, "list_object_versions")
        .into_iter()
        .filter(|list| copies[0] < *list && *list < copies[1])
        .count();
    assert_eq!(between, 2);
    assert_eq!(destination_versions(&fixture), 1);
    fixture.run("verify").unwrap();
}

#[test]
fn copy_that_lands_while_settling_is_adopted_and_not_sent_again() {
    let mut fixture = retrying_fixture();
    fixture.store.source("data", "one", b"first", false);
    fixture.store.source("data", "two", b"second", false);
    fixture.reserve();
    // Invisible to the first look after the failure, present at the second.
    fixture
        .store
        .state
        .borrow_mut()
        .late
        .insert("copy_object".to_owned(), (1, 2));
    assert_eq!(fixture.run("copy").unwrap()["status"], "copied");
    assert_eq!(positions(&fixture, "copy_object").len(), 2);
    assert_eq!(destination_versions(&fixture), 2);
    fixture.run("verify").unwrap();
}

#[test]
fn copy_that_lands_after_its_repeat_is_refused_before_any_further_version() {
    let mut fixture = retrying_fixture();
    fixture.store.source("data", "one", b"first", false);
    fixture.store.source("data", "two", b"second", false);
    fixture.reserve();
    // Still absent at both looks; it lands only once the repeat has been sent.
    fixture
        .store
        .state
        .borrow_mut()
        .late
        .insert("copy_object".to_owned(), (1, 3));
    let error = fixture.run("copy").unwrap_err();
    assert!(!error.is_transient(), "{error}");
    assert!(
        error
            .to_string()
            .contains("unrelated or ambiguous object history"),
        "{error}"
    );
    // The unanswered copy and its repeat; the second source version was not
    // touched, and the duplicate is there for cancellation to remove.
    assert_eq!(positions(&fixture, "copy_object").len(), 2);
    assert_eq!(destination_versions(&fixture), 2);
    assert!(fixture.journal()["versions"][1]["destination_version_id"].is_null());
    fixture.run("cancel").unwrap();
    assert_eq!(destination_versions(&fixture), 0);
}

#[test]
fn retry_budget_is_per_version() {
    let mut fixture = Fixture::new();
    fixture.store.state.borrow_mut().copy_retries = 1;
    fixture.store.source("data", "one", b"first", false);
    fixture.store.source("data", "two", b"second", false);
    fixture.reserve();
    {
        let mut state = fixture.store.state.borrow_mut();
        state.busy.insert("copy_object".to_owned(), 1);
        state.fail.insert("copy_object".to_owned(), 3);
    }
    assert_eq!(fixture.run("copy").unwrap()["status"], "copied");
    assert_eq!(positions(&fixture, "copy_object").len(), 4);
    assert_eq!(destination_versions(&fixture), 2);
}

#[test]
fn lost_multipart_completion_is_adopted_in_the_same_invocation() {
    let mut fixture = retrying_fixture();
    fixture.store.add(
        "storage/task/large",
        "source",
        b"large",
        false,
        Some(COPY_LIMIT + 1),
        json!({"Metadata":{"original":"kept"},"ContentType":"application/test","TagSet":[]}),
    );
    fixture.reserve();
    fixture
        .store
        .state
        .borrow_mut()
        .lose
        .insert("complete_multipart_upload".to_owned(), 1);
    let receipt = fixture.run("copy").unwrap();
    assert_eq!(receipt["status"], "copied");
    assert_eq!(fixture.store.count("complete_multipart_upload"), 1);
    assert_eq!(fixture.store.count("create_multipart_upload"), 1);
    assert_eq!(destination_versions(&fixture), 1);
    assert!(fixture.journal()["versions"][0]["multipart_upload_id"].is_null());
    fixture.run("verify").unwrap();
}

#[test]
fn failed_part_copy_restarts_the_multipart_copy_once() {
    let mut fixture = retrying_fixture();
    fixture.store.add(
        "storage/task/large",
        "source",
        b"large",
        false,
        Some(COPY_LIMIT + 1),
        json!({"Metadata":{},"TagSet":[]}),
    );
    fixture.reserve();
    fixture
        .store
        .state
        .borrow_mut()
        .fail
        .insert("upload_part_copy".to_owned(), 1);
    assert_eq!(fixture.run("copy").unwrap()["status"], "copied");
    assert_eq!(fixture.store.count("create_multipart_upload"), 2);
    assert_eq!(fixture.store.count("complete_multipart_upload"), 1);
    assert_eq!(destination_versions(&fixture), 1);
    fixture.run("verify").unwrap();
}

#[test]
fn unanswered_delete_marker_is_never_written_twice_in_one_invocation() {
    let mut fixture = retrying_fixture();
    fixture.store.source("data", "payload", b"payload", false);
    fixture.store.source("data", "marker", b"", true);
    fixture.reserve();
    fixture
        .store
        .state
        .borrow_mut()
        .fail
        .insert("delete_object".to_owned(), 1);
    let error = fixture.run("copy").unwrap_err();
    assert!(error.is_unanswered(), "{error}");
    assert_eq!(fixture.store.count("delete_object"), 1);
    // A later invocation, as before this retry existed, writes it.
    assert_eq!(fixture.run("copy").unwrap()["status"], "copied");
    assert_eq!(fixture.store.count("delete_object"), 2);
}

#[test]
fn lost_delete_marker_response_is_adopted_in_the_same_invocation() {
    let mut fixture = retrying_fixture();
    fixture.store.source("data", "payload", b"payload", false);
    fixture.store.source("data", "marker", b"", true);
    fixture.reserve();
    fixture
        .store
        .state
        .borrow_mut()
        .lose
        .insert("delete_object".to_owned(), 1);
    assert_eq!(fixture.run("copy").unwrap()["status"], "copied");
    assert_eq!(fixture.store.count("delete_object"), 1);
    fixture.run("verify").unwrap();
}

#[test]
fn persistent_copy_failure_stops_after_bounded_retries_and_stays_resumable() {
    let mut fixture = retrying_fixture();
    fixture.store.source("data", "source", b"payload", false);
    fixture.reserve();
    fixture.store.state.borrow_mut().fail_always = Some("copy_object".to_owned());
    let error = fixture.run("copy").unwrap_err();
    assert!(error.is_transient(), "{error}");
    assert_eq!(fixture.store.count("copy_object"), 6);
    let journal = fixture.journal();
    assert_eq!(journal["status"], "copying");
    assert_eq!(journal["versions"][0]["started"], true);
    assert!(journal["versions"][0]["destination_version_id"].is_null());
    fixture.store.state.borrow_mut().fail_always = None;
    assert_eq!(fixture.run("copy").unwrap()["status"], "copied");
    assert_eq!(fixture.store.count("copy_object"), 7);
}

#[test]
fn a_refusal_is_never_retried() {
    let mut fixture = retrying_fixture();
    fixture.store.source("data", "source", b"payload", false);
    fixture.reserve();
    fixture
        .store
        .state
        .borrow_mut()
        .reject
        .insert("copy_object".to_owned(), "AccessDenied".to_owned());
    let error = fixture.run("copy").unwrap_err();
    assert!(!error.is_transient(), "{error}");
    assert_eq!(fixture.store.count("copy_object"), 1);
}

#[test]
fn failed_abort_does_not_hide_a_pending_multipart_completion() {
    let mut fixture = retrying_fixture();
    fixture.store.add(
        "storage/task/large",
        "source",
        b"large",
        false,
        Some(COPY_LIMIT + 1),
        json!({"Metadata":{},"TagSet":[]}),
    );
    fixture.reserve();
    {
        // The completion gets no answer and lands while the copy settles; the
        // abort that follows the failure is turned away by a busy provider.
        let mut state = fixture.store.state.borrow_mut();
        state
            .late
            .insert("complete_multipart_upload".to_owned(), (1, 2));
        state.busy.insert("abort_multipart_upload".to_owned(), 1);
    }
    assert_eq!(fixture.run("copy").unwrap()["status"], "copied");
    assert_eq!(fixture.store.count("create_multipart_upload"), 1);
    assert_eq!(fixture.store.count("complete_multipart_upload"), 1);
    assert_eq!(destination_versions(&fixture), 1);
    fixture.run("verify").unwrap();
}

#[test]
fn failed_read_before_a_copy_does_not_wait_for_a_pending_write() {
    let mut fixture = retrying_fixture();
    fixture.store.source("data", "source", b"payload", false);
    fixture.reserve();
    // The source HEAD that precedes the copy loses its connection.
    let heads = fixture.store.count("head_object");
    fixture
        .store
        .state
        .borrow_mut()
        .fail
        .insert("head_object".to_owned(), heads + 1);
    assert_eq!(fixture.run("copy").unwrap()["status"], "copied");
    let copies = positions(&fixture, "copy_object");
    assert_eq!(copies.len(), 1);
    // One reconciliation between the failed attempt and the copy, not two.
    let first_head = positions(&fixture, "head_object")[heads];
    let between = positions(&fixture, "list_object_versions")
        .into_iter()
        .filter(|list| first_head < *list && *list < copies[0])
        .count();
    assert_eq!(between, 1);
}

#[test]
fn a_claim_answer_stands_only_for_the_same_claim_and_a_short_time_by_both_clocks() {
    let at = Instant::now();
    let wall = SystemTime::now();
    let seen = ("claim".to_owned(), at, wall);
    let window = Duration::from_secs(10);
    let nine = Duration::from_secs(9);
    let ten = Duration::from_secs(10);
    assert!(claim_is_recent(Some(&seen), "claim", at, wall, window));
    assert!(claim_is_recent(
        Some(&seen),
        "claim",
        at + nine,
        wall + nine,
        window
    ));
    assert!(!claim_is_recent(
        Some(&seen),
        "claim",
        at + ten,
        wall + ten,
        window
    ));
    // A suspended machine: the monotonic clock stood still, the wall clock
    // did not.
    assert!(!claim_is_recent(
        Some(&seen),
        "claim",
        at + Duration::from_secs(1),
        wall + Duration::from_secs(3600),
        window
    ));
    // A wall clock set backwards proves nothing about the age.
    assert!(!claim_is_recent(
        Some(&seen),
        "claim",
        at,
        wall - Duration::from_secs(1),
        window
    ));
    assert!(!claim_is_recent(Some(&seen), "another", at, wall, window));
    assert!(!claim_is_recent(None, "claim", at, wall, window));
    // No window means every check asks the remote, as tests do by default.
    assert!(!claim_is_recent(
        Some(&seen),
        "claim",
        at,
        wall,
        Duration::ZERO
    ));
    assert_eq!(claim_freshness(), Duration::ZERO);
}

fn claim_removed_after_first_copy(fixture: &Fixture) {
    fixture.store.state.borrow_mut().remove_claim_after = Some((
        "copy_object".to_owned(),
        fixture.remote.clone(),
        fixture.payload["reservation"]["ref"]
            .as_str()
            .unwrap()
            .to_owned(),
    ));
}

#[test]
fn a_recent_claim_answer_covers_payload_copies_but_never_completion() {
    TEST_CLAIM_FRESHNESS.set(Duration::from_secs(600));
    let mut fixture = Fixture::new();
    fixture.store.source("a", "one", b"payload", false);
    fixture.store.source("b", "two", b"payload", false);
    fixture.reserve();
    claim_removed_after_first_copy(&fixture);
    let error = fixture.run("copy").unwrap_err().to_string();
    // The second copy went out on the answer given before the first; the
    // final check asked the remote and refused to finish.
    assert!(error.contains("removed or replaced"), "{error}");
    assert_eq!(fixture.store.count("copy_object"), 2);
    assert_eq!(fixture.journal()["status"], "copying");
    // The refusal dropped the answer: nothing further is written.
    assert!(
        fixture
            .run("copy")
            .unwrap_err()
            .to_string()
            .contains("removed or replaced")
    );
    assert_eq!(fixture.store.count("copy_object"), 2);
    TEST_CLAIM_FRESHNESS.set(Duration::ZERO);
}

#[test]
fn a_delete_marker_is_never_written_on_a_recent_claim_answer() {
    TEST_CLAIM_FRESHNESS.set(Duration::from_secs(600));
    let mut fixture = Fixture::new();
    fixture.store.source("a", "one", b"payload", false);
    fixture.store.source("a", "two", b"", true);
    fixture.reserve();
    claim_removed_after_first_copy(&fixture);
    let error = fixture.run("copy").unwrap_err().to_string();
    assert!(error.contains("removed or replaced"), "{error}");
    assert_eq!(fixture.store.count("copy_object"), 1);
    assert_eq!(fixture.store.count("delete_object"), 0);
    TEST_CLAIM_FRESHNESS.set(Duration::ZERO);
}

#[test]
fn without_a_window_the_copy_after_a_lost_claim_is_not_sent() {
    let mut fixture = Fixture::new();
    fixture.store.source("a", "one", b"payload", false);
    fixture.store.source("b", "two", b"payload", false);
    fixture.reserve();
    claim_removed_after_first_copy(&fixture);
    assert!(fixture.run("copy").is_err());
    assert_eq!(fixture.store.count("copy_object"), 1);
}

/// A fixture that copies up to four versions at once and repeats failures.
fn batching_fixture(retries: usize) -> Fixture {
    let fixture = Fixture::new();
    fixture.store.state.borrow_mut().copy_retries = retries;
    fixture.store.state.borrow_mut().copy_workers = 4;
    fixture
}

fn copied_rows(fixture: &Fixture) -> usize {
    fixture.journal()["versions"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|row| row["destination_version_id"].is_string())
        .count()
}

#[test]
fn versions_of_different_objects_are_copied_together_and_one_object_keeps_its_order() {
    let mut fixture = batching_fixture(0);
    for object in ["a", "b", "c", "d", "e"] {
        fixture.store.source(object, "one", b"first", false);
    }
    fixture.store.source("a", "two", b"second", false);
    fixture.store.source("b", "gone", b"", true);
    fixture.store.source("f", "one", b"first", false);
    fixture.reserve();
    let receipt = fixture.run("copy").unwrap();
    assert_eq!(receipt["status"], "copied");
    assert_eq!(fixture.store.count("copy_object"), 7);
    assert_eq!(fixture.store.count("delete_object"), 1);
    assert_eq!(destination_versions(&fixture), 8);
    // The newest version of each object is the newest of its source.
    let latest = |object: &str| {
        fixture
            .store
            .versions(&format!("storage/2026/07/task/{object}"))
            .into_iter()
            .find(|version| version.value["IsLatest"] == true)
            .unwrap()
    };
    assert_eq!(latest("a").body, b"second");
    assert_eq!(latest("b").value["delete_marker"], true);
    assert_eq!(fixture.run("verify").unwrap()["status"], "verified");
}

#[test]
fn a_batch_never_holds_two_versions_of_one_object_or_a_version_written_alone() {
    let row = |object: &str, extra: Value| {
        let mut row = json!({"destination_object":object,"size":1,"delete_marker":false});
        for (name, value) in extra.as_object().unwrap() {
            row[name] = value.clone();
        }
        row
    };
    let journal = json!({"versions":[
        row("a", json!({"destination_version_id":"done"})),
        row("b", json!({})),
        row("c", json!({})),
        row("a", json!({})),
        row("d", json!({})),
    ]});
    // `a` was copied earlier in this scan, so its next version waits.
    assert_eq!(copy_batch_rows(&journal, 0, 16).unwrap(), [1, 2]);
    assert_eq!(copy_batch_rows(&journal, 0, 1).unwrap(), [1]);
    assert_eq!(copy_batch_rows(&journal, 3, 16).unwrap(), [3, 4]);
    for alone in [
        json!({"delete_marker":true}),
        json!({"multipart_upload_id":"upload"}),
        json!({"size":BATCH_COPY_LIMIT + 1}),
        json!({"size":null}),
    ] {
        let journal =
            json!({"versions":[row("a", json!({})), row("b", alone), row("c", json!({}))]});
        assert_eq!(copy_batch_rows(&journal, 0, 16).unwrap(), [0]);
        assert!(copy_batch_rows(&journal, 1, 16).unwrap().is_empty());
    }
}

#[test]
fn several_lost_answers_of_one_batch_are_each_adopted_by_their_token() {
    let mut fixture = batching_fixture(5);
    for object in ["a", "b", "c", "d"] {
        fixture.store.source(object, "one", b"payload", false);
    }
    fixture.reserve();
    fixture.store.state.borrow_mut().lose_copies = BTreeSet::from([2, 3]);
    assert_eq!(fixture.run("copy").unwrap()["status"], "copied");
    // Nothing was written twice.
    assert_eq!(fixture.store.count("copy_object"), 4);
    assert_eq!(destination_versions(&fixture), 4);
}

#[test]
fn an_interrupted_batch_with_several_pending_copies_resumes_without_another_copy() {
    let mut fixture = batching_fixture(0);
    for object in ["a", "b", "c", "d"] {
        fixture.store.source(object, "one", b"payload", false);
    }
    fixture.reserve();
    fixture.store.state.borrow_mut().lose_copies = BTreeSet::from([1, 4]);
    let error = fixture.run("copy").unwrap_err();
    assert!(error.is_transient() && error.is_unanswered(), "{error}");
    // The two answered copies were journaled before the failure was reported.
    assert_eq!(copied_rows(&fixture), 2);
    assert_eq!(fixture.run("copy").unwrap()["status"], "copied");
    assert_eq!(fixture.store.count("copy_object"), 4);
    assert_eq!(destination_versions(&fixture), 4);
}

#[test]
fn an_interrupted_batch_with_several_pending_copies_is_cancelled_completely() {
    let mut fixture = batching_fixture(0);
    for object in ["a", "b", "c", "d"] {
        fixture.store.source(object, "one", b"payload", false);
    }
    fixture.reserve();
    fixture.store.state.borrow_mut().lose_copies = BTreeSet::from([1, 4]);
    assert!(fixture.run("copy").is_err());
    assert_eq!(destination_versions(&fixture), 4);
    fixture.run("cancel").unwrap();
    assert_eq!(destination_versions(&fixture), 0);
}

#[test]
fn a_busy_copy_in_a_batch_is_sent_again_and_the_others_are_not() {
    let mut fixture = batching_fixture(5);
    for object in ["a", "b", "c", "d"] {
        fixture.store.source(object, "one", b"payload", false);
    }
    fixture.reserve();
    fixture
        .store
        .state
        .borrow_mut()
        .busy
        .insert("copy_object".to_owned(), 2);
    assert_eq!(fixture.run("copy").unwrap()["status"], "copied");
    assert_eq!(fixture.store.count("copy_object"), 5);
    assert_eq!(destination_versions(&fixture), 4);
}

#[test]
fn a_batch_copy_that_lands_after_its_repeat_is_refused_and_cancellable() {
    let mut fixture = batching_fixture(5);
    for object in ["a", "b", "c", "d", "e", "f"] {
        fixture.store.source(object, "one", b"payload", false);
    }
    fixture.reserve();
    // Absent at both looks; it lands only once the repeat has been sent.
    fixture
        .store
        .state
        .borrow_mut()
        .late
        .insert("copy_object".to_owned(), (2, 3));
    let error = fixture.run("copy").unwrap_err();
    assert!(!error.is_transient(), "{error}");
    assert!(
        error
            .to_string()
            .contains("unrelated or ambiguous object history"),
        "{error}"
    );
    // The first four, then the repeat together with the next two; the
    // duplicate was found before anything further was sent.
    assert_eq!(fixture.store.count("copy_object"), 7);
    assert_eq!(destination_versions(&fixture), 7);
    fixture.run("cancel").unwrap();
    assert_eq!(destination_versions(&fixture), 0);
}

#[test]
fn a_refused_copy_in_a_batch_is_not_repeated_and_keeps_what_was_answered() {
    let mut fixture = batching_fixture(5);
    for object in ["a", "b", "c", "d"] {
        fixture.store.source(object, "one", b"payload", false);
    }
    fixture.reserve();
    fixture.store.state.borrow_mut().refuse_copy = Some(2);
    fixture.store.state.borrow_mut().lose_copies = BTreeSet::from([3]);
    let error = fixture.run("copy").unwrap_err();
    // The refusal is what is reported, ahead of the unanswered copy.
    assert!(!error.is_transient(), "{error}");
    assert_eq!(fixture.store.count("copy_object"), 4);
    assert_eq!(copied_rows(&fixture), 2);
    // A later attempt adopts the unanswered copy and sends only the refused.
    fixture.store.state.borrow_mut().refuse_copy = None;
    assert_eq!(fixture.run("copy").unwrap()["status"], "copied");
    assert_eq!(fixture.store.count("copy_object"), 5);
    assert_eq!(destination_versions(&fixture), 4);
}

#[test]
fn a_foreign_version_at_a_pending_object_is_refused_whatever_else_is_pending() {
    let mut fixture = batching_fixture(0);
    for object in ["a", "b", "c"] {
        fixture.store.source(object, "one", b"payload", false);
    }
    fixture.reserve();
    fixture.store.state.borrow_mut().lose_copies = BTreeSet::from([1, 2]);
    assert!(fixture.run("copy").is_err());
    // Same object and bytes as a pending copy, but without its token.
    fixture.store.add(
        "storage/2026/07/task/a",
        "foreign",
        b"payload",
        false,
        None,
        Value::Null,
    );
    let error = fixture.run("copy").unwrap_err().to_string();
    assert!(
        error.contains("unrelated or ambiguous object history"),
        "{error}"
    );
    assert_eq!(fixture.store.count("copy_object"), 3);
}

#[test]
fn a_batch_persistently_failing_stops_within_its_budget_and_resumes() {
    let mut fixture = batching_fixture(2);
    for object in ["a", "b", "c"] {
        fixture.store.source(object, "one", b"payload", false);
    }
    fixture.reserve();
    fixture.store.state.borrow_mut().fail_always = Some("copy_object".to_owned());
    let error = fixture.run("copy").unwrap_err();
    assert!(error.is_transient(), "{error}");
    // Three attempts of three copies each, none applied.
    assert_eq!(fixture.store.count("copy_object"), 9);
    assert_eq!(destination_versions(&fixture), 0);
    fixture.store.state.borrow_mut().fail_always = None;
    assert_eq!(fixture.run("copy").unwrap()["status"], "copied");
    assert_eq!(destination_versions(&fixture), 3);
}

fn objects(fixture: &Fixture, names: &[&str]) {
    for object in names {
        fixture.store.source(object, "one", b"payload", false);
    }
}

#[test]
fn every_copy_of_a_batch_is_journaled_as_started_before_it_is_sent() {
    let mut fixture = batching_fixture(0);
    objects(&fixture, &["a", "b", "c", "d", "e", "f"]);
    fixture.store.source("f", "two", b"second", false);
    fixture.reserve();
    let state = PathBuf::from(fixture.payload["state_path"].as_str().unwrap());
    fixture.store.state.borrow_mut().require_started = Some(state);
    assert_eq!(fixture.run("copy").unwrap()["status"], "copied");
    // Four at once, then the two left, then the second version of `f` alone.
    assert_eq!(fixture.store.state.borrow().batches, [4, 2]);
    assert_eq!(fixture.store.count("copy_object"), 7);
}

#[test]
fn a_lost_claim_stops_the_next_batch_before_it_is_sent() {
    let mut fixture = batching_fixture(0);
    objects(&fixture, &["a", "b", "c", "d", "e", "f"]);
    fixture.reserve();
    claim_removed_after_first_copy(&fixture);
    let error = fixture.run("copy").unwrap_err().to_string();
    assert!(error.contains("removed or replaced"), "{error}");
    // The claim was asked once for the first batch and again for the second.
    assert_eq!(fixture.store.count("copy_object"), 4);
    assert_eq!(fixture.journal()["status"], "copying");
}

#[test]
fn a_changed_source_stops_a_batch_before_any_copy() {
    let mut fixture = batching_fixture(0);
    objects(&fixture, &["a", "b", "c"]);
    fixture.reserve();
    for version in &mut fixture.store.state.borrow_mut().versions {
        if version.value["Key"] == "storage/task/b" {
            version.value["ETag"] = "\"changed\"".into();
        }
    }
    assert!(fixture.run("copy").is_err());
    assert_eq!(fixture.store.count("copy_object"), 0);
}

#[test]
fn a_failed_source_read_of_a_batch_is_repeated_without_waiting_for_a_write() {
    let mut fixture = batching_fixture(5);
    objects(&fixture, &["a", "b", "c"]);
    fixture.reserve();
    let reads = fixture.store.count("head_object");
    fixture
        .store
        .state
        .borrow_mut()
        .fail
        .insert("head_object".to_owned(), reads + 2);
    assert_eq!(fixture.run("copy").unwrap()["status"], "copied");
    assert_eq!(fixture.store.count("copy_object"), 3);
    assert_eq!(destination_versions(&fixture), 3);
}

#[test]
fn a_batch_copy_that_lands_while_settling_is_adopted_and_not_sent_again() {
    let mut fixture = batching_fixture(5);
    objects(
        &fixture,
        &["a", "b", "c", "d", "e", "f", "g", "h", "i", "j"],
    );
    fixture.reserve();
    // Absent at the first look, there at the second.
    fixture
        .store
        .state
        .borrow_mut()
        .late
        .insert("copy_object".to_owned(), (2, 2));
    assert_eq!(fixture.run("copy").unwrap()["status"], "copied");
    assert_eq!(fixture.store.count("copy_object"), 10);
    assert_eq!(destination_versions(&fixture), 10);
}

#[test]
fn a_batch_copy_that_lands_after_its_repeat_stops_the_copy_at_the_next_batch() {
    let mut fixture = batching_fixture(5);
    objects(
        &fixture,
        &["a", "b", "c", "d", "e", "f", "g", "h", "i", "j"],
    );
    fixture.reserve();
    fixture
        .store
        .state
        .borrow_mut()
        .late
        .insert("copy_object".to_owned(), (2, 3));
    let error = fixture.run("copy").unwrap_err().to_string();
    assert!(
        error.contains("unrelated or ambiguous object history"),
        "{error}"
    );
    // Four, then the repeat with three more: the last three were never sent.
    assert_eq!(fixture.store.count("copy_object"), 8);
    fixture.run("cancel").unwrap();
    assert_eq!(destination_versions(&fixture), 0);
}

#[test]
fn an_interrupted_attempt_is_given_time_to_land_before_its_copies_are_repeated() {
    let mut fixture = batching_fixture(0);
    objects(&fixture, &["a", "b", "c", "d"]);
    fixture.reserve();
    // Unanswered, and still absent when the next attempt first looks: its
    // source listing and its first destination listing come before it lands.
    fixture
        .store
        .state
        .borrow_mut()
        .late
        .insert("copy_object".to_owned(), (2, 3));
    assert!(fixture.run("copy").unwrap_err().is_unanswered());
    assert_eq!(destination_versions(&fixture), 3);
    assert_eq!(fixture.run("copy").unwrap()["status"], "copied");
    // The second look found it: nothing was sent twice.
    assert_eq!(fixture.store.count("copy_object"), 4);
    assert_eq!(destination_versions(&fixture), 4);
}

#[test]
fn the_wait_for_an_interrupted_attempt_shrinks_with_the_time_since_it_last_saved() {
    let sent = SystemTime::now();
    let bound = Duration::from_secs(120);
    let after = |seconds| sent + Duration::from_secs(seconds);
    assert_eq!(settle_remaining(Some(sent), sent, bound), bound);
    assert_eq!(
        settle_remaining(Some(sent), after(100), bound),
        Duration::from_secs(20)
    );
    assert_eq!(
        settle_remaining(Some(sent), after(120), bound),
        Duration::ZERO
    );
    assert_eq!(
        settle_remaining(Some(sent), after(9999), bound),
        Duration::ZERO
    );
    // An unknown time, or one in the future, leaves everything to wait.
    assert_eq!(settle_remaining(None, sent, bound), bound);
    assert_eq!(settle_remaining(Some(after(5)), sent, bound), bound);
}

#[test]
fn a_version_too_large_to_share_a_batch_is_copied_alone() {
    let row = |object: &str, size: u64| json!({"destination_object":object,"size":size,"delete_marker":false});
    let journal = json!({"versions":[
        row("a", 1),
        row("b", BATCH_COPY_LIMIT),
        row("c", BATCH_COPY_LIMIT + 1),
        row("d", 1),
    ]});
    assert_eq!(copy_batch_rows(&journal, 0, 16).unwrap(), [0, 1]);
    assert!(copy_batch_rows(&journal, 2, 16).unwrap().is_empty());
}

fn copied_receipt(fixture: &mut Fixture) -> (Value, Value) {
    fixture.store.source("data", "source", b"payload", false);
    fixture.reserve();
    let receipt = fixture.run("copy").unwrap();
    let proof = fixture.claim_registry(&receipt);
    (receipt, proof)
}

#[test]
fn a_registry_write_the_provider_did_not_apply_is_repeated() {
    let mut fixture = Fixture::new();
    let (receipt, proof) = copied_receipt(&mut fixture);
    fixture
        .store
        .state
        .borrow_mut()
        .busy
        .insert("put_object".to_owned(), 1);
    assert_eq!(
        fixture.registry("publish", &receipt, &proof).unwrap()["status"],
        "published"
    );
    assert_eq!(fixture.store.count("put_object"), 2);
}

#[test]
fn a_registry_write_with_an_unknown_outcome_is_not_repeated() {
    let mut fixture = Fixture::new();
    let (receipt, proof) = copied_receipt(&mut fixture);
    fixture
        .store
        .state
        .borrow_mut()
        .fail
        .insert("put_object".to_owned(), 1);
    assert!(fixture.registry("publish", &receipt, &proof).is_err());
    assert_eq!(fixture.store.count("put_object"), 1);
    // A later publication finds nothing there and writes it once.
    assert_eq!(
        fixture.registry("publish", &receipt, &proof).unwrap()["status"],
        "published"
    );
    assert_eq!(fixture.store.count("put_object"), 2);
}

#[test]
fn a_copy_answered_as_not_applied_leaves_nothing_for_a_later_attempt_to_wait_for() {
    let mut fixture = batching_fixture(0);
    objects(&fixture, &["a", "b", "c"]);
    fixture.reserve();
    fixture
        .store
        .state
        .borrow_mut()
        .busy
        .insert("copy_object".to_owned(), 2);
    let error = fixture.run("copy").unwrap_err();
    assert!(error.is_transient() && !error.is_unanswered(), "{error}");
    let journal = fixture.journal();
    assert!(
        journal["versions"]
            .as_array()
            .unwrap()
            .iter()
            .all(|row| row.get("started").is_none())
    );
    assert_eq!(fixture.run("copy").unwrap()["status"], "copied");
    assert_eq!(fixture.store.count("copy_object"), 4);
}

#[test]
fn a_version_copied_alone_and_answered_as_not_applied_is_not_left_started() {
    let mut fixture = Fixture::new();
    fixture.store.source("data", "source", b"payload", false);
    fixture.reserve();
    fixture
        .store
        .state
        .borrow_mut()
        .busy
        .insert("copy_object".to_owned(), 1);
    assert!(fixture.run("copy").is_err());
    assert!(fixture.journal()["versions"][0].get("started").is_none());
    assert_eq!(fixture.run("copy").unwrap()["status"], "copied");
}

#[test]
fn a_registry_write_that_stays_unapplied_stops_within_its_budget() {
    let mut fixture = Fixture::new();
    let (receipt, proof) = copied_receipt(&mut fixture);
    fixture.store.state.borrow_mut().busy_always = Some("put_object".to_owned());
    assert!(fixture.registry("publish", &receipt, &proof).is_err());
    assert_eq!(
        fixture.store.count("put_object"),
        REGISTRY_WRITE_RETRIES + 1
    );
    fixture.store.state.borrow_mut().busy_always = None;
    assert_eq!(
        fixture.registry("publish", &receipt, &proof).unwrap()["status"],
        "published"
    );
}

/// A copied archive of `objects` payload objects and one delete marker.
fn verified_fixture(objects: usize) -> (Fixture, Value, Value) {
    let mut fixture = Fixture::new();
    for index in 0..objects {
        fixture.store.source(
            &format!("object-{index:03}"),
            &format!("source-{index}"),
            format!("payload {index}").as_bytes(),
            false,
        );
    }
    fixture.store.source("retired", "retired", b"", true);
    fixture.reserve();
    let receipt = fixture.run("copy").unwrap();
    let context = receipt_context(&receipt);
    (fixture, receipt, context)
}

#[test]
fn destination_heads_of_one_inventory_are_one_request_list_for_the_workers() {
    struct Batches<'a> {
        memory: &'a Memory,
        heads: RefCell<Vec<usize>>,
    }
    impl Storage for Batches<'_> {
        fn call(
            &self,
            operation: &str,
            args: &Value,
            body: Option<&[u8]>,
        ) -> std::result::Result<S3Response, S3Error> {
            self.memory.call(operation, args, body)
        }
        fn bucket(&self) -> &str {
            self.memory.bucket()
        }
        fn prefix(&self) -> &str {
            self.memory.prefix()
        }
        fn b2(&self) -> bool {
            false
        }
        fn read_heads(&self, requests: &[Value]) -> Result<Vec<Value>> {
            self.heads.borrow_mut().push(requests.len());
            requests
                .iter()
                .map(|args| Ok(self.call("head_object", args, None)?.value))
                .collect()
        }
    }
    let objects = 20;
    let (fixture, receipt, context) = verified_fixture(objects);
    let store = Batches {
        memory: &fixture.store,
        heads: RefCell::new(Vec::new()),
    };
    verify_history_with(&store, &context, &mut receipt.clone()).unwrap();
    // A chunk per worker count made every chunk wait for its slowest answer.
    assert_eq!(*store.heads.borrow(), [objects]);
}

#[test]
fn a_verified_history_is_confirmed_by_one_listing_without_another_head() {
    let (fixture, receipt, context) = verified_fixture(5);
    let heads = fixture.store.count("head_object");
    let verified = verified_history_with(&fixture.store, &context, &receipt).unwrap();
    assert_eq!(fixture.store.count("head_object"), heads + 5);
    assert!(!verified.additions);
    assert_eq!(verified.rows.len(), 6);
    let listings = fixture.store.count("list_object_versions");
    confirm_history_with(&fixture.store, &context, &receipt, &verified).unwrap();
    confirm_history_with(&fixture.store, &context, &receipt, &verified).unwrap();
    assert_eq!(fixture.store.count("head_object"), heads + 5);
    assert_eq!(fixture.store.count("list_object_versions"), listings + 2);
}

#[test]
fn a_confirmation_fails_when_any_listed_row_of_the_destination_differs() {
    let destination = "storage/2026/07/task/";
    type Change = fn(&mut Vec<Version>);
    let changes: [(&str, Change); 7] = [
        ("lost payload", |versions| {
            let at = versions
                .iter()
                .position(|row| row.value["delete_marker"] != true)
                .unwrap();
            versions.remove(at);
        }),
        ("lost marker", |versions| {
            let at = versions
                .iter()
                .position(|row| row.value["delete_marker"] == true)
                .unwrap();
            versions.remove(at);
        }),
        ("replaced", |versions| {
            versions[0].value["VersionId"] = "replacement".into();
        }),
        ("size", |versions| {
            let row = versions
                .iter_mut()
                .find(|row| row.value["delete_marker"] != true)
                .unwrap();
            row.value["Size"] = 999.into();
        }),
        ("etag", |versions| {
            let row = versions
                .iter_mut()
                .find(|row| row.value["delete_marker"] != true)
                .unwrap();
            row.value["ETag"] = "\"00000000000000000000000000000000\"".into();
        }),
        ("kind", |versions| {
            let row = versions
                .iter_mut()
                .find(|row| row.value["delete_marker"] != true)
                .unwrap();
            row.value["delete_marker"] = true.into();
        }),
        ("no longer current", |versions| {
            versions[0].value["IsLatest"] = false.into();
        }),
    ];
    for (name, change) in changes {
        let (fixture, receipt, context) = verified_fixture(3);
        let verified = verified_history_with(&fixture.store, &context, &receipt).unwrap();
        let heads = fixture.store.count("head_object");
        {
            let mut state = fixture.store.state.borrow_mut();
            let (mut copied, mut others): (Vec<_>, Vec<_>) = state
                .versions
                .drain(..)
                .partition(|row| row.value["Key"].as_str().unwrap().starts_with(destination));
            assert_eq!(copied.len(), 4);
            change(&mut copied);
            others.extend(copied);
            state.versions = others;
        }
        let error = confirm_history_with(&fixture.store, &context, &receipt, &verified)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("archive destination history changed after it was verified"),
            "{name}: {error}"
        );
        assert_eq!(fixture.store.count("head_object"), heads, "{name}");
    }
    // A version nothing in the receipt names changes the history as well.
    let (fixture, receipt, context) = verified_fixture(3);
    let verified = verified_history_with(&fixture.store, &context, &receipt).unwrap();
    fixture.store.add(
        &format!("{destination}foreign"),
        "foreign",
        b"foreign",
        false,
        None,
        Value::Null,
    );
    assert!(confirm_history_with(&fixture.store, &context, &receipt, &verified).is_err());
}

#[test]
fn a_confirmation_reads_every_head_again_for_another_receipt() {
    // The record of one receipt proves nothing about another.
    let (fixture, receipt, context) = verified_fixture(3);
    let verified = verified_history_with(&fixture.store, &context, &receipt).unwrap();
    let mut other = receipt.clone();
    other["versions"][0]["size"] = 12345.into();
    let heads = fixture.store.count("head_object");
    assert!(
        confirm_history_with(&fixture.store, &context, &other, &verified)
            .unwrap_err()
            .to_string()
            .contains("missing or mismatched")
    );
    assert!(fixture.store.count("head_object") > heads);
    // Nor is a destination version ever the replaceable null generation.
    let mut null = receipt.clone();
    null["versions"][0]["destination_version_id"] = "null".into();
    assert!(verified_history_with(&fixture.store, &context, &null).is_err());
}

#[test]
fn a_renamed_task_confirmation_allows_later_versions_but_no_lost_copy() {
    let (fixture, receipt) = renamed_history_fixture();
    let context = receipt_context(&receipt);
    let verified = verified_history_with(&fixture.store, &context, &receipt).unwrap();
    assert!(verified.additions);
    fixture.store.add(
        "storage/20260702-123456-renamed/data",
        "later",
        b"updated payload",
        false,
        None,
        Value::Null,
    );
    let heads = fixture.store.count("head_object");
    confirm_history_with(&fixture.store, &context, &receipt, &verified).unwrap();
    assert_eq!(fixture.store.count("head_object"), heads);
    let copied = receipt["versions"][0]["destination_version_id"].clone();
    fixture
        .store
        .state
        .borrow_mut()
        .versions
        .retain(|row| row.value["VersionId"] != copied);
    assert!(confirm_history_with(&fixture.store, &context, &receipt, &verified).is_err());
}

/// What a copy and a registry write do when the Git remote answers with an
/// HTTP `200` without a body, which Git reads as a remote without refs.
/// Each test runs in a process of its own.
#[cfg(unix)]
mod empty_answers {
    use super::*;
    use crate::git::empty_answer::{Remote, apart};

    #[test]
    fn an_empty_listing_is_a_lost_reservation_and_nothing_is_copied() {
        if !apart!() {
            return;
        }
        let mut fixture = Fixture::new();
        fixture.store.source("data", "source", b"payload", false);
        fixture.reserve();
        let Some(empty) = Remote::empty(&fixture.repo) else {
            return;
        };
        empty.answer_for(&fixture.repo, "origin");
        let error = fixture.run("copy").unwrap_err().to_string();
        assert!(
            error.contains("archive copy reservation Git claim was removed or replaced"),
            "{error}"
        );
        assert!(empty.served() >= 1);
        for operation in ["copy_object", "put_object", "delete_object"] {
            assert_eq!(fixture.store.count(operation), 0, "{operation}");
        }
    }

    #[test]
    fn an_empty_listing_is_a_lost_binding_and_the_registry_is_not_written() {
        if !apart!() {
            return;
        }
        let mut fixture = Fixture::new();
        fixture.store.source("data", "source", b"payload", false);
        fixture.reserve();
        let receipt = fixture.run("copy").unwrap();
        let proof = fixture.claim_registry(&receipt);
        let copies = fixture.store.count("copy_object");
        let Some(empty) = Remote::empty(&fixture.repo) else {
            return;
        };
        empty.answer_for(&fixture.repo, "origin");
        for operation in ["publish", "cancel"] {
            let error = fixture
                .registry(operation, &receipt, &proof)
                .unwrap_err()
                .to_string();
            assert!(
                error.contains("archive registry Git CAS binding was removed or replaced"),
                "{operation}: {error}"
            );
        }
        assert!(empty.served() >= 2);
        assert_eq!(fixture.store.count("copy_object"), copies);
        assert_eq!(fixture.store.count("put_object"), 0);
        assert_eq!(fixture.store.count("delete_object"), 0);
    }

    #[test]
    fn an_empty_listing_of_the_shared_branch_is_a_stale_publication_proof() {
        if !apart!() {
            return;
        }
        let mut fixture = Fixture::new();
        fixture.store.source("data", "source", b"payload", false);
        fixture.reserve();
        let receipt = fixture.run("copy").unwrap();
        let mut proof = fixture.claim_registry(&receipt);
        let repo = &fixture.repo;
        repo.run(["config", "user.name", "Native archive fixture"])
            .unwrap();
        repo.run(["config", "user.email", "fixture@example.invalid"])
            .unwrap();
        let path = "2026/07/task/.workspace-mgr-archive.json";
        fs::create_dir_all(repo.root.join(path).parent().unwrap()).unwrap();
        fs::write(repo.root.join(path), canonical(&receipt).unwrap()).unwrap();
        repo.run(["add", path]).unwrap();
        repo.run(["commit", "-q", "-m", "Record exact published receipt"])
            .unwrap();
        repo.run(["push", "-q", "origin", "main"]).unwrap();
        object_mut(&mut proof).unwrap().remove("state_path");
        proof["publication_oid"] = repo
            .run(["rev-parse", "HEAD"])
            .unwrap()
            .stdout
            .trim()
            .into();
        proof["receipt_path"] = path.into();
        // The binding is listed by the remote (1), the shared branch is
        // answered empty (2).
        let Some(remote) =
            Remote::serving(repo, Path::new(&fixture.remote), |listing| listing == 2)
        else {
            return;
        };
        remote.answer_for(repo, "origin");
        let error = fixture
            .registry("publish", &receipt, &proof)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains(
                "archive registry publication proof is not the current configured shared branch"
            ),
            "{error}"
        );
        assert_eq!(remote.listings(), 2);
        assert_eq!(fixture.store.count("put_object"), 0);
        assert_eq!(fixture.store.count("delete_object"), 0);
        // With both answered by the remote the same proof publishes.
        assert_eq!(
            fixture.registry("publish", &receipt, &proof).unwrap()["status"],
            "published"
        );
    }
}
