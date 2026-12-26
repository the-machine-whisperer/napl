//! Store transaction core: markers, locks, recovery, and install planning as a
//! pure decision core. Every function here is total and deterministic, and no
//! function touches a filesystem, a clock, or a source of randomness.

use crate::{store_hash, store_tree};
use serde::de::Error as DeError;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value};

/// The failure of a strict record parse: JSON that is malformed, that carries
/// an unknown field, or that carries an unknown wire token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TxnCoreError {
    /// The record could not be parsed strictly, with a human-readable context
    /// string.
    Malformed(String),
}

/// The lock file record: who holds a purpose, on which host, under which
/// token.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LockFile {
    /// The host on which the holder runs, the only host that may judge its
    /// liveness.
    pub host: String,
    pub pid: u64,
    /// The resource this lock covers, such as a module domain.
    pub purpose: String,
    #[serde(rename = "startTime")]
    pub start_time: u64,
    /// The opaque token a release must present to be honored.
    pub token: String,
}

/// The state of an in-flight or finished attempt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AttemptState {
    /// The operation started and has not recorded its completion.
    InFlight,
    /// The operation finished and never yields an interruption.
    Completed,
}

/// The attempt marker record: a durable note that an operation began.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AttemptMarker {
    #[serde(rename = "attemptId")]
    pub attempt_id: String,
    /// The diagnostic blob hashes collected for this attempt, possibly empty.
    pub diagnostics: Vec<String>,
    pub module: String,
    pub operation: String,
    pub state: AttemptState,
    /// The target this attempt ran for, omitted entirely when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
}

/// One ordered step of an install plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "op")]
pub enum InstallStep {
    /// Write a domain-owned file with its content hash and mode.
    #[serde(rename = "writeFile")]
    WriteFile {
        path: String,
        hash: String,
        mode: u32,
    },
    /// Write a snapshot-wide derived view, which carries no mode.
    #[serde(rename = "writeView")]
    WriteView { path: String, hash: String },
    /// Set the mode of an already written path.
    #[serde(rename = "setMode")]
    SetMode { path: String, mode: u32 },
    /// Delete an obsolete path.
    #[serde(rename = "deleteFile")]
    DeleteFile { path: String },
}

/// The commit marker record: the domain, its owner, the snapshot it commits,
/// and the ordered install steps.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommitMarker {
    /// The module whose domain this transaction owns.
    pub domain: String,
    /// The owner token of the writer that placed this marker.
    pub owner: String,
    /// The snapshot hash this marker is keyed by.
    pub snapshot: String,
    pub steps: Vec<InstallStep>,
}

/// Every object a commit marker names: the snapshot it commits, the transition
/// that owns it, and the content each write step installs. Until recovery has
/// dropped the marker, none of them is garbage.
pub fn marker_references(marker: &CommitMarker) -> Vec<String> {
    let installed = marker.steps.iter().filter_map(|step| match step {
        InstallStep::WriteFile { hash, .. } | InstallStep::WriteView { hash, .. } => {
            Some(hash.clone())
        }
        InstallStep::SetMode { .. } | InstallStep::DeleteFile { .. } => None,
    });
    [marker.snapshot.clone(), marker.owner.clone()]
        .into_iter()
        .chain(installed)
        .collect()
}

/// What recovery does with a commit marker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MarkerDisposition {
    /// The commit landed: run the installer to current HEAD, then delete the
    /// marker.
    RollForwardDelete,
    /// A live owner is inside its deliberate pre-HEAD window: leave the marker
    /// alone.
    LeavePreHeadWindow,
    /// The commit never landed: delete the marker and let the janitor collect
    /// its objects.
    DeleteAndCollect,
}

/// What recovery does with an attempt marker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttemptOutcome {
    /// Record an event with outcome interrupted.
    EmitInterrupted,
    /// An event already carries this attempt id: record nothing.
    SkipDuplicate,
    /// A completed record names a finished operation: record nothing.
    NoEventCompleted,
}

/// The result of reading a lock file's bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LockState {
    /// The bytes parsed into a well-formed lock file.
    Parsed(LockFile),
    /// The bytes did not parse and the lock is treated as held and stale
    /// eligible, never as releasable by token.
    MalformedStaleEligible,
}

/// What the shell observed before attempting the exclusive creation of a lock
/// file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AcquireObservation {
    /// No lock file exists, so the exclusive create succeeds.
    Absent,
    /// A lock file exists, parses, and its owner is live on this host.
    HeldLive,
    /// A lock file exists, parses, and its owner is on a foreign host, which is
    /// never judged dead here.
    HeldForeignHost,
    /// A lock file exists, parses, and its owner is dead on this host.
    HeldDead,
    /// A lock file exists but fails to parse, so it is held and stale eligible
    /// and never trusted.
    HeldMalformed,
}

/// The outcome of an exclusive-creation acquisition attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AcquireDecision {
    /// The exclusive create won a vacant lock and the caller now holds it.
    Acquired,
    /// A live or foreign-host owner holds the lock, which is never acquired and
    /// never stolen.
    AlreadyHeld,
    /// The existing lock is stale eligible, so the caller enters the
    /// rename-aside steal protocol under the janitor lock.
    ContendStaleEligible,
}

/// Whether a release is honored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReleaseDecision {
    /// The presented token matched the held token.
    Released,
    /// The presented token did not match the held token.
    Denied,
}

/// The liveness verdict on a lock's owner.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Liveness {
    /// Same host, and the process probe reports the owner alive.
    Live,
    /// Same host, and the process probe reports the owner gone.
    Dead,
    /// The lock belongs to another host and is never judged nor stolen here.
    ForeignHost,
}

/// Whether a lock may be stolen aside.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StealDecision {
    /// Atomically rename the lock aside.
    Steal,
    /// The owner is not stealable.
    Refuse,
    /// The owner is dead but the janitor lock must be acquired first.
    NeedJanitorLock,
}

/// The authority class of a path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PathClass {
    /// A module's crate file or a per-module derivation document.
    DomainOwned,
    /// A snapshot-wide derived view such as the map cache or the workspace
    /// root manifest.
    SnapshotWideDerived,
    /// Build-local ephemera that no transaction owns.
    BuildLocalEphemera,
}

/// Parse a commit marker strictly, rejecting unknown fields and unknown wire
/// tokens.
pub fn parse_commit_marker(bytes: &[u8]) -> Result<CommitMarker, TxnCoreError> {
    serde_json::from_slice(bytes).map_err(|error| TxnCoreError::Malformed(error.to_string()))
}

/// Parse an attempt marker strictly, rejecting unknown fields and unknown
/// state tokens.
pub fn parse_attempt_marker(bytes: &[u8]) -> Result<AttemptMarker, TxnCoreError> {
    serde_json::from_slice(bytes).map_err(|error| TxnCoreError::Malformed(error.to_string()))
}

/// Parse an install step strictly, rejecting unknown sibling fields and any
/// `op` token outside the four this module defines.
pub fn parse_install_step(bytes: &[u8]) -> Result<InstallStep, TxnCoreError> {
    serde_json::from_slice(bytes).map_err(|error| TxnCoreError::Malformed(error.to_string()))
}

/// Canonical bytes of a commit marker: the canonical JSON of its serialized
/// value, sorted keys, compact, one trailing newline, exactly what
/// `parse_commit_marker` accepts back.
pub fn canonical_commit_marker(m: &CommitMarker) -> Vec<u8> {
    canonical_record(m)
}

/// Canonical bytes of an attempt marker: the canonical JSON of its serialized
/// value, sorted keys, compact, one trailing newline, exactly what
/// `parse_attempt_marker` accepts back.
pub fn canonical_attempt_marker(m: &AttemptMarker) -> Vec<u8> {
    canonical_record(m)
}

/// Canonical bytes of a lock file: the canonical JSON of its serialized value,
/// sorted keys, compact, one trailing newline, exactly what `parse_lock`
/// accepts back.
pub fn canonical_lock(l: &LockFile) -> Vec<u8> {
    canonical_record(l)
}

/// Classify a commit marker against HEAD. A marker whose snapshot is HEAD or
/// an ancestor of HEAD rolls forward regardless of owner liveness; otherwise a
/// live owner is left in its pre-HEAD window and a dead owner is collected.
pub fn classify_marker(is_ancestor_or_equal: bool, owner_live: bool) -> MarkerDisposition {
    if is_ancestor_or_equal {
        MarkerDisposition::RollForwardDelete
    } else if owner_live {
        MarkerDisposition::LeavePreHeadWindow
    } else {
        MarkerDisposition::DeleteAndCollect
    }
}

/// Convert a durable attempt marker into an interrupted event exactly once.
pub fn attempt_disposition(state: AttemptState, event_exists: bool) -> AttemptOutcome {
    match state {
        AttemptState::Completed => AttemptOutcome::NoEventCompleted,
        AttemptState::InFlight => {
            if event_exists {
                AttemptOutcome::SkipDuplicate
            } else {
                AttemptOutcome::EmitInterrupted
            }
        }
    }
}

/// Decide an exclusive-creation acquisition from the pre-create observation the
/// shell hands it: a vacant lock is acquired, a live or foreign-host owner is
/// already held, and a dead or malformed lock is stale eligible.
pub fn acquire_decision(observed: AcquireObservation) -> AcquireDecision {
    match observed {
        AcquireObservation::Absent => AcquireDecision::Acquired,
        AcquireObservation::HeldLive | AcquireObservation::HeldForeignHost => {
            AcquireDecision::AlreadyHeld
        }
        AcquireObservation::HeldDead | AcquireObservation::HeldMalformed => {
            AcquireDecision::ContendStaleEligible
        }
    }
}

/// Parse a lock file's bytes, treating any failure as held and stale eligible.
pub fn parse_lock(bytes: &[u8]) -> LockState {
    match serde_json::from_slice::<LockFile>(bytes) {
        Ok(lock) => LockState::Parsed(lock),
        Err(_) => LockState::MalformedStaleEligible,
    }
}

/// Decide a token-checked release: only the exact held token releases.
pub fn release_decision(held_token: &str, release_token: &str) -> ReleaseDecision {
    if held_token == release_token {
        ReleaseDecision::Released
    } else {
        ReleaseDecision::Denied
    }
}

/// Judge a lock owner's liveness, which is only ever judged on the same host.
pub fn liveness_decision(lock_host: &str, observer_host: &str, probe_alive: bool) -> Liveness {
    if lock_host != observer_host {
        Liveness::ForeignHost
    } else if probe_alive {
        Liveness::Live
    } else {
        Liveness::Dead
    }
}

/// Decide a rename-aside steal, which only a dead owner permits and only under
/// the janitor lock.
pub fn steal_decision(liveness: Liveness, janitor_held: bool) -> StealDecision {
    match liveness {
        Liveness::Dead => {
            if janitor_held {
                StealDecision::Steal
            } else {
                StealDecision::NeedJanitorLock
            }
        }
        Liveness::Live | Liveness::ForeignHost => StealDecision::Refuse,
    }
}

/// Turn a generated-tree diff into the complete stamp-last install plan: every
/// domain-owned write first, then every snapshot-wide derived view, then every
/// permission change, then every deletion, each group sorted by path. Build-local
/// ephemera is never installed and the durable stamp is never an install step.
pub fn plan_install_steps(diff: &[store_tree::TreeChange]) -> Vec<InstallStep> {
    let mut writes: Vec<InstallStep> = Vec::new();
    let mut views: Vec<InstallStep> = Vec::new();
    let mut modes: Vec<InstallStep> = Vec::new();
    let mut deletes: Vec<InstallStep> = Vec::new();

    for change in diff {
        match change {
            store_tree::TreeChange::Added { path, hash, mode } => {
                match classify_path(path) {
                    PathClass::DomainOwned => writes.push(InstallStep::WriteFile {
                        path: path.clone(),
                        hash: hash.clone(),
                        mode: *mode,
                    }),
                    PathClass::SnapshotWideDerived => views.push(InstallStep::WriteView {
                        path: path.clone(),
                        hash: hash.clone(),
                    }),
                    PathClass::BuildLocalEphemera => {}
                }
            }
            store_tree::TreeChange::Modified {
                path,
                old_hash,
                old_mode,
                new_hash,
                new_mode,
            } => match (classify_path(path), old_hash == new_hash) {
                (PathClass::DomainOwned, false) => writes.push(InstallStep::WriteFile {
                    path: path.clone(),
                    hash: new_hash.clone(),
                    mode: *new_mode,
                }),
                (PathClass::SnapshotWideDerived, false) => views.push(InstallStep::WriteView {
                    path: path.clone(),
                    hash: new_hash.clone(),
                }),
                (PathClass::DomainOwned, true) if old_mode != new_mode => {
                    modes.push(InstallStep::SetMode {
                        path: path.clone(),
                        mode: *new_mode,
                    })
                }
                _ => {}
            },
            store_tree::TreeChange::Removed { path, .. } => {
                if classify_path(path) != PathClass::BuildLocalEphemera {
                    deletes.push(InstallStep::DeleteFile { path: path.clone() })
                }
            }
        }
    }

    for group in [&mut writes, &mut views, &mut modes, &mut deletes] {
        group.sort_by(|left, right| step_path(left).cmp(step_path(right)));
    }
    writes.extend(views);
    writes.extend(modes);
    writes.extend(deletes);
    writes
}

/// Map any path into exactly one authority class, build-local ephemera first,
/// then snapshot-wide derived views, then domain-owned.
pub fn classify_path(path: &str) -> PathClass {
    if is_build_local(path) {
        PathClass::BuildLocalEphemera
    } else if path == "map.json" || path == "Cargo.toml" {
        PathClass::SnapshotWideDerived
    } else {
        PathClass::DomainOwned
    }
}

fn canonical_record<T: Serialize>(record: &T) -> Vec<u8> {
    store_hash::canonical_json(&serde_json::to_value(record).expect("record serializes to JSON"))
}

fn is_build_local(path: &str) -> bool {
    let mut components = path.split('/').peekable();
    while let Some(component) = components.next() {
        if component == "target" || component == "tmp" {
            return true;
        }
        if component == "Cargo.lock" && components.peek().is_none() {
            return true;
        }
    }
    false
}

fn step_path(step: &InstallStep) -> &str {
    match step {
        InstallStep::WriteFile { path, .. }
        | InstallStep::WriteView { path, .. }
        | InstallStep::SetMode { path, .. }
        | InstallStep::DeleteFile { path } => path,
    }
}

impl<'de> Deserialize<'de> for InstallStep {
    fn deserialize<D>(deserializer: D) -> Result<InstallStep, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = Value::deserialize(deserializer)?;
        install_step_from_value(&value).map_err(|error| match error {
            TxnCoreError::Malformed(message) => D::Error::custom(message),
        })
    }
}

fn install_step_from_value(value: &Value) -> Result<InstallStep, TxnCoreError> {
    let object = value
        .as_object()
        .ok_or_else(|| TxnCoreError::Malformed("install step is not a JSON object".to_string()))?;
    let op = require_str(object, "op")?;

    match op.as_str() {
        "writeFile" => {
            reject_unknown(object, &["op", "path", "hash", "mode"])?;
            Ok(InstallStep::WriteFile {
                path: require_str(object, "path")?,
                hash: require_str(object, "hash")?,
                mode: require_mode(object, "mode")?,
            })
        }
        "writeView" => {
            reject_unknown(object, &["op", "path", "hash"])?;
            Ok(InstallStep::WriteView {
                path: require_str(object, "path")?,
                hash: require_str(object, "hash")?,
            })
        }
        "setMode" => {
            reject_unknown(object, &["op", "path", "mode"])?;
            Ok(InstallStep::SetMode {
                path: require_str(object, "path")?,
                mode: require_mode(object, "mode")?,
            })
        }
        "deleteFile" => {
            reject_unknown(object, &["op", "path"])?;
            Ok(InstallStep::DeleteFile {
                path: require_str(object, "path")?,
            })
        }
        other => Err(TxnCoreError::Malformed(format!(
            "unknown install step op token `{other}`"
        ))),
    }
}

fn reject_unknown(object: &Map<String, Value>, allowed: &[&str]) -> Result<(), TxnCoreError> {
    for key in object.keys() {
        if !allowed.contains(&key.as_str()) {
            return Err(TxnCoreError::Malformed(format!(
                "unknown install step field `{key}`"
            )));
        }
    }
    Ok(())
}

fn require_str(object: &Map<String, Value>, key: &str) -> Result<String, TxnCoreError> {
    object
        .get(key)
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| TxnCoreError::Malformed(format!("install step field `{key}` is missing or not a string")))
}

fn require_mode(object: &Map<String, Value>, key: &str) -> Result<u32, TxnCoreError> {
    let raw = object
        .get(key)
        .and_then(Value::as_u64)
        .ok_or_else(|| TxnCoreError::Malformed(format!("install step field `{key}` is missing or not an integer")))?;
    u32::try_from(raw)
        .map_err(|_| TxnCoreError::Malformed(format!("install step field `{key}` does not fit a u32")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store_tree::TreeChange;

    const SNAP: &str = "1111111111111111111111111111111111111111111111111111111111111111";
    const FILEHASH: &str = "2222222222222222222222222222222222222222222222222222222222222222";
    const DIAG: &str = "3333333333333333333333333333333333333333333333333333333333333333";
    const VIEWHASH: &str = "4444444444444444444444444444444444444444444444444444444444444444";
    const NEWHASH: &str = "5555555555555555555555555555555555555555555555555555555555555555";
    const OLDHASH: &str = "6666666666666666666666666666666666666666666666666666666666666666";

    fn lock_fixture() -> LockFile {
        LockFile {
            host: "host-a".to_string(),
            pid: 4321,
            purpose: "domain:greeting".to_string(),
            start_time: 1000,
            token: "tok-aaaa".to_string(),
        }
    }

    fn att_inflight_fixture() -> AttemptMarker {
        AttemptMarker {
            attempt_id: "att-0001".to_string(),
            diagnostics: Vec::new(),
            module: "greeting".to_string(),
            operation: "agent-run".to_string(),
            state: AttemptState::InFlight,
            target: Some("rust".to_string()),
        }
    }

    fn att_done_fixture() -> AttemptMarker {
        AttemptMarker {
            attempt_id: "att-0001".to_string(),
            diagnostics: vec![DIAG.to_string()],
            module: "greeting".to_string(),
            operation: "agent-run".to_string(),
            state: AttemptState::Completed,
            target: Some("rust".to_string()),
        }
    }

    fn att_notarget_fixture() -> AttemptMarker {
        AttemptMarker {
            attempt_id: "att-0002".to_string(),
            diagnostics: Vec::new(),
            module: "greeting".to_string(),
            operation: "derivation:mapl".to_string(),
            state: AttemptState::InFlight,
            target: None,
        }
    }

    fn step_write_fixture() -> InstallStep {
        InstallStep::WriteFile {
            path: "greeting/src/lib.rs".to_string(),
            hash: FILEHASH.to_string(),
            mode: 33188,
        }
    }

    fn commit_fixture() -> CommitMarker {
        CommitMarker {
            domain: "greeting".to_string(),
            owner: "tok-aaaa".to_string(),
            snapshot: SNAP.to_string(),
            steps: vec![step_write_fixture()],
        }
    }

    fn canonical<T: Serialize>(record: &T) -> Vec<u8> {
        store_hash::canonical_json(&serde_json::to_value(record).unwrap())
    }

    #[test]
    fn lock_canonical_bytes() {
        assert_eq!(
            canonical(&lock_fixture()),
            b"{\"host\":\"host-a\",\"pid\":4321,\"purpose\":\"domain:greeting\",\"startTime\":1000,\"token\":\"tok-aaaa\"}\n"
                .to_vec()
        );
    }

    #[test]
    fn att_inflight_canonical_bytes() {
        assert_eq!(
            canonical(&att_inflight_fixture()),
            b"{\"attemptId\":\"att-0001\",\"diagnostics\":[],\"module\":\"greeting\",\"operation\":\"agent-run\",\"state\":\"inFlight\",\"target\":\"rust\"}\n"
                .to_vec()
        );
    }

    #[test]
    fn att_done_canonical_bytes() {
        assert_eq!(
            canonical(&att_done_fixture()),
            b"{\"attemptId\":\"att-0001\",\"diagnostics\":[\"3333333333333333333333333333333333333333333333333333333333333333\"],\"module\":\"greeting\",\"operation\":\"agent-run\",\"state\":\"completed\",\"target\":\"rust\"}\n"
                .to_vec()
        );
    }

    #[test]
    fn att_notarget_canonical_bytes() {
        assert_eq!(
            canonical(&att_notarget_fixture()),
            b"{\"attemptId\":\"att-0002\",\"diagnostics\":[],\"module\":\"greeting\",\"operation\":\"derivation:mapl\",\"state\":\"inFlight\"}\n"
                .to_vec()
        );
    }

    #[test]
    fn commit_canonical_bytes() {
        assert_eq!(
            canonical(&commit_fixture()),
            b"{\"domain\":\"greeting\",\"owner\":\"tok-aaaa\",\"snapshot\":\"1111111111111111111111111111111111111111111111111111111111111111\",\"steps\":[{\"hash\":\"2222222222222222222222222222222222222222222222222222222222222222\",\"mode\":33188,\"op\":\"writeFile\",\"path\":\"greeting/src/lib.rs\"}]}\n"
                .to_vec()
        );
    }

    #[test]
    fn step_write_canonical_bytes() {
        assert_eq!(
            canonical(&step_write_fixture()),
            b"{\"hash\":\"2222222222222222222222222222222222222222222222222222222222222222\",\"mode\":33188,\"op\":\"writeFile\",\"path\":\"greeting/src/lib.rs\"}\n"
                .to_vec()
        );
    }

    #[test]
    fn step_view_canonical_bytes() {
        let step = InstallStep::WriteView {
            path: "map.json".to_string(),
            hash: VIEWHASH.to_string(),
        };
        assert_eq!(
            canonical(&step),
            b"{\"hash\":\"4444444444444444444444444444444444444444444444444444444444444444\",\"op\":\"writeView\",\"path\":\"map.json\"}\n"
                .to_vec()
        );
    }

    #[test]
    fn step_setmode_canonical_bytes() {
        let step = InstallStep::SetMode {
            path: "greeting/src/lib.rs".to_string(),
            mode: 33261,
        };
        assert_eq!(
            canonical(&step),
            b"{\"mode\":33261,\"op\":\"setMode\",\"path\":\"greeting/src/lib.rs\"}\n".to_vec()
        );
    }

    #[test]
    fn step_delete_canonical_bytes() {
        let step = InstallStep::DeleteFile {
            path: "greeting/src/old.rs".to_string(),
        };
        assert_eq!(
            canonical(&step),
            b"{\"op\":\"deleteFile\",\"path\":\"greeting/src/old.rs\"}\n".to_vec()
        );
    }

    #[test]
    fn canonical_lock_returns_pinned_bytes() {
        let original = lock_fixture();
        let bytes = canonical_lock(&original);
        assert_eq!(
            bytes,
            b"{\"host\":\"host-a\",\"pid\":4321,\"purpose\":\"domain:greeting\",\"startTime\":1000,\"token\":\"tok-aaaa\"}\n"
                .to_vec()
        );
        assert_eq!(parse_lock(&bytes), LockState::Parsed(original));
    }

    #[test]
    fn canonical_attempt_marker_returns_pinned_bytes() {
        let original = att_inflight_fixture();
        let bytes = canonical_attempt_marker(&original);
        assert_eq!(
            bytes,
            b"{\"attemptId\":\"att-0001\",\"diagnostics\":[],\"module\":\"greeting\",\"operation\":\"agent-run\",\"state\":\"inFlight\",\"target\":\"rust\"}\n"
                .to_vec()
        );
        assert_eq!(parse_attempt_marker(&bytes), Ok(original));
    }

    #[test]
    fn canonical_commit_marker_returns_pinned_bytes() {
        let original = commit_fixture();
        let bytes = canonical_commit_marker(&original);
        assert_eq!(
            bytes,
            b"{\"domain\":\"greeting\",\"owner\":\"tok-aaaa\",\"snapshot\":\"1111111111111111111111111111111111111111111111111111111111111111\",\"steps\":[{\"hash\":\"2222222222222222222222222222222222222222222222222222222222222222\",\"mode\":33188,\"op\":\"writeFile\",\"path\":\"greeting/src/lib.rs\"}]}\n"
                .to_vec()
        );
        assert_eq!(parse_commit_marker(&bytes), Ok(original));
    }

    #[test]
    fn lock_round_trip() {
        let original = lock_fixture();
        let bytes = canonical(&original);
        let recovered: LockFile = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(recovered, original);
    }

    #[test]
    fn att_inflight_round_trip() {
        let original = att_inflight_fixture();
        let bytes = canonical(&original);
        let recovered = parse_attempt_marker(&bytes).unwrap();
        assert_eq!(recovered, original);
    }

    #[test]
    fn commit_round_trip() {
        let original = commit_fixture();
        let bytes = canonical(&original);
        let recovered = parse_commit_marker(&bytes).unwrap();
        assert_eq!(recovered, original);
    }

    #[test]
    fn marker_ancestor_live_owner_rolls_forward() {
        assert_eq!(classify_marker(true, true), MarkerDisposition::RollForwardDelete);
    }

    #[test]
    fn marker_ancestor_dead_owner_rolls_forward() {
        assert_eq!(classify_marker(true, false), MarkerDisposition::RollForwardDelete);
    }

    #[test]
    fn marker_non_ancestor_live_owner_is_left() {
        assert_eq!(classify_marker(false, true), MarkerDisposition::LeavePreHeadWindow);
    }

    #[test]
    fn marker_non_ancestor_dead_owner_is_collected() {
        assert_eq!(classify_marker(false, false), MarkerDisposition::DeleteAndCollect);
    }

    #[test]
    fn attempt_in_flight_without_event_emits_interrupted() {
        assert_eq!(
            attempt_disposition(AttemptState::InFlight, false),
            AttemptOutcome::EmitInterrupted
        );
    }

    #[test]
    fn attempt_in_flight_with_event_skips_duplicate() {
        assert_eq!(
            attempt_disposition(AttemptState::InFlight, true),
            AttemptOutcome::SkipDuplicate
        );
    }

    #[test]
    fn attempt_completed_without_event_records_nothing() {
        assert_eq!(
            attempt_disposition(AttemptState::Completed, false),
            AttemptOutcome::NoEventCompleted
        );
    }

    #[test]
    fn attempt_completed_with_event_records_nothing() {
        assert_eq!(
            attempt_disposition(AttemptState::Completed, true),
            AttemptOutcome::NoEventCompleted
        );
    }

    #[test]
    fn parse_lock_accepts_well_formed_lock() {
        let bytes = canonical(&lock_fixture());
        assert_eq!(parse_lock(&bytes), LockState::Parsed(lock_fixture()));
    }

    #[test]
    fn parse_lock_treats_garbage_as_stale_eligible() {
        assert_eq!(parse_lock(b"not a lock at all"), LockState::MalformedStaleEligible);
    }

    #[test]
    fn parse_lock_treats_extra_key_as_stale_eligible() {
        let bytes = b"{\"bogus\": 1,\"host\":\"host-a\",\"pid\":4321,\"purpose\":\"domain:greeting\",\"startTime\":1000,\"token\":\"tok-aaaa\"}\n";
        assert_eq!(parse_lock(bytes), LockState::MalformedStaleEligible);
    }

    #[test]
    fn release_with_matching_token_is_released() {
        assert_eq!(release_decision("tok-aaaa", "tok-aaaa"), ReleaseDecision::Released);
    }

    #[test]
    fn release_with_differing_token_is_denied() {
        assert_eq!(release_decision("tok-aaaa", "tok-bbbb"), ReleaseDecision::Denied);
    }

    #[test]
    fn liveness_same_host_live_probe_is_live() {
        assert_eq!(liveness_decision("host-a", "host-a", true), Liveness::Live);
    }

    #[test]
    fn liveness_same_host_dead_probe_is_dead() {
        assert_eq!(liveness_decision("host-a", "host-a", false), Liveness::Dead);
    }

    #[test]
    fn liveness_foreign_host_live_probe_is_foreign() {
        assert_eq!(liveness_decision("host-b", "host-a", true), Liveness::ForeignHost);
    }

    #[test]
    fn liveness_foreign_host_dead_probe_is_foreign() {
        assert_eq!(liveness_decision("host-b", "host-a", false), Liveness::ForeignHost);
    }

    #[test]
    fn steal_dead_owner_with_janitor_lock_steals() {
        assert_eq!(steal_decision(Liveness::Dead, true), StealDecision::Steal);
    }

    #[test]
    fn steal_dead_owner_without_janitor_lock_needs_it() {
        assert_eq!(steal_decision(Liveness::Dead, false), StealDecision::NeedJanitorLock);
    }

    #[test]
    fn steal_live_owner_with_janitor_lock_refuses() {
        assert_eq!(steal_decision(Liveness::Live, true), StealDecision::Refuse);
    }

    #[test]
    fn steal_foreign_host_with_janitor_lock_refuses() {
        assert_eq!(steal_decision(Liveness::ForeignHost, true), StealDecision::Refuse);
    }

    #[test]
    fn acquire_absent_lock_is_acquired() {
        assert_eq!(
            acquire_decision(AcquireObservation::Absent),
            AcquireDecision::Acquired
        );
    }

    #[test]
    fn acquire_losing_race_to_live_owner_is_already_held() {
        assert_eq!(
            acquire_decision(AcquireObservation::HeldLive),
            AcquireDecision::AlreadyHeld
        );
    }

    #[test]
    fn acquire_foreign_host_owner_is_already_held() {
        assert_eq!(
            acquire_decision(AcquireObservation::HeldForeignHost),
            AcquireDecision::AlreadyHeld
        );
    }

    #[test]
    fn acquire_dead_same_host_owner_is_stale_eligible() {
        assert_eq!(
            acquire_decision(AcquireObservation::HeldDead),
            AcquireDecision::ContendStaleEligible
        );
    }

    #[test]
    fn acquire_malformed_lock_is_stale_eligible() {
        assert_eq!(
            acquire_decision(AcquireObservation::HeldMalformed),
            AcquireDecision::ContendStaleEligible
        );
    }

    #[test]
    fn classify_crate_file_is_domain_owned() {
        assert_eq!(classify_path("greeting/src/lib.rs"), PathClass::DomainOwned);
    }

    #[test]
    fn classify_derivation_document_is_domain_owned() {
        assert_eq!(classify_path("derivations/greeting/mapl.yaml"), PathClass::DomainOwned);
    }

    #[test]
    fn classify_map_cache_is_snapshot_wide_derived() {
        assert_eq!(classify_path("map.json"), PathClass::SnapshotWideDerived);
    }

    #[test]
    fn classify_workspace_manifest_is_snapshot_wide_derived() {
        assert_eq!(classify_path("Cargo.toml"), PathClass::SnapshotWideDerived);
    }

    #[test]
    fn classify_target_entry_is_build_local_ephemera() {
        assert_eq!(classify_path("target/debug/build"), PathClass::BuildLocalEphemera);
    }

    #[test]
    fn classify_staging_lockfile_is_build_local_ephemera() {
        assert_eq!(classify_path("Cargo.lock"), PathClass::BuildLocalEphemera);
    }

    #[test]
    fn classify_unmatched_path_is_total() {
        assert_eq!(classify_path("greeting/notes.txt"), PathClass::DomainOwned);
    }

    #[test]
    fn plan_mixed_orders_writes_then_deletes() {
        let diff = vec![
            TreeChange::Modified {
                path: "greeting/src/lib.rs".to_string(),
                old_hash: OLDHASH.to_string(),
                old_mode: 33188,
                new_hash: FILEHASH.to_string(),
                new_mode: 33188,
            },
            TreeChange::Removed {
                path: "greeting/src/old.rs".to_string(),
                hash: OLDHASH.to_string(),
                mode: 33188,
            },
            TreeChange::Added {
                path: "greeting/src/new.rs".to_string(),
                hash: NEWHASH.to_string(),
                mode: 33188,
            },
        ];
        assert_eq!(
            plan_install_steps(&diff),
            vec![
                InstallStep::WriteFile {
                    path: "greeting/src/lib.rs".to_string(),
                    hash: FILEHASH.to_string(),
                    mode: 33188,
                },
                InstallStep::WriteFile {
                    path: "greeting/src/new.rs".to_string(),
                    hash: NEWHASH.to_string(),
                    mode: 33188,
                },
                InstallStep::DeleteFile {
                    path: "greeting/src/old.rs".to_string(),
                },
            ]
        );
    }

    #[test]
    fn plan_empty_diff_yields_empty_plan() {
        assert_eq!(plan_install_steps(&[]), Vec::new());
    }

    #[test]
    fn plan_full_orders_writes_views_modes_then_deletes() {
        let diff = vec![
            TreeChange::Removed {
                path: "target/debug/junk.o".to_string(),
                hash: OLDHASH.to_string(),
                mode: 33188,
            },
            TreeChange::Modified {
                path: "map.json".to_string(),
                old_hash: OLDHASH.to_string(),
                old_mode: 33188,
                new_hash: VIEWHASH.to_string(),
                new_mode: 33188,
            },
            TreeChange::Removed {
                path: "greeting/src/old.rs".to_string(),
                hash: OLDHASH.to_string(),
                mode: 33188,
            },
            TreeChange::Added {
                path: "greeting/src/new.rs".to_string(),
                hash: NEWHASH.to_string(),
                mode: 33188,
            },
            TreeChange::Modified {
                path: "greeting/src/perm.rs".to_string(),
                old_hash: FILEHASH.to_string(),
                old_mode: 33188,
                new_hash: FILEHASH.to_string(),
                new_mode: 33261,
            },
            TreeChange::Modified {
                path: "greeting/src/lib.rs".to_string(),
                old_hash: OLDHASH.to_string(),
                old_mode: 33188,
                new_hash: FILEHASH.to_string(),
                new_mode: 33188,
            },
            TreeChange::Modified {
                path: "Cargo.toml".to_string(),
                old_hash: OLDHASH.to_string(),
                old_mode: 33188,
                new_hash: VIEWHASH.to_string(),
                new_mode: 33188,
            },
            TreeChange::Removed {
                path: "greeting/src/gone.rs".to_string(),
                hash: OLDHASH.to_string(),
                mode: 33188,
            },
        ];
        assert_eq!(
            plan_install_steps(&diff),
            vec![
                InstallStep::WriteFile {
                    path: "greeting/src/lib.rs".to_string(),
                    hash: FILEHASH.to_string(),
                    mode: 33188,
                },
                InstallStep::WriteFile {
                    path: "greeting/src/new.rs".to_string(),
                    hash: NEWHASH.to_string(),
                    mode: 33188,
                },
                InstallStep::WriteView {
                    path: "Cargo.toml".to_string(),
                    hash: VIEWHASH.to_string(),
                },
                InstallStep::WriteView {
                    path: "map.json".to_string(),
                    hash: VIEWHASH.to_string(),
                },
                InstallStep::SetMode {
                    path: "greeting/src/perm.rs".to_string(),
                    mode: 33261,
                },
                InstallStep::DeleteFile {
                    path: "greeting/src/gone.rs".to_string(),
                },
                InstallStep::DeleteFile {
                    path: "greeting/src/old.rs".to_string(),
                },
            ]
        );
    }

    #[test]
    fn commit_marker_unknown_top_level_field_is_rejected() {
        let bytes = b"{\"bogus\": 1,\"domain\":\"greeting\",\"owner\":\"tok-aaaa\",\"snapshot\":\"1111111111111111111111111111111111111111111111111111111111111111\",\"steps\":[{\"hash\":\"2222222222222222222222222222222222222222222222222222222222222222\",\"mode\":33188,\"op\":\"writeFile\",\"path\":\"greeting/src/lib.rs\"}]}\n";
        assert!(matches!(
            parse_commit_marker(bytes),
            Err(TxnCoreError::Malformed(_))
        ));
    }

    #[test]
    fn install_step_unknown_field_is_rejected() {
        let bytes = b"{\"domain\":\"greeting\",\"owner\":\"tok-aaaa\",\"snapshot\":\"1111111111111111111111111111111111111111111111111111111111111111\",\"steps\":[{\"bogus\": 1,\"hash\":\"2222222222222222222222222222222222222222222222222222222222222222\",\"mode\":33188,\"op\":\"writeFile\",\"path\":\"greeting/src/lib.rs\"}]}\n";
        assert!(matches!(
            parse_commit_marker(bytes),
            Err(TxnCoreError::Malformed(_))
        ));
    }

    #[test]
    fn attempt_marker_unknown_field_is_rejected() {
        let bytes = b"{\"bogus\": 1,\"attemptId\":\"att-0001\",\"diagnostics\":[],\"module\":\"greeting\",\"operation\":\"agent-run\",\"state\":\"inFlight\",\"target\":\"rust\"}\n";
        assert!(matches!(
            parse_attempt_marker(bytes),
            Err(TxnCoreError::Malformed(_))
        ));
    }

    #[test]
    fn install_step_unknown_op_token_is_rejected() {
        let bytes = b"{\"hash\":\"2222222222222222222222222222222222222222222222222222222222222222\",\"mode\":33188,\"op\":\"frobnicate\",\"path\":\"greeting/src/lib.rs\"}\n";
        assert!(matches!(
            parse_install_step(bytes),
            Err(TxnCoreError::Malformed(_))
        ));
    }

    #[test]
    fn attempt_marker_unknown_state_token_is_rejected() {
        let bytes = b"{\"attemptId\":\"att-0001\",\"diagnostics\":[],\"module\":\"greeting\",\"operation\":\"agent-run\",\"state\":\"bogus\",\"target\":\"rust\"}\n";
        assert!(matches!(
            parse_attempt_marker(bytes),
            Err(TxnCoreError::Malformed(_))
        ));
    }
}
