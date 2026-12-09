//! Native exact-version archive transport and immutable registry protocol.
//!
//! Receipts and private journals remain compatible with the 0.6.1 adapter.
//! Every mutation is authorized by the existing Git claims; S3 never supplies
//! an implicit retry for a write whose response may have been lost. A copy
//! that fails transiently is repeated only after the destination has been
//! reconciled against the private journal, exactly as a later invocation
//! would recover it; when the outcome of the failed write is unknown, only
//! after a wait that outlasts the copy and a second reconciliation.
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{BufReader, Write};
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use base64::Engine;
use md5::Md5;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::config::Config;
use crate::error::{Error, IoContext, Result};
use crate::git::GitRepo;
use crate::hex::encode_lower;
use crate::native_s3::{S3Client, S3Error, S3Response};
use crate::process;
use crate::purge_run::PurgeRun;

const MAX_PAGES: usize = 100_000;
const COPY_LIMIT: u64 = 5 * (1 << 30);
const COPY_PART_SIZE: u64 = 512 * (1 << 20);
const READ_WORKERS: usize = 16;
/// HEAD requests of one inventory in flight at once: as many as the client
/// keeps idle connections for, so that every worker reuses a connection.
const HEAD_WORKERS: usize = 32;
/// Repeats of one version's copy after transient failures, each preceded by a
/// delay and a reconciliation of the destination with the journal.
const COPY_RETRIES: usize = 5;
/// Repeats of the read-only Git claim check when Git cannot answer.
const CLAIM_READ_RETRIES: usize = 3;
/// Repeats of a registry receipt write the provider did not apply.
const REGISTRY_WRITE_RETRIES: usize = 4;
/// Versions of different objects whose copy requests are in flight at once.
const COPY_WORKERS: usize = 16;
/// The largest version copied together with others. A larger one is copied
/// alone, so that a slow copy does not hold back the answers of fast ones.
const BATCH_COPY_LIMIT: u64 = 256 * (1 << 20);
/// How long the remote's answer about a copy claim stands in for asking again
/// while versions are being copied. Asking before every version cost one Git
/// round trip each, most of the time of a copy of thousands of small versions.
/// The price is bounded: should the claim be removed or replaced out of band,
/// payload copies started within this window of the last answer are still
/// sent, where before only the request already in flight was. Each of those
/// carries this transaction's token and is found by `cancel`. The writes that
/// cannot be attributed or that finish a large object, a delete marker and a
/// multipart completion, and the first and final checks of a copy, always ask.
const CLAIM_FRESHNESS: Duration = Duration::from_secs(10);

/// The claim the remote last confirmed and when, by the monotonic clock and by
/// the wall clock: the monotonic clock stops while the machine is suspended.
type ClaimSeen = (String, Instant, SystemTime);

thread_local! {
    static CLAIM_SEEN: RefCell<Option<ClaimSeen>> = const { RefCell::new(None) };
    #[cfg(test)]
    static TEST_CLAIM_FRESHNESS: std::cell::Cell<Duration> =
        const { std::cell::Cell::new(Duration::ZERO) };
}

/// Tests ask the remote every time unless one sets a window for its thread.
fn claim_freshness() -> Duration {
    if cfg!(test) {
        #[cfg(test)]
        return TEST_CLAIM_FRESHNESS.get();
    }
    CLAIM_FRESHNESS
}

/// Whether `seen` answers for `claim` within `window` by both clocks. A wall
/// clock that went backwards makes the answer stale.
fn claim_is_recent(
    seen: Option<&ClaimSeen>,
    claim: &str,
    now: Instant,
    wall: SystemTime,
    window: Duration,
) -> bool {
    seen.is_some_and(|(known, at, at_wall)| {
        known == claim
            && now.saturating_duration_since(*at) < window
            && wall
                .duration_since(*at_wall)
                .is_ok_and(|elapsed| elapsed < window)
    })
}

/// How long the provider may take to answer a server-side copy of `size`
/// bytes: two minutes plus a second per MiB, within the whole-request limit.
/// Giving up earlier would leave the outcome of a healthy copy unknown.
fn copy_response_bound(size: u64) -> Duration {
    Duration::from_secs((120 + size / (1 << 20)).min(1800))
}

/// How much longer a write may still land that was sent no earlier than
/// `sent`, when it can take `bound` to land. The journal is saved right before
/// every request that creates a version, so its last save is that time. An
/// unknown or future time leaves the whole bound to wait.
fn settle_remaining(sent: Option<SystemTime>, now: SystemTime, bound: Duration) -> Duration {
    sent.and_then(|sent| now.duration_since(sent).ok())
        .map_or(bound, |elapsed| bound.saturating_sub(elapsed))
}

/// How long to wait for a write whose answer never arrived before concluding
/// that the provider did not apply it: as long as a copy of that size may take
/// to answer, counted from the failure because the request may have been lost
/// the moment it was sent.
fn settle_delay(size: u64) -> Duration {
    if cfg!(test) {
        return Duration::from_millis(1);
    }
    copy_response_bound(size)
}
const SOURCE_FIELDS: [&str; 9] = [
    "source_object",
    "destination_object",
    "source_version_id",
    "source_last_modified",
    "source_is_latest",
    "source_list_order",
    "delete_marker",
    "size",
    "source_etag",
];
const COPY_HEADERS: [&str; 14] = [
    "CacheControl",
    "ContentDisposition",
    "ContentEncoding",
    "ContentLanguage",
    "ContentType",
    "Expires",
    "WebsiteRedirectLocation",
    "StorageClass",
    "ServerSideEncryption",
    "SSEKMSKeyId",
    "BucketKeyEnabled",
    "ObjectLockMode",
    "ObjectLockRetainUntilDate",
    "ObjectLockLegalHoldStatus",
];
const PRIVATE_FIELDS: [&str; 5] = [
    "started",
    "multipart_upload_id",
    "cancel_started",
    "cancel_deleted",
    "cancel_owned_versions",
];

trait Storage {
    fn call(
        &self,
        operation: &str,
        args: &Value,
        body: Option<&[u8]>,
    ) -> std::result::Result<S3Response, S3Error>;
    /// A call whose answer the provider can take up to `response` to begin,
    /// such as a server-side copy of a known size.
    fn call_within(
        &self,
        operation: &str,
        args: &Value,
        body: Option<&[u8]>,
        _response: Duration,
    ) -> std::result::Result<S3Response, S3Error> {
        self.call(operation, args, body)
    }
    fn bucket(&self) -> &str;
    fn prefix(&self) -> &str;
    fn b2(&self) -> bool;
    /// How often one version's copy is repeated after a transient failure.
    fn copy_retries(&self) -> usize {
        COPY_RETRIES
    }
    /// How many versions of different objects are copied at once.
    fn copy_workers(&self) -> usize {
        1
    }
    /// Sends one `copy_object` per request, each with its own response bound,
    /// and returns every outcome in request order.
    fn copy_objects(
        &self,
        requests: &[(Value, Duration)],
    ) -> Result<Vec<std::result::Result<S3Response, S3Error>>> {
        Ok(requests
            .iter()
            .map(|(args, bound)| self.call_within("copy_object", args, None, *bound))
            .collect())
    }
    fn read_heads(&self, requests: &[Value]) -> Result<Vec<Value>> {
        requests
            .iter()
            .map(|args| Ok(self.call("head_object", args, None)?.value))
            .collect()
    }
    fn read_registry(&self, args: &Value) -> Result<Value> {
        let response = self.call("get_object", args, None)?;
        validate_registry_get(&response.value, args, response.body.len() as u64)?;
        serde_json::from_slice(&response.body)
            .map_err(|error| message(format!("invalid archive registry JSON: {error}")))
    }
    fn read_registries(&self, requests: &[Value], _limit: usize) -> Result<Vec<Value>> {
        requests
            .iter()
            .map(|args| self.read_registry(args))
            .collect()
    }
}

impl Storage for S3Client {
    fn call(
        &self,
        operation: &str,
        args: &Value,
        body: Option<&[u8]>,
    ) -> std::result::Result<S3Response, S3Error> {
        self.call_s3(operation, args, body)
    }
    fn call_within(
        &self,
        operation: &str,
        args: &Value,
        body: Option<&[u8]>,
        response: Duration,
    ) -> std::result::Result<S3Response, S3Error> {
        S3Client::call_within(self, operation, args, body, Some(response))
    }
    fn bucket(&self) -> &str {
        &self.bucket
    }
    fn prefix(&self) -> &str {
        &self.prefix
    }
    fn b2(&self) -> bool {
        self.b2
    }
    fn copy_workers(&self) -> usize {
        COPY_WORKERS
    }
    fn copy_objects(
        &self,
        requests: &[(Value, Duration)],
    ) -> Result<Vec<std::result::Result<S3Response, S3Error>>> {
        crate::native_versions::bounded_map_with_workers(
            requests,
            COPY_WORKERS,
            false,
            |(args, bound): &(Value, Duration)| {
                Ok(S3Client::call_within(
                    self,
                    "copy_object",
                    args,
                    None,
                    Some(*bound),
                ))
            },
        )
    }
    fn read_heads(&self, requests: &[Value]) -> Result<Vec<Value>> {
        parallel_heads(self, requests)
    }
    fn read_registry(&self, args: &Value) -> Result<Value> {
        let scratch = tempfile::tempdir().at(std::env::temp_dir())?;
        let path = scratch.path().join("receipt.json");
        let response = self.get_to_file(args, &path)?;
        let input = fs::File::open(&path).at(&path)?;
        validate_registry_get(&response.value, args, input.metadata().at(&path)?.len())?;
        serde_json::from_reader(BufReader::new(input))
            .map_err(|error| message(format!("invalid archive registry JSON: {error}")))
    }
    fn read_registries(&self, requests: &[Value], limit: usize) -> Result<Vec<Value>> {
        parallel_registries(self, requests, limit)
    }
}

/// HEAD requests in flight across every inventory of this process. A cleanup
/// run verifies several destinations at once; together they stay within the
/// connections the client keeps open instead of multiplying them.
static HEADS_IN_FLIGHT: (std::sync::Mutex<usize>, std::sync::Condvar) =
    (std::sync::Mutex::new(0), std::sync::Condvar::new());

struct HeadSlot;

impl HeadSlot {
    fn take() -> Self {
        let (count, freed) = &HEADS_IN_FLIGHT;
        let mut count = count
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        while *count >= HEAD_WORKERS {
            count = freed
                .wait(count)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
        *count += 1;
        Self
    }
}

impl Drop for HeadSlot {
    fn drop(&mut self) {
        let (count, freed) = &HEADS_IN_FLIGHT;
        *count
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) -= 1;
        freed.notify_one();
    }
}

/// The answers are used only when every request succeeded, so no further
/// request is started once one has failed.
fn parallel_heads(store: &(impl Storage + Sync), requests: &[Value]) -> Result<Vec<Value>> {
    crate::native_versions::bounded_map_with_workers(
        requests,
        HEAD_WORKERS,
        true,
        |args: &Value| {
            let _slot = HeadSlot::take();
            Ok(store.call("head_object", args, None)?.value)
        },
    )
}

fn parallel_registries(
    store: &(impl Storage + Sync),
    requests: &[Value],
    limit: usize,
) -> Result<Vec<Value>> {
    crate::native_versions::bounded_map_with_workers(
        requests,
        limit.clamp(1, READ_WORKERS),
        false,
        |args: &Value| store.read_registry(args),
    )
}

fn checked_heads(store: &impl Storage, requests: &[Value]) -> Result<Vec<Value>> {
    let responses = store.read_heads(requests)?;
    if responses.len() != requests.len() {
        return Err(message(
            "archive HEAD batch returned an incomplete inventory",
        ));
    }
    Ok(responses)
}

fn validate_registry_get(info: &Value, request: &Value, count: u64) -> Result<()> {
    if info["VersionId"] != request["VersionId"]
        || info["DeleteMarker"] == true
        || info["delete_marker"] == true
    {
        return Err(message(
            "archive registry read did not return its exact requested payload version",
        ));
    }
    let size = info
        .get("ContentLength")
        .or_else(|| info.get("Size"))
        .and_then(Value::as_u64)
        .ok_or_else(|| message("archive registry GET returned no complete payload size"))?;
    if size != count
        || info
            .get("Size")
            .and_then(Value::as_u64)
            .is_some_and(|listed| listed != count)
    {
        return Err(message(
            "archive registry GET has a mismatched payload count",
        ));
    }
    Ok(())
}

fn message(text: impl Into<String>) -> Error {
    Error::message(text)
}
fn text<'a>(value: &'a Value, key: &str) -> Result<&'a str> {
    value
        .get(key)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| message(format!("archive record has no {key}")))
}
fn rows(value: &Value) -> Result<&Vec<Value>> {
    value
        .get("versions")
        .and_then(Value::as_array)
        .ok_or_else(|| message("archive receipt contains no version inventory"))
}
fn object_mut(value: &mut Value) -> Result<&mut Map<String, Value>> {
    value
        .as_object_mut()
        .ok_or_else(|| message("archive record is not an object"))
}
fn canonical(value: &Value) -> Result<Vec<u8>> {
    serde_json::to_vec(value).map_err(|error| message(error.to_string()))
}
fn digest(bytes: &[u8]) -> String {
    encode_lower(Sha256::digest(bytes))
}
fn etag(value: &Value) -> Option<&str> {
    value
        .as_str()
        .map(|value| value.trim_matches('"'))
        .filter(|value| !value.is_empty())
}
fn timestamp(value: &Value) -> Result<String> {
    let raw = value
        .as_str()
        .ok_or_else(|| message("S3 history contains no timezone-aware timestamp"))?;
    let date = crate::timestamp::parse_rfc3339(raw)
        .ok_or_else(|| message("S3 history contains an invalid timestamp"))?;
    Ok(crate::timestamp::utc_isoformat(date))
}
fn relative_path(raw: &str) -> Result<&str> {
    if raw.is_empty()
        || raw.starts_with('/')
        || raw
            .split('/')
            .any(|part| part.is_empty() || part == "." || part == "..")
    {
        return Err(message(format!("invalid archive task path: {raw:?}")));
    }
    Ok(raw)
}
fn key(store: &impl Storage, object: &str) -> String {
    if store.prefix().is_empty() {
        object.to_owned()
    } else {
        format!("{}/{object}", store.prefix())
    }
}
fn context(store: &impl Storage, payload: &Value) -> Result<Value> {
    let source = relative_path(text(payload, "source")?)?;
    let destination = relative_path(text(payload, "destination")?)?;
    if source == destination
        || source.starts_with(&format!("{destination}/"))
        || destination.starts_with(&format!("{source}/"))
    {
        return Err(message(
            "archive source and destination task paths must not overlap",
        ));
    }
    Ok(
        json!({"schema_version":1,"remote":"workspace-mgr","bucket":store.bucket(),
              "remote_prefix":store.prefix(),"source":source,"destination":destination}),
    )
}
fn receipt_context(receipt: &Value) -> Value {
    let mut context: Value = [
        "schema_version",
        "remote",
        "bucket",
        "remote_prefix",
        "source",
        "destination",
    ]
    .into_iter()
    .map(|name| (name.to_owned(), receipt[name].clone()))
    .collect::<Map<String, Value>>()
    .into();
    if supported_copy_schema(receipt) {
        context["schema_version"] = 1.into();
    }
    context
}
fn supported_copy_schema(receipt: &Value) -> bool {
    receipt["schema_version"] == 1
        || receipt["schema_version"] == crate::policy::ARCHIVE_COPY_JOURNAL_SCHEMA_VERSION
}
fn validate_receipt(receipt: &Value, context: &Value) -> Result<()> {
    if !receipt.is_object() || receipt_context(receipt) != *context {
        return Err(message(
            "archive receipt does not match its source, destination, or remote",
        ));
    }
    let source = text(context, "source")?;
    let destination = text(context, "destination")?;
    let mut sources = BTreeSet::new();
    let mut destinations = BTreeSet::new();
    for row in rows(receipt)? {
        if !row.is_object() || SOURCE_FIELDS.iter().any(|name| row.get(*name).is_none()) {
            return Err(message(
                "archive receipt contains incomplete version records",
            ));
        }
        let old = text(row, "source_object")?;
        let suffix = old
            .strip_prefix(&format!("{source}/"))
            .ok_or_else(|| message("archive receipt escaped its source task"))?;
        if row["destination_object"] != format!("{destination}/{suffix}") {
            return Err(message("archive receipt escaped its destination task"));
        }
        if !sources.insert((old, text(row, "source_version_id")?)) {
            return Err(message(
                "archive receipt contains missing or repeated source versions",
            ));
        }
        timestamp(&row["source_last_modified"])?;
        if !row["source_is_latest"].is_boolean()
            || !row["delete_marker"].is_boolean()
            || row["source_list_order"].as_u64().is_none()
        {
            return Err(message(
                "archive receipt contains invalid version chronology",
            ));
        }
        if row["delete_marker"] == true {
            if !row["size"].is_null() || !row["source_etag"].is_null() {
                return Err(message(
                    "archive receipt gives payload metadata to a delete marker",
                ));
            }
        } else if row["size"].as_u64().is_none() || etag(&row["source_etag"]).is_none() {
            return Err(message(
                "archive receipt contains incomplete payload metadata",
            ));
        }
        if !row["destination_version_id"].is_null() {
            let version = text(row, "destination_version_id")?;
            if version == "null"
                || !destinations.insert((text(row, "destination_object")?, version))
            {
                return Err(message(
                    "archive receipt contains missing or repeated destination versions",
                ));
            }
        }
    }
    Ok(())
}
fn load_journal(path: &Path) -> Result<Option<Value>> {
    if !path.is_absolute() || path.is_symlink() {
        return Err(message(
            "archive journal must be an absolute regular-file path",
        ));
    }
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(source) => {
            return Err(Error::Io {
                path: path.to_owned(),
                source,
            });
        }
    };
    if !path.is_file() {
        return Err(message("archive journal must be a regular file"));
    }
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|error| message(format!("invalid archive journal: {error}")))
}
fn load_copy_journal(path: &Path) -> Result<Option<Value>> {
    let journal = load_journal(path)?;
    if journal
        .as_ref()
        .is_some_and(|value| !supported_copy_schema(value))
    {
        return Err(message(
            "private archive copy journal has an unsupported schema",
        ));
    }
    Ok(journal)
}
fn save_journal(path: &Path, journal: &Value) -> Result<()> {
    if !path.is_absolute() || path.is_symlink() {
        return Err(message(
            "archive journal must be an absolute regular-file path",
        ));
    }
    let parent = path
        .parent()
        .ok_or_else(|| message("archive journal has no parent"))?;
    if !supported_copy_schema(journal) {
        return Err(message(
            "private archive copy journal has an unsupported schema",
        ));
    }
    let mut upgraded = journal.clone();
    upgraded["schema_version"] = crate::policy::ARCHIVE_COPY_JOURNAL_SCHEMA_VERSION.into();
    fs::create_dir_all(parent).at(parent)?;
    let mut temporary = tempfile::NamedTempFile::new_in(parent).at(parent)?;
    let mut body =
        serde_json::to_vec_pretty(&upgraded).map_err(|error| message(error.to_string()))?;
    body.push(b'\n');
    temporary.write_all(&body).at(path)?;
    temporary.as_file().sync_all().at(path)?;
    temporary.persist(path).map_err(|error| Error::Io {
        path: path.to_owned(),
        source: error.error,
    })?;
    fs::File::open(parent).at(parent)?.sync_all().at(parent)?;
    Ok(())
}
fn list_versions(store: &impl Storage, prefix: &str) -> Result<Vec<Value>> {
    let mut request = json!({"Bucket":store.bucket(),"Prefix":prefix,"MaxKeys":1000});
    let mut result = Vec::new();
    let mut seen = BTreeSet::new();
    let mut markers = BTreeSet::new();
    for _ in 0..MAX_PAGES {
        let response = store.call("list_object_versions", &request, None)?.value;
        for section in ["Versions", "DeleteMarkers"] {
            if let Some(items) = response.get(section).and_then(Value::as_array) {
                for item in items {
                    let name = text(item, "Key")?;
                    let version = text(item, "VersionId")?;
                    if !name.starts_with(prefix)
                        || !seen.insert((name.to_owned(), version.to_owned()))
                    {
                        return Err(message(
                            "S3 history listing escaped its prefix or repeated an object version",
                        ));
                    }
                    let mut item = item.clone();
                    item["delete_marker"] = (section == "DeleteMarkers").into();
                    result.push(item);
                }
            }
        }
        if response["IsTruncated"] != true {
            return Ok(result);
        }
        let marker = (
            text(&response, "NextKeyMarker")?.to_owned(),
            text(&response, "NextVersionIdMarker")?.to_owned(),
        );
        if !markers.insert(marker.clone()) {
            return Err(message(
                "S3 history listing has missing or repeated pagination markers",
            ));
        }
        request["KeyMarker"] = marker.0.into();
        request["VersionIdMarker"] = marker.1.into();
    }
    Err(message(
        "S3 history listing exceeded the archive pagination limit",
    ))
}
fn destination_inventory(store: &impl Storage, context: &Value) -> Result<Vec<Value>> {
    list_versions(
        store,
        &key(store, &format!("{}/", text(context, "destination")?)),
    )
}
fn source_inventory(store: &impl Storage, context: &Value) -> Result<Vec<Value>> {
    let source = text(context, "source")?;
    let destination = text(context, "destination")?;
    let prefix = key(store, &format!("{source}/"));
    let mut rows = Vec::new();
    let mut latest = BTreeMap::<String, (usize, usize)>::new();
    for (index, item) in list_versions(store, &prefix)?.into_iter().enumerate() {
        let suffix = text(&item, "Key")?
            .strip_prefix(&prefix)
            .ok_or_else(|| message("S3 history escaped source task"))?;
        let deleted = item["delete_marker"] == true;
        let size = if deleted {
            Value::Null
        } else {
            item["Size"].clone()
        };
        let source_etag = if deleted {
            Value::Null
        } else {
            etag(&item["ETag"]).map(Value::from).unwrap_or(Value::Null)
        };
        if !deleted && (size.as_u64().is_none() || source_etag.is_null()) {
            return Err(message("S3 history contains incomplete payload metadata"));
        }
        let object = format!("{source}/{suffix}");
        let group = latest.entry(object.clone()).or_default();
        group.0 += 1;
        group.1 += usize::from(item["IsLatest"] == true);
        rows.push(json!({"source_object":object,"destination_object":format!("{destination}/{suffix}"),
            "source_version_id":item["VersionId"],"destination_version_id":null,
            "source_last_modified":timestamp(&item["LastModified"])? ,"source_is_latest":item["IsLatest"] == true,
            "source_list_order":index,"delete_marker":deleted,"size":size,"source_etag":source_etag,"destination_etag":null}));
    }
    if latest.values().any(|(_, latest)| *latest != 1) {
        return Err(message(
            "S3 history does not identify exactly one current version per object",
        ));
    }
    rows.sort_by(|left, right| {
        left["source_object"]
            .as_str()
            .cmp(&right["source_object"].as_str())
            .then_with(|| {
                (left["source_is_latest"] == true).cmp(&(right["source_is_latest"] == true))
            })
            .then_with(|| {
                left["source_last_modified"]
                    .as_str()
                    .cmp(&right["source_last_modified"].as_str())
            })
            .then_with(|| {
                right["source_list_order"]
                    .as_u64()
                    .cmp(&left["source_list_order"].as_u64())
            })
    });
    Ok(rows)
}
fn source_signature(rows: &[Value]) -> Value {
    rows.iter()
        .map(|row| {
            SOURCE_FIELDS
                .into_iter()
                .map(|name| (name.to_owned(), row[name].clone()))
                .collect::<Map<String, Value>>()
                .into()
        })
        .collect::<Vec<Value>>()
        .into()
}
fn token(journal: &Value, row: &Value) -> Result<String> {
    let rendered = serde_json::to_string(&json!([
        text(journal, "transaction_id")?,
        text(row, "source_object")?,
        text(row, "source_version_id")?
    ]))
    .map_err(|error| message(error.to_string()))?;
    // The 0.6.1 Python journal uses json.dumps(..., ensure_ascii=True)
    // for this token alone. Preserve those bytes, including UTF-16 pairs,
    // so existing copies remain recoverable and cancellable.
    let mut ascii = String::with_capacity(rendered.len());
    for character in rendered.chars() {
        if character <= '\u{7e}' {
            ascii.push(character);
        } else {
            let mut buffer = [0u16; 2];
            for code in character.encode_utf16(&mut buffer) {
                ascii.push_str(&format!("\\u{code:04x}"));
            }
        }
    }
    Ok(digest(ascii.as_bytes()))
}
fn metadata_key(journal: &Value) -> Result<String> {
    // B2 file-info names are limited to 50 UTF-8 bytes and lowercased by
    // the provider. This selector is 50 ASCII bytes; the value still carries
    // the complete transaction/source-version token, never a truncated proof.
    let transaction = digest(text(journal, "transaction_id")?.as_bytes());
    Ok(format!("wm-ac-{}", &transaction[..44]))
}
fn legacy_metadata_key(journal: &Value) -> Result<String> {
    Ok(format!(
        "workspace-mgr-archive-copy-{}",
        text(journal, "transaction_id")?
    ))
}
fn metadata_owned(info: &Value, compact: &str, legacy: &str, expected: &str) -> bool {
    let Some(metadata) = info["Metadata"].as_object() else {
        return false;
    };
    let mut found = false;
    for (name, value) in metadata {
        if name.eq_ignore_ascii_case(compact) || name.eq_ignore_ascii_case(legacy) {
            if value.as_str() != Some(expected) {
                return false;
            }
            found = true;
        }
    }
    found
}
fn public_receipt(journal: &Value, status: Option<&str>) -> Result<Value> {
    if !supported_copy_schema(journal) {
        return Err(message(
            "private archive copy journal has an unsupported schema",
        ));
    }
    let mut receipt = journal.clone();
    receipt["schema_version"] = 1.into();
    for row in receipt["versions"]
        .as_array_mut()
        .ok_or_else(|| message("archive journal has no rows"))?
    {
        for name in PRIVATE_FIELDS {
            object_mut(row)?.remove(name);
        }
    }
    if let Some(status) = status {
        receipt["status"] = status.into();
    }
    receipt["source_cleanup"] = "after_verified_git_publication".into();
    Ok(receipt)
}
fn head_payload(
    store: &impl Storage,
    object: &str,
    version: &str,
    size: &Value,
    expected_etag: &Value,
) -> Result<Value> {
    let info = store
        .call(
            "head_object",
            &json!({"Bucket":store.bucket(),"Key":key(store,object),"VersionId":version}),
            None,
        )?
        .value;
    validate_payload_head(&info, object, version, size, expected_etag)?;
    Ok(info)
}
fn validate_payload_head(
    info: &Value,
    object: &str,
    version: &str,
    size: &Value,
    expected_etag: &Value,
) -> Result<()> {
    if info["VersionId"] != version
        || info["DeleteMarker"] == true
        || info["ContentLength"] != *size
        || etag(&info["ETag"]) != etag(expected_etag)
    {
        return Err(message(format!(
            "archive payload version is missing or mismatched: {object:?}"
        )));
    }
    Ok(())
}
fn cached_version_head<'a>(
    store: &impl Storage,
    object: &str,
    version: &str,
    heads: &'a mut BTreeMap<(String, String), Value>,
) -> Result<&'a Value> {
    use std::collections::btree_map::Entry;
    let id = (object.to_owned(), version.to_owned());
    // A legacy null generation can be overwritten. It is not an immutable
    // version and must retain a fresh HEAD on each ownership comparison.
    if version == "null" {
        heads.remove(&id);
    }
    Ok(match heads.entry(id) {
        Entry::Occupied(entry) => entry.into_mut(),
        Entry::Vacant(entry) => entry.insert(
            store
                .call(
                    "head_object",
                    &json!({"Bucket":store.bucket(),"Key":object,"VersionId":version}),
                    None,
                )?
                .value,
        ),
    })
}
fn record_destination(
    row: &mut Value,
    version: &Value,
    destination_etag: &Value,
    modified: &Value,
) -> Result<()> {
    let version = version
        .as_str()
        .filter(|value| !value.is_empty() && *value != "null")
        .ok_or_else(|| message("archive copy returned no exact destination version ID"))?;
    let destination_etag = if row["delete_marker"] == true {
        Value::Null
    } else {
        etag(destination_etag)
            .map(Value::from)
            .ok_or_else(|| message("archive copy returned no destination ETag"))?
    };
    row["destination_version_id"] = version.into();
    row["destination_etag"] = destination_etag;
    if !modified.is_null() {
        row["destination_last_modified"] = timestamp(modified)?.into();
    }
    for name in ["started", "multipart_upload_id"] {
        object_mut(row)?.remove(name);
    }
    Ok(())
}
fn destination_uploads(store: &impl Storage, context: &Value) -> Result<Vec<Value>> {
    let prefix = key(store, &format!("{}/", text(context, "destination")?));
    let mut request = json!({"Bucket":store.bucket(),"Prefix":prefix,"MaxUploads":1000});
    let mut uploads = Vec::new();
    let mut seen = BTreeSet::new();
    let mut markers = BTreeSet::new();
    for _ in 0..MAX_PAGES {
        let response = store.call("list_multipart_uploads", &request, None)?.value;
        if let Some(items) = response["Uploads"].as_array() {
            for item in items {
                let object = text(item, "Key")?;
                let upload = text(item, "UploadId")?;
                if !object.starts_with(&prefix)
                    || !seen.insert((object.to_owned(), upload.to_owned()))
                {
                    return Err(message(
                        "archive multipart inventory contains an escaped or repeated upload",
                    ));
                }
                uploads.push(json!({"key":object,"upload_id":upload}));
            }
        }
        if response["IsTruncated"] != true {
            return Ok(uploads);
        }
        let marker = (
            text(&response, "NextKeyMarker")?.to_owned(),
            text(&response, "NextUploadIdMarker")?.to_owned(),
        );
        if !markers.insert(marker.clone()) {
            return Err(message(
                "archive multipart inventory has missing or repeated pagination markers",
            ));
        }
        request["KeyMarker"] = marker.0.into();
        request["UploadIdMarker"] = marker.1.into();
    }
    Err(message(
        "archive multipart inventory exceeded the archive pagination limit",
    ))
}

fn git(repo: &GitRepo, args: &[&str]) -> Result<Vec<u8>> {
    Ok(process::run_bytes("git", args, &repo.root, &BTreeMap::new(), None, true)?.stdout)
}
fn valid_oid(raw: &str) -> bool {
    [40, 64].contains(&raw.len())
        && raw
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}
fn verify_reservation(
    repo: &GitRepo,
    context: &Value,
    payload: &Value,
    journal: Option<&Value>,
) -> Result<()> {
    verify_reservation_within(repo, context, payload, journal, Duration::ZERO)
}

/// The check made before a payload copy of a copy in progress. Everything
/// local is verified every time; the remote is asked again only when its last
/// answer about this same claim is older than [`CLAIM_FRESHNESS`].
fn verify_recent_reservation(
    repo: &GitRepo,
    context: &Value,
    payload: &Value,
    journal: Option<&Value>,
) -> Result<()> {
    verify_reservation_within(repo, context, payload, journal, claim_freshness())
}

fn verify_reservation_within(
    repo: &GitRepo,
    context: &Value,
    payload: &Value,
    journal: Option<&Value>,
    window: Duration,
) -> Result<()> {
    let proof = payload
        .get("reservation")
        .ok_or_else(|| message("archive copy requires a valid Git copy reservation"))?;
    if proof["mode"] != "git-copy-reservation" {
        return Err(message(
            "archive copy requires a valid Git copy reservation",
        ));
    }
    let receipt = &proof["receipt"];
    validate_receipt(receipt, context)?;
    if crate::archive_reservation::normalized_receipt(receipt)? != *receipt {
        return Err(message(
            "archive copy reservation does not contain a normalized planned receipt",
        ));
    }
    if let Some(planned) = payload.get("planned")
        && crate::archive_reservation::normalized_receipt(planned)? != *receipt
    {
        return Err(message(
            "archive copy reservation selects another planned receipt",
        ));
    }
    if let Some(journal) = journal
        && source_signature(rows(journal)?) != source_signature(rows(receipt)?)
    {
        return Err(message(
            "archive copy reservation selects another original source snapshot",
        ));
    }
    let root = text(proof, "repo_path")?;
    let canonical_root = repo.root.canonicalize().at(&repo.root)?;
    if canonical_root.to_str() != Some(root)
        || !Path::new(root).is_absolute()
        || payload.get("repo_path").is_some_and(|value| value != root)
    {
        return Err(message(
            "archive copy reservation selects another repository",
        ));
    }
    let owner = digest(root.as_bytes());
    let nonce = text(proof, "attempt_nonce")?;
    let body = canonical(&json!({"attempt_nonce":nonce,"owner_hash":owner,"receipt":receipt}))?;
    let identity = canonical(&json!([
        context["bucket"],
        context["remote_prefix"],
        context["source"]
    ]))?;
    let reference = format!("refs/tags/workspace-mgr/archive-copy/{}", digest(&identity));
    let oid = text(proof, "oid")?;
    let remote = text(proof, "remote")?;
    if proof["owner_hash"] != owner
        || proof["ref"] != reference
        || proof["descriptor_sha256"] != digest(&body)
        || proof["receipt_sha256"] != digest(&canonical(receipt)?)
        || !valid_oid(oid)
        || remote.starts_with('-')
        || remote.chars().any(char::is_control)
    {
        return Err(message(
            "archive copy reservation has an invalid immutable identity",
        ));
    }
    let state = load_journal(Path::new(text(proof, "state_path")?))?
        .ok_or_else(|| message("archive copy reservation has no private journal"))?;
    if state["schema_version"] != 1
        || state["acquired"] != true
        || state["attempt_nonce"] != nonce
        || state["owner_hash"] != owner
        || state["receipt"] != *receipt
    {
        return Err(message(
            "archive copy reservation is not owned by its acquired private journal",
        ));
    }
    if Config::load(repo)?.git.remote != remote {
        return Err(message(
            "archive copy reservation selects another configured Git remote",
        ));
    }
    let fetch = git(repo, &["remote", "get-url", "--all", remote])?;
    let push = git(repo, &["remote", "get-url", "--push", "--all", remote])?;
    if fetch
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
        .count()
        != 1
        || push != fetch
    {
        return Err(message(
            "archive copy reservation requires one identical Git fetch and push destination",
        ));
    }
    let seen = format!(
        "{root}\0{remote}\0{}\0{reference}\0{oid}\0{}",
        String::from_utf8_lossy(&fetch),
        digest(&body)
    );
    if CLAIM_SEEN.with_borrow(|known| {
        claim_is_recent(
            known.as_ref(),
            &seen,
            Instant::now(),
            SystemTime::now(),
            window,
        )
    }) {
        return Ok(());
    }
    // Failing to reach the remote says nothing about the claim, so the read is
    // repeated; an answer that differs from the claim is final.
    let asked = (Instant::now(), SystemTime::now());
    CLAIM_SEEN.set(None);
    let mut unanswered = 0;
    let claim = loop {
        match git(repo, &["ls-remote", "--refs", "--", remote, &reference]) {
            Ok(claim) => break claim,
            Err(Error::Command { .. }) if unanswered < CLAIM_READ_RETRIES => {
                unanswered += 1;
                thread::sleep(crate::native_s3::retry_delay(
                    unanswered,
                    Duration::from_secs(2),
                    Duration::from_secs(30),
                ));
            }
            Err(error) => return Err(error),
        }
    };
    if claim != format!("{oid}\t{reference}\n").as_bytes() {
        return Err(message(
            "archive copy reservation Git claim was removed or replaced",
        ));
    }
    if crate::archive_git_control::read_body(&repo.root, oid)?.as_bytes() != body {
        return Err(message(
            "archive copy reservation Git control body differs from its descriptor",
        ));
    }
    CLAIM_SEEN.set(Some((seen, asked.0, asked.1)));
    Ok(())
}

fn validate_destination(
    store: &impl Storage,
    context: &Value,
    journal: &mut Value,
    recover: bool,
    allow_additions: bool,
) -> Result<Vec<Value>> {
    let mut actual = destination_inventory(store, context)?;
    let mut wanted = BTreeMap::<(String, String), usize>::new();
    let mut pending = Vec::new();
    for (index, row) in rows(journal)?.iter().enumerate() {
        if let Some(version) = row["destination_version_id"].as_str() {
            wanted.insert(
                (
                    key(store, text(row, "destination_object")?),
                    version.to_owned(),
                ),
                index,
            );
        } else if row["started"] == true {
            pending.push(index);
        }
    }
    if allow_additions {
        // A renamed task stays active. Later publications may add immutable
        // versions at its new path; only the signed migration's exact copied
        // history belongs to this retirement verification.
        actual.retain(|item| {
            wanted.contains_key(&(
                item["Key"].as_str().unwrap_or("").to_owned(),
                item["VersionId"].as_str().unwrap_or("").to_owned(),
            ))
        });
    }
    let unknown = actual
        .iter()
        .filter(|item| {
            !wanted.contains_key(&(
                item["Key"].as_str().unwrap_or("").to_owned(),
                item["VersionId"].as_str().unwrap_or("").to_owned(),
            ))
        })
        .collect::<Vec<_>>();
    // A version nothing in the journal names belongs to this transaction only
    // when a started version of the same object is still waiting for its
    // answer and the version proves it: a payload by the ownership token its
    // copy wrote, which several copies in flight at once each carry; a delete
    // marker, which carries nothing, only when it is the one unknown version
    // and its row the one waiting.
    let lone = unknown.len() == 1 && pending.len() == 1;
    let mut adopted = 0;
    if recover {
        let mut waiting = pending;
        for item in &unknown {
            let mut owner = None;
            for (slot, &index) in waiting.iter().enumerate() {
                let row = &journal["versions"][index];
                if item["Key"] != key(store, text(row, "destination_object")?)
                    || item["delete_marker"] != row["delete_marker"]
                {
                    continue;
                }
                let owned = if row["delete_marker"] == true {
                    lone
                } else {
                    let info = head_payload(
                        store,
                        text(row, "destination_object")?,
                        text(item, "VersionId")?,
                        &row["size"],
                        &item["ETag"],
                    )?;
                    metadata_owned(
                        &info,
                        &metadata_key(journal)?,
                        &legacy_metadata_key(journal)?,
                        &token(journal, row)?,
                    )
                };
                if owned {
                    owner = Some((slot, index));
                    break;
                }
            }
            let Some((slot, index)) = owner else {
                continue;
            };
            waiting.swap_remove(slot);
            wanted.insert(
                (
                    text(item, "Key")?.to_owned(),
                    text(item, "VersionId")?.to_owned(),
                ),
                index,
            );
            record_destination(
                &mut journal["versions"][index],
                &item["VersionId"],
                &item["ETag"],
                &item["LastModified"],
            )?;
            adopted += 1;
        }
    }
    if unknown.len() != adopted {
        return Err(message(
            "archive destination contains unrelated or ambiguous object history",
        ));
    }
    if actual.len() != wanted.len() {
        return Err(message(
            "archive destination lost a previously copied object version",
        ));
    }
    // One request list for the whole inventory: the store's workers take the
    // next HEAD as soon as one answers instead of waiting for a whole chunk.
    let mut indices = Vec::with_capacity(actual.len());
    let mut payloads = Vec::new();
    let mut requests = Vec::new();
    for item in &actual {
        let index = *wanted
            .get(&identity(item)?)
            .ok_or_else(|| message("archive destination contains an unknown version"))?;
        let row = &journal["versions"][index];
        if item["delete_marker"] != row["delete_marker"] {
            return Err(message(
                "archive destination has a mismatched delete marker",
            ));
        }
        indices.push(index);
        if row["delete_marker"] != true {
            payloads.push(index);
            requests.push(json!({"Bucket":store.bucket(),
                "Key":key(store,text(row,"destination_object")?),
                "VersionId":text(row,"destination_version_id")?}));
        }
    }
    for (index, info) in payloads.into_iter().zip(checked_heads(store, &requests)?) {
        let row = &journal["versions"][index];
        validate_payload_head(
            &info,
            text(row, "destination_object")?,
            text(row, "destination_version_id")?,
            &row["size"],
            &row["destination_etag"],
        )?;
    }
    for (index, item) in indices.into_iter().zip(&actual) {
        journal["versions"][index]["destination_last_modified"] =
            timestamp(&item["LastModified"])?.into();
    }
    Ok(actual)
}
fn verify_history_with(store: &impl Storage, context: &Value, journal: &mut Value) -> Result<()> {
    verify_history_mode(store, context, journal, false).map(|_| ())
}
/// Returns the destination listing rows of the receipt's versions, every
/// payload among them confirmed by its own HEAD.
fn verify_history_mode(
    store: &impl Storage,
    context: &Value,
    journal: &mut Value,
    allow_additions: bool,
) -> Result<Vec<Value>> {
    if rows(journal)?.iter().any(|row| {
        row["destination_version_id"]
            .as_str()
            .is_none_or(str::is_empty)
    }) {
        return Err(message("archive history copy is incomplete"));
    }
    let actual = validate_destination(store, context, journal, false, allow_additions)?;
    if allow_additions {
        return Ok(actual);
    }
    let latest = actual
        .iter()
        .filter(|item| item["IsLatest"] == true)
        .map(|item| (item["Key"].clone(), item["VersionId"].clone()))
        .collect::<Vec<_>>();
    let mut expected = rows(journal)?
        .iter()
        .filter(|row| row["source_is_latest"] == true)
        .map(|row| {
            Ok((
                key(store, text(row, "destination_object")?).into(),
                row["destination_version_id"].clone(),
            ))
        })
        .collect::<Result<Vec<(Value, Value)>>>()?;
    let mut latest = latest;
    latest.sort_by_key(|item| canonical(&json!(item)).unwrap_or_default());
    expected.sort_by_key(|item| canonical(&json!(item)).unwrap_or_default());
    if latest != expected {
        return Err(message(
            "archive destination current versions differ from the source snapshot",
        ));
    }
    Ok(actual)
}
fn verify_receipt_history_with(
    store: &impl Storage,
    context: &Value,
    receipt: &mut Value,
) -> Result<()> {
    let allow_additions = validated_rename_receipt(receipt)?;
    verify_history_mode(store, context, receipt, allow_additions).map(|_| ())
}

/// What one listing row says about a destination version: size, ETag, whether
/// it is a delete marker and whether it is the current version of its object.
type HistoryRow = (Value, Value, bool, bool);

/// The destination of one receipt as listed by a verification in which every
/// payload version also answered its own HEAD. Object versions are immutable,
/// so a later listing with these exact rows shows the same verified history.
/// A receipt never names the replaceable `null` generation as a destination:
/// `validate_receipt` refuses it.
pub(crate) struct VerifiedHistory {
    /// Digest of the complete receipt this history was verified against.
    receipt: String,
    rows: BTreeMap<(String, String), HistoryRow>,
    /// A renamed task stays active: versions beyond the receipt's may appear
    /// and replace its current ones, so only the receipt's rows are compared.
    additions: bool,
}

fn history_rows(
    actual: &[Value],
    additions: bool,
) -> Result<BTreeMap<(String, String), HistoryRow>> {
    let mut rows = BTreeMap::new();
    for item in actual {
        let row = (
            item["Size"].clone(),
            item["ETag"].clone(),
            item["delete_marker"] == true,
            !additions && item["IsLatest"] == true,
        );
        if rows.insert(identity(item)?, row).is_some() {
            return Err(message("S3 history listing repeated an object version"));
        }
    }
    Ok(rows)
}

fn verified_history_with(
    store: &impl Storage,
    context: &Value,
    receipt: &Value,
) -> Result<VerifiedHistory> {
    validate_receipt(receipt, context)?;
    let additions = validated_rename_receipt(receipt)?;
    let actual = verify_history_mode(store, context, &mut receipt.clone(), additions)?;
    let rows = history_rows(&actual, additions)?;
    Ok(VerifiedHistory {
        receipt: digest(&canonical(receipt)?),
        rows,
        additions,
    })
}

/// Confirms that the destination still is the history `verified` describes
/// by listing it again and comparing every row, without another HEAD of each
/// version. A different receipt is verified completely instead.
fn confirm_history_with(
    store: &impl Storage,
    context: &Value,
    receipt: &Value,
    verified: &VerifiedHistory,
) -> Result<()> {
    if verified.receipt != digest(&canonical(receipt)?) {
        return verified_history_with(store, context, receipt).map(|_| ());
    }
    let mut actual = destination_inventory(store, context)?;
    if verified.additions {
        let mut kept = Vec::with_capacity(actual.len());
        for item in actual {
            if verified.rows.contains_key(&identity(&item)?) {
                kept.push(item);
            }
        }
        actual = kept;
    }
    if history_rows(&actual, verified.additions)? != verified.rows {
        return Err(message(
            "archive destination history changed after it was verified",
        ));
    }
    Ok(())
}
fn validated_rename_receipt(receipt: &Value) -> Result<bool> {
    if receipt.get("migration_kind").is_none() {
        return Ok(false);
    }
    // A discriminator alone cannot turn an archive into an active-task
    // exception. Bind it to the task's immutable ID/timestamp and the exact
    // top-level old/new namespace mapping before accepting later versions.
    let path = format!(
        "{}/{}",
        text(receipt, "destination")?,
        crate::archive_migration::RECEIPT_NAME,
    );
    crate::archive_migration::validate(&path, receipt)?;
    Ok(crate::archive_migration::is_task_rename(receipt))
}
/// Verifies the complete destination history of `receipt`, one HEAD for each
/// payload version, and returns what a later `confirm_history` compares.
pub(crate) fn verify_history(client: &S3Client, receipt: &Value) -> Result<VerifiedHistory> {
    verified_history_with(client, &context(client, receipt)?, receipt)
}
/// Confirms by one listing that the destination of `receipt` is unchanged
/// since `verified`. See `confirm_history_with`.
pub(crate) fn confirm_history(
    client: &S3Client,
    receipt: &Value,
    verified: &VerifiedHistory,
) -> Result<()> {
    confirm_history_with(client, &context(client, receipt)?, receipt, verified)
}
fn verify_cancel_source_with(store: &impl Storage, context: &Value, receipt: &Value) -> Result<()> {
    validate_receipt(receipt, context)?;
    let current = source_inventory(store, context)?;
    let originals = current
        .iter()
        .map(|item| {
            Ok((
                (
                    text(item, "source_object")?,
                    text(item, "source_version_id")?,
                ),
                item,
            ))
        })
        .collect::<Result<BTreeMap<_, _>>>()?;
    for chunk in rows(receipt)?.chunks(READ_WORKERS) {
        let mut payloads = Vec::new();
        let mut requests = Vec::new();
        for row in chunk {
            let original =
                originals.get(&(text(row, "source_object")?, text(row, "source_version_id")?));
            if original.is_none_or(|item| {
                [
                    "source_last_modified",
                    "delete_marker",
                    "size",
                    "source_etag",
                ]
                .iter()
                .any(|name| item[*name] != row[*name])
            }) {
                return Err(message(
                    "archive cancellation requires every unchanged original source version and delete marker",
                ));
            }
            if row["delete_marker"] != true {
                payloads.push(row);
                requests.push(
                    json!({"Bucket":store.bucket(),"Key":key(store,text(row,"source_object")?),
                "VersionId":text(row,"source_version_id")?}),
                );
            }
        }
        for (row, info) in payloads.into_iter().zip(checked_heads(store, &requests)?) {
            validate_payload_head(
                &info,
                text(row, "source_object")?,
                text(row, "source_version_id")?,
                &row["size"],
                &row["source_etag"],
            )?;
        }
    }
    Ok(())
}
fn abort_upload(
    store: &impl Storage,
    row: &mut Value,
    authorize: impl FnOnce() -> Result<()>,
) -> Result<()> {
    if let Some(upload) = row["multipart_upload_id"].as_str() {
        authorize()?;
        match store.call("abort_multipart_upload",&json!({"Bucket":store.bucket(),"Key":key(store,text(row,"destination_object")?),"UploadId":upload}),None) {
            Ok(_) => (), Err(error) if error.code == "NoSuchUpload" => (), Err(error) => return Err(error.into()),
        }
        object_mut(row)?.remove("multipart_upload_id");
    }
    Ok(())
}
/// The headers a copy of `row` carries over from its source, whose HEAD
/// answered `info`, with this transaction's ownership token added.
fn copy_headers(journal: &Value, row: &Value, info: &Value) -> Result<Map<String, Value>> {
    let mut headers = Map::new();
    for field in COPY_HEADERS {
        if let Some(value) = info.get(field) {
            headers.insert(field.to_owned(), value.clone());
        }
    }
    let mut metadata = info["Metadata"].as_object().cloned().unwrap_or_default();
    let metadata_key = metadata_key(journal)?;
    let legacy_key = legacy_metadata_key(journal)?;
    if metadata.keys().any(|name| {
        name.eq_ignore_ascii_case(&metadata_key) || name.eq_ignore_ascii_case(&legacy_key)
    }) {
        return Err(message(
            "archive transaction metadata would replace existing source metadata",
        ));
    }
    metadata.insert(metadata_key, token(journal, row)?.into());
    headers.insert("Metadata".to_owned(), metadata.into());
    Ok(headers)
}

/// The one `copy_object` request that copies the payload version `row`.
fn single_copy_request(
    store: &impl Storage,
    row: &Value,
    info: &Value,
    headers: Map<String, Value>,
) -> Result<Value> {
    let mut request = Value::Object(headers);
    request["Bucket"] = store.bucket().into();
    request["Key"] = key(store, text(row, "destination_object")?).into();
    request["CopySource"] = json!({"Bucket":store.bucket(),"Key":key(store,text(row,"source_object")?),"VersionId":row["source_version_id"]});
    request["CopySourceIfMatch"] = info["ETag"].clone();
    request["MetadataDirective"] = "REPLACE".into();
    request["TaggingDirective"] = "COPY".into();
    Ok(request)
}

/// The versions from `start` on that can be copied at once: payload versions
/// that one copy request each can write, every one of a different object. The
/// batch ends at the first version that has to be written alone or that
/// follows another version of its object, so the versions of one object are
/// still written in their order.
fn copy_batch_rows(journal: &Value, start: usize, limit: usize) -> Result<Vec<usize>> {
    let mut batch = Vec::new();
    let mut objects = BTreeSet::new();
    for (index, row) in rows(journal)?.iter().enumerate().skip(start) {
        if batch.len() >= limit {
            break;
        }
        let fresh = objects.insert(text(row, "destination_object")?);
        if row["destination_version_id"].is_string() {
            continue;
        }
        if !fresh
            || row["delete_marker"] == true
            || !row["multipart_upload_id"].is_null()
            || row["size"]
                .as_u64()
                .is_none_or(|size| size > BATCH_COPY_LIMIT)
        {
            break;
        }
        batch.push(index);
    }
    Ok(batch)
}

/// Copies the payload versions `batch`, each of a different object, at once.
/// Every outcome is journaled before a failure is reported: a refusal before
/// an unanswered copy before any other. `unanswered` receives the versions
/// whose copy got no answer and may still land.
#[allow(clippy::too_many_arguments)]
fn copy_batch(
    store: &impl Storage,
    repo: &GitRepo,
    context: &Value,
    payload: &Value,
    journal: &mut Value,
    state: &Path,
    batch: &[usize],
    unanswered: &mut Vec<usize>,
) -> Result<()> {
    let sources = batch
        .iter()
        .map(|&index| {
            let row = &journal["versions"][index];
            Ok(
                json!({"Bucket":store.bucket(),"Key":key(store,text(row,"source_object")?),
                "VersionId":text(row,"source_version_id")?}),
            )
        })
        .collect::<Result<Vec<_>>>()?;
    // Nothing has been written yet: a failed read leaves no copy pending.
    let heads = checked_heads(store, &sources).map_err(Error::settled)?;
    let mut requests = Vec::new();
    for (&index, info) in batch.iter().zip(&heads) {
        let row = &journal["versions"][index];
        validate_payload_head(
            info,
            text(row, "source_object")?,
            text(row, "source_version_id")?,
            &row["size"],
            &row["source_etag"],
        )?;
        let size = row["size"]
            .as_u64()
            .ok_or_else(|| message("archive payload has no size"))?;
        requests.push((
            single_copy_request(store, row, info, copy_headers(journal, row, info)?)?,
            copy_response_bound(size),
        ));
    }
    verify_recent_reservation(repo, context, payload, Some(journal)).map_err(Error::settled)?;
    // Journaled right before the copies are sent: a later attempt counts the
    // time they may still take to land from this save.
    for &index in batch {
        journal["versions"][index]["started"] = true.into();
    }
    save_journal(state, journal)?;
    let outcomes = store.copy_objects(&requests)?;
    if outcomes.len() != batch.len() {
        return Err(message("archive copy batch returned an incomplete result"));
    }
    let rank = |error: &Error| match (error.is_transient(), error.is_unanswered()) {
        (false, _) => 2,
        (true, true) => 1,
        (true, false) => 0,
    };
    let mut failure: Option<Error> = None;
    for (&index, outcome) in batch.iter().zip(outcomes) {
        let recorded = outcome.map_err(Error::from).and_then(|response| {
            record_destination(
                &mut journal["versions"][index],
                &response.value["VersionId"],
                &response.value["CopyObjectResult"]["ETag"],
                &response.value["CopyObjectResult"]["LastModified"],
            )
        });
        if let Err(error) = recorded {
            if error.is_unanswered() {
                unanswered.push(index);
            } else if error.is_transient() {
                // The provider answered that it did not copy this version.
                object_mut(&mut journal["versions"][index])?.remove("started");
            }
            if failure
                .as_ref()
                .is_none_or(|kept| rank(&error) > rank(kept))
            {
                failure = Some(error);
            }
        }
    }
    save_journal(state, journal)?;
    failure.map_or(Ok(()), Err)
}

/// Copies one payload version. Only the request that creates the destination
/// version, a single copy or a multipart completion, can leave a write
/// pending; a transient failure of any other step is reported as settled.
fn copy_payload(
    store: &impl Storage,
    repo: &GitRepo,
    context: &Value,
    payload: &Value,
    journal: &mut Value,
    index: usize,
    state: &Path,
) -> Result<()> {
    let creating = std::cell::Cell::new(false);
    copy_payload_steps(
        store, repo, context, payload, journal, index, state, &creating,
    )
    .map_err(|error| {
        if creating.get() {
            error
        } else {
            error.settled()
        }
    })
}

#[allow(clippy::too_many_arguments)]
fn copy_payload_steps(
    store: &impl Storage,
    repo: &GitRepo,
    context: &Value,
    payload: &Value,
    journal: &mut Value,
    index: usize,
    state: &Path,
    creating: &std::cell::Cell<bool>,
) -> Result<()> {
    let row = journal["versions"][index].clone();
    let info = head_payload(
        store,
        text(&row, "source_object")?,
        text(&row, "source_version_id")?,
        &row["size"],
        &row["source_etag"],
    )?;
    let headers = copy_headers(journal, &row, &info)?;
    let source = json!({"Bucket":store.bucket(),"Key":key(store,text(&row,"source_object")?),"VersionId":row["source_version_id"]});
    let destination = key(store, text(&row, "destination_object")?);
    if row["size"]
        .as_u64()
        .ok_or_else(|| message("archive payload has no size"))?
        <= COPY_LIMIT
    {
        let request = single_copy_request(store, &row, &info, headers)?;
        verify_recent_reservation(repo, context, payload, Some(journal))?;
        let bound = copy_response_bound(row["size"].as_u64().unwrap_or(COPY_LIMIT));
        // A later attempt counts the time this copy may take from this save.
        save_journal(state, journal)?;
        creating.set(true);
        let response = store
            .call_within("copy_object", &request, None, bound)?
            .value;
        return record_destination(
            &mut journal["versions"][index],
            &response["VersionId"],
            &response["CopyObjectResult"]["ETag"],
            &response["CopyObjectResult"]["LastModified"],
        );
    }
    let mut headers = headers;
    let tags = store.call("get_object_tagging",&json!({"Bucket":store.bucket(),"Key":key(store,text(&row,"source_object")?),"VersionId":row["source_version_id"]}),None)?.value;
    if let Some(tags) = tags["TagSet"].as_array().filter(|tags| !tags.is_empty()) {
        let mut encoded = url::form_urlencoded::Serializer::new(String::new());
        for item in tags {
            encoded.append_pair(
                text(item, "Key")?,
                item["Value"]
                    .as_str()
                    .ok_or_else(|| message("archive source contains an invalid tag value"))?,
            );
        }
        headers.insert("Tagging".to_owned(), encoded.finish().into());
    }
    let mut request = Value::Object(headers);
    request["Bucket"] = store.bucket().into();
    request["Key"] = destination.clone().into();
    verify_recent_reservation(repo, context, payload, Some(journal))?;
    let created = store.call("create_multipart_upload", &request, None)?.value;
    let upload = text(&created, "UploadId")?.to_owned();
    journal["versions"][index]["multipart_upload_id"] = upload.clone().into();
    save_journal(state, journal)?;
    let size = row["size"]
        .as_u64()
        .ok_or_else(|| message("archive payload has no size"))?;
    let part_size = COPY_PART_SIZE.max(size.div_ceil(10_000));
    let copying = (|| -> Result<()> {
        if part_size > COPY_LIMIT {
            return Err(message(
                "archive object exceeds the S3 multipart-copy limit",
            ));
        }
        let mut parts = Vec::new();
        for (index, start) in (0..size).step_by(part_size as usize).enumerate() {
            let last = (start + part_size).min(size) - 1;
            verify_recent_reservation(repo, context, payload, Some(journal))?;
            let response = store.call("upload_part_copy",&json!({"Bucket":store.bucket(),"Key":destination,"UploadId":upload,
                "PartNumber":index+1,"CopySource":source,"CopySourceIfMatch":info["ETag"],"CopySourceRange":format!("bytes={start}-{last}")}),None)?.value;
            parts.push(
                json!({"PartNumber":index+1,"ETag":text(&response["CopyPartResult"],"ETag")?}),
            );
        }
        verify_reservation(repo, context, payload, Some(journal))?;
        // The parts may have taken long: a later attempt counts the time the
        // completion may take from this save, not from the upload's start.
        save_journal(state, journal)?;
        creating.set(true);
        let completed = store.call("complete_multipart_upload",&json!({"Bucket":store.bucket(),"Key":destination,"UploadId":upload,"MultipartUpload":{"Parts":parts}}),None)?.value;
        record_destination(
            &mut journal["versions"][index],
            &completed["VersionId"],
            &completed["ETag"],
            &Value::Null,
        )
    })();
    if let Err(error) = copying {
        let mut row = journal["versions"][index].clone();
        match abort_upload(store, &mut row, || {
            verify_recent_reservation(repo, context, payload, Some(journal))
        }) {
            Ok(()) => {
                journal["versions"][index] = row;
                save_journal(state, journal)?;
            }
            // The abort did not go through either. Its failure must not hide
            // what the copy's own failure says about a pending completion,
            // and the journaled upload is aborted by the next attempt.
            Err(abort) if abort.is_transient() => {
                return Err(match error {
                    Error::Transient { detail, unanswered } => Error::Transient {
                        detail: format!(
                            "{detail}; aborting its multipart upload also failed: {abort}"
                        ),
                        unanswered,
                    },
                    other => other,
                });
            }
            Err(abort) => return Err(abort),
        }
        return Err(error);
    }
    Ok(())
}

#[derive(Clone)]
struct OwnedVersion {
    row: usize,
    record: usize,
    key: String,
    version: String,
    marker: bool,
}
fn identity(item: &Value) -> Result<(String, String)> {
    Ok((
        text(item, "Key")?.to_owned(),
        text(item, "VersionId")?.to_owned(),
    ))
}
fn cancel_inventory(
    store: &impl Storage,
    context: &Value,
    journal: &mut Value,
    verify_originals: bool,
) -> Result<(Vec<OwnedVersion>, Vec<Value>)> {
    text(journal, "transaction_id")?;
    let metadata = metadata_key(journal)?;
    let legacy_metadata = legacy_metadata_key(journal)?;
    let actual = destination_inventory(store, context)?;
    let mut actual_by_id = BTreeMap::new();
    let mut actual_by_key = BTreeMap::<String, Vec<usize>>::new();
    for (index, item) in actual.iter().enumerate() {
        let id = identity(item)?;
        actual_by_key.entry(id.0.clone()).or_default().push(index);
        actual_by_id.insert(id, index);
    }
    // Exact-version payload metadata is immutable. Reuse responses only in
    // this read-only inventory pass, checking each row's ownership and payload
    // expectations again. Every resume or post-delete inventory starts fresh.
    let mut heads = BTreeMap::new();
    let payload_keys = rows(journal)?
        .iter()
        .filter(|row| row["delete_marker"] != true)
        .map(|row| Ok(key(store, text(row, "destination_object")?)))
        .collect::<Result<BTreeSet<_>>>()?;
    let requests = actual
        .iter()
        .filter(|item| item["delete_marker"] != true && item["VersionId"] != "null")
        .filter(|item| {
            item["Key"]
                .as_str()
                .is_some_and(|key| payload_keys.contains(key))
        })
        .map(
            |item| json!({"Bucket":store.bucket(),"Key":item["Key"],"VersionId":item["VersionId"]}),
        )
        .collect::<Vec<_>>();
    for chunk in requests.chunks(READ_WORKERS) {
        for (request, response) in chunk.iter().zip(checked_heads(store, chunk)?) {
            heads.insert(identity(request)?, response);
        }
    }
    let mut tracked = BTreeSet::new();
    let mut owned = Vec::new();
    let mut owned_ids = BTreeSet::new();
    for index in 0..rows(journal)?.len() {
        let row_token = token(journal, &journal["versions"][index])?;
        let row = &mut journal["versions"][index];
        let version = row["destination_version_id"].as_str().map(str::to_owned);
        if row.get("cancel_owned_versions").is_none() {
            row["cancel_owned_versions"] = json!([]);
        }
        let records = row["cancel_owned_versions"].as_array().ok_or_else(|| {
            message("archive cancellation contains an invalid private version inventory")
        })?;
        if let Some(version) = &version
            && !records
                .iter()
                .any(|record| record["version_id"] == *version)
        {
            let record = json!({"version_id":version,"etag":row["destination_etag"],"delete_marker":row["delete_marker"],"started":row["cancel_started"] == true,"deleted":row["cancel_deleted"] == true});
            row["cancel_owned_versions"]
                .as_array_mut()
                .ok_or_else(|| message("invalid cancel inventory"))?
                .push(record);
        }
        let records = row["cancel_owned_versions"]
            .as_array()
            .ok_or_else(|| message("invalid cancel inventory"))?;
        for (record_index, record) in records.iter().enumerate() {
            let recorded = text(record, "version_id")?;
            let marker = record["delete_marker"] == true;
            if recorded == "null"
                || !record["delete_marker"].is_boolean()
                || !record["started"].is_boolean()
                || !record["deleted"].is_boolean()
                || record["delete_marker"] != row["delete_marker"]
                || (record["deleted"] == true && record["started"] != true)
                || (marker && (version.as_deref() != Some(recorded) || !record["etag"].is_null()))
                || (!marker && etag(&record["etag"]).is_none())
            {
                return Err(message(
                    "archive cancellation contains an invalid private copied version",
                ));
            }
            let object = key(store, text(row, "destination_object")?);
            let id = (object.clone(), recorded.to_owned());
            if !tracked.insert(id.clone()) {
                return Err(message(
                    "archive cancellation repeated a private copied version",
                ));
            }
            let item = actual_by_id.get(&id).map(|index| &actual[*index]);
            let Some(item) = item else {
                if record["started"] != true {
                    return Err(message(
                        "archive cancellation lost an unretired copied version",
                    ));
                }
                continue;
            };
            if item["delete_marker"] != row["delete_marker"] {
                return Err(message(
                    "archive cancellation found a mismatched copied delete marker",
                ));
            }
            if !marker {
                let info = cached_version_head(store, &object, recorded, &mut heads)?;
                validate_payload_head(
                    info,
                    text(row, "destination_object")?,
                    recorded,
                    &row["size"],
                    &record["etag"],
                )?;
                if !metadata_owned(info, &metadata, &legacy_metadata, &row_token) {
                    return Err(message(
                        "archive cancellation cannot verify copied version ownership",
                    ));
                }
                if item["Size"] != row["size"] || etag(&item["ETag"]) != etag(&record["etag"]) {
                    return Err(message(
                        "archive cancellation found mismatched copied payload metadata",
                    ));
                }
            }
            owned_ids.insert(id);
            owned.push(OwnedVersion {
                row: index,
                record: record_index,
                key: object,
                version: recorded.to_owned(),
                marker,
            });
        }
    }
    for index in 0..rows(journal)?.len() {
        let row = journal["versions"][index].clone();
        let object = key(store, text(&row, "destination_object")?);
        let row_token = token(journal, &row)?;
        for item_index in actual_by_key.get(&object).into_iter().flatten() {
            let item = &actual[*item_index];
            let id = identity(item)?;
            if owned_ids.contains(&id) {
                continue;
            }
            if row["delete_marker"] == true {
                if row["started"] == true
                    && row["destination_version_id"].is_null()
                    && item["delete_marker"] == true
                {
                    return Err(message(
                        "archive cancellation cannot prove ownership of an unrecorded delete marker",
                    ));
                }
                continue;
            }
            if item["delete_marker"] == true {
                continue;
            }
            let info = cached_version_head(store, &id.0, &id.1, &mut heads)?;
            if !metadata_owned(info, &metadata, &legacy_metadata, &row_token) {
                continue;
            }
            if item["VersionId"] == "null"
                || info["DeleteMarker"] == true
                || info["VersionId"] != item["VersionId"]
                || info["ContentLength"] != row["size"]
                || item["Size"] != row["size"]
                || etag(&item["ETag"]).is_none()
                || etag(&info["ETag"]) != etag(&item["ETag"])
            {
                return Err(message(
                    "archive cancellation recovered a mismatched copied version",
                ));
            }
            let records = journal["versions"][index]["cancel_owned_versions"]
                .as_array_mut()
                .ok_or_else(|| message("invalid cancel inventory"))?;
            let record = records.len();
            records.push(json!({"version_id":item["VersionId"],"etag":etag(&item["ETag"]),"delete_marker":false,"started":false,"deleted":false}));
            tracked.insert(id.clone());
            owned_ids.insert(id.clone());
            owned.push(OwnedVersion {
                row: index,
                record,
                key: id.0,
                version: id.1,
                marker: false,
            });
        }
    }
    let unrelated = actual
        .into_iter()
        .filter(|item| identity(item).is_ok_and(|id| !owned_ids.contains(&id)))
        .collect();
    if verify_originals {
        verify_cancel_source_with(store, context, journal)?;
    }
    Ok((owned, unrelated))
}
fn version_report(items: &[Value]) -> Value {
    items.iter().map(|item| json!({"key":item["Key"],"version_id":item["VersionId"],"delete_marker":item["delete_marker"]})).collect::<Vec<_>>().into()
}
fn cancel_copy(
    store: &impl Storage,
    context: &Value,
    journal: &mut Value,
    state: &Path,
    preview: bool,
) -> Result<Value> {
    let terminal = journal["status"] == "cancelled";
    let (owned, unrelated) = cancel_inventory(store, context, journal, !terminal)?;
    let uploads = rows(journal)?.iter().filter(|row| row["multipart_upload_id"].is_string()).map(|row| json!({"object":row["destination_object"],"upload_id":row["multipart_upload_id"]})).collect::<Vec<_>>();
    let owned_uploads = uploads
        .iter()
        .map(|upload| {
            Ok((
                key(store, text(upload, "object")?),
                text(upload, "upload_id")?.to_owned(),
            ))
        })
        .collect::<Result<BTreeSet<_>>>()?;
    let inventory = destination_uploads(store, context)?;
    let unrelated_uploads = inventory
        .iter()
        .filter(|item| {
            !owned_uploads.contains(&(
                item["key"].as_str().unwrap_or("").to_owned(),
                item["upload_id"].as_str().unwrap_or("").to_owned(),
            ))
        })
        .cloned()
        .collect::<Vec<_>>();
    if terminal {
        if !owned.is_empty()
            || inventory.iter().any(|item| {
                owned_uploads.contains(&(
                    item["key"].as_str().unwrap_or("").to_owned(),
                    item["upload_id"].as_str().unwrap_or("").to_owned(),
                ))
            })
        {
            return Err(message(
                "completed archive cancellation unexpectedly contains owned versions or uploads",
            ));
        }
        if !preview
            && journal["schema_version"] != crate::policy::ARCHIVE_COPY_JOURNAL_SCHEMA_VERSION
        {
            save_journal(state, journal)?;
        }
        return Ok(
            json!({"status":"cancelled","already_cancelled":true,"deleted_versions":[],"delete_versions":[],"retained_versions":version_report(&unrelated),"uploads":[],"retained_uploads":unrelated_uploads}),
        );
    }
    let deletions = owned
        .iter()
        .map(
            |entry| json!({"Key":entry.key,"VersionId":entry.version,"delete_marker":entry.marker}),
        )
        .collect::<Vec<_>>();
    if preview {
        return Ok(
            json!({"status":"would_cancel","delete_versions":version_report(&deletions),"retained_versions":version_report(&unrelated),"uploads":uploads,"retained_uploads":unrelated_uploads}),
        );
    }
    journal["status"] = "canceling".into();
    save_journal(state, journal)?;
    for index in 0..rows(journal)?.len() {
        abort_upload(store, &mut journal["versions"][index], || Ok(()))?;
        save_journal(state, journal)?;
    }
    for entry in &owned {
        journal["versions"][entry.row]["cancel_owned_versions"][entry.record]["started"] =
            true.into();
        if journal["versions"][entry.row]["destination_version_id"] == entry.version {
            journal["versions"][entry.row]["cancel_started"] = true.into();
        }
        save_journal(state, journal)?;
        store.call(
            "delete_object",
            &json!({"Bucket":store.bucket(),"Key":entry.key,"VersionId":entry.version}),
            None,
        )?;
        journal["versions"][entry.row]["cancel_owned_versions"][entry.record]["deleted"] =
            true.into();
        if journal["versions"][entry.row]["destination_version_id"] == entry.version {
            journal["versions"][entry.row]["cancel_deleted"] = true.into();
        }
        save_journal(state, journal)?;
    }
    for row in journal["versions"]
        .as_array_mut()
        .ok_or_else(|| message("invalid cancel inventory"))?
    {
        for record in row["cancel_owned_versions"]
            .as_array_mut()
            .ok_or_else(|| message("invalid cancel inventory"))?
        {
            if record["started"] == true {
                record["deleted"] = true.into();
            }
        }
        if row["cancel_started"] == true {
            row["cancel_deleted"] = true.into();
        }
    }
    let (remaining_owned, remaining) = cancel_inventory(store, context, journal, false)?;
    let remaining_uploads = destination_uploads(store, context)?;
    if !remaining_owned.is_empty() {
        save_journal(state, journal)?;
        return Err(message(
            "archive cancellation still contains an owned copied version",
        ));
    }
    if remaining_uploads.iter().any(|item| {
        owned_uploads.contains(&(
            item["key"].as_str().unwrap_or("").to_owned(),
            item["upload_id"].as_str().unwrap_or("").to_owned(),
        ))
    }) {
        return Err(message(
            "archive cancellation still contains an owned multipart upload",
        ));
    }
    let complete = remaining.is_empty() && remaining_uploads.is_empty();
    journal["status"] = if complete { "cancelled" } else { "canceling" }.into();
    save_journal(state, journal)?;
    Ok(
        json!({"status":if complete {"cancelled"} else {"cancelled_with_unrelated_history"},"deleted_versions":version_report(&deletions),"retained_versions":version_report(&remaining),"uploads":uploads,"retained_uploads":remaining_uploads}),
    )
}

/// Reconciles the destination with the journal between copy attempts. The
/// reads are many and the provider is already failing, so a transient failure
/// here spends the same retry budget instead of ending the run. No copy is
/// attempted until one reconciliation has succeeded.
fn reconcile(
    store: &impl Storage,
    context: &Value,
    journal: &mut Value,
    state: &Path,
    failures: &mut usize,
) -> Result<()> {
    loop {
        match validate_destination(store, context, journal, true, false) {
            Ok(_) => return save_journal(state, journal),
            Err(error) if error.is_transient() && *failures < store.copy_retries() => {
                *failures += 1;
                eprintln!(
                    "workspace-mgr: archive copy reconciliation failed ({error}); retry {failures} of {}",
                    store.copy_retries()
                );
                thread::sleep(crate::native_s3::retry_delay(
                    *failures,
                    Duration::from_secs(2),
                    Duration::from_secs(60),
                ));
            }
            Err(error) => return Err(error),
        }
    }
}

/// Writes the one version `index` alone: a delete marker, a multipart or
/// large copy, a payload version that follows another version of its object,
/// or the only version a batch would hold.
fn copy_one(
    store: &impl Storage,
    repo: &GitRepo,
    context: &Value,
    payload: &Value,
    journal: &mut Value,
    state: &Path,
    index: usize,
) -> Result<()> {
    let destination = text(&journal["versions"][index], "destination_object")?.to_owned();
    let mut row = journal["versions"][index].clone();
    // Aborting an upload cannot create a version.
    abort_upload(store, &mut row, || {
        verify_recent_reservation(repo, context, payload, Some(journal))
    })
    .map_err(Error::settled)?;
    journal["versions"][index] = row;
    journal["versions"][index]["started"] = true.into();
    save_journal(state, journal)?;
    if journal["versions"][index]["delete_marker"] == true {
        // A marker carries nothing that names its writer: always ask.
        verify_reservation(repo, context, payload, Some(journal))?;
        save_journal(state, journal)?;
        let response = store
            .call(
                "delete_object",
                &json!({"Bucket":store.bucket(),"Key":key(store,&destination)}),
                None,
            )?
            .value;
        if response["DeleteMarker"] != true {
            return Err(message(
                "archive delete-marker copy did not return a delete marker",
            ));
        }
        record_destination(
            &mut journal["versions"][index],
            &response["VersionId"],
            &Value::Null,
            &Value::Null,
        )?;
    } else {
        copy_payload(store, repo, context, payload, journal, index, state)?;
    }
    save_journal(state, journal)
}

pub(crate) fn execute(repo: &GitRepo, operation: &str, payload: &Value) -> Result<Value> {
    require_archive_protocol()?;
    let client = S3Client::from_repo(repo)?;
    require_versioning(&client)?;
    execute_with(&client, repo, operation, payload)
}
fn execute_with(
    store: &impl Storage,
    repo: &GitRepo,
    operation: &str,
    payload: &Value,
) -> Result<Value> {
    let context = context(store, payload)?;
    if operation == "plan" {
        let versions = source_inventory(store, &context)?;
        if !destination_inventory(store, &context)?.is_empty()
            || !destination_uploads(store, &context)?.is_empty()
        {
            return Err(message(
                "archive destination already contains object history or multipart uploads",
            ));
        }
        let mut receipt = context;
        receipt["status"] = "planned".into();
        receipt["versions"] = versions.into();
        receipt["source_cleanup"] = "after_verified_git_publication".into();
        return Ok(receipt);
    }
    if ![
        "copy",
        "verify",
        "verify-source",
        "cancel",
        "cancel-preview",
    ]
    .contains(&operation)
    {
        return Err(message(format!(
            "unknown archive storage operation: {operation:?}"
        )));
    }
    let state = payload["state_path"].as_str().map(Path::new);
    let mut journal = if let Some(state) = state {
        load_copy_journal(state)?
    } else {
        None
    };
    if ["cancel", "cancel-preview"].contains(&operation) {
        let Some(mut journal) = journal else {
            return Ok(json!({"status":"no_remote_copy","retained_versions":[],"uploads":[]}));
        };
        validate_receipt(&journal, &context)?;
        return cancel_copy(
            store,
            &context,
            &mut journal,
            state.ok_or_else(|| message("archive cancel requires a private journal"))?,
            operation == "cancel-preview",
        );
    }
    if ["verify", "verify-source"].contains(&operation) {
        let migration_receipt = payload
            .get("receipt")
            .filter(|receipt| receipt.get("migration_kind").is_some())
            .cloned();
        let mut receipt = migration_receipt
            .or(journal)
            .or_else(|| payload.get("receipt").cloned())
            .or_else(|| payload.get("planned").cloned())
            .or_else(|| payload.get("versions").is_some().then(|| payload.clone()))
            .ok_or_else(|| message("archive verification requires a receipt"))?;
        validate_receipt(&receipt, &context)?;
        validated_rename_receipt(&receipt)?;
        if operation == "verify-source" {
            if source_signature(&source_inventory(store, &context)?)
                != source_signature(rows(&receipt)?)
            {
                return Err(message(
                    "archive receipt does not preserve the complete live source history",
                ));
            }
            return public_receipt(&receipt, Some("source-verified"));
        }
        verify_receipt_history_with(store, &context, &mut receipt)?;
        return public_receipt(&receipt, Some("verified"));
    }
    let state =
        state.ok_or_else(|| message("archive copy requires a durable private journal path"))?;
    verify_reservation(
        repo,
        &context,
        payload,
        journal
            .as_ref()
            .filter(|journal| journal["status"] != "cancelled"),
    )?;
    if let Some(current) = journal.as_ref() {
        validate_receipt(current, &context)?;
        if current["status"] == "canceling" {
            return Err(message(
                "archive cancellation is incomplete; finish cancel before starting another copy",
            ));
        }
        if current["status"] == "cancelled" {
            if !destination_inventory(store, &context)?.is_empty()
                || !destination_uploads(store, &context)?.is_empty()
            {
                return Err(message(
                    "archive destination contains unrelated history after cancellation",
                ));
            }
            journal = None;
        } else if current["schema_version"] != crate::policy::ARCHIVE_COPY_JOURNAL_SCHEMA_VERSION {
            // Even an already-copied retry must fence 0.6.0's resume path;
            // validation and ownership checks precede this durable upgrade.
            save_journal(state, current)?;
        }
    }
    if let Some(current) = journal
        .as_mut()
        .filter(|journal| journal["status"] == "copied")
    {
        if let Some(planned) = payload.get("planned") {
            validate_receipt(planned, &context)?;
            if source_signature(rows(planned)?) != source_signature(rows(current)?) {
                return Err(message(
                    "retained archive copy differs from this attempt's complete source history",
                ));
            }
        }
        verify_history_with(store, &context, current)?;
        verify_reservation(repo, &context, payload, Some(current))?;
        return public_receipt(current, None);
    }
    let current = source_inventory(store, &context)?;
    if journal.is_none() {
        if let Some(planned) = payload.get("planned") {
            validate_receipt(planned, &context)?;
            if source_signature(rows(planned)?) != source_signature(&current) {
                return Err(message("archive source history changed after planning"));
            }
        }
        if !destination_inventory(store, &context)?.is_empty()
            || !destination_uploads(store, &context)?.is_empty()
        {
            return Err(message(
                "archive destination already contains object history or multipart uploads",
            ));
        }
        let parent = state
            .parent()
            .ok_or_else(|| message("archive journal has no parent"))?;
        fs::create_dir_all(parent).at(parent)?;
        let nonce = tempfile::Builder::new()
            .prefix("copy-")
            .rand_bytes(32)
            .tempfile_in(parent)
            .at(parent)?;
        let nonce = nonce
            .path()
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| message("archive transaction is not UTF-8"))?;
        // S3 normalizes metadata names to lowercase. Hash the random nonce so
        // the persisted token key round-trips through HTTP exactly.
        let transaction = digest(nonce.as_bytes());
        let mut receipt = context.clone();
        receipt["schema_version"] = crate::policy::ARCHIVE_COPY_JOURNAL_SCHEMA_VERSION.into();
        receipt["status"] = "copying".into();
        receipt["transaction_id"] = transaction.into();
        receipt["versions"] = current.clone().into();
        save_journal(state, &receipt)?;
        journal = Some(receipt);
    }
    let mut journal = journal.ok_or_else(|| message("archive copy has no private journal"))?;
    validate_receipt(&journal, &context)?;
    text(&journal, "transaction_id")?;
    if source_signature(rows(&journal)?) != source_signature(&current) {
        return Err(message("archive source history changed during copying"));
    }
    // An earlier attempt may have ended, or been killed, while writes it had
    // sent were unanswered. Until they have had the time to land, not finding
    // them proves nothing, and sending them again could write them twice.
    let last_saved = fs::metadata(state).and_then(|file| file.modified()).ok();
    let interrupted = rows(&journal)?
        .iter()
        .enumerate()
        .filter(|(_, row)| row["started"] == true && !row["destination_version_id"].is_string())
        .map(|(index, _)| index)
        .collect::<Vec<_>>();
    validate_destination(store, &context, &mut journal, true, false)?;
    if !interrupted.is_empty() {
        // Also when the first look found them all: one found may be the first
        // of two that an attempt before sent. Nothing is saved until the wait
        // is over, so that an interrupted wait is not started anew.
        let size = interrupted
            .iter()
            .map(|row| {
                journal["versions"][*row]["size"]
                    .as_u64()
                    .unwrap_or(COPY_LIMIT)
            })
            .max()
            .unwrap_or(COPY_LIMIT);
        let wait = settle_remaining(last_saved, SystemTime::now(), settle_delay(size));
        if !wait.is_zero() {
            eprintln!(
                "workspace-mgr: archive copy {}: {} write(s) of an interrupted attempt may still land; waiting {}s before continuing",
                text(&context, "destination")?,
                interrupted.len(),
                wait.as_secs()
            );
            thread::sleep(wait);
        }
        validate_destination(store, &context, &mut journal, true, false)?;
    }
    save_journal(state, &journal)?;
    let mut written = rows(&journal)?
        .iter()
        .filter(|row| row["destination_version_id"].is_string())
        .map(|row| text(row, "destination_object").map(str::to_owned))
        .collect::<Result<BTreeSet<_>>>()?;
    let total = rows(&journal)?.len();
    let mut progress = crate::progress::Progress::new(
        format!("archive copy {}", text(&context, "destination")?),
        total,
    );
    let mut index = 0;
    let mut failures = 0;
    // The versions sent again after a write of theirs got no answer, here or
    // in an interrupted attempt.
    let mut resent = interrupted
        .into_iter()
        .filter(|row| !journal["versions"][*row]["destination_version_id"].is_string())
        .collect::<BTreeSet<_>>();
    while index < total {
        let destination = text(&journal["versions"][index], "destination_object")?.to_owned();
        if journal["versions"][index]["destination_version_id"].is_string() {
            // Also a version that reconciliation adopted after a lost response.
            written.insert(destination);
            failures = 0;
            index += 1;
            progress.tick(index);
            continue;
        }
        let batch = if store.copy_workers() > 1 {
            copy_batch_rows(&journal, index, store.copy_workers())?
        } else {
            Vec::new()
        };
        let together = batch.len() > 1;
        let rewrites = |row: &usize| {
            journal["versions"][*row]["destination_object"]
                .as_str()
                .is_some_and(|object| written.contains(object))
        };
        if store.b2() && (written.contains(&destination) || together && batch.iter().any(rewrites))
        {
            thread::sleep(Duration::from_millis(1050));
        }
        // The versions whose write got no answer and may still land.
        let mut pending = Vec::new();
        let copied = if together {
            copy_batch(
                store,
                repo,
                &context,
                payload,
                &mut journal,
                state,
                &batch,
                &mut pending,
            )
        } else {
            copy_one(store, repo, &context, payload, &mut journal, state, index)
        };
        if !together && copied.as_ref().is_err_and(Error::is_unanswered) {
            pending.push(index);
        } else if !together
            && copied
                .as_ref()
                .is_err_and(|error| error.is_transient() && !error.is_unanswered())
        {
            // Nothing was written and nothing is pending: a later attempt
            // need not wait for this version.
            object_mut(&mut journal["versions"][index])?.remove("started");
            save_journal(state, &journal)?;
        }
        match copied {
            // A write repeated after an unanswered one may be the second to
            // land. Look now, while the duplicate is the only fault, rather
            // than after every remaining version has been copied.
            Ok(()) if !resent.is_empty() => {
                reconcile(store, &context, &mut journal, state, &mut failures)?;
                resent.clear();
            }
            Ok(()) => (),
            Err(error) if error.is_transient() && failures < store.copy_retries() => {
                failures += 1;
                if together {
                    eprintln!(
                        "workspace-mgr: archive copy {}: {} versions copied together from version {} of {total} did not all succeed ({error}); reconciling before retry {failures} of {}",
                        text(&context, "destination")?,
                        batch.len(),
                        index + 1,
                        store.copy_retries()
                    );
                } else {
                    eprintln!(
                        "workspace-mgr: archive copy {destination}: version {} of {total} failed ({error}); reconciling before retry {failures} of {}",
                        index + 1,
                        store.copy_retries()
                    );
                }
                thread::sleep(crate::native_s3::retry_delay(
                    failures,
                    Duration::from_secs(2),
                    Duration::from_secs(60),
                ));
                // Reconcile the destination with the journal as a later
                // invocation would: a version this transaction wrote is
                // adopted and anything else unknown is refused.
                reconcile(store, &context, &mut journal, state, &mut failures)?;
                let waiting = |journal: &Value| {
                    pending
                        .iter()
                        .copied()
                        .filter(|row| {
                            !journal["versions"][*row]["destination_version_id"].is_string()
                        })
                        .collect::<Vec<_>>()
                };
                let unsettled = waiting(&journal);
                // A version found now whose write was sent twice may be the
                // first of two to land.
                let doubtful = pending.iter().any(|row| resent.contains(row));
                if !unsettled.is_empty() || doubtful {
                    // A duplicate delete marker carries nothing that proves
                    // who wrote it, so a marker whose outcome is unknown is
                    // adopted when it is there and never written again here.
                    if unsettled
                        .iter()
                        .any(|row| journal["versions"][*row]["delete_marker"] == true)
                    {
                        return Err(error);
                    }
                    // The provider may still be applying the write. Absence
                    // now proves nothing, so wait as long as the largest of
                    // these copies can take and look again before writing a
                    // second time.
                    let size = pending
                        .iter()
                        .map(|row| {
                            journal["versions"][*row]["size"]
                                .as_u64()
                                .unwrap_or(COPY_LIMIT)
                        })
                        .max()
                        .unwrap_or(COPY_LIMIT);
                    let wait = settle_delay(size);
                    eprintln!(
                        "workspace-mgr: archive copy {}: {} unanswered write(s) may still land; waiting {}s before looking again",
                        text(&context, "destination")?,
                        pending.len(),
                        wait.as_secs()
                    );
                    thread::sleep(wait);
                    reconcile(store, &context, &mut journal, state, &mut failures)?;
                    resent.extend(waiting(&journal));
                }
            }
            Err(error) => return Err(error),
        }
    }
    if source_signature(&source_inventory(store, &context)?) != source_signature(rows(&journal)?) {
        return Err(message("archive source history changed before completion"));
    }
    verify_history_with(store, &context, &mut journal)?;
    verify_reservation(repo, &context, payload, Some(&journal))?;
    journal["status"] = "copied".into();
    save_journal(state, &journal)?;
    public_receipt(&journal, None)
}

fn registry_key(store: &impl Storage, source: &str) -> Result<String> {
    relative_path(source)?;
    Ok(key(
        store,
        &format!(".workspace-mgr/archive/{}.json", digest(source.as_bytes())),
    ))
}
fn validate_registry_receipt(store: &impl Storage, receipt: &Value) -> Result<()> {
    if !receipt.is_object() || receipt["schema_version"] != 1 {
        return Err(message("unsupported archive registry receipt schema"));
    }
    validated_rename_receipt(receipt)?;
    let source = relative_path(text(receipt, "source")?)?;
    let destination = relative_path(text(receipt, "destination")?)?;
    if source == destination {
        return Err(message(
            "archive registry source and destination are identical",
        ));
    }
    if receipt["bucket"] != store.bucket()
        || receipt["remote_prefix"] != store.prefix()
        || receipt["remote"] != "workspace-mgr"
    {
        return Err(message(
            "archive registry receipt selects another storage location or remote",
        ));
    }
    let mut identities = BTreeMap::new();
    for row in rows(receipt)? {
        let old = text(row, "source_object")?;
        let new = text(row, "destination_object")?;
        if old.starts_with('/')
            || new.starts_with('/')
            || !old.starts_with(&format!("{source}/"))
            || new != format!("{destination}{}", &old[source.len()..])
        {
            return Err(message(
                "archive registry object does not match its source and destination",
            ));
        }
        let source_version = text(row, "source_version_id")?;
        let destination_version = text(row, "destination_version_id")?;
        if destination_version == "null" || !row["delete_marker"].is_boolean() {
            return Err(message(
                "archive registry mapping has no exact destination version or marker type",
            ));
        }
        if row["delete_marker"] != true
            && (row["size"].as_u64().is_none() || etag(&row["destination_etag"]).is_none())
        {
            return Err(message(
                "archive registry data mapping has no valid size or destination etag",
            ));
        }
        if identities
            .insert((old, source_version), row)
            .is_some_and(|previous| previous != row)
        {
            return Err(message(
                "archive registry contains conflicting version mappings",
            ));
        }
    }
    Ok(())
}
fn verify_coordination_with(
    store: &impl Storage,
    repo: &GitRepo,
    receipt: &Value,
    proof: &Value,
    allow_published: bool,
) -> Result<()> {
    verify_coordination_shared(store, repo, receipt, proof, allow_published, None)
}
/// What the remote must confirm about a proof. With a run, one answer that
/// was requested after this call began covers the binding and the shared
/// branch together, and the local objects it names are read once per run.
fn verify_coordination_shared(
    store: &impl Storage,
    repo: &GitRepo,
    receipt: &Value,
    proof: &Value,
    allow_published: bool,
    run: Option<&PurgeRun>,
) -> Result<()> {
    validate_registry_receipt(store, receipt)?;
    if proof["mode"] != "git-cas" {
        return Err(message(
            "archive registry mutation requires a verified Git CAS binding",
        ));
    }
    let body = canonical(receipt)?;
    if proof["receipt_sha256"] != digest(&body)
        || proof["ref"] != crate::archive_registry::binding_ref(receipt)?
    {
        return Err(message(
            "archive registry Git binding selects another receipt or storage identity",
        ));
    }
    let oid = text(proof, "oid")?;
    let remote = text(proof, "remote")?;
    let configured = Config::load(repo)?;
    if !valid_oid(oid)
        || remote.starts_with('-')
        || remote.chars().any(char::is_control)
        || configured.git.remote != remote
    {
        return Err(message(
            "archive registry Git binding has no valid configured remote or object identity",
        ));
    }
    let publication = proof["publication_oid"]
        .as_str()
        .filter(|value| !value.is_empty());
    if let Some(revision) = publication {
        if !allow_published {
            return Err(message(
                "published archive evidence cannot withdraw a mapping",
            ));
        }
        if !valid_oid(revision) {
            return Err(message(
                "archive registry has no exact Git publication identity",
            ));
        }
        let path = relative_path(text(proof, "receipt_path")?)?;
        if path
            != format!(
                "{}/{}",
                text(receipt, "destination")?,
                crate::archive_migration::RECEIPT_NAME
            )
        {
            return Err(message(
                "archive registry publication proof does not select its canonical archived receipt path",
            ));
        }
    } else {
        let journal =
            load_copy_journal(Path::new(text(proof, "state_path")?))?.ok_or_else(|| {
                message("archive registry mutation requires its private copy journal")
            })?;
        let transaction = text(proof, "transaction_id")?;
        if journal["transaction_id"] != transaction || receipt["transaction_id"] != transaction {
            return Err(message(
                "archive registry mutation is not owned by this private copy transaction",
            ));
        }
        let mut public = public_receipt(&journal, None)?;
        public["status"] = receipt["status"].clone();
        let mut expected = receipt.clone();
        for value in [&mut public, &mut expected] {
            for name in crate::archive_migration::RECEIPT_METADATA_FIELDS {
                object_mut(value)?.remove(name);
            }
        }
        if canonical(&public)? != canonical(&expected)? {
            return Err(message(
                "archive registry receipt differs from its private copy journal",
            ));
        }
    }
    let reference = text(proof, "ref")?;
    if let Some(run) = run {
        let confirmed = confirm_remote(
            run,
            repo,
            &configured,
            proof,
            (reference, oid, publication),
            &body,
        );
        if confirmed.is_err() {
            run.forget_refs();
        }
        return confirmed;
    }
    let fetch = git(repo, &["remote", "get-url", "--all", remote])?;
    let push = git(repo, &["remote", "get-url", "--push", "--all", remote])?;
    if fetch
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
        .count()
        != 1
        || fetch != push
    {
        return Err(message(
            "archive coordination requires one identical verified Git fetch and push destination",
        ));
    }
    if git(repo, &["ls-remote", "--refs", "--", remote, reference])?
        != format!("{oid}\t{reference}\n").as_bytes()
    {
        return Err(message(
            "archive registry Git CAS binding was removed or replaced",
        ));
    }
    if crate::archive_git_control::read_body(&repo.root, oid)?.as_bytes() != body {
        return Err(message(
            "archive registry Git CAS control body differs from its receipt",
        ));
    }
    if let Some(revision) = publication {
        let branch = format!("refs/heads/{}", configured.git.branch);
        if proof
            .get("base_branch")
            .is_some_and(|value| value != configured.git.branch.as_str())
            || git(repo, &["ls-remote", "--refs", "--", remote, &branch])?
                != format!("{revision}\t{branch}\n").as_bytes()
        {
            return Err(message(
                "archive registry publication proof is not the current configured shared branch",
            ));
        }
        let path = text(proof, "receipt_path")?;
        let shown = repo
            .file_bytes_at(revision, path)?
            .ok_or_else(|| message(crate::purge_run::show_absent(revision, path)))?;
        let published: Value = serde_json::from_slice(&shown)
            .map_err(|_| message("archive registry Git publication receipt is invalid"))?;
        if canonical(&published)? != body {
            return Err(message(
                "archive registry Git publication selects another receipt",
            ));
        }
    }
    Ok(())
}
/// The remote part of a cleanup confirmation within a run: the binding still
/// names the proof's control object, and the receipt is still the file
/// published at the tip of the shared branch, both by one answer requested
/// after this call began.
///
/// A shared branch that moved since the proof was built is not a refusal by
/// itself. What must hold is that the receipt is published at the tip the
/// remote now reports, so that revision is fetched and read instead.
fn confirm_remote(
    run: &PurgeRun,
    repo: &GitRepo,
    configured: &Config,
    proof: &Value,
    (reference, oid, publication): (&str, &str, Option<&str>),
    body: &[u8],
) -> Result<()> {
    if configured.git.remote != run.remote() || configured.git.branch != run.branch() {
        return Err(message(
            "archive cleanup Git remote or shared branch was reconfigured during the run",
        ));
    }
    let refs = run.fresh_refs(repo)?;
    if refs.get(reference).map(String::as_str) != Some(oid) {
        return Err(message(
            "archive registry Git CAS binding was removed or replaced",
        ));
    }
    if run.body(repo, oid)?.as_bytes() != body {
        return Err(message(
            "archive registry Git CAS control body differs from its receipt",
        ));
    }
    let Some(revision) = publication else {
        return Ok(());
    };
    let stale = || {
        message("archive registry publication proof is not the current configured shared branch")
    };
    if proof
        .get("base_branch")
        .is_some_and(|value| value != run.branch())
    {
        return Err(stale());
    }
    let tip = refs.get(&run.branch_ref()).ok_or_else(stale)?;
    if tip != revision {
        run.advance(repo, tip)?;
    }
    let raw = run
        .shown(repo, tip, text(proof, "receipt_path")?)?
        .map_err(|git| {
            message(format!(
                "archive registry receipt is not published on the current shared branch: {git}"
            ))
        })?;
    let published: Value = serde_json::from_str(&raw)
        .map_err(|_| message("archive registry Git publication receipt is invalid"))?;
    if canonical(&published)? != body {
        return Err(message(
            "archive registry Git publication selects another receipt",
        ));
    }
    Ok(())
}
pub(crate) fn verify_coordination(
    client: &S3Client,
    repo: &GitRepo,
    receipt: &Value,
    proof: &Value,
    allow_published: bool,
    run: Option<&PurgeRun>,
) -> Result<()> {
    verify_coordination_shared(client, repo, receipt, proof, allow_published, run)
}
/// The registry receipt of `source` as cleanup reads it before coordinating.
pub(crate) fn registry_inspect(client: &S3Client, source: &str) -> Result<Option<Value>> {
    require_archive_protocol()?;
    registry_read_with(client, source)
}
fn registry_versions(store: &impl Storage, object: &str) -> Result<BTreeSet<String>> {
    let mut versions = BTreeSet::new();
    for item in list_versions(store, object)? {
        if item["Key"] != object {
            continue;
        }
        if item["delete_marker"] == true {
            return Err(message(
                "archive registry history contains a delete marker; refusing a hidden mapping",
            ));
        }
        let version = text(&item, "VersionId")?;
        if version == "null" {
            return Err(message(
                "archive registry requires exact non-null object versions",
            ));
        }
        versions.insert(version.to_owned());
    }
    Ok(versions)
}
fn registry_read_version(
    store: &impl Storage,
    source: &str,
    object: &str,
    version: &str,
) -> Result<Value> {
    let receipt =
        store.read_registry(&json!({"Bucket":store.bucket(),"Key":object,"VersionId":version}))?;
    validate_registry_source(store, source, &receipt)?;
    Ok(receipt)
}
fn validate_registry_source(store: &impl Storage, source: &str, receipt: &Value) -> Result<()> {
    validate_registry_receipt(store, receipt)?;
    if receipt["source"] != source {
        return Err(message(
            "archive registry source does not match its canonical key",
        ));
    }
    Ok(())
}
fn registry_read_with(store: &impl Storage, source: &str) -> Result<Option<Value>> {
    registry_read_bounded(store, source, READ_WORKERS)
}
fn registry_read_bounded(
    store: &impl Storage,
    source: &str,
    limit: usize,
) -> Result<Option<Value>> {
    let limit = limit.clamp(1, READ_WORKERS);
    let object = registry_key(store, source)?;
    for _ in 0..3 {
        let versions = registry_versions(store, &object)?;
        let mut selected = None;
        let mut encoded = None;
        let version_ids = versions.iter().collect::<Vec<_>>();
        // Bound both concurrent downloads and decoded receipt memory. Keep the
        // complete before/after version sets so parallel reads cannot hide a
        // registry generation added or removed during this validation pass.
        for chunk in version_ids.chunks(limit) {
            let requests = chunk
                .iter()
                .map(|version| {
                    json!({"Bucket":store.bucket(),
                "Key":object,"VersionId":version})
                })
                .collect::<Vec<_>>();
            let receipts = store.read_registries(&requests, limit)?;
            if receipts.len() != requests.len() {
                return Err(message(
                    "archive registry batch returned an incomplete inventory",
                ));
            }
            for receipt in receipts {
                validate_registry_source(store, source, &receipt)?;
                let body = canonical(&receipt)?;
                if encoded.as_ref().is_some_and(|previous| previous != &body) {
                    return Err(message(format!(
                        "conflicting archive registry history at {object:?}"
                    )));
                }
                selected = Some(receipt);
                encoded = Some(body);
            }
        }
        if registry_versions(store, &object)? == versions {
            return Ok(selected);
        }
    }
    Err(message(
        "archive registry history changed while verifying its complete versions",
    ))
}
pub(crate) fn registry_read(
    client: &S3Client,
    repo: &GitRepo,
    source: &str,
) -> Result<Option<Value>> {
    registry_read_with_parallelism(client, repo, source, READ_WORKERS)
}
pub(crate) fn registry_read_with_parallelism(
    client: &S3Client,
    _repo: &GitRepo,
    source: &str,
    limit: usize,
) -> Result<Option<Value>> {
    registry_read_bounded(client, source, limit)
}
fn registry_lookup_with(
    store: &impl Storage,
    object: &str,
    version: &str,
) -> Result<Option<Value>> {
    let prefix = if store.prefix().is_empty() {
        String::new()
    } else {
        format!("{}/", store.prefix())
    };
    let relative = object
        .strip_prefix(&prefix)
        .ok_or_else(|| message("historical archive lookup escaped its storage prefix"))?;
    if relative.is_empty() || relative.starts_with('/') {
        return Err(message("invalid archive registry lookup object"));
    }
    let parts = relative.split('/').collect::<Vec<_>>();
    for length in (1..parts.len()).rev() {
        let source = parts[..length].join("/");
        if relative_path(&source).is_err() {
            continue;
        }
        let Some(receipt) = registry_read_with(store, &source)? else {
            continue;
        };
        for row in rows(&receipt)? {
            if row["source_object"] != relative || row["source_version_id"] != version {
                continue;
            }
            if row["delete_marker"] == true {
                return Err(message("historical data lookup selected a delete marker"));
            }
            let mut mapping = row.clone();
            mapping["destination_key"] = key(store, text(row, "destination_object")?).into();
            return Ok(Some(mapping));
        }
    }
    Ok(None)
}
pub(crate) fn registry_lookup(
    client: &S3Client,
    _repo: &GitRepo,
    object: &str,
    version: &str,
) -> Result<Option<Value>> {
    registry_lookup_with(client, object, version)
}
fn authorize_publish(
    store: &impl Storage,
    repo: &GitRepo,
    receipt: &Value,
    proof: &Value,
) -> Result<()> {
    verify_coordination_with(store, repo, receipt, proof, true)?;
    if proof["publication_oid"].as_str().is_none_or(str::is_empty) {
        let journal = load_copy_journal(Path::new(text(proof, "state_path")?))?
            .ok_or_else(|| message("archive publication has no copy journal"))?;
        if journal["status"] != "copied"
            || rows(&journal)?.iter().any(|row| {
                row["cancel_started"] == true
                    || row["cancel_deleted"] == true
                    || row["cancel_owned_versions"]
                        .as_array()
                        .is_some_and(|rows| !rows.is_empty())
            })
        {
            return Err(message(
                "archive registry publication requires a complete uncancelled copy journal",
            ));
        }
    }
    Ok(())
}
fn registry_matches(store: &impl Storage, receipt: &Value) -> Result<bool> {
    let Some(existing) = registry_read_with(store, text(receipt, "source")?)? else {
        return Ok(false);
    };
    if canonical(&existing)? != canonical(receipt)? {
        return Err(message("conflicting archive registry history"));
    }
    Ok(true)
}
/// Writes the registry receipt, repeating a write the provider is known not
/// to have applied: one it never fully received, or one it answered as busy.
/// A write whose outcome is unknown is not repeated here.
fn put_registry(
    store: &impl Storage,
    request: &Value,
    body: &[u8],
) -> std::result::Result<(), S3Error> {
    let mut failures = 0;
    loop {
        match store.call("put_object", request, Some(body)) {
            Ok(_) => return Ok(()),
            Err(error)
                if error.is_retryable()
                    && !error.outcome_unknown()
                    && failures < REGISTRY_WRITE_RETRIES =>
            {
                failures += 1;
                eprintln!(
                    "workspace-mgr: archive registry write was not applied ({error}); retry {failures} of {REGISTRY_WRITE_RETRIES}"
                );
                thread::sleep(crate::native_s3::retry_delay(
                    failures,
                    Duration::from_secs(2),
                    Duration::from_secs(60),
                ));
            }
            Err(error) => return Err(error),
        }
    }
}

fn registry_publish(
    store: &impl Storage,
    repo: &GitRepo,
    receipt: &Value,
    proof: &Value,
) -> Result<Value> {
    validate_registry_receipt(store, receipt)?;
    authorize_publish(store, repo, receipt, proof)?;
    fence_owner_journal(proof)?;
    let object = registry_key(store, text(receipt, "source")?)?;
    if registry_matches(store, receipt)? {
        authorize_publish(store, repo, receipt, proof)?;
        return Ok(json!({"status":"unchanged","registry_key":object}));
    }
    let body = canonical(receipt)?;
    let mut request = json!({"Bucket":store.bucket(),"Key":object,"ContentType":"application/json",
        "ContentMD5":base64::engine::general_purpose::STANDARD.encode(Md5::digest(&body)),"IfNoneMatch":"*"});
    authorize_publish(store, repo, receipt, proof)?;
    let first = put_registry(store, &request, &body);
    if let Err(error) = first {
        if registry_matches(store, receipt)? {
            authorize_publish(store, repo, receipt, proof)?;
            return Ok(json!({"status":"unchanged","registry_key":object}));
        }
        if error.code == "NotImplemented" || error.code == "NotSupported" {
            if store.b2() {
                if error
                    .header
                    .as_deref()
                    .is_some_and(|header| !header.eq_ignore_ascii_case("if-none-match"))
                {
                    return Err(message(format!(
                        "archive registry provider rejected request header {:?}",
                        error.header
                    )));
                }
                // The claim is held through both copies and registry cleanup.
                // It replaces unsupported provider CAS, never receipt identity.
                authorize_publish(store, repo, receipt, proof)?;
                object_mut(&mut request)?.remove("IfNoneMatch");
                if let Err(error) = put_registry(store, &request, &body) {
                    if registry_matches(store, receipt)? {
                        authorize_publish(store, repo, receipt, proof)?;
                        return Ok(json!({"status":"unchanged","registry_key":object}));
                    }
                    return Err(error.into());
                }
            } else {
                return Err(message(
                    "archive registry provider rejected a request header; atomic conditional publication is unavailable, refusing an unsafe unconditional write",
                ));
            }
        } else {
            return Err(error.into());
        }
    }
    if !registry_matches(store, receipt)? {
        return Err(message("archive registry publication was not readable"));
    }
    authorize_publish(store, repo, receipt, proof)?;
    Ok(json!({"status":"published","registry_key":object}))
}
fn registry_cancel(
    store: &impl Storage,
    repo: &GitRepo,
    receipt: &Value,
    proof: Option<&Value>,
    preview: bool,
) -> Result<Value> {
    let source = relative_path(text(receipt, "source")?)?;
    let object = registry_key(store, source)?;
    let Some(proof) = proof.filter(|value| !value.is_null()) else {
        if registry_read_with(store, source)?.is_some() {
            return Err(message(
                "archive registry cancellation requires the owning complete copy transaction",
            ));
        }
        return Ok(
            json!({"status":"no_registry","registry_key":object,"delete_registry_versions":[],"deleted_registry_versions":[]}),
        );
    };
    verify_coordination_with(store, repo, receipt, proof, false)?;
    verify_cancel_source_with(store, &receipt_context(receipt), receipt)?;
    let versions = registry_versions(store, &object)?;
    let body = canonical(receipt)?;
    for version in &versions {
        if canonical(&registry_read_version(store, source, &object, version)?)? != body {
            return Err(message(
                "archive registry cancellation found another transaction's receipt",
            ));
        }
    }
    if registry_versions(store, &object)? != versions {
        return Err(message(
            "archive registry changed during cancellation preview",
        ));
    }
    if preview {
        return Ok(
            json!({"status":"would_cancel","registry_key":object,"delete_registry_versions":versions}),
        );
    }
    fence_owner_journal(proof)?;
    let mut deleted = Vec::new();
    let mut absent = Vec::new();
    for version in &versions {
        verify_coordination_with(store, repo, receipt, proof, false)?;
        if registry_read_with(store, source)?
            .as_ref()
            .is_some_and(|current| canonical(current).is_ok_and(|current| current != body))
        {
            return Err(message("archive registry changed during cancellation"));
        }
        match store.call(
            "delete_object",
            &json!({"Bucket":store.bucket(),"Key":object,"VersionId":version}),
            None,
        ) {
            Ok(_) => deleted.push(version.clone()),
            Err(error) => {
                if registry_versions(store, &object)?.contains(version) {
                    return Err(error.into());
                }
                absent.push(version.clone());
            }
        }
    }
    verify_coordination_with(store, repo, receipt, proof, false)?;
    if !registry_versions(store, &object)?.is_empty() {
        return Err(message(
            "archive registry cancellation left object versions behind",
        ));
    }
    Ok(
        json!({"status":"cancelled","registry_key":object,"deleted_registry_versions":deleted,"already_absent":absent}),
    )
}
pub(crate) fn registry(repo: &GitRepo, operation: &str, payload: &Value) -> Result<Value> {
    require_archive_protocol()?;
    let client = S3Client::from_repo(repo)?;
    require_versioning(&client)?;
    registry_with(&client, repo, operation, payload)
}
fn require_archive_protocol() -> Result<()> {
    let installed = crate::config::installed_cli_version();
    let required = crate::policy::ARCHIVE_STORAGE_PROTOCOL_MINIMUM_CLI_VERSION;
    if !crate::config::cli_version_satisfies(&installed, &required) {
        return Err(message(format!(
            "archive storage coordination requires workspace-mgr {required} or newer; this build is workspace-mgr {installed}"
        )));
    }
    Ok(())
}
// Owner evidence is checked first. Persist the incompatible private protocol
// before any registry write or withdrawal; published evidence has no journal.
fn fence_owner_journal(proof: &Value) -> Result<()> {
    if proof["publication_oid"]
        .as_str()
        .is_some_and(|value| !value.is_empty())
    {
        return Ok(());
    }
    let path = Path::new(text(proof, "state_path")?);
    let journal = load_copy_journal(path)?
        .ok_or_else(|| message("archive registry mutation requires its private copy journal"))?;
    if journal["schema_version"] != crate::policy::ARCHIVE_COPY_JOURNAL_SCHEMA_VERSION {
        save_journal(path, &journal)?;
    }
    Ok(())
}
fn require_versioning(store: &impl Storage) -> Result<()> {
    let versioning = store
        .call(
            "get_bucket_versioning",
            &json!({"Bucket":store.bucket()}),
            None,
        )?
        .value;
    if versioning["Status"] != "Enabled" {
        return Err(message(
            "archive storage requires an enabled versioned bucket",
        ));
    }
    Ok(())
}
fn registry_with(
    store: &impl Storage,
    repo: &GitRepo,
    operation: &str,
    payload: &Value,
) -> Result<Value> {
    match operation {
        "publish" => registry_publish(
            store,
            repo,
            payload.get("receipt").unwrap_or(payload),
            payload.get("coordination").unwrap_or(&Value::Null),
        ),
        "cancel" | "cancel-preview" => registry_cancel(
            store,
            repo,
            &payload["receipt"],
            payload.get("coordination"),
            operation == "cancel-preview",
        ),
        "inspect" => {
            let receipt = registry_read_with(store, text(payload, "source")?)?;
            Ok(json!({"status":if receipt.is_some() {"mapped"} else {"missing"},"receipt":receipt}))
        }
        "read" => {
            let mapping = registry_lookup_with(
                store,
                text(payload, "object")?,
                text(payload, "version_id")?,
            )?;
            Ok(json!({"status":if mapping.is_some() {"mapped"} else {"missing"},"mapping":mapping}))
        }
        _ => Err(message(format!(
            "unknown archive registry operation: {operation:?}"
        ))),
    }
}

#[cfg(test)]
#[path = "native_archive_tests.rs"]
mod tests;
