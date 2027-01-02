//! Core allocation logic for switchyard.
//!
//! A stack is a plain directory. Inside it live a git repository, a
//! worktrees directory, a lock file, and one registry file that
//! records the port pool and every live claim and every standing
//! wait. Routed claims append to a routing log in the root, and
//! waits and their leavings append to a queue log in the root,
//! and no command reads either log to decide anything. The
//! registry is the only record, and every mutating command holds
//! an exclusive flock lock on the lock file across the whole read
//! and check and modify and write of the registry, so racing
//! processes cannot both take the same agent name or overlapping
//! port ranges.

pub mod cli;

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fmt;
use std::fs;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::de::{MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer};
use sha2::{Digest, Sha256};

pub const REGISTRY_NAME: &str = "switchyard-registry.json";
pub const CONFIG_NAME: &str = "switchyard-config.json";
pub const ROUTING_LOG_NAME: &str = "switchyard-routing.jsonl";
/// The queue log of obligation SY-23, an append-only evidence
/// document that no command reads to decide anything.
pub const QUEUE_LOG_NAME: &str = "switchyard-queue.jsonl";
/// The claim lease expiry and quarantine log of obligation SY-32,
/// an append-only evidence document that no command reads to
/// decide anything.
pub const CLAIMS_LOG_NAME: &str = "switchyard-claims.jsonl";
/// The quarantine directory for dirty expired claim worktrees, of
/// obligation SY-32.
pub const EXPIRED_DIR_NAME: &str = "expired";
/// The maximum claim lease duration in seconds (365 days), of
/// obligation SY-32.
pub const MAX_TTL_SECONDS: i64 = 31_536_000;
/// Bounds and default for blocking wait polling in milliseconds, of
/// obligation SY-33.
pub const MIN_POLL_MS: u64 = 50;
pub const MAX_POLL_MS: u64 = 5_000;
pub const DEFAULT_POLL_MS: u64 = 200;
/// The most waits that may stand in one stack, the bound of
/// obligation SY-17.
pub const QUEUE_BOUND: usize = 64;
pub const LOCK_NAME: &str = "switchyard.lock";
pub const REPO_NAME: &str = "repo";
pub const WORKTREES_NAME: &str = "worktrees";
pub const SEED_DIR_NAME: &str = "seed";
pub const ENV_NAME: &str = ".env.switchyard";
pub const WORKTREEINCLUDE_NAME: &str = ".worktreeinclude";
pub const EMPTY_HOOKS_NAME: &str = ".switchyard-empty-hooks";
pub const DEFAULT_BASE_BRANCH: &str = "main";
pub const REGISTRY_VERSION: i64 = 1;
pub const CONFIG_VERSION: i64 = 1;
pub const ENV_TEMPLATE_MAX_BYTES: u64 = 64 * 1024;
pub const WORKTREEINCLUDE_MAX_BYTES: u64 = 64 * 1024;
pub const SEED_FILE_MAX_COUNT: usize = 256;
pub const SEED_FILE_MAX_BYTES: u64 = 16 * 1024 * 1024;
pub const SEED_TOTAL_MAX_BYTES: u64 = 64 * 1024 * 1024;
pub const ENV_PORT_VAR_CAP: usize = 40;

pub const DEFAULT_PORT_START: i64 = 20000;
pub const DEFAULT_RANGE_SIZE: i64 = 10;
pub const DEFAULT_RANGE_COUNT: i64 = 16;

pub const AGENT_NAME_MAX: usize = 40;
pub const GIT_TIMEOUT_SECONDS: u64 = 120;

/// The model the routed entry point pins in every request it
/// builds. A request naming any other model is never built,
/// because the routing log must name a model that was actually
/// consulted.
pub const ROUTING_MODEL: &str = "jev-1.13.0";

/// The name of the one question a routing request carries.
pub const ROUTING_QUESTION: &str = "profile";

/// The bound on a routed claim's job description, in UTF-8 bytes.
pub const DESCRIPTION_MAX_BYTES: usize = 4096;

/// The confidence bar a verdict must clear to stand. A verdict
/// below it lands the claim on its declared default profile under
/// the low confidence class of obligation SY-14.
pub const LOW_CONFIDENCE_THRESHOLD: f64 = 0.5;

/// The timeout the subprocess judge transport runs under, in
/// seconds, fixed here so every caller shares the one bound.
pub const JUDGE_TIMEOUT_SECONDS: u64 = 30;

/// The four labels a verdict document may choose among, the three
/// declared profiles and the none of these label the wire names
/// other.
pub const VERDICT_LABELS: [&str; 4] = ["lean", "standard", "roomy", "other"];

/// An error the CLI reports with a nonzero exit and no traceback.
/// The variants carry the exit codes the Python implementation's
/// exception hierarchy carried, one variant per exit code shape.
#[derive(Debug)]
pub enum Error {
    /// A plain failure, reported at exit 1.
    Plain(String),
    /// The stack root holds no registry, reported at exit 2.
    NotInitialised(String),
    /// The registry cannot be parsed or its shape is wrong, exit 2.
    Corrupt(String),
    /// The agent name is not one path safe component, exit 2.
    InvalidName(String),
    /// A raw operating system failure inside stack initialisation,
    /// wrapped by the caller that knows the stack path.
    Io(String),
}

impl Error {
    pub fn exit_code(&self) -> i32 {
        match self {
            Error::Plain(_) | Error::Io(_) => 1,
            Error::NotInitialised(_) | Error::Corrupt(_) | Error::InvalidName(_) => 2,
        }
    }

    pub fn message(&self) -> &str {
        match self {
            Error::Plain(text)
            | Error::NotInitialised(text)
            | Error::Corrupt(text)
            | Error::InvalidName(text)
            | Error::Io(text) => text,
        }
    }

    fn plain(message: impl Into<String>) -> Error {
        Error::Plain(message.into())
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.message())
    }
}

impl std::error::Error for Error {}

pub type Result<T> = std::result::Result<T, Error>;

fn not_initialised(registry_path: &Path) -> Error {
    Error::NotInitialised(format!(
        "no registry at {}, run switchyard init to create the stack",
        registry_path.display()
    ))
}

fn corrupt(path: &Path, why: impl fmt::Display) -> Error {
    Error::Corrupt(format!("registry at {} is corrupt, {why}", path.display()))
}

/// The refusal of a recorded claim carrying a field that is
/// not sound, in the one wording both field loops of the
/// registry reader return it in. The text field loop answers
/// it for a field that is missing or empty and the port field
/// loop answers it for a field that is not an integer, and
/// which loop a caller meets is decided by the failing
/// field's kind alone.
fn claim_field_unsound_error(path: &Path, agent: &str, key: &str) -> Error {
    corrupt(path, format!("the claim for {agent} has no sound {key}"))
}

fn corrupt_config(path: &Path, why: impl fmt::Display) -> Error {
    Error::Corrupt(format!("config at {} is corrupt, {why}", path.display()))
}

fn is_switchyard_branch_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower == "switchyard" || lower.starts_with("switchyard/")
}

/// Whether `branch` is a safe git branch ref name outside the
/// `switchyard/*` agent namespace, under obligation SY-27.
pub fn is_valid_base_branch(branch: &str) -> bool {
    let bytes = branch.as_bytes();
    if bytes.is_empty() || bytes.len() > 255 {
        return false;
    }
    let lower = branch.to_ascii_lowercase();
    if branch == "@" || lower == "head" || is_switchyard_branch_name(branch) {
        return false;
    }
    if matches!(bytes[0], b'-' | b'/' | b'.')
        || matches!(bytes[bytes.len() - 1], b'/' | b'.')
        || lower.ends_with(".lock")
    {
        return false;
    }
    if branch.contains("..") || branch.contains("//") || branch.contains("@{") {
        return false;
    }
    if bytes.iter().any(|&b| {
        b <= 0x20 || b == 0x7f || matches!(b, b'~' | b'^' | b':' | b'?' | b'*' | b'[' | b'\\')
    }) {
        return false;
    }
    branch.split('/').all(|part| {
        !part.is_empty()
            && part.len() <= 250
            && !part.starts_with('.')
            && !part.ends_with('.')
            && !part.to_ascii_lowercase().ends_with(".lock")
    })
}

/// Refuse a base branch name that is not a safe git branch ref name
/// outside `switchyard/*`, under obligation SY-27.
pub fn validate_base_branch(branch: &str) -> Result<()> {
    if !is_valid_base_branch(branch) {
        return Err(Error::plain(format!(
            "invalid base branch {}, use a valid git branch name outside switchyard/*",
            py_repr(branch)
        )));
    }
    Ok(())
}

/// Whether `source` spells a URL scheme or SCP-style remote target
/// (`scheme://...` or `host:path` with `:` before any `/`), which
/// offline `init --from` refuses before invoking git.
fn is_remote_repo_spec(source: &Path) -> bool {
    let bytes = source.as_os_str().as_bytes();
    if bytes.windows(3).any(|window| window == b"://") {
        return true;
    }
    let before_slash = match bytes.iter().position(|&b| b == b'/') {
        Some(pos) => &bytes[..pos],
        None => bytes,
    };
    before_slash.contains(&b':')
}

/// Quote a string the way Python's repr quotes it, for the error
/// messages that interpolate a caller supplied agent name.
fn py_repr(text: &str) -> String {
    let double = text.contains('\'') && !text.contains('"');
    let delimiter = if double { '"' } else { '\'' };
    let mut out = String::new();
    out.push(delimiter);
    for ch in text.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\'' => {
                if double {
                    out.push('\'');
                } else {
                    out.push_str("\\'");
                }
            }
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            ch if (ch as u32) < 0x20 || (0x7f..=0x9f).contains(&(ch as u32)) => {
                out.push_str(&format!("\\x{:02x}", ch as u32));
            }
            ch => out.push(ch),
        }
    }
    out.push(delimiter);
    out
}

fn is_agent_name_char(byte: u8) -> bool {
    byte.is_ascii_lowercase() || byte.is_ascii_digit()
}

/// The agent name pattern, one path safe component of lowercase
/// letters and digits and hyphens, opening and closing on a letter
/// or a digit, at most AGENT_NAME_MAX characters long.
pub fn validate_agent_name(agent: &str) -> Result<()> {
    let bytes = agent.as_bytes();
    let shape = !bytes.is_empty()
        && is_agent_name_char(bytes[0])
        && is_agent_name_char(bytes[bytes.len() - 1])
        && bytes
            .iter()
            .all(|byte| is_agent_name_char(*byte) || *byte == b'-');
    if agent.chars().count() > AGENT_NAME_MAX || !shape {
        return Err(Error::InvalidName(format!(
            "invalid agent name {}, use one path safe component of lowercase \
             letters and digits and hyphens, at most {AGENT_NAME_MAX} characters long",
            py_repr(agent)
        )));
    }
    Ok(())
}

pub fn branch_name(agent: &str) -> String {
    format!("switchyard/{agent}")
}

fn worktree_name(agent: &str) -> String {
    format!("{WORKTREES_NAME}/{agent}")
}

pub fn database_name(agent: &str) -> String {
    format!("switchyard_{}", agent.replace('-', "_"))
}

/// Resolve a path the way Python's Path.resolve resolves it. The
/// longest standing prefix is canonicalised and the rest is applied
/// lexically, so a path that does not stand yet still resolves.
pub fn resolve_path(path: &Path) -> PathBuf {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    let mut existing = absolute.clone();
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    while !existing.exists() {
        match existing.file_name() {
            Some(name) => {
                tail.push(name.to_os_string());
                existing.pop();
            }
            None => break,
        }
    }
    let mut resolved = fs::canonicalize(&existing).unwrap_or(existing);
    for name in tail.iter().rev() {
        if name == ".." {
            resolved.pop();
        } else if name != "." {
            resolved.push(name);
        }
    }
    resolved
}

/// One recorded claim, carrying exactly the fields the registry
/// format records, with optional `expires_at` when bounded by a
/// lease under obligation SY-32.
#[derive(Debug, Clone, PartialEq)]
pub struct Record {
    pub agent: String,
    pub branch: String,
    pub worktree: String,
    pub port_start: i64,
    pub port_end: i64,
    pub database: String,
    pub env_file: String,
    pub claimed_at: String,
    pub expires_at: Option<String>,
}

/// The port pool a stack allocates ranges from.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Pool {
    pub start: i64,
    pub range_size: i64,
    pub range_count: i64,
}

/// The registry document, the only record of who holds what.
#[derive(Debug, Clone, PartialEq)]
pub struct Registry {
    pub version: i64,
    pub port_pool: Pool,
    pub claims: BTreeMap<String, Record>,
    /// The standing waits of obligation SY-18, in the order they
    /// were recorded. The registry document carries the waits key
    /// exactly while this list stands non-empty, under the
    /// presence rule of that obligation.
    pub waits: Vec<Wait>,
    /// Optional per-agent claim lease durations in seconds for
    /// standing waits requested with `--ttl`, omitted from the
    /// registry document whenever empty, under obligation SY-32.
    pub wait_claim_ttls: BTreeMap<String, u64>,
}

/// One recorded wait, carrying exactly the fields obligation
/// SY-18 records and no others.
#[derive(Debug, Clone, PartialEq)]
pub struct Wait {
    pub agent: String,
    /// The settled profile word, one of plain and lean and
    /// standard and roomy.
    pub profile: String,
    pub recorded_at: String,
    pub wait_for: Option<i64>,
    pub score: Option<i64>,
    pub confidence: Option<f64>,
    pub model: Option<String>,
    /// The fallback word of obligation SY-20, one of the seven
    /// scoring vocabulary words, which is none exactly where a
    /// score stands.
    pub fallback: String,
}

/// The draw in ranges of a settled profile word, where plain
/// settles on its own word with a draw of one range, the same
/// size as lean and a different kind.
fn settled_draw(profile: &str) -> i64 {
    Profile::from_name(profile)
        .map(|profile| profile.draw())
        .unwrap_or(1)
}

/// A parsed JSON value that keeps object pairs in document order,
/// so the registry reader can reject a repeated key the way the
/// Python reader did instead of letting a later value win quietly.
#[derive(Debug, Clone, PartialEq)]
enum JVal {
    Null,
    Bool(bool),
    Int(i64),
    UInt(u64),
    Float(f64),
    Str(String),
    Arr(Vec<JVal>),
    Obj(Vec<(String, JVal)>),
}

impl JVal {
    fn as_int(&self) -> Option<i64> {
        match self {
            JVal::Int(value) => Some(*value),
            JVal::UInt(value) => i64::try_from(*value).ok(),
            _ => None,
        }
    }

    fn get(&self, key: &str) -> Option<&JVal> {
        match self {
            JVal::Obj(pairs) => pairs.iter().find(|(name, _)| name == key).map(|(_, v)| v),
            _ => None,
        }
    }

    fn as_str(&self) -> Option<&str> {
        match self {
            JVal::Str(text) => Some(text),
            _ => None,
        }
    }
}

struct JValVisitor;

impl<'de> Visitor<'de> for JValVisitor {
    type Value = JVal;

    fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        formatter.write_str("any JSON value")
    }

    fn visit_bool<E>(self, value: bool) -> std::result::Result<JVal, E> {
        Ok(JVal::Bool(value))
    }

    fn visit_unit<E>(self) -> std::result::Result<JVal, E> {
        Ok(JVal::Null)
    }

    fn visit_none<E>(self) -> std::result::Result<JVal, E> {
        Ok(JVal::Null)
    }

    fn visit_some<D: Deserializer<'de>>(
        self,
        deserializer: D,
    ) -> std::result::Result<JVal, D::Error> {
        JVal::deserialize(deserializer)
    }

    fn visit_i64<E>(self, value: i64) -> std::result::Result<JVal, E> {
        Ok(JVal::Int(value))
    }

    fn visit_u64<E>(self, value: u64) -> std::result::Result<JVal, E> {
        Ok(JVal::UInt(value))
    }

    fn visit_f64<E>(self, value: f64) -> std::result::Result<JVal, E> {
        Ok(JVal::Float(value))
    }

    fn visit_str<E>(self, value: &str) -> std::result::Result<JVal, E> {
        Ok(JVal::Str(value.to_string()))
    }

    fn visit_string<E>(self, value: String) -> std::result::Result<JVal, E> {
        Ok(JVal::Str(value))
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> std::result::Result<JVal, A::Error> {
        let mut items = Vec::new();
        while let Some(item) = seq.next_element()? {
            items.push(item);
        }
        Ok(JVal::Arr(items))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> std::result::Result<JVal, A::Error> {
        let mut pairs = Vec::new();
        while let Some((key, value)) = map.next_entry()? {
            pairs.push((key, value));
        }
        Ok(JVal::Obj(pairs))
    }
}

impl<'de> Deserialize<'de> for JVal {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<JVal, D::Error> {
        deserializer.deserialize_any(JValVisitor)
    }
}

/// The first repeated key in the document, checked the way
/// Python's object pairs hook fired, innermost objects first and
/// each object in document order.
fn first_duplicate_key(value: &JVal) -> Option<String> {
    match value {
        JVal::Arr(items) => {
            for item in items {
                if let Some(key) = first_duplicate_key(item) {
                    return Some(key);
                }
            }
            None
        }
        JVal::Obj(pairs) => {
            for (_, item) in pairs {
                if let Some(key) = first_duplicate_key(item) {
                    return Some(key);
                }
            }
            let mut seen = std::collections::HashSet::new();
            for (key, _) in pairs {
                if !seen.insert(key) {
                    return Some(key.clone());
                }
            }
            None
        }
        _ => None,
    }
}

const REGISTRY_KEYS: [&str; 3] = ["version", "port_pool", "claims"];
const POOL_KEYS: [&str; 3] = ["start", "range_size", "range_count"];
const RECORD_KEYS: [&str; 8] = [
    "agent",
    "branch",
    "worktree",
    "port_start",
    "port_end",
    "database",
    "env_file",
    "claimed_at",
];
/// The field set of one recorded wait, of obligation SY-18.
const WAIT_KEYS: [&str; 8] = [
    "agent",
    "profile",
    "recorded_at",
    "wait_for",
    "score",
    "confidence",
    "model",
    "fallback",
];
/// The settled profile words a wait may carry, of obligation
/// SY-18.
const SETTLED_PROFILES: [&str; 4] = ["plain", "lean", "standard", "roomy"];
/// The fallback vocabulary of a wait record, of obligation
/// SY-20. A wait that carries a score carries the word none, and
/// every other wait carries the class that left it scoreless.
const SCORE_FALLBACKS: [&str; 7] = [
    "none",
    "low confidence",
    "abstention",
    "malformed",
    "silence",
    "transport",
    "no transport",
];

fn exact_keys(pairs: &[(String, JVal)], expected: &[&str]) -> bool {
    pairs.len() == expected.len()
        && expected
            .iter()
            .all(|key| pairs.iter().any(|(name, _)| name == key))
}

fn derived_fields(agent: &str) -> [(&'static str, String); 4] {
    let worktree = worktree_name(agent);
    [
        ("branch", branch_name(agent)),
        ("worktree", worktree.clone()),
        ("database", database_name(agent)),
        ("env_file", format!("{worktree}/{ENV_NAME}")),
    ]
}

/// The last port of a pool, computed wide with checked
/// multiplication, so pool numbers of any magnitude the caller or
/// the file can carry resolve to a value or to no value, and never
/// wrap into a small plausible port. Python computed this in
/// unbounded integers and refused any pool reaching past the port
/// limit, so no value here means exactly that refusal.
fn pool_end_wide(start: i128, range_size: i128, range_count: i128) -> Option<i128> {
    range_size
        .checked_mul(range_count)
        .and_then(|span| start.checked_add(span))
        .map(|end| end - 1)
}

fn validate_registry(data: &JVal, path: &Path) -> Result<Registry> {
    let pairs = match data {
        JVal::Obj(pairs) => pairs,
        _ => return Err(corrupt(path, "the top level is not an object")),
    };
    let mut top_keys: Vec<&str> = REGISTRY_KEYS.to_vec();
    if data.get("waits").is_some() {
        top_keys.push("waits");
    }
    if data.get("wait_claim_ttls").is_some() {
        top_keys.push("wait_claim_ttls");
    }
    if !exact_keys(pairs, &top_keys) {
        return Err(corrupt(
            path,
            "the top level fields are not exactly version and port_pool and claims, with waits standing only where a wait stands and wait_claim_ttls standing only where a waited claim carries a ttl",
        ));
    }
    let version = data.get("version").unwrap();
    if version.as_int() != Some(REGISTRY_VERSION) {
        return Err(corrupt(path, "the version is missing or unsupported"));
    }
    let pool_value = data.get("port_pool").unwrap();
    let pool_pairs = match pool_value {
        JVal::Obj(pairs) => pairs,
        _ => return Err(corrupt(path, "the port pool is missing")),
    };
    if !exact_keys(pool_pairs, &POOL_KEYS) {
        return Err(corrupt(
            path,
            "the port pool fields are not exactly start and range_size and range_count",
        ));
    }
    let mut pool_ints = [0i64; 3];
    for (slot, key) in pool_ints.iter_mut().zip(POOL_KEYS.iter()) {
        match pool_value.get(key).and_then(JVal::as_int) {
            Some(value) if value > 0 => *slot = value,
            _ => {
                return Err(corrupt(
                    path,
                    format!("the port pool field {key} is not a positive integer"),
                ))
            }
        }
    }
    let pool = Pool {
        start: pool_ints[0],
        range_size: pool_ints[1],
        range_count: pool_ints[2],
    };
    let pool_end = match pool_end_wide(
        pool.start as i128,
        pool.range_size as i128,
        pool.range_count as i128,
    ) {
        Some(end) if end <= 65535 => end as i64,
        _ => return Err(corrupt(path, "the port pool reaches past port 65535")),
    };
    let claims_value = data.get("claims").unwrap();
    let claim_pairs = match claims_value {
        JVal::Obj(pairs) => pairs,
        _ => return Err(corrupt(path, "the claims are missing or not an object")),
    };
    let mut records = Vec::new();
    let mut ranges: Vec<(i64, i64, String)> = Vec::new();
    for (agent, record_value) in claim_pairs {
        if validate_agent_name(agent).is_err() {
            return Err(corrupt(
                path,
                format!("the claim key {agent} is not a safe agent name"),
            ));
        }
        let record_pairs = match record_value {
            JVal::Obj(pairs) => pairs,
            _ => {
                return Err(corrupt(
                    path,
                    format!("the claim for {agent} is not an object"),
                ))
            }
        };
        let has_expires_at = record_value.get("expires_at").is_some();
        let mut expected_record_keys: Vec<&str> = RECORD_KEYS.to_vec();
        if has_expires_at {
            expected_record_keys.push("expires_at");
        }
        if !exact_keys(record_pairs, &expected_record_keys) {
            return Err(corrupt(
                path,
                format!("the claim for {agent} does not carry exactly the recorded fields"),
            ));
        }
        let field = |key: &str| record_value.get(key).unwrap();
        if field("agent").as_str() != Some(agent.as_str()) {
            return Err(corrupt(
                path,
                format!("the claim keyed {agent} names a different agent"),
            ));
        }
        for key in ["branch", "worktree", "database", "env_file", "claimed_at"] {
            match field(key).as_str() {
                Some(text) if !text.is_empty() => {}
                _ => return Err(claim_field_unsound_error(path, agent, key)),
            }
        }
        for (key, expected) in derived_fields(agent) {
            let actual = field(key).as_str().unwrap();
            if actual != expected {
                return Err(corrupt(
                    path,
                    format!(
                        "the claim for {agent} records {key} as {actual} \
                         where the agent name derives {expected}"
                    ),
                ));
            }
        }
        let claimed_at = field("claimed_at").as_str().unwrap().to_string();
        if !is_valid_timestamp(&claimed_at) {
            return Err(corrupt(
                path,
                format!(
                    "the claim for {agent} has a claimed_at that does not parse as a timestamp"
                ),
            ));
        }
        let expires_at = match record_value.get("expires_at") {
            None => None,
            Some(JVal::Str(text)) if !text.is_empty() && is_valid_timestamp(text) => {
                let (Some(exp_us), Some(claimed_us)) =
                    (stamp_micros(text), stamp_micros(&claimed_at))
                else {
                    return Err(corrupt(
                        path,
                        format!(
                            "the claim for {agent} has an expires_at that does not parse as a timestamp"
                        ),
                    ));
                };
                if exp_us < claimed_us {
                    return Err(corrupt(
                        path,
                        format!("the claim for {agent} has an expires_at earlier than claimed_at"),
                    ));
                }
                Some(text.clone())
            }
            Some(_) => {
                return Err(corrupt(
                    path,
                    format!(
                        "the claim for {agent} has an expires_at that does not parse as a timestamp"
                    ),
                ));
            }
        };
        let mut ports = [0i64; 2];
        for (slot, key) in ports.iter_mut().zip(["port_start", "port_end"].iter()) {
            match field(key).as_int() {
                Some(value) => *slot = value,
                None => return Err(claim_field_unsound_error(path, agent, key)),
            }
        }
        let (port_start, port_end) = (ports[0], ports[1]);
        if port_start > port_end {
            return Err(corrupt(
                path,
                format!("the claim for {agent} has an inverted port range"),
            ));
        }
        if port_start < pool.start || port_end > pool_end {
            return Err(corrupt(
                path,
                format!("the claim for {agent} reaches outside the port pool"),
            ));
        }
        // A record holds whole slots of the grid, aligned at its
        // start. Round 1 records hold exactly one slot, and the
        // routing slice of Round 3 grows the span a record may
        // carry to the consecutive slots a profile drew, which
        // obligation SY-15 names as the one growth of the format.
        let span = port_end - port_start + 1;
        if (port_start - pool.start) % pool.range_size != 0 || span % pool.range_size != 0 {
            return Err(corrupt(
                path,
                format!("the claim for {agent} does not hold whole slots of the port pool grid"),
            ));
        }
        ranges.push((port_start, port_end, agent.clone()));
        records.push(Record {
            agent: agent.clone(),
            branch: field("branch").as_str().unwrap().to_string(),
            worktree: field("worktree").as_str().unwrap().to_string(),
            port_start,
            port_end,
            database: field("database").as_str().unwrap().to_string(),
            env_file: field("env_file").as_str().unwrap().to_string(),
            claimed_at,
            expires_at,
        });
    }
    ranges.sort();
    for pair in ranges.windows(2) {
        let (prev, current) = (&pair[0], &pair[1]);
        if current.0 <= prev.1 {
            return Err(corrupt(
                path,
                format!(
                    "the claims for {} and {} hold overlapping ranges",
                    prev.2, current.2
                ),
            ));
        }
    }
    let claims = records
        .into_iter()
        .map(|record| (record.agent.clone(), record))
        .collect();
    let waits = match data.get("waits") {
        Some(value) => validate_waits(value, &claims, path)?,
        None => Vec::new(),
    };
    let wait_claim_ttls = match data.get("wait_claim_ttls") {
        Some(value) => validate_wait_claim_ttls(value, &waits, path)?,
        None => BTreeMap::new(),
    };
    Ok(Registry {
        version: REGISTRY_VERSION,
        port_pool: pool,
        claims,
        waits,
        wait_claim_ttls,
    })
}

fn validate_wait_claim_ttls(
    value: &JVal,
    waits: &[Wait],
    path: &Path,
) -> Result<BTreeMap<String, u64>> {
    let pairs = match value {
        JVal::Obj(pairs) => pairs,
        _ => return Err(corrupt(path, "wait_claim_ttls is not an object")),
    };
    if pairs.is_empty() {
        return Err(corrupt(
            path,
            "wait_claim_ttls is empty, and wait_claim_ttls stands only where a waited claim carries a ttl",
        ));
    }
    let standing_waits: BTreeSet<&str> = waits.iter().map(|w| w.agent.as_str()).collect();
    let mut out = BTreeMap::new();
    for (agent, raw_ttl) in pairs {
        if validate_agent_name(agent).is_err() || !standing_waits.contains(agent.as_str()) {
            return Err(corrupt(
                path,
                format!("wait_claim_ttls names agent {agent} that does not stand in waits"),
            ));
        }
        let Some(seconds) = raw_ttl.as_int() else {
            return Err(corrupt(
                path,
                format!("wait_claim_ttls for {agent} is not an integer"),
            ));
        };
        if !(1..=MAX_TTL_SECONDS).contains(&seconds) {
            return Err(corrupt(
                path,
                format!("wait_claim_ttls for {agent} is outside 1 to {MAX_TTL_SECONDS} seconds"),
            ));
        }
        if out.insert(agent.clone(), seconds as u64).is_some() {
            return Err(corrupt(
                path,
                format!("wait_claim_ttls repeats key {agent}"),
            ));
        }
    }
    Ok(out)
}

/// Validate the waits key of a registry document, under
/// obligation SY-18. A document whose waits do not carry exactly
/// the fields that obligation names, or whose waits stand in a
/// shape no writer of this slice writes, is corrupt, and the
/// reader refuses it whole.
fn validate_waits(
    value: &JVal,
    claims: &BTreeMap<String, Record>,
    path: &Path,
) -> Result<Vec<Wait>> {
    let entries = match value {
        JVal::Arr(entries) => entries,
        _ => return Err(corrupt(path, "the waits are not a list")),
    };
    if entries.is_empty() {
        return Err(corrupt(
            path,
            "the waits list is empty, and waits stands only where a wait stands",
        ));
    }
    if entries.len() > QUEUE_BOUND {
        return Err(corrupt(
            path,
            format!("more than {QUEUE_BOUND} waits stand in the registry"),
        ));
    }
    let mut waits: Vec<Wait> = Vec::new();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    for entry in entries {
        let pairs = match entry {
            JVal::Obj(pairs) => pairs,
            _ => return Err(corrupt(path, "a wait is not an object")),
        };
        if !exact_keys(pairs, &WAIT_KEYS) {
            return Err(corrupt(
                path,
                "the fields of a wait are not exactly the fields obligation SY-18 names",
            ));
        }
        let agent = match entry.get("agent").and_then(JVal::as_str) {
            Some(agent) if validate_agent_name(agent).is_ok() => agent.to_string(),
            _ => return Err(corrupt(path, "a wait carries an agent name SY-10 refuses")),
        };
        if !seen.insert(agent.clone()) {
            return Err(corrupt(
                path,
                format!("the agent {agent} stands in two waits"),
            ));
        }
        if claims.contains_key(&agent) {
            return Err(corrupt(
                path,
                format!("the agent {agent} stands in both a claim and a wait"),
            ));
        }
        let profile = match entry.get("profile").and_then(JVal::as_str) {
            Some(profile) if SETTLED_PROFILES.contains(&profile) => profile.to_string(),
            _ => {
                return Err(corrupt(
                    path,
                    "a wait carries a settled profile outside the four",
                ))
            }
        };
        let recorded_at = match entry.get("recorded_at").and_then(JVal::as_str) {
            Some(stamp) if is_valid_timestamp(stamp) => stamp.to_string(),
            _ => {
                return Err(corrupt(
                    path,
                    "a wait carries a recorded instant that is not a timestamp",
                ))
            }
        };
        let wait_for = match entry.get("wait_for") {
            Some(JVal::Null) => None,
            Some(value) => match value.as_int() {
                Some(bound) if bound > 0 => Some(bound),
                _ => {
                    return Err(corrupt(
                        path,
                        "a wait carries a wait bound that is not a positive number of seconds",
                    ))
                }
            },
            None => return Err(corrupt(path, "a wait carries no wait bound field")),
        };
        let score = match entry.get("score") {
            Some(JVal::Null) => None,
            Some(value) => match value.as_int() {
                Some(level) if (1..=10).contains(&level) => Some(level),
                _ => return Err(corrupt(path, "a wait carries a score outside 1 to 10")),
            },
            None => return Err(corrupt(path, "a wait carries no score field")),
        };
        let confidence = match entry.get("confidence") {
            Some(JVal::Null) => None,
            Some(value) => match jval_f64(value) {
                Some(number) if (0.0..=1.0).contains(&number) => Some(number),
                _ => return Err(corrupt(path, "a wait carries a confidence outside 0 to 1")),
            },
            None => return Err(corrupt(path, "a wait carries no confidence field")),
        };
        if score.is_some() != confidence.is_some() {
            return Err(corrupt(
                path,
                "a wait carries a score without its confidence or a confidence without its score",
            ));
        }
        let model = match entry.get("model") {
            Some(JVal::Null) => None,
            Some(value) => match value.as_str() {
                Some(name) if !name.is_empty() => Some(name.to_string()),
                _ => return Err(corrupt(path, "a wait carries a model that is not a name")),
            },
            None => return Err(corrupt(path, "a wait carries no model field")),
        };
        let fallback = match entry.get("fallback").and_then(JVal::as_str) {
            Some(word) if SCORE_FALLBACKS.contains(&word) => word.to_string(),
            _ => {
                return Err(corrupt(
                    path,
                    "a wait carries a fallback word outside the vocabulary of SY-20",
                ))
            }
        };
        if score.is_some() != (fallback == "none") {
            return Err(corrupt(
                path,
                "a wait carries a score beside a fallback word that is not none, or no score beside the word none",
            ));
        }
        if model.is_some() == (fallback == "no transport") {
            return Err(corrupt(
                path,
                "a wait carries a model beside the word no transport, or no model beside a word that names a consultation",
            ));
        }
        waits.push(Wait {
            agent,
            profile,
            recorded_at,
            wait_for,
            score,
            confidence,
            model,
            fallback,
        });
    }
    Ok(waits)
}

/// Read and validate the registry, changing nothing on disk.
pub fn load_registry(stack: &Path) -> Result<Registry> {
    let path = stack.join(REGISTRY_NAME);
    if !path.exists() {
        return Err(not_initialised(&path));
    }
    if !path.is_file() {
        return Err(corrupt(&path, "the registry path is not a file"));
    }
    let raw = match fs::read(&path) {
        Ok(bytes) => match String::from_utf8(bytes) {
            Ok(text) => text,
            Err(exc) => {
                return Err(corrupt(&path, format!("it is not valid UTF-8 text, {exc}")));
            }
        },
        Err(exc) => {
            return Err(corrupt(&path, format!("it cannot be read, {exc}")));
        }
    };
    let data: JVal = match serde_json::from_str(&raw) {
        Ok(value) => value,
        Err(exc) => {
            if exc.to_string().contains("recursion limit") {
                return Err(corrupt(&path, "it nests too deeply to be read"));
            }
            return Err(corrupt(&path, format!("it is not valid JSON, {exc}")));
        }
    };
    if let Some(key) = first_duplicate_key(&data) {
        return Err(corrupt(&path, format!("it repeats the key {key}")));
    }
    validate_registry(&data, &path)
}

/// The JSON object of one recorded wait, carrying exactly the
/// fields obligation SY-18 names.
pub fn wait_json_value(wait: &Wait) -> serde_json::Value {
    wait_value(wait)
}

fn wait_value(wait: &Wait) -> serde_json::Value {
    let mut entry = serde_json::Map::new();
    entry.insert("agent".to_string(), wait.agent.clone().into());
    entry.insert(
        "confidence".to_string(),
        match wait.confidence {
            Some(number) => serde_json::json!(number),
            None => serde_json::Value::Null,
        },
    );
    entry.insert("fallback".to_string(), wait.fallback.clone().into());
    entry.insert(
        "model".to_string(),
        match &wait.model {
            Some(model) => model.clone().into(),
            None => serde_json::Value::Null,
        },
    );
    entry.insert("profile".to_string(), wait.profile.clone().into());
    entry.insert("recorded_at".to_string(), wait.recorded_at.clone().into());
    entry.insert(
        "score".to_string(),
        match wait.score {
            Some(level) => level.into(),
            None => serde_json::Value::Null,
        },
    );
    entry.insert(
        "wait_for".to_string(),
        match wait.wait_for {
            Some(bound) => bound.into(),
            None => serde_json::Value::Null,
        },
    );
    serde_json::Value::Object(entry)
}

/// The JSON object of one recorded claim, carrying the eight Round 1
/// fields and conditionally `expires_at` only when `Some`, under
/// obligations SY-18, SY-32, and SY-34.
pub fn record_json_value(record: &Record) -> serde_json::Value {
    let mut entry = serde_json::Map::new();
    entry.insert("agent".to_string(), record.agent.clone().into());
    entry.insert("branch".to_string(), record.branch.clone().into());
    entry.insert("claimed_at".to_string(), record.claimed_at.clone().into());
    entry.insert("database".to_string(), record.database.clone().into());
    entry.insert("env_file".to_string(), record.env_file.clone().into());
    if let Some(expires_at) = &record.expires_at {
        entry.insert("expires_at".to_string(), expires_at.clone().into());
    }
    entry.insert("port_end".to_string(), record.port_end.into());
    entry.insert("port_start".to_string(), record.port_start.into());
    entry.insert("worktree".to_string(), record.worktree.clone().into());
    serde_json::Value::Object(entry)
}

fn registry_value(data: &Registry) -> serde_json::Value {
    let mut claims = serde_json::Map::new();
    for (agent, record) in &data.claims {
        claims.insert(agent.clone(), record_json_value(record));
    }
    let mut pool = serde_json::Map::new();
    pool.insert("range_count".to_string(), data.port_pool.range_count.into());
    pool.insert("range_size".to_string(), data.port_pool.range_size.into());
    pool.insert("start".to_string(), data.port_pool.start.into());
    let mut top = serde_json::Map::new();
    top.insert("claims".to_string(), serde_json::Value::Object(claims));
    top.insert("port_pool".to_string(), serde_json::Value::Object(pool));
    top.insert("version".to_string(), data.version.into());
    if !data.wait_claim_ttls.is_empty() {
        let mut ttls = serde_json::Map::new();
        for (agent, ttl) in &data.wait_claim_ttls {
            ttls.insert(agent.clone(), (*ttl).into());
        }
        top.insert(
            "wait_claim_ttls".to_string(),
            serde_json::Value::Object(ttls),
        );
    }
    if !data.waits.is_empty() {
        let waits: Vec<serde_json::Value> = data.waits.iter().map(wait_value).collect();
        top.insert("waits".to_string(), serde_json::Value::Array(waits));
    }
    serde_json::Value::Object(top)
}

/// A random suffix for one save's temporary file, drawn fresh on
/// every call, so the name is never standing in the stack before
/// the save creates it.
fn random_suffix() -> String {
    let mut bytes = [0u8; 8];
    match getrandom::fill(&mut bytes) {
        Ok(()) => bytes.iter().map(|byte| format!("{byte:02x}")).collect(),
        Err(_) => {
            // The random source failed, so fall back to the clock,
            // the process id, and a counter. The create_new open in
            // the save still refuses any name that already stands,
            // so a collision here costs a retry and never becomes
            // a write through a planted name.
            static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let tick = COUNTER.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|span| span.as_nanos() as u64)
                .unwrap_or(0);
            let mixed = nanos
                ^ (std::process::id() as u64) << 32
                ^ tick.wrapping_mul(0x9e37_79b9_7f4a_7c15);
            format!("{mixed:016x}")
        }
    }
}

/// Private seam for save_registry durability and ordering pins.
trait PublishOps {
    fn draw_suffix(&self) -> String {
        random_suffix()
    }
    fn sync_file(&self, file: &fs::File) -> io::Result<()> {
        file.sync_all()
    }
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        fs::rename(from, to)
    }
    fn sync_dir(&self, stack: &Path) {
        if let Ok(dir) = fs::File::open(stack) {
            let _ = dir.sync_all();
        }
    }
}

struct OsPublishOps;

impl PublishOps for OsPublishOps {}

/// Save the registry by rename from a sibling temporary file, so a
/// reader never sees a half written registry.
///
/// The temporary file carries a random suffix drawn for this save
/// alone and is created with create_new, so the save never opens or
/// removes a name that already stands in the stack. Only the
/// temporary file this save created is removed when writing, syncing,
/// or renaming fails, and directory sync runs best effort after the
/// rename has already published the registry.
pub fn save_registry(stack: &Path, data: &Registry) -> Result<()> {
    save_registry_with_ops(stack, data, &OsPublishOps)
}

fn save_registry_with_ops(stack: &Path, data: &Registry, ops: &dyn PublishOps) -> Result<()> {
    let path = stack.join(REGISTRY_NAME);
    let text = serde_json::to_string_pretty(&registry_value(data)).unwrap() + "\n";
    let fail = |exc: io::Error| {
        Error::plain(format!(
            "the registry at {} cannot be written, {exc}",
            path.display()
        ))
    };
    let mut attempt = 0;
    let (tmp, mut file) = loop {
        attempt += 1;
        let candidate = stack.join(format!("{REGISTRY_NAME}.tmp-{}", ops.draw_suffix()));
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => break (candidate, file),
            Err(exc) if exc.kind() == io::ErrorKind::AlreadyExists && attempt < 8 => continue,
            Err(exc) => return Err(fail(exc)),
        }
    };
    let staged = (|| -> io::Result<()> {
        file.write_all(text.as_bytes())?;
        ops.sync_file(&file)?;
        drop(file);
        ops.rename(&tmp, &path)
    })();
    if let Err(exc) = staged {
        let _ = fs::remove_file(&tmp);
        return Err(fail(exc));
    }
    ops.sync_dir(stack);
    Ok(())
}

const CONFIG_KEYS: [&str; 6] = [
    "base_branch",
    "env_template",
    "probe_ports",
    "seed_files",
    "source_repo",
    "version",
];

const ENV_TEMPLATE_ENTRY_KEYS: [&str; 2] = ["key", "template"];
const SEED_FILE_KEYS: [&str; 2] = ["path", "sha256"];

/// One validated `KEY=TEMPLATE` entry stored under `env_template` in
/// `switchyard-config.json`, under obligation SY-31.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnvTemplateEntry {
    pub key: String,
    pub template: String,
}

/// One `.worktreeinclude` seed file snapshot recorded under
/// `seed_files` in `switchyard-config.json`, under obligation SY-31.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeedFile {
    pub path: String,
    pub sha256: String,
}

/// Stack-wide configuration written to `switchyard-config.json` when
/// non-default `init` options (`--from`, `--branch`, `--probe-ports`,
/// or `--env-template`) stand, and omitted on bare `init`, under
/// obligations SY-27, SY-30, and SY-31.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StackConfig {
    pub version: i64,
    pub base_branch: String,
    pub source_repo: Option<String>,
    pub probe_ports: bool,
    pub env_template: Option<Vec<EnvTemplateEntry>>,
    pub seed_files: Vec<SeedFile>,
}

/// Optional repository attachment, base branch, port probing, and env
/// template arguments for `init_stack_with_options`, under obligations
/// SY-27, SY-30, and SY-31.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InitOptions {
    pub from_repo: Option<PathBuf>,
    pub branch: Option<String>,
    pub probe_ports: bool,
    pub env_template: Option<PathBuf>,
}

/// Optional per-call claim flags for `claim_with_options` and its
/// profiled, routed, and waiting siblings, under obligation SY-30.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ClaimOptions {
    pub probe_ports: bool,
}

/// Optional per-call claim flags including lease `ttl`, under
/// obligations SY-30 and SY-32.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ClaimCallOptions {
    pub probe_ports: bool,
    pub ttl: Option<i64>,
}

impl From<ClaimOptions> for ClaimCallOptions {
    fn from(options: ClaimOptions) -> Self {
        Self {
            probe_ports: options.probe_ports,
            ttl: None,
        }
    }
}

/// Seam for point-in-time loopback port probing, under obligation SY-30.
pub trait PortProber {
    fn is_port_free(&self, port: u16) -> bool;
}

fn ipv6_bind_error_means_disabled(err: &io::Error) -> bool {
    err.kind() == io::ErrorKind::AddrNotAvailable
        || err.raw_os_error() == Some(libc::EAFNOSUPPORT)
        || err.raw_os_error() == Some(libc::EPROTONOSUPPORT)
}

/// Real host loopback prober testing both IPv4 `127.0.0.1` and IPv6 `::1`,
/// treating IPv6-disabled hosts (`AddrNotAvailable` / `EAFNOSUPPORT` /
/// `EPROTONOSUPPORT` on `::1`) as clean while rejecting `AddrInUse` or
/// other bind errors on either family.
pub struct LoopbackProber;

impl PortProber for LoopbackProber {
    fn is_port_free(&self, port: u16) -> bool {
        use std::net::{Ipv4Addr, Ipv6Addr, SocketAddrV4, SocketAddrV6, TcpListener};
        if TcpListener::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port)).is_err() {
            return false;
        }
        match TcpListener::bind(SocketAddrV6::new(Ipv6Addr::LOCALHOST, port, 0, 0)) {
            Ok(_) => true,
            Err(exc) if ipv6_bind_error_means_disabled(&exc) => true,
            Err(_) => false,
        }
    }
}

/// Optional branch-preservation and cleanliness-guard flags for
/// `release_with_options`, under obligation SY-28.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ReleaseOptions {
    pub keep_branch: bool,
    pub safe: bool,
}

/// Optional repair and quarantine-pruning flags for
/// `doctor_with_options`, under obligations SY-29 and SY-32.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DoctorOptions {
    pub fix: bool,
    pub prune_expired: bool,
}

/// One stack health issue reported by `doctor`, under obligation SY-29.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DoctorIssue {
    pub kind: String,
    pub target: String,
    pub detail: String,
    pub fixed: bool,
}

/// Full stack health audit report returned by `doctor`, under
/// obligations SY-29 and SY-32.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DoctorReport {
    pub ok: bool,
    pub fixed: usize,
    pub issues: Vec<DoctorIssue>,
    pub kept_branches: Vec<String>,
    pub quarantined_worktrees: Vec<String>,
    pub pruned_expired: Vec<String>,
}

/// Full `doctor_with_options` outcome carrying any `SY-25` furnishing
/// failures encountered while sweeping expired claims under `--fix`.
#[derive(Debug, Clone, PartialEq)]
pub struct DoctorOutcome {
    pub report: DoctorReport,
    pub furnishing_failures: Vec<FurnishingFailure>,
}

/// Outcome returned by `renew_claim`, under obligation SY-32.
#[derive(Debug, Clone, PartialEq)]
pub struct RenewReport {
    pub agent: String,
    pub expires_at: String,
    pub record: Record,
    pub furnishing_failures: Vec<FurnishingFailure>,
}

/// Agent position kind reported by `agent_status`, under obligation SY-34.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatusKind {
    Claimed,
    Waiting,
    Absent,
}

impl StatusKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            StatusKind::Claimed => "claimed",
            StatusKind::Waiting => "waiting",
            StatusKind::Absent => "absent",
        }
    }
}

/// Read-only inspection report for one agent, under obligation SY-34.
#[derive(Debug, Clone, PartialEq)]
pub struct AgentStatus {
    pub agent: String,
    pub status: StatusKind,
    pub record: Option<Record>,
    pub wait: Option<Wait>,
    pub dirty: Option<bool>,
    pub ahead_commits: Option<u64>,
}

/// Outcome of `cancel_wait_only`, under obligation SY-33.
#[derive(Debug, Clone, PartialEq)]
pub enum CancelWaitOutcome {
    Claimed(Record),
    Cancelled(Wait),
    Absent,
}

/// Outcome of one under-lock wakeup step of a blocking wait, under
/// obligation SY-33.
#[derive(Debug, Clone, PartialEq)]
pub enum PollWaitStep {
    Claimed(Record),
    StillWaiting,
    Cancelled(Wait),
    Gone,
}

fn effective_base_branch(config: Option<&StackConfig>) -> &str {
    config
        .map(|cfg| cfg.base_branch.as_str())
        .unwrap_or(DEFAULT_BASE_BRANCH)
}

fn validate_env_template_key_shape(key: &str) -> std::result::Result<(), String> {
    let bytes = key.as_bytes();
    if bytes.is_empty() || bytes.len() > 128 {
        return Err(format!(
            "env template key {} must be 1 to 128 ASCII identifier bytes",
            py_repr(key)
        ));
    }
    let valid_head = bytes[0].is_ascii_alphabetic() || bytes[0] == b'_';
    let valid_tail = bytes[1..]
        .iter()
        .all(|&b| b.is_ascii_alphanumeric() || b == b'_');
    if !valid_head || !valid_tail {
        return Err(format!(
            "env template key {} is not a valid [A-Za-z_][A-Za-z0-9_]* identifier",
            py_repr(key)
        ));
    }
    if key.starts_with("SWITCHYARD_") {
        return Err(format!(
            "env template key {} starts with reserved prefix SWITCHYARD_",
            py_repr(key)
        ));
    }
    Ok(())
}

fn parse_env_port_placeholder_index(name: &str) -> Option<usize> {
    let idx_str = name.strip_prefix("port_")?;
    if idx_str.is_empty()
        || idx_str.len() > 2
        || !idx_str.bytes().all(|b| b.is_ascii_digit())
        || (idx_str != "0" && idx_str.starts_with('0'))
    {
        return None;
    }
    let idx = idx_str.parse::<usize>().ok()?;
    (idx < ENV_PORT_VAR_CAP).then_some(idx)
}

fn is_valid_env_placeholder(name: &str) -> bool {
    matches!(
        name,
        "agent"
            | "branch"
            | "worktree"
            | "worktree_abs"
            | "database"
            | "port_start"
            | "port_end"
            | "port_count"
    ) || parse_env_port_placeholder_index(name).is_some()
}

fn validate_env_template_value(template: &str) -> std::result::Result<(), String> {
    if template.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err("contains forbidden ASCII control character".to_string());
    }
    let bytes = template.as_bytes();
    let mut at = 0;
    while at < bytes.len() {
        match bytes[at] {
            b'{' => {
                if bytes.get(at + 1) != Some(&b'{') {
                    return Err("contains single or unclosed '{' brace".to_string());
                }
                let start = at + 2;
                let Some(rel_close) = template[start..].find("}}") else {
                    return Err("contains unclosed '{{' placeholder".to_string());
                };
                let inner = &template[start..start + rel_close];
                if inner.bytes().any(|b| b == b'{' || b == b'}') {
                    return Err(
                        "contains nested or stray brace inside '{{...}}' placeholder".to_string(),
                    );
                }
                if !is_valid_env_placeholder(inner) {
                    return Err(format!("contains unknown placeholder '{{{{{inner}}}}}'"));
                }
                at = start + rel_close + 2;
            }
            b'}' => {
                return Err("contains stray closing '}' brace".to_string());
            }
            _ => {
                at += 1;
            }
        }
    }
    Ok(())
}

#[derive(Default)]
struct SeedCollisionTracker {
    dir_spellings: BTreeMap<String, String>,
    leaf_paths: BTreeMap<String, String>,
}

impl SeedCollisionTracker {
    fn insert(&mut self, rel: &str) -> std::result::Result<(), String> {
        let parts: Vec<&str> = rel.split('/').collect();
        let mut exact_prefix = String::new();
        let mut lower_prefix = String::new();
        for parent in &parts[..parts.len() - 1] {
            if !exact_prefix.is_empty() {
                exact_prefix.push('/');
                lower_prefix.push('/');
            }
            exact_prefix.push_str(parent);
            lower_prefix.push_str(&parent.to_ascii_lowercase());
            if let Some(leaf) = self.leaf_paths.get(&lower_prefix) {
                return Err(format!(
                    "seed path {} conflicts with seed file {} standing as a directory prefix",
                    py_repr(rel),
                    py_repr(leaf)
                ));
            }
            match self.dir_spellings.get(&lower_prefix) {
                Some(existing) if existing != &exact_prefix => {
                    return Err(format!(
                        "seed path {} collides in directory casing ({} vs {})",
                        py_repr(rel),
                        py_repr(&exact_prefix),
                        py_repr(existing)
                    ));
                }
                Some(_) => {}
                None => {
                    self.dir_spellings
                        .insert(lower_prefix.clone(), exact_prefix.clone());
                }
            }
        }
        let lower_full = rel.to_ascii_lowercase();
        if let Some(dir_exact) = self.dir_spellings.get(&lower_full) {
            return Err(format!(
                "seed path {} conflicts with directory prefix {}",
                py_repr(rel),
                py_repr(dir_exact)
            ));
        }
        if let Some(existing) = self.leaf_paths.get(&lower_full) {
            if existing == rel {
                return Err(format!("repeats path {}", py_repr(rel)));
            }
            return Err(format!(
                "seed path {} collides ASCII-case-insensitively with {}",
                py_repr(rel),
                py_repr(existing)
            ));
        }
        self.leaf_paths.insert(lower_full, rel.to_string());
        Ok(())
    }
}

fn validate_seed_rel_path(rel: &str) -> std::result::Result<(), String> {
    if rel.is_empty() || rel.len() > 512 {
        return Err(format!("seed path {} must be 1 to 512 bytes", py_repr(rel)));
    }
    if rel.starts_with('/') || rel.ends_with('/') {
        return Err(format!(
            "seed path {} must be a relative file path without leading or trailing slashes",
            py_repr(rel)
        ));
    }
    for b in rel.bytes() {
        if b < 0x20
            || b == 0x7f
            || matches!(b, b'\\' | b':' | b'*' | b'?' | b'[' | b']' | b'{' | b'}')
        {
            return Err(format!(
                "seed path {} contains a forbidden control, separator, or glob character",
                py_repr(rel)
            ));
        }
    }
    if rel
        .split('/')
        .next()
        .is_some_and(|first| first.eq_ignore_ascii_case(ENV_NAME))
    {
        return Err(format!(
            "seed path {} targets reserved {}",
            py_repr(rel),
            ENV_NAME
        ));
    }
    for part in rel.split('/') {
        if part.is_empty() {
            return Err(format!(
                "seed path {} contains consecutive slashes",
                py_repr(rel)
            ));
        }
        if part == "." || part == ".." {
            return Err(format!(
                "seed path {} contains traversal component {}",
                py_repr(rel),
                py_repr(part)
            ));
        }
        if part.len() > 250 {
            return Err(format!(
                "seed path {} contains a component exceeding 250 bytes",
                py_repr(rel)
            ));
        }
        if part.eq_ignore_ascii_case(".git") {
            return Err(format!(
                "seed path {} targets reserved .git metadata",
                py_repr(rel)
            ));
        }
        if part.eq_ignore_ascii_case(EMPTY_HOOKS_NAME) {
            return Err(format!(
                "seed path {} targets reserved {}",
                py_repr(rel),
                EMPTY_HOOKS_NAME
            ));
        }
    }
    Ok(())
}

fn is_lower_hex64(text: &str) -> bool {
    text.len() == 64
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn validate_config(data: &JVal, path: &Path) -> Result<StackConfig> {
    let pairs = match data {
        JVal::Obj(pairs) => pairs,
        _ => return Err(corrupt_config(path, "the top level is not an object")),
    };
    if !exact_keys(pairs, &CONFIG_KEYS) {
        return Err(corrupt_config(
            path,
            "the top level fields are not exactly base_branch, env_template, probe_ports, seed_files, source_repo, and version",
        ));
    }
    if data.get("version").and_then(JVal::as_int) != Some(CONFIG_VERSION) {
        return Err(corrupt_config(
            path,
            "the version is missing or unsupported",
        ));
    }
    let base_branch = match data.get("base_branch").and_then(JVal::as_str) {
        Some(branch) if is_valid_base_branch(branch) => branch.to_string(),
        _ => {
            return Err(corrupt_config(
                path,
                "base_branch is missing or not a valid branch name",
            ))
        }
    };
    let source_repo = match data.get("source_repo") {
        Some(JVal::Null) => None,
        Some(JVal::Str(text)) if !text.is_empty() && Path::new(text).is_absolute() => {
            Some(text.clone())
        }
        _ => {
            return Err(corrupt_config(
                path,
                "source_repo must be an absolute path string or null",
            ))
        }
    };
    let probe_ports = match data.get("probe_ports") {
        Some(JVal::Bool(flag)) => *flag,
        _ => return Err(corrupt_config(path, "probe_ports is not a boolean")),
    };
    let env_template = match data.get("env_template") {
        Some(JVal::Null) => None,
        Some(JVal::Arr(items)) => {
            let mut entries = Vec::with_capacity(items.len());
            let mut seen_keys = BTreeSet::new();
            for item in items {
                let JVal::Obj(item_pairs) = item else {
                    return Err(corrupt_config(
                        path,
                        "an env_template entry is not an object",
                    ));
                };
                if !exact_keys(item_pairs, &ENV_TEMPLATE_ENTRY_KEYS) {
                    return Err(corrupt_config(
                        path,
                        "an env_template entry does not carry exactly key and template",
                    ));
                }
                let Some(key) = item.get("key").and_then(JVal::as_str) else {
                    return Err(corrupt_config(
                        path,
                        "an env_template entry key is not a string",
                    ));
                };
                if let Err(why) = validate_env_template_key_shape(key) {
                    return Err(corrupt_config(path, why));
                }
                if !seen_keys.insert(key.to_string()) {
                    return Err(corrupt_config(
                        path,
                        format!("env_template repeats key {key}"),
                    ));
                }
                let Some(tpl) = item.get("template").and_then(JVal::as_str) else {
                    return Err(corrupt_config(
                        path,
                        "an env_template entry template is not a string",
                    ));
                };
                if let Err(why) = validate_env_template_value(tpl) {
                    return Err(corrupt_config(
                        path,
                        format!("env_template entry {key} {why}"),
                    ));
                }
                entries.push(EnvTemplateEntry {
                    key: key.to_string(),
                    template: tpl.to_string(),
                });
            }
            Some(entries)
        }
        _ => return Err(corrupt_config(path, "env_template must be a list or null")),
    };
    let seed_files = match data.get("seed_files") {
        Some(JVal::Arr(items)) => {
            if items.len() > SEED_FILE_MAX_COUNT {
                return Err(corrupt_config(
                    path,
                    format!("seed_files exceeds the {SEED_FILE_MAX_COUNT} file limit"),
                ));
            }
            let mut seeds = Vec::with_capacity(items.len());
            let mut prev_path: Option<&str> = None;
            let mut collisions = SeedCollisionTracker::default();
            for item in items {
                let JVal::Obj(item_pairs) = item else {
                    return Err(corrupt_config(path, "a seed_files entry is not an object"));
                };
                if !exact_keys(item_pairs, &SEED_FILE_KEYS) {
                    return Err(corrupt_config(
                        path,
                        "a seed_files entry does not carry exactly path and sha256",
                    ));
                }
                let Some(rel) = item.get("path").and_then(JVal::as_str) else {
                    return Err(corrupt_config(
                        path,
                        "a seed_files entry path is not a string",
                    ));
                };
                if let Err(why) = validate_seed_rel_path(rel) {
                    return Err(corrupt_config(path, why));
                }
                if let Some(prev) = prev_path {
                    if rel <= prev {
                        return Err(corrupt_config(
                            path,
                            "seed_files must be sorted strictly ascending by path with no duplicates",
                        ));
                    }
                }
                if let Err(why) = collisions.insert(rel) {
                    return Err(corrupt_config(path, why));
                }
                prev_path = Some(rel);
                let Some(digest) = item.get("sha256").and_then(JVal::as_str) else {
                    return Err(corrupt_config(
                        path,
                        "a seed_files entry sha256 is not a string",
                    ));
                };
                if !is_lower_hex64(digest) {
                    return Err(corrupt_config(
                        path,
                        "a seed_files entry sha256 is not 64 lowercase hex characters",
                    ));
                }
                seeds.push(SeedFile {
                    path: rel.to_string(),
                    sha256: digest.to_string(),
                });
            }
            seeds
        }
        _ => return Err(corrupt_config(path, "seed_files must be a list")),
    };
    Ok(StackConfig {
        version: CONFIG_VERSION,
        base_branch,
        source_repo,
        probe_ports,
        env_template,
        seed_files,
    })
}

/// Read and strictly validate `switchyard-config.json` when present,
/// returning `Ok(None)` when absent and `Error::Corrupt` when
/// malformed, under obligation SY-27.
pub fn load_config(stack: &Path) -> Result<Option<StackConfig>> {
    let path = stack.join(CONFIG_NAME);
    match path.symlink_metadata() {
        Err(exc) if exc.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(exc) => return Err(corrupt_config(&path, format!("it cannot be read, {exc}"))),
        Ok(_) => {}
    }
    if !path.is_file() {
        return Err(corrupt_config(&path, "the config path is not a file"));
    }
    let raw = match fs::read(&path) {
        Ok(bytes) => match String::from_utf8(bytes) {
            Ok(text) => text,
            Err(exc) => {
                return Err(corrupt_config(
                    &path,
                    format!("it is not valid UTF-8 text, {exc}"),
                ))
            }
        },
        Err(exc) => return Err(corrupt_config(&path, format!("it cannot be read, {exc}"))),
    };
    let data: JVal = match serde_json::from_str(&raw) {
        Ok(value) => value,
        Err(exc) => {
            if exc.to_string().contains("recursion limit") {
                return Err(corrupt_config(&path, "it nests too deeply to be read"));
            }
            return Err(corrupt_config(
                &path,
                format!("it is not valid JSON, {exc}"),
            ));
        }
    };
    if let Some(key) = first_duplicate_key(&data) {
        return Err(corrupt_config(&path, format!("it repeats the key {key}")));
    }
    validate_config(&data, &path).map(Some)
}

fn config_value(config: &StackConfig) -> serde_json::Value {
    let mut top = serde_json::Map::new();
    top.insert("base_branch".to_string(), config.base_branch.clone().into());
    top.insert(
        "env_template".to_string(),
        match &config.env_template {
            None => serde_json::Value::Null,
            Some(entries) => serde_json::Value::Array(
                entries
                    .iter()
                    .map(|entry| {
                        let mut obj = serde_json::Map::new();
                        obj.insert("key".to_string(), entry.key.clone().into());
                        obj.insert("template".to_string(), entry.template.clone().into());
                        serde_json::Value::Object(obj)
                    })
                    .collect(),
            ),
        },
    );
    top.insert("probe_ports".to_string(), config.probe_ports.into());
    top.insert(
        "seed_files".to_string(),
        serde_json::Value::Array(
            config
                .seed_files
                .iter()
                .map(|seed| {
                    let mut obj = serde_json::Map::new();
                    obj.insert("path".to_string(), seed.path.clone().into());
                    obj.insert("sha256".to_string(), seed.sha256.clone().into());
                    serde_json::Value::Object(obj)
                })
                .collect(),
        ),
    );
    top.insert(
        "source_repo".to_string(),
        match &config.source_repo {
            Some(source) => source.clone().into(),
            None => serde_json::Value::Null,
        },
    );
    top.insert("version".to_string(), config.version.into());
    serde_json::Value::Object(top)
}

/// Publish `switchyard-config.json` by exclusive sibling temporary
/// file write, `sync_all`, rename, and best-effort stack directory
/// sync, under obligation SY-27.
pub fn save_config(stack: &Path, config: &StackConfig) -> Result<()> {
    let path = stack.join(CONFIG_NAME);
    let text = serde_json::to_string_pretty(&config_value(config)).unwrap() + "\n";
    let fail = |exc: io::Error| {
        Error::plain(format!(
            "the config at {} cannot be written, {exc}",
            path.display()
        ))
    };
    let mut attempt = 0;
    let (tmp, mut file) = loop {
        attempt += 1;
        let candidate = stack.join(format!("{CONFIG_NAME}.tmp-{}", random_suffix()));
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => break (candidate, file),
            Err(exc) if exc.kind() == io::ErrorKind::AlreadyExists && attempt < 8 => continue,
            Err(exc) => return Err(fail(exc)),
        }
    };
    let staged = (|| -> io::Result<()> {
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp, &path)
    })();
    if let Err(exc) = staged {
        let _ = fs::remove_file(&tmp);
        return Err(fail(exc));
    }
    if let Ok(dir) = fs::File::open(stack) {
        let _ = dir.sync_all();
    }
    Ok(())
}

/// The stack lock, held across the whole read and check and modify
/// and write of the registry.
///
/// The lock is a file identity and not a path name. A lock file
/// deleted and recreated at the same path while a command holds
/// the old file gives the next command a different file to lock,
/// and two holders of two different files exclude nobody. So the
/// holder confirms the file it holds is the file the lock path
/// still names, once after taking the lock and again immediately
/// before publishing the registry, and a mismatch aborts the
/// command with the registry untouched.
struct Locked {
    file: fs::File,
    lock_path: PathBuf,
}

impl Drop for Locked {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

fn lock_identity_error(lock_path: &Path) -> Error {
    Error::plain(format!(
        "the lock file at {} is not the file this command locked, \
         so the registry was left unchanged",
        lock_path.display()
    ))
}

impl Locked {
    /// Confirm the lock path still names the very file this lock
    /// holds, by device and inode on both sides.
    fn verify_current(&self) -> Result<()> {
        use std::os::unix::fs::MetadataExt;
        let held = match self.file.metadata() {
            Ok(meta) => meta,
            Err(_) => return Err(lock_identity_error(&self.lock_path)),
        };
        let same = match fs::metadata(&self.lock_path) {
            Ok(meta) => meta.dev() == held.dev() && meta.ino() == held.ino(),
            Err(_) => false,
        };
        if same {
            Ok(())
        } else {
            Err(lock_identity_error(&self.lock_path))
        }
    }
}

/// How many times taking the lock retries when the lock file is
/// replaced between the open and the identity check.
const LOCK_ACQUIRE_ATTEMPTS: usize = 5;

fn locked(stack: &Path) -> Result<Locked> {
    let lock_path = stack.join(LOCK_NAME);
    for _ in 0..LOCK_ACQUIRE_ATTEMPTS {
        let file = match fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&lock_path)
        {
            Ok(file) => file,
            Err(exc) if exc.kind() == io::ErrorKind::NotFound => recreate_lock(stack, &lock_path)?,
            Err(exc) => {
                return Err(Error::plain(format!(
                    "the lock file at {} cannot be opened, {exc}",
                    lock_path.display()
                )));
            }
        };
        file.lock().map_err(|exc| {
            Error::plain(format!(
                "the lock file at {} cannot be locked, {exc}",
                lock_path.display()
            ))
        })?;
        let held = Locked {
            file,
            lock_path: lock_path.clone(),
        };
        if held.verify_current().is_ok() {
            return Ok(held);
        }
    }
    Err(Error::plain(format!(
        "the lock file at {} kept being replaced while it was being locked, \
         so the registry was left unchanged",
        lock_path.display()
    )))
}

/// Recreate a missing lock file when the registry survives.
///
/// The lock file is an empty marker whose only job is to be
/// flocked, so a stack whose registry is intact but whose lock file
/// was deleted recovers by recreating the marker. The registry is
/// loaded and validated before the marker is created, so a stack
/// with no registry is reported as uninitialised and a stack whose
/// registry is corrupt is reported as corrupt, and neither report
/// leaves a new lock file behind.
fn recreate_lock(stack: &Path, lock_path: &Path) -> Result<fs::File> {
    load_registry(stack)?;
    let _ = load_config(stack)?;
    use std::os::unix::fs::OpenOptionsExt;
    fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o644)
        .open(lock_path)
        .map_err(|exc| {
            Error::plain(format!(
                "the lock file at {} cannot be recreated, {exc}",
                lock_path.display()
            ))
        })
}

fn locked_for_doctor(stack: &Path, mutating: bool) -> Result<Option<Locked>> {
    if mutating {
        return locked(stack).map(Some);
    }
    let lock_path = stack.join(LOCK_NAME);
    for _ in 0..LOCK_ACQUIRE_ATTEMPTS {
        let file = match fs::OpenOptions::new()
            .read(true)
            .create(false)
            .open(&lock_path)
        {
            Ok(file) => file,
            Err(exc) if exc.kind() == io::ErrorKind::NotFound => {
                let reg_path = stack.join(REGISTRY_NAME);
                if !reg_path.exists() {
                    return Err(not_initialised(&reg_path));
                }
                return Ok(None);
            }
            Err(exc) => {
                return Err(Error::plain(format!(
                    "the lock file at {} cannot be opened, {exc}",
                    lock_path.display()
                )));
            }
        };
        file.lock_shared().map_err(|exc| {
            Error::plain(format!(
                "the lock file at {} cannot be locked, {exc}",
                lock_path.display()
            ))
        })?;
        let held = Locked {
            file,
            lock_path: lock_path.clone(),
        };
        if held.verify_current().is_ok() {
            return Ok(Some(held));
        }
    }
    Err(Error::plain(format!(
        "the lock file at {} kept being replaced while it was being locked, \
         so the registry was left unchanged",
        lock_path.display()
    )))
}

fn is_leap_year(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

fn days_in_month(year: i64, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(year) {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if month <= 2 { year + 1 } else { year }, month, day)
}

fn format_epoch_micros(total_micros: i128) -> Option<String> {
    let secs = total_micros.div_euclid(1_000_000);
    let micros = total_micros.rem_euclid(1_000_000) as u32;
    let days_i128 = secs.div_euclid(86_400);
    let days = i64::try_from(days_i128).ok()?;
    let (year, month, day) = civil_from_days(days);
    if !(0..=9999).contains(&year) {
        return None;
    }
    let rest = secs.rem_euclid(86_400) as i64;
    let (hour, minute, second) = (rest / 3600, (rest % 3600) / 60, rest % 60);
    if micros == 0 {
        Some(format!(
            "{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}+00:00"
        ))
    } else {
        Some(format!(
            "{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{micros:06}+00:00"
        ))
    }
}

/// Add `ttl_seconds` (`1..=MAX_TTL_SECONDS`) to a validated timestamp
/// and format the resulting UTC ISO 8601 instant.
pub fn add_seconds_to_stamp(instant: &str, ttl_seconds: i64) -> Result<String> {
    validate_required_ttl(ttl_seconds)?;
    let Some(base_micros) = stamp_micros(instant) else {
        return Err(Error::plain(format!(
            "cannot compute lease expiry from invalid timestamp {}",
            py_repr(instant)
        )));
    };
    let target = base_micros
        .checked_add(i128::from(ttl_seconds) * 1_000_000)
        .and_then(format_epoch_micros)
        .ok_or_else(|| {
            Error::plain("computed lease expiry timestamp exceeds supported 4-digit ISO 8601 year")
        })?;
    Ok(target)
}

/// The instant a claim is made, stamped the way Python's
/// datetime.now(timezone.utc).isoformat stamps it.
fn now_stamp() -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let total_micros = now.as_secs() as i128 * 1_000_000 + now.subsec_micros() as i128;
    format_epoch_micros(total_micros).unwrap_or_else(|| "1970-01-01T00:00:00+00:00".to_string())
}

/// The inverse of civil_from_days, the number of days from the
/// civil date to the epoch, by the same era arithmetic.
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let shifted = if month <= 2 { year - 1 } else { year };
    let era = if shifted >= 0 { shifted } else { shifted - 399 } / 400;
    let yoe = shifted - era * 400;
    let mp = if month > 2 { month - 3 } else { month + 9 } as i64;
    let doy = (153 * mp + 2) / 5 + day as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// The epoch microseconds a timestamp names, for a timestamp in
/// the grammar is_valid_timestamp accepts. The parser refuses a
/// value outside that grammar at its head, by the validator
/// itself, so the two readers agree by construction. A month or
/// a day or an hour outside its range, and a shape the grammar
/// does not carry, return None here rather than an instant the
/// validator would refuse. The registry reader validates every
/// recorded instant against that grammar before an expiry
/// comparison reads it, so a value outside the grammar never
/// reaches this parser from a validated document, and the
/// parser reads every shape inside the grammar, the minute and
/// the second and the offset second standing optional exactly
/// where the grammar leaves them optional.
fn stamp_micros(text: &str) -> Option<i128> {
    if !is_valid_timestamp(text) {
        return None;
    }
    let bytes = text.as_bytes();
    let (year, mut at) = take_digits(bytes, 0, 4)?;
    let extended = bytes.get(at) == Some(&b'-');
    if extended {
        at += 1;
    }
    let (month, next) = take_digits(bytes, at, 2)?;
    at = next;
    if extended {
        if bytes.get(at) != Some(&b'-') {
            return None;
        }
        at += 1;
    }
    let (day, next) = take_digits(bytes, at, 2)?;
    at = next;
    let days = days_from_civil(year as i64, month, day) as i128;
    // A date alone stands at the start of its day.
    let Some(&separator) = bytes.get(at) else {
        return Some(days * 86_400_000_000);
    };
    let _ = separator;
    at += 1;
    let (hour, next) = take_digits(bytes, at, 2)?;
    at = next;
    let mut minute: u32 = 0;
    let mut second: u32 = 0;
    if bytes.get(at) == Some(&b':') {
        let (parsed, next) = take_digits(bytes, at + 1, 2)?;
        minute = parsed;
        at = next;
        if bytes.get(at) == Some(&b':') {
            let (parsed, next) = take_digits(bytes, at + 1, 2)?;
            second = parsed;
            at = next;
        }
    } else if let Some((parsed, next)) = take_digits(bytes, at, 2) {
        minute = parsed;
        at = next;
        if let Some((parsed, next)) = take_digits(bytes, at, 2) {
            second = parsed;
            at = next;
        }
    }
    let mut micros: i128 = 0;
    if matches!(bytes.get(at), Some(b'.') | Some(b',')) {
        at += 1;
        let start = at;
        let mut value: i128 = 0;
        while let Some(&byte) = bytes.get(at) {
            if !byte.is_ascii_digit() {
                break;
            }
            // Only the first six digits are accumulated, and
            // the rest are counted and passed over. The standing
            // division of the whole accumulation by
            // 10^(digits - 6) yields exactly those six digits,
            // because the remainder is smaller than the divisor,
            // so the truncated value is the same number; and
            // accumulating every digit overflows the i128 on a
            // long enough fraction, 39 digits of nines being
            // enough, in a panic under the test profile and in
            // silence under release (SY-A41).
            if at - start < 6 {
                value = value * 10 + (byte - b'0') as i128;
            }
            at += 1;
        }
        let digits = (at - start) as u32;
        if digits == 0 {
            return None;
        }
        micros = if digits <= 6 {
            value * 10_i128.pow(6 - digits)
        } else {
            value
        };
    }
    let mut offset_seconds: i128 = 0;
    match bytes.get(at) {
        None | Some(b'Z') | Some(b'z') => {}
        Some(sign @ (b'+' | b'-')) => {
            let direction: i128 = if *sign == b'+' { 1 } else { -1 };
            at += 1;
            let (off_hour, next) = take_digits(bytes, at, 2)?;
            at = next;
            let mut off_minute: u32 = 0;
            let mut off_second: u32 = 0;
            if bytes.get(at) == Some(&b':') {
                at += 1;
                if let Some((parsed, next)) = take_digits(bytes, at, 2) {
                    off_minute = parsed;
                    at = next;
                }
                if bytes.get(at) == Some(&b':') {
                    at += 1;
                    if let Some((parsed, _)) = take_digits(bytes, at, 2) {
                        off_second = parsed;
                    }
                }
            } else {
                if let Some((parsed, next)) = take_digits(bytes, at, 2) {
                    off_minute = parsed;
                    at = next;
                }
                if let Some((parsed, _)) = take_digits(bytes, at, 2) {
                    off_second = parsed;
                }
            }
            offset_seconds = direction
                * (off_hour as i128 * 3600 + off_minute as i128 * 60 + off_second as i128);
        }
        Some(_) => return None,
    }
    let local = days * 86_400 + hour as i128 * 3600 + minute as i128 * 60 + second as i128;
    Some(local * 1_000_000 + micros - offset_seconds * 1_000_000)
}

/// Whether a wait stands expired at an instant, under obligation
/// SY-22. A wait is expired where the operation instant stands
/// at or past the recorded instant plus its bound, and a wait
/// with no bound never expires.
fn wait_expired(wait: &Wait, instant: &str) -> bool {
    let Some(bound) = wait.wait_for else {
        return false;
    };
    let (Some(recorded), Some(now)) = (stamp_micros(&wait.recorded_at), stamp_micros(instant))
    else {
        return false;
    };
    now >= recorded + bound as i128 * 1_000_000
}

/// Whether a claim lease stands expired at an instant, under
/// obligation SY-32.
fn claim_expired(record: &Record, instant: &str) -> bool {
    let Some(expires_at) = &record.expires_at else {
        return false;
    };
    let (Some(exp), Some(now)) = (stamp_micros(expires_at), stamp_micros(instant)) else {
        return false;
    };
    now >= exp
}

/// Remove the waits that stand expired at an instant from a
/// loaded registry, returning them in the order they were
/// recorded and removing any matching `wait_claim_ttls` entries.
/// The removal takes effect only in the publish of the operation
/// that swept, so a refusing operation publishes nothing and the
/// expired waits stay recorded.
fn sweep_expired(data: &mut Registry, instant: &str) -> Vec<Wait> {
    let (standing, expired): (Vec<Wait>, Vec<Wait>) = std::mem::take(&mut data.waits)
        .into_iter()
        .partition(|wait| !wait_expired(wait, instant));
    for wait in &expired {
        data.wait_claim_ttls.remove(&wait.agent);
    }
    data.waits = standing;
    expired
}

fn take_digits(bytes: &[u8], at: usize, count: usize) -> Option<(u32, usize)> {
    if at + count > bytes.len() {
        return None;
    }
    let mut value: u32 = 0;
    for offset in 0..count {
        let byte = bytes[at + offset];
        if !byte.is_ascii_digit() {
            return None;
        }
        value = value * 10 + (byte - b'0') as u32;
    }
    Some((value, at + count))
}

/// Whether a claimed_at value parses as a timestamp. The accepted
/// grammar is the ISO 8601 shape the implementation itself writes,
/// an extended or basic format date, one separator character, a
/// time with an optional fraction, and an optional offset, with the
/// field ranges checked, which is the shape the registry format
/// carries.
pub fn is_valid_timestamp(text: &str) -> bool {
    let bytes = text.as_bytes();
    let (year, mut at) = match take_digits(bytes, 0, 4) {
        Some(pair) => pair,
        None => return false,
    };
    let (month, day);
    if at < bytes.len() && bytes[at] == b'-' {
        let (value, next) = match take_digits(bytes, at + 1, 2) {
            Some(pair) => pair,
            None => return false,
        };
        month = value;
        if next >= bytes.len() || bytes[next] != b'-' {
            return false;
        }
        let (value, next) = match take_digits(bytes, next + 1, 2) {
            Some(pair) => pair,
            None => return false,
        };
        day = value;
        at = next;
    } else {
        let (value, next) = match take_digits(bytes, at, 2) {
            Some(pair) => pair,
            None => return false,
        };
        month = value;
        let (value, next) = match take_digits(bytes, next, 2) {
            Some(pair) => pair,
            None => return false,
        };
        day = value;
        at = next;
    }
    if !(1..=12).contains(&month) || day < 1 || day > days_in_month(year as i64, month) {
        return false;
    }
    if at == bytes.len() {
        return true;
    }
    at += 1;
    let (hour, next) = match take_digits(bytes, at, 2) {
        Some(pair) => pair,
        None => return false,
    };
    at = next;
    if hour > 23 {
        return false;
    }
    if at == bytes.len() {
        return true;
    }
    if bytes[at] != b':' {
        return false;
    }
    let (minute, next) = match take_digits(bytes, at + 1, 2) {
        Some(pair) => pair,
        None => return false,
    };
    at = next;
    let mut second = 0;
    if at < bytes.len() && bytes[at] == b':' {
        let (value, next) = match take_digits(bytes, at + 1, 2) {
            Some(pair) => pair,
            None => return false,
        };
        second = value;
        at = next;
    }
    if minute > 59 || second > 59 {
        return false;
    }
    if at < bytes.len() && bytes[at] == b'.' {
        let start = at + 1;
        let mut end = start;
        while end < bytes.len() && bytes[end].is_ascii_digit() {
            end += 1;
        }
        if end == start {
            return false;
        }
        at = end;
    }
    if at == bytes.len() {
        return true;
    }
    if bytes[at] == b'Z' {
        return at + 1 == bytes.len();
    }
    if bytes[at] == b'+' || bytes[at] == b'-' {
        let rest = &bytes[at + 1..];
        let digits_only = |part: &[u8]| part.iter().all(|byte| byte.is_ascii_digit());
        let shape = match rest.len() {
            2 | 4 | 6 => digits_only(rest),
            5 => rest[2] == b':' && digits_only(&rest[..2]) && digits_only(&rest[3..]),
            8 => {
                rest[2] == b':'
                    && rest[5] == b':'
                    && digits_only(&rest[..2])
                    && digits_only(&rest[3..5])
                    && digits_only(&rest[6..])
            }
            _ => false,
        };
        if !shape {
            return false;
        }
        let offset_hour = (rest[0] - b'0') as u32 * 10 + (rest[1] - b'0') as u32;
        let pair = |first: u8, second: u8| (first - b'0') as u32 * 10 + (second - b'0') as u32;
        let (offset_minute, offset_second) = match rest.len() {
            2 => (0, 0),
            4 => (pair(rest[2], rest[3]), 0),
            5 => (pair(rest[3], rest[4]), 0),
            6 => (pair(rest[2], rest[3]), pair(rest[4], rest[5])),
            _ => (pair(rest[3], rest[4]), pair(rest[6], rest[7])),
        };
        return offset_hour <= 23 && offset_minute <= 59 && offset_second <= 59;
    }
    false
}

pub const GIT_LOCATION_VARIABLES: [&str; 6] = [
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_NAMESPACE",
];

pub const GIT_CONFIG_VARIABLES: [&str; 6] = [
    "GIT_COMMON_DIR",
    "GIT_CONFIG",
    "GIT_CONFIG_PARAMETERS",
    "GIT_CONFIG_COUNT",
    "GIT_CEILING_DIRECTORIES",
    "GIT_DISCOVERY_ACROSS_FILESYSTEM",
];

fn is_git_config_pair(name: &str) -> bool {
    for prefix in ["GIT_CONFIG_KEY_", "GIT_CONFIG_VALUE_"] {
        if let Some(rest) = name.strip_prefix(prefix) {
            return !rest.is_empty() && rest.bytes().all(|byte| byte.is_ascii_digit());
        }
    }
    false
}

/// The environment handed to git, with caller steering removed.
///
/// A location variable inherited from the caller, GIT_DIR above
/// all, would retarget every git call at a foreign repository even
/// though this helper names its repository with -C, so the location
/// variables never pass through. The config variables and the
/// numbered config key and value pairs would let the caller steer
/// what git reads as its configuration, so they never pass through
/// either.
pub fn git_env_from<I: IntoIterator<Item = (String, String)>>(vars: I) -> Vec<(String, String)> {
    vars.into_iter()
        .filter(|(name, _)| {
            !GIT_LOCATION_VARIABLES.contains(&name.as_str())
                && !GIT_CONFIG_VARIABLES.contains(&name.as_str())
                && !is_git_config_pair(name)
        })
        .collect()
}

pub fn git_env() -> Vec<(String, String)> {
    git_env_from(std::env::vars_os().map(|(key, value)| {
        (
            key.to_string_lossy().into_owned(),
            value.to_string_lossy().into_owned(),
        )
    }))
}

/// The captured outcome of one git call.
#[derive(Debug)]
pub struct GitOutput {
    pub code: i32,
    pub stdout_bytes: Vec<u8>,
    pub stdout: String,
    pub stderr: String,
}

/// The seam the git calls run through, so the crate's own tests can
/// stage a git failure no real repository offers.
pub trait GitRunner {
    fn result(&self, repo: &Path, args: &[&OsStr]) -> Result<GitOutput>;
}

/// The real git runner, a subprocess under a timeout.
pub struct ProcessGit;

impl GitRunner for ProcessGit {
    fn result(&self, repo: &Path, args: &[&OsStr]) -> Result<GitOutput> {
        run_git(
            repo,
            args,
            &git_env(),
            Duration::from_secs(GIT_TIMEOUT_SECONDS),
        )
    }
}

fn git_result<A: AsRef<OsStr>>(git: &dyn GitRunner, repo: &Path, args: &[A]) -> Result<GitOutput> {
    let os_args: Vec<&OsStr> = args.iter().map(AsRef::as_ref).collect();
    git.result(repo, &os_args)
}

/// Stop a spawned child and every process in its group.
///
/// The subprocesses this crate spawns, git here and the judge
/// command in the CLI, are made leaders of a new process group
/// at the spawn, so the group takes the child's own pid and the
/// negative of that pid addresses the whole group. A timeout
/// that killed only the child would leave its descendants
/// standing orphaned, holding the pipes and whatever else they
/// took, past the operation that spawned them. The direct kill
/// stands behind the group signal for the case where the group
/// is already gone.
pub(crate) fn kill_process_group(child: &mut std::process::Child) {
    kill_group(child.id());
    let _ = child.kill();
}

/// Stop every process in the group led by the child of the given
/// pid, where no handle on the child itself stands. The reply
/// collection deadlines of the judge runner stop a group whose
/// child already stands reaped, where only the pid remains to
/// name the group.
pub(crate) fn kill_group(pid: u32) {
    let pid = pid as libc::pid_t;
    // The child leads its process group by construction, so the
    // negated pid names the group and nothing outside it.
    unsafe {
        libc::kill(-pid, libc::SIGKILL);
    }
}

/// The process group of the one subprocess this process stands
/// inside, git or a judge command, or zero where none stands.
///
/// The runners record their child here as its wait begins and
/// clear the record as the wait completes, and the command
/// line's signal handlers read it to forward an operator's
/// interrupt or a supervisor's termination to the child's
/// group, because a spawned child leads its own group and the
/// terminal's signal never reaches it. One child stands at a
/// time in every caller this crate serves, the command line
/// running one operation after another, so one record serves,
/// and a record is cleared only by the spawn that wrote it, so a
/// nested spawn cannot clear the record of the spawn that
/// contains it. An embedding process installs no handler, and
/// the record stands inert there.
static ACTIVE_CHILD_GROUP: AtomicI32 = AtomicI32::new(0);

/// Record the group of a child whose wait is beginning, for the
/// signal forwarding the command line installs.
pub(crate) fn note_child_spawned(pid: u32) {
    ACTIVE_CHILD_GROUP.store(pid as i32, Ordering::SeqCst);
}

/// Clear the record of a child whose wait completed, where the
/// record still names that child.
pub(crate) fn note_child_finished(pid: u32) {
    let _ = ACTIVE_CHILD_GROUP.compare_exchange(pid as i32, 0, Ordering::SeqCst, Ordering::SeqCst);
}

/// The recorded group of the standing child, or zero where none
/// stands. The command line's signal handlers read this.
pub(crate) fn active_child_group() -> i32 {
    ACTIVE_CHILD_GROUP.load(Ordering::SeqCst)
}

/// RAII registration of a spawned child's process group across both
/// its wait and its pipe drains, so a signal arriving while a
/// descendant holds stdout or stderr open still reaches the group.
pub(crate) struct ActiveChildGuard {
    pid: u32,
}

impl ActiveChildGuard {
    pub(crate) fn new(pid: u32) -> Self {
        note_child_spawned(pid);
        Self { pid }
    }
}

impl Drop for ActiveChildGuard {
    fn drop(&mut self) {
        note_child_finished(self.pid);
    }
}

/// How a wait on a spawned child ended, as the waiter thread
/// that owns the child reports it.
pub(crate) enum ChildWait {
    /// The child exited, and its status stands.
    Exited(std::process::ExitStatus),
    /// The wait itself failed. The waiter stopped the child's
    /// group before reporting, so no path out of a runner leaves
    /// a spawned child standing.
    Failed(io::Error),
    /// The deadline passed with the child still standing. The
    /// caller stopped the group before returning this.
    TimedOut,
}

/// Wait for a spawned child against a deadline without polling.
///
/// A waiter thread owns the child and waits blocking, reporting
/// the exit or the wait failure over a channel, and the caller
/// takes the report against the deadline, so a finished child is
/// reported as it finishes rather than at the next poll. On a
/// timeout the caller stops the group and then collects the
/// waiter, whose own wait returns once the group stops, so the
/// child stands reaped on every path. The caller holds an
/// ActiveChildGuard across both this wait and any subsequent pipe
/// collection so signal forwarding covers the whole child group
/// lifetime.
pub(crate) fn await_child(
    child: std::process::Child,
    timeout: Duration,
    _guard: &ActiveChildGuard,
) -> ChildWait {
    let pid = child.id();
    let (out, inside) = std::sync::mpsc::channel();
    let waiter = std::thread::spawn(move || {
        let mut child = child;
        let report = match child.wait() {
            Ok(status) => ChildWait::Exited(status),
            Err(exc) => {
                kill_process_group(&mut child);
                ChildWait::Failed(exc)
            }
        };
        let _ = out.send(report);
    });
    let report = match inside.recv_timeout(timeout) {
        Ok(report) => report,
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
            kill_group(pid);
            let _ = inside.recv();
            ChildWait::TimedOut
        }
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => ChildWait::Failed(
            io::Error::other("the waiter thread ended without reporting"),
        ),
    };
    let _ = waiter.join();
    report
}

fn format_git_args(args: &[&OsStr]) -> String {
    args.iter()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Spawn a child command with a bounded retry on ETXTBSY.
///
/// Setting process_group(0) forces Unix stdlib to take fork and
/// exec rather than posix_spawn, so a concurrent fork on another
/// thread can briefly inherit an open write descriptor to a newly
/// written script between fork and exec, making exec return
/// ETXTBSY until the sibling completes its exec.
pub(crate) fn spawn_with_etxtbsy_retry(command: &mut Command) -> io::Result<std::process::Child> {
    let mut attempts = 0usize;
    loop {
        match command.spawn() {
            Ok(child) => return Ok(child),
            Err(err) if err.raw_os_error() == Some(libc::ETXTBSY) && attempts < 20 => {
                attempts += 1;
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(err) => return Err(err),
        }
    }
}

/// Drain one of a git child's pipes to its end on its own
/// thread, answering the receiving end the collected bytes
/// arrive on.
fn drain_pipe<R: Read + Send + 'static>(mut pipe: R) -> std::sync::mpsc::Receiver<Vec<u8>> {
    let (send, recv) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = pipe.read_to_end(&mut buf);
        let _ = send.send(buf);
    });
    recv
}

fn run_git(
    repo: &Path,
    args: &[&OsStr],
    env: &[(String, String)],
    timeout: Duration,
) -> Result<GitOutput> {
    let joined = format_git_args(args);
    let mut command = Command::new("git");
    // The child leads a new process group, so the timeout below
    // can stop the whole group and not only git itself.
    command
        .arg("-C")
        .arg(repo)
        .args(args)
        .env_clear()
        .envs(env.iter().map(|(key, value)| (key, value)))
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_LFS_SKIP_SMUDGE", "1")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    let mut child = spawn_with_etxtbsy_retry(&mut command)
        .map_err(|exc| Error::plain(format!("git {joined} could not be started, {exc}")))?;
    let pid = child.id();
    let group_guard = ActiveChildGuard::new(pid);
    let deadline = Instant::now() + timeout;
    let out_recv = drain_pipe(child.stdout.take().unwrap());
    let err_recv = drain_pipe(child.stderr.take().unwrap());
    let status = match await_child(child, timeout, &group_guard) {
        ChildWait::Exited(status) => status,
        ChildWait::TimedOut => {
            return Err(Error::plain(format!(
                "git {joined} did not finish within {} seconds and was stopped",
                timeout.as_secs()
            )));
        }
        ChildWait::Failed(exc) => {
            return Err(Error::plain(format!(
                "git {joined} could not be waited on, {exc}"
            )));
        }
    };
    // Bound pipe reader collection against the remaining deadline,
    // killing the whole process group if a background descendant of
    // git keeps stdout or stderr open after git itself exited.
    let collect_pipe = |rx: std::sync::mpsc::Receiver<Vec<u8>>| -> Result<Vec<u8>> {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(remaining) {
            Ok(bytes) => Ok(bytes),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                kill_group(pid);
                Err(Error::plain(format!(
                    "git {joined} did not finish within {} seconds and was stopped",
                    timeout.as_secs()
                )))
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => Ok(Vec::new()),
        }
    };
    let stdout = collect_pipe(out_recv)?;
    let stderr = collect_pipe(err_recv)?;
    let stdout_text = String::from_utf8_lossy(&stdout).into_owned();
    Ok(GitOutput {
        code: status.code().unwrap_or(-1),
        stdout_bytes: stdout,
        stdout: stdout_text,
        stderr: String::from_utf8_lossy(&stderr).into_owned(),
    })
}

fn git_detail(result: &GitOutput) -> String {
    let stderr = result.stderr.trim();
    if stderr.is_empty() {
        result.stdout.trim().to_string()
    } else {
        stderr.to_string()
    }
}

fn git_checked<A: AsRef<OsStr>>(git: &dyn GitRunner, repo: &Path, args: &[A]) -> Result<String> {
    let os_args: Vec<&OsStr> = args.iter().map(AsRef::as_ref).collect();
    let result = git.result(repo, &os_args)?;
    if result.code < 0 {
        return Err(Error::plain(format!(
            "git {} ended without an exit code, {}",
            format_git_args(&os_args),
            git_detail(&result)
        )));
    }
    if result.code != 0 {
        return Err(Error::plain(format!(
            "git {} failed with exit {}, {}",
            format_git_args(&os_args),
            result.code,
            git_detail(&result)
        )));
    }
    Ok(result.stdout)
}

fn trim_line_endings(mut bytes: &[u8]) -> &[u8] {
    while let Some((&last, rest)) = bytes.split_last() {
        if last == b'\n' || last == b'\r' {
            bytes = rest;
        } else {
            break;
        }
    }
    bytes
}

/// The refusal of a repository verification whose probe git
/// could not read, in the one wording both probes of
/// fn verify_own_repo return it in. Each probe answers it
/// where its exit code stands nonzero, carrying the failing
/// probe own detail through fn git_detail.
fn repo_unreadable_error(repo: &Path, result: &GitOutput) -> Error {
    Error::plain(format!(
        "the stack repository at {} cannot be read by git, {}",
        repo.display(),
        git_detail(result)
    ))
}

/// Refuse to run git unless the stack repo is its own repository.
///
/// Git finds a repository by walking upward, so a stack repo that
/// lost its .git entry while sitting inside a larger repository
/// would make every git operation land silently in the ancestor. A
/// stack repo that is a linked worktree of a foreign repository
/// passes that test, because its top level is itself, while every
/// git operation still lands in the foreign repository that owns
/// the common git directory. Claim and release call this before
/// they run any git command, and the common git directory must
/// resolve to exactly the stack repo's own .git directory.
fn verify_own_repo(git: &dyn GitRunner, stack: &Path) -> Result<()> {
    let repo = stack.join(REPO_NAME);
    if !repo.join(".git").exists() {
        return Err(Error::plain(format!(
            "the stack repository at {} has no .git entry of its own, \
             so switchyard will not run git against it",
            repo.display()
        )));
    }
    let result = git_result(
        git,
        &repo,
        &["-c", "core.quotePath=false", "rev-parse", "--show-toplevel"],
    )?;
    if result.code != 0 {
        return Err(repo_unreadable_error(&repo, &result));
    }
    let top_path = Path::new(OsStr::from_bytes(trim_line_endings(&result.stdout_bytes)));
    if resolve_path(top_path) != resolve_path(&repo) {
        return Err(Error::plain(format!(
            "the stack repository at {} resolves to the repository at {}, \
             which is not the stack repository, \
             so switchyard will not run git against it",
            repo.display(),
            top_path.display()
        )));
    }
    let common = git_result(
        git,
        &repo,
        &[
            "-c",
            "core.quotePath=false",
            "rev-parse",
            "--git-common-dir",
        ],
    )?;
    if common.code != 0 {
        return Err(repo_unreadable_error(&repo, &common));
    }
    let printed = PathBuf::from(OsStr::from_bytes(trim_line_endings(&common.stdout_bytes)));
    let common_dir = if printed.is_absolute() {
        printed
    } else {
        repo.join(printed)
    };
    if resolve_path(&common_dir) != resolve_path(&repo.join(".git")) {
        return Err(Error::plain(format!(
            "the stack repository at {} shares the git directory at {}, \
             which is not its own .git directory, \
             so switchyard will not run git against it",
            repo.display(),
            resolve_path(&common_dir).display()
        )));
    }
    Ok(())
}

fn remove_created(paths: &[PathBuf]) -> Vec<String> {
    let mut problems = Vec::new();
    for path in paths {
        let removed = match path.symlink_metadata() {
            Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => fs::remove_dir_all(path),
            Ok(_) => fs::remove_file(path),
            Err(_) => Ok(()),
        };
        if let Err(exc) = removed {
            problems.push(format!("{} could not be removed, {exc}", path.display()));
        }
    }
    problems
}

/// Create a stack root with a repository, a lock file, and a
/// registry.
///
/// Init is failure atomic in effect. If any step fails, everything
/// init created is removed again and the failure is reported as one
/// clean error, so no half initialised stack is left for later
/// commands to misread.
pub fn init_stack(
    stack: &Path,
    port_start: i128,
    range_size: i128,
    range_count: i128,
) -> Result<Pool> {
    init_stack_with(stack, port_start, range_size, range_count, &ProcessGit)
}

/// Create a stack root with optional local repository attachment
/// (`--from`) and base branch selection (`--branch`), under
/// obligation SY-27.
pub fn init_stack_with_options(
    stack: &Path,
    port_start: i128,
    range_size: i128,
    range_count: i128,
    options: &InitOptions,
) -> Result<Pool> {
    init_stack_with_options_and_git(
        stack,
        port_start,
        range_size,
        range_count,
        options,
        &ProcessGit,
    )
}

fn init_stack_with(
    stack: &Path,
    port_start: i128,
    range_size: i128,
    range_count: i128,
    git: &dyn GitRunner,
) -> Result<Pool> {
    init_stack_with_options_and_git(
        stack,
        port_start,
        range_size,
        range_count,
        &InitOptions::default(),
        git,
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SourceBranchOrigin {
    LocalHead,
    RemoteOrigin,
}

fn inspect_source_repo(
    from_path: &Path,
    explicit_branch: Option<&str>,
    git: &dyn GitRunner,
) -> Result<(PathBuf, String, String, SourceBranchOrigin)> {
    if is_remote_repo_spec(from_path) {
        return Err(Error::plain(format!(
            "remote or URL repository {} is refused, switchyard operates offline on local paths only",
            from_path.display()
        )));
    }
    let canonical_src = fs::canonicalize(from_path).map_err(|exc| {
        Error::plain(format!(
            "source repository at {} cannot be accessed, {exc}",
            from_path.display()
        ))
    })?;
    let source_str = canonical_src
        .to_str()
        .ok_or_else(|| {
            Error::plain(format!(
                "source repository path at {} is not valid UTF-8 and cannot be recorded in {}",
                canonical_src.display(),
                CONFIG_NAME
            ))
        })?
        .to_string();
    let bare = git_result(
        git,
        &canonical_src,
        &[
            "-c",
            "core.quotePath=false",
            "rev-parse",
            "--is-bare-repository",
        ],
    )?;
    if bare.code != 0 {
        return Err(Error::plain(format!(
            "source path at {} is not a git repository",
            canonical_src.display()
        )));
    }
    if bare.stdout.trim() == "true" {
        let git_dir_out = git_result(
            git,
            &canonical_src,
            &["-c", "core.quotePath=false", "rev-parse", "--git-dir"],
        )?;
        if git_dir_out.code != 0 {
            return Err(Error::plain(format!(
                "source path at {} is not a git repository",
                canonical_src.display()
            )));
        }
        let raw_dir = PathBuf::from(OsStr::from_bytes(trim_line_endings(
            &git_dir_out.stdout_bytes,
        )));
        let actual_dir = if raw_dir.is_absolute() {
            raw_dir
        } else {
            canonical_src.join(raw_dir)
        };
        if resolve_path(&actual_dir) != resolve_path(&canonical_src) {
            return Err(Error::plain(format!(
                "source path at {} is not a git repository root",
                canonical_src.display()
            )));
        }
    } else {
        let top = git_result(
            git,
            &canonical_src,
            &["-c", "core.quotePath=false", "rev-parse", "--show-toplevel"],
        )?;
        if top.code != 0 {
            return Err(Error::plain(format!(
                "source path at {} is not a git repository",
                canonical_src.display()
            )));
        }
        let top_path = Path::new(OsStr::from_bytes(trim_line_endings(&top.stdout_bytes)));
        if resolve_path(top_path) != resolve_path(&canonical_src) {
            return Err(Error::plain(format!(
                "source path at {} is inside {}, pass the repository root instead",
                canonical_src.display(),
                top_path.display()
            )));
        }
    }
    let any_ref = git_result(
        git,
        &canonical_src,
        &[
            "for-each-ref",
            "--count=1",
            "--format=%(objectname)",
            "refs/heads/",
            "refs/remotes/origin/",
        ],
    )?;
    let head_commit = git_result(
        git,
        &canonical_src,
        &["rev-parse", "--verify", "--quiet", "HEAD^{commit}"],
    )?;
    if any_ref.stdout.trim().is_empty() && head_commit.code != 0 {
        return Err(Error::plain(format!(
            "source repository at {} has no commits",
            canonical_src.display()
        )));
    }
    let (base_branch, origin) = match explicit_branch {
        Some(branch) => {
            let local_check = git_result(
                git,
                &canonical_src,
                &[
                    "rev-parse",
                    "--verify",
                    "--quiet",
                    &format!("refs/heads/{branch}^{{commit}}"),
                ],
            )?;
            if local_check.code == 0 {
                (branch.to_string(), SourceBranchOrigin::LocalHead)
            } else {
                let remote_check = git_result(
                    git,
                    &canonical_src,
                    &[
                        "rev-parse",
                        "--verify",
                        "--quiet",
                        &format!("refs/remotes/origin/{branch}^{{commit}}"),
                    ],
                )?;
                if remote_check.code == 0 {
                    (branch.to_string(), SourceBranchOrigin::RemoteOrigin)
                } else {
                    return Err(Error::plain(format!(
                        "branch {branch} does not exist in source repository at {}",
                        canonical_src.display()
                    )));
                }
            }
        }
        None => {
            let sym = git_result(git, &canonical_src, &["symbolic-ref", "--quiet", "HEAD"])?;
            if sym.code != 0 {
                return Err(Error::plain(format!(
                    "source repository at {} has a detached HEAD, pass --branch to name a base branch",
                    canonical_src.display()
                )));
            }
            let raw_ref =
                std::str::from_utf8(trim_line_endings(&sym.stdout_bytes)).map_err(|_| {
                    Error::plain(format!(
                        "source repository at {} has a non-UTF-8 HEAD reference",
                        canonical_src.display()
                    ))
                })?;
            let Some(short) = raw_ref.strip_prefix("refs/heads/") else {
                return Err(Error::plain(format!(
                    "source repository at {} has an unsupported HEAD reference {raw_ref}",
                    canonical_src.display()
                )));
            };
            validate_base_branch(short)?;
            let check = git_result(
                git,
                &canonical_src,
                &[
                    "rev-parse",
                    "--verify",
                    "--quiet",
                    &format!("refs/heads/{short}^{{commit}}"),
                ],
            )?;
            if check.code != 0 {
                return Err(Error::plain(format!(
                    "branch {short} has no commits in source repository at {}, pass --branch to name a committed branch",
                    canonical_src.display()
                )));
            }
            (short.to_string(), SourceBranchOrigin::LocalHead)
        }
    };
    Ok((canonical_src, base_branch, source_str, origin))
}

#[derive(Debug, Clone)]
struct PlannedSeed {
    path: String,
    bytes: Vec<u8>,
    sha256: String,
    executable: bool,
}

fn read_bounded_regular_file(
    path: &Path,
    max_bytes: u64,
    label: &str,
) -> Result<(Vec<u8>, fs::Metadata)> {
    use std::os::unix::fs::OpenOptionsExt;
    let sym_meta = path.symlink_metadata().map_err(|exc| {
        Error::plain(format!(
            "{label} at {} cannot be read, {exc}",
            path.display()
        ))
    })?;
    if sym_meta.file_type().is_symlink() || !sym_meta.file_type().is_file() {
        return Err(Error::plain(format!(
            "{label} at {} is not a regular file",
            path.display()
        )));
    }
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .map_err(|exc| {
            Error::plain(format!(
                "{label} at {} cannot be read, {exc}",
                path.display()
            ))
        })?;
    let meta = file.metadata().map_err(|exc| {
        Error::plain(format!(
            "{label} at {} cannot be read, {exc}",
            path.display()
        ))
    })?;
    if !meta.file_type().is_file() {
        return Err(Error::plain(format!(
            "{label} at {} is not a regular file",
            path.display()
        )));
    }
    if meta.len() > max_bytes {
        return Err(Error::plain(format!(
            "{label} at {} exceeds the {max_bytes} byte limit",
            path.display()
        )));
    }
    let mut bytes = Vec::new();
    file.take(max_bytes + 1)
        .read_to_end(&mut bytes)
        .map_err(|exc| {
            Error::plain(format!(
                "{label} at {} cannot be read, {exc}",
                path.display()
            ))
        })?;
    if bytes.len() as u64 > max_bytes {
        return Err(Error::plain(format!(
            "{label} at {} exceeds the {max_bytes} byte limit",
            path.display()
        )));
    }
    Ok((bytes, meta))
}

fn load_env_template_file(path: &Path) -> Result<Vec<EnvTemplateEntry>> {
    let (raw, _) = read_bounded_regular_file(path, ENV_TEMPLATE_MAX_BYTES, "env template")?;
    let text = String::from_utf8(raw).map_err(|_| {
        Error::plain(format!(
            "env template at {} is not valid UTF-8 text",
            path.display()
        ))
    })?;
    let mut entries = Vec::new();
    let mut seen_keys = BTreeSet::new();
    for (idx, line) in text.lines().enumerate() {
        let line_no = idx + 1;
        if line.trim().is_empty() || line.trim_start().starts_with('#') {
            continue;
        }
        let Some((key, template)) = line.split_once('=') else {
            return Err(Error::plain(format!(
                "env template at {} line {line_no} is missing '=' in KEY=TEMPLATE",
                path.display()
            )));
        };
        if let Err(why) = validate_env_template_key_shape(key) {
            return Err(Error::plain(format!(
                "env template at {} line {line_no} is invalid, {why}",
                path.display()
            )));
        }
        if !seen_keys.insert(key.to_string()) {
            return Err(Error::plain(format!(
                "env template at {} line {line_no} repeats key {key}",
                path.display()
            )));
        }
        if let Err(why) = validate_env_template_value(template) {
            return Err(Error::plain(format!(
                "env template at {} line {line_no} for key {key} {why}",
                path.display()
            )));
        }
        entries.push(EnvTemplateEntry {
            key: key.to_string(),
            template: template.to_string(),
        });
    }
    Ok(entries)
}

fn verify_symlink_free_seed_source(
    root: &Path,
    rel: &str,
    label: &str,
    mut exact_case_cache: Option<&mut BTreeMap<PathBuf, BTreeSet<std::ffi::OsString>>>,
) -> Result<PathBuf> {
    let mut cursor = root.to_path_buf();
    let parts: Vec<&str> = rel.split('/').collect();
    for (idx, part) in parts.iter().enumerate() {
        let parent = cursor.clone();
        cursor.push(part);
        let meta = cursor.symlink_metadata().map_err(|exc| {
            Error::plain(format!(
                "{label} cannot be read at {}, {exc}",
                cursor.display()
            ))
        })?;
        if meta.file_type().is_symlink() {
            return Err(Error::plain(format!(
                "{label} traverses symlink at {}, symlinks are refused",
                cursor.display()
            )));
        }
        if let Some(cache) = exact_case_cache.as_deref_mut() {
            if !cache.contains_key(&parent) {
                let mut names = BTreeSet::new();
                let entries = fs::read_dir(&parent).map_err(|exc| {
                    Error::plain(format!(
                        "{label} parent directory {} cannot be read, {exc}",
                        parent.display()
                    ))
                })?;
                for entry in entries {
                    let entry = entry.map_err(|exc| {
                        Error::plain(format!(
                            "{label} parent directory {} cannot be read, {exc}",
                            parent.display()
                        ))
                    })?;
                    names.insert(entry.file_name());
                }
                cache.insert(parent.clone(), names);
            }
            if !cache[&parent].contains(OsStr::new(part)) {
                return Err(Error::plain(format!(
                    "{label} component {} does not match exact on-disk casing under {}",
                    py_repr(part),
                    parent.display()
                )));
            }
        }
        let is_leaf = idx + 1 == parts.len();
        if is_leaf {
            if !meta.file_type().is_file() {
                return Err(Error::plain(format!(
                    "{label} at {} is not a regular file",
                    cursor.display()
                )));
            }
        } else if !meta.file_type().is_dir() {
            return Err(Error::plain(format!(
                "{label} parent at {} is not a directory",
                cursor.display()
            )));
        }
    }
    Ok(cursor)
}

fn verify_base_branch_seed_casing(
    git: &dyn GitRunner,
    repo: &Path,
    base_branch: &str,
    planned: &[PlannedSeed],
) -> Result<()> {
    if planned.is_empty() {
        return Ok(());
    }
    let mut seed_dirs: BTreeMap<String, String> = BTreeMap::new();
    let mut seed_leaves: BTreeMap<String, String> = BTreeMap::new();
    for item in planned {
        let parts: Vec<&str> = item.path.split('/').collect();
        let mut exact = String::new();
        let mut lower = String::new();
        for parent in &parts[..parts.len() - 1] {
            if !exact.is_empty() {
                exact.push('/');
                lower.push('/');
            }
            exact.push_str(parent);
            lower.push_str(&parent.to_ascii_lowercase());
            seed_dirs.insert(lower.clone(), exact.clone());
        }
        seed_leaves.insert(item.path.to_ascii_lowercase(), item.path.clone());
    }
    let base_ref = format!("refs/heads/{base_branch}");
    let out = git_result(
        git,
        repo,
        &["ls-tree", "-r", "--name-only", "-z", &base_ref],
    )?;
    if out.code < 0 {
        return Err(Error::plain(format!(
            "git ls-tree on {base_ref} ended without an exit code, {}",
            git_detail(&out)
        )));
    }
    if out.code != 0 {
        return Err(Error::plain(format!(
            "git ls-tree on {base_ref} failed with exit {}, {}",
            out.code,
            git_detail(&out)
        )));
    }
    for raw_entry in out.stdout_bytes.split(|&b| b == 0) {
        if raw_entry.is_empty() {
            continue;
        }
        let raw_parts: Vec<&[u8]> = raw_entry.split(|&b| b == b'/').collect();
        let mut t_exact = String::new();
        let mut t_lower = String::new();
        for (idx, raw_part) in raw_parts.iter().enumerate() {
            let Ok(part) = std::str::from_utf8(raw_part) else {
                break;
            };
            if !t_exact.is_empty() {
                t_exact.push('/');
                t_lower.push('/');
            }
            t_exact.push_str(part);
            t_lower.push_str(&part.to_ascii_lowercase());
            let is_leaf = idx + 1 == raw_parts.len();
            if let Some(seed_dir_exact) = seed_dirs.get(&t_lower) {
                if seed_dir_exact != &t_exact {
                    return Err(Error::plain(format!(
                        "{} seed directory {} mismatches tracked path {} on branch {base_branch}",
                        WORKTREEINCLUDE_NAME,
                        py_repr(seed_dir_exact),
                        py_repr(&t_exact)
                    )));
                }
            }
            if let Some(seed_leaf_exact) = seed_leaves.get(&t_lower) {
                if seed_leaf_exact != &t_exact || !is_leaf {
                    return Err(Error::plain(format!(
                        "{} seed path {} conflicts with tracked entry {} on branch {base_branch}",
                        WORKTREEINCLUDE_NAME,
                        py_repr(seed_leaf_exact),
                        py_repr(&t_exact)
                    )));
                }
            }
        }
    }
    Ok(())
}

fn inspect_worktreeinclude(canonical_src: &Path) -> Result<Vec<PlannedSeed>> {
    use std::os::unix::fs::PermissionsExt;
    let wti_path = canonical_src.join(WORKTREEINCLUDE_NAME);
    match wti_path.symlink_metadata() {
        Err(exc) if exc.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(exc) => {
            return Err(Error::plain(format!(
                "{} at {} cannot be read, {exc}",
                WORKTREEINCLUDE_NAME,
                wti_path.display()
            )))
        }
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                return Err(Error::plain(format!(
                    "{} at {} is not a regular file",
                    WORKTREEINCLUDE_NAME,
                    wti_path.display()
                )));
            }
        }
    }
    let (raw, _) =
        read_bounded_regular_file(&wti_path, WORKTREEINCLUDE_MAX_BYTES, WORKTREEINCLUDE_NAME)?;
    let text = String::from_utf8(raw).map_err(|_| {
        Error::plain(format!(
            "{} at {} is not valid UTF-8 text",
            WORKTREEINCLUDE_NAME,
            wti_path.display()
        ))
    })?;
    let mut ordered_paths = BTreeSet::new();
    let mut collisions = SeedCollisionTracker::default();
    for (idx, line) in text.lines().enumerate() {
        let line_no = idx + 1;
        if line.trim().is_empty() || line.trim_start().starts_with('#') {
            continue;
        }
        if let Err(why) = validate_seed_rel_path(line) {
            return Err(Error::plain(format!(
                "{} at {} line {line_no} is invalid, {why}",
                WORKTREEINCLUDE_NAME,
                wti_path.display()
            )));
        }
        if let Err(why) = collisions.insert(line) {
            return Err(Error::plain(format!(
                "{} at {} line {line_no} {why}",
                WORKTREEINCLUDE_NAME,
                wti_path.display()
            )));
        }
        ordered_paths.insert(line.to_string());
        if ordered_paths.len() > SEED_FILE_MAX_COUNT {
            return Err(Error::plain(format!(
                "{} at {} exceeds the {SEED_FILE_MAX_COUNT} file limit",
                WORKTREEINCLUDE_NAME,
                wti_path.display()
            )));
        }
    }
    let mut total_bytes: u64 = 0;
    let mut planned = Vec::with_capacity(ordered_paths.len());
    let mut exact_case_cache: BTreeMap<PathBuf, BTreeSet<std::ffi::OsString>> = BTreeMap::new();
    for rel in ordered_paths {
        let label = format!("{} entry {}", WORKTREEINCLUDE_NAME, py_repr(&rel));
        let cursor = verify_symlink_free_seed_source(
            canonical_src,
            &rel,
            &label,
            Some(&mut exact_case_cache),
        )?;
        let (bytes, meta) = read_bounded_regular_file(&cursor, SEED_FILE_MAX_BYTES, &label)?;
        total_bytes = total_bytes.saturating_add(bytes.len() as u64);
        if total_bytes > SEED_TOTAL_MAX_BYTES {
            return Err(Error::plain(format!(
                "{} at {} exceeds the {SEED_TOTAL_MAX_BYTES} byte total seed limit",
                WORKTREEINCLUDE_NAME,
                wti_path.display()
            )));
        }
        let sha256 = sha256_hex(&bytes);
        let executable = (meta.permissions().mode() & 0o100) != 0;
        planned.push(PlannedSeed {
            path: rel,
            bytes,
            sha256,
            executable,
        });
    }
    Ok(planned)
}

fn populate_seed_dir(stack: &Path, planned: &[PlannedSeed]) -> Result<Vec<SeedFile>> {
    use std::os::unix::fs::OpenOptionsExt;
    if planned.is_empty() {
        return Ok(Vec::new());
    }
    let seed_root = stack.join(SEED_DIR_NAME);
    fs::create_dir(&seed_root).map_err(|exc| Error::Io(exc.to_string()))?;
    let mut out = Vec::with_capacity(planned.len());
    for item in planned {
        let parts: Vec<&str> = item.path.split('/').collect();
        let mut dir = seed_root.clone();
        for parent in &parts[..parts.len() - 1] {
            dir.push(parent);
            match dir.symlink_metadata() {
                Ok(meta) if meta.file_type().is_dir() && !meta.file_type().is_symlink() => {}
                Ok(_) => {
                    return Err(Error::plain(format!(
                        "seed directory parent at {} is not a directory",
                        dir.display()
                    )))
                }
                Err(exc) if exc.kind() == io::ErrorKind::NotFound => {
                    fs::create_dir(&dir).map_err(|e| Error::Io(e.to_string()))?;
                }
                Err(exc) => return Err(Error::Io(exc.to_string())),
            }
        }
        let dest = dir.join(parts[parts.len() - 1]);
        let mode = if item.executable { 0o700 } else { 0o600 };
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode)
            .open(&dest)
            .map_err(|exc| Error::Io(exc.to_string()))?;
        file.write_all(&item.bytes)
            .and_then(|()| file.sync_all())
            .map_err(|exc| Error::Io(exc.to_string()))?;
        drop(file);
        if let Ok(dir_handle) = fs::File::open(&dir) {
            let _ = dir_handle.sync_all();
        }
        out.push(SeedFile {
            path: item.path.clone(),
            sha256: item.sha256.clone(),
        });
    }
    if let Ok(seed_handle) = fs::File::open(&seed_root) {
        let _ = seed_handle.sync_all();
    }
    Ok(out)
}

/// The refusal of an init that finds a finished stack
/// already standing at the path, in the one wording both
/// roads to the refusal return it in. The pre-check answers
/// it where the registry file stands before anything is
/// created, and the claim race re-judgement answers it where
/// the lock claim failed as already existing and the registry
/// file now stands, and which road a caller took is decided
/// by the timing of the race alone.
fn already_initialised_error(stack: &Path) -> Error {
    Error::plain(format!(
        "stack at {} is already initialised",
        stack.display()
    ))
}

/// The refusal of an init whose stack could not be brought
/// into being, in the one wording every seat of the init
/// family returns it in. The directory creation answers it
/// and the lock claim open failure answers it, each carrying
/// its io error text, and the failure report rewords every
/// io failure of the attempt into it carrying the attempt
/// detail, so the creation failure speaks in one voice
/// whichever step failed.
fn stack_create_error(stack: &Path, detail: &str) -> Error {
    Error::plain(format!(
        "the stack at {} cannot be created, {detail}",
        stack.display()
    ))
}

fn init_stack_with_options_and_git(
    stack: &Path,
    port_start: i128,
    range_size: i128,
    range_count: i128,
    options: &InitOptions,
    git: &dyn GitRunner,
) -> Result<Pool> {
    let stack = resolve_path(stack);
    if stack.join(REGISTRY_NAME).is_file() {
        return Err(already_initialised_error(&stack));
    }
    for (value, label) in [
        (port_start, "port start"),
        (range_size, "range size"),
        (range_count, "range count"),
    ] {
        if value <= 0 {
            return Err(Error::plain(format!(
                "the {label} must be a positive integer"
            )));
        }
    }
    match pool_end_wide(port_start, range_size, range_count) {
        Some(end) if end <= 65535 => {}
        _ => return Err(Error::plain("the port pool reaches past port 65535")),
    }
    if let Some(branch) = &options.branch {
        validate_base_branch(branch)?;
    }
    let env_template = match &options.env_template {
        Some(tpl_path) => Some(load_env_template_file(tpl_path)?),
        None => None,
    };
    let (source_plan, planned_seeds) = match &options.from_repo {
        Some(from_path) => {
            let plan = inspect_source_repo(from_path, options.branch.as_deref(), git)?;
            let seeds = inspect_worktreeinclude(&plan.0)?;
            (Some(plan), seeds)
        }
        None => (None, Vec::new()),
    };
    // Every pool number is positive and the pool ends at or before
    // port 65535, so each number fits the recorded width exactly.
    let pool = Pool {
        start: port_start as i64,
        range_size: range_size as i64,
        range_count: range_count as i64,
    };
    let repo = stack.join(REPO_NAME);
    let worktrees = stack.join(WORKTREES_NAME);
    let seed_dir = stack.join(SEED_DIR_NAME);
    let lock_path = stack.join(LOCK_NAME);
    let registry = stack.join(REGISTRY_NAME);
    let config_path = stack.join(CONFIG_NAME);
    let watched: Vec<PathBuf> = vec![
        registry,
        config_path.clone(),
        lock_path.clone(),
        repo.clone(),
        worktrees.clone(),
        stack.clone(),
    ];
    let preexisting: Vec<bool> = watched
        .iter()
        .map(|path| path.exists() || path.symlink_metadata().is_ok())
        .collect();
    // Claim the stack before the attempt creates anything in
    // it. The claim is the lock file itself, created with
    // create_new, so exactly one of two racing inits holds it
    // and the other refuses here, before it has created
    // anything a rollback of its own could remove, let alone
    // the winner's stack. A finished stack carries the lock
    // file already, so a won claim leaves no marker behind,
    // and a failed attempt removes the claim with the rest of
    // what it created, because the snapshot above predates the
    // claim and names the lock path among the created.
    let stack_preexisting = preexisting[5];
    fs::create_dir_all(&stack).map_err(|exc| stack_create_error(&stack, &exc.to_string()))?;
    match fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&lock_path)
    {
        Ok(_) => {}
        Err(exc) if exc.kind() == io::ErrorKind::AlreadyExists => {
            if stack.join(REGISTRY_NAME).is_file() {
                return Err(already_initialised_error(&stack));
            }
            return Err(Error::plain(format!(
                "init of the stack at {} refuses because another init of the \
                 same stack is in progress, so nothing was changed",
                stack.display()
            )));
        }
        Err(exc) => {
            if !stack_preexisting {
                let _ = fs::remove_dir(&stack);
            }
            return Err(stack_create_error(&stack, &exc.to_string()));
        }
    }
    // The shape refusals stand behind the claim, so a racing
    // init meets the claim first and refuses there, and only an
    // init holding the claim reaches these checks. A refusal
    // here drops the claim again before it returns, and the
    // root with it where this call created it, so the refusal's
    // word that nothing was changed stays literal.
    let drop_claim = || {
        let _ = fs::remove_file(&lock_path);
        if !stack_preexisting {
            let _ = fs::remove_dir(&stack);
        }
    };
    if config_path.exists() || config_path.symlink_metadata().is_ok() {
        drop_claim();
        return Err(Error::plain(format!(
            "init refuses the stack at {} because {} already exists, \
             so nothing was changed",
            stack.display(),
            config_path.display()
        )));
    }
    if !planned_seeds.is_empty() && (seed_dir.exists() || seed_dir.symlink_metadata().is_ok()) {
        drop_claim();
        return Err(Error::plain(format!(
            "init refuses the stack at {} because {} already exists, \
             so nothing was changed",
            stack.display(),
            seed_dir.display()
        )));
    }
    if repo.exists() || repo.symlink_metadata().is_ok() {
        drop_claim();
        return Err(Error::plain(format!(
            "init refuses the stack at {} because {} already exists, \
             and the stack root must not already hold a repo path \
             that init did not create, so nothing was changed",
            stack.display(),
            repo.display()
        )));
    }
    if (worktrees.exists() || worktrees.symlink_metadata().is_ok()) && !worktrees.is_dir() {
        drop_claim();
        return Err(Error::plain(format!(
            "init refuses the stack at {} because {} already exists \
             and is not a directory, so nothing was changed",
            stack.display(),
            worktrees.display()
        )));
    }
    let mut created_seed_dir = false;
    let attempt = (|| -> Result<Pool> {
        fs::create_dir_all(&worktrees).map_err(|exc| Error::Io(exc.to_string()))?;
        if let Some((canonical_src, base_branch, source_str, branch_origin)) = source_plan {
            use std::os::unix::ffi::OsStringExt;
            let tmp_hooks = stack.join(format!(".tmp-init-hooks-{}", random_suffix()));
            fs::create_dir(&tmp_hooks).map_err(|exc| Error::Io(exc.to_string()))?;
            let clone_and_detach = (|| -> Result<()> {
                let mut hooks_cfg = b"core.hooksPath=".to_vec();
                hooks_cfg.extend_from_slice(tmp_hooks.as_os_str().as_bytes());
                let hooks_cfg_os = std::ffi::OsString::from_vec(hooks_cfg);
                let mut template_arg = b"--template=".to_vec();
                template_arg.extend_from_slice(tmp_hooks.as_os_str().as_bytes());
                let template_arg_os = std::ffi::OsString::from_vec(template_arg);
                git_checked(
                    git,
                    &stack,
                    &[
                        OsStr::new("-c"),
                        OsStr::new("protocol.file.allow=always"),
                        OsStr::new("-c"),
                        OsStr::new("protocol.allow=never"),
                        OsStr::new("-c"),
                        hooks_cfg_os.as_os_str(),
                        OsStr::new("clone"),
                        OsStr::new("--no-hardlinks"),
                        OsStr::new("--no-checkout"),
                        template_arg_os.as_os_str(),
                        canonical_src.as_os_str(),
                        repo.as_os_str(),
                    ],
                )?;
                match branch_origin {
                    SourceBranchOrigin::RemoteOrigin => {
                        git_checked(
                            git,
                            &repo,
                            &[
                                OsStr::new("-c"),
                                OsStr::new("protocol.file.allow=always"),
                                OsStr::new("-c"),
                                OsStr::new("protocol.allow=never"),
                                OsStr::new("-c"),
                                hooks_cfg_os.as_os_str(),
                                OsStr::new("fetch"),
                                OsStr::new("-q"),
                                OsStr::new("--no-tags"),
                                canonical_src.as_os_str(),
                                OsStr::new(&format!(
                                    "+refs/remotes/origin/{base_branch}:refs/heads/{base_branch}"
                                )),
                            ],
                        )?;
                    }
                    SourceBranchOrigin::LocalHead => {
                        let local_base = git_result(
                            git,
                            &repo,
                            &[
                                "show-ref",
                                "--verify",
                                "--quiet",
                                &format!("refs/heads/{base_branch}"),
                            ],
                        )?;
                        if local_base.code != 0 {
                            git_checked(
                                git,
                                &repo,
                                &[
                                    OsStr::new("-c"),
                                    hooks_cfg_os.as_os_str(),
                                    OsStr::new("branch"),
                                    OsStr::new("--"),
                                    OsStr::new(&base_branch),
                                    OsStr::new(&format!("refs/remotes/origin/{base_branch}")),
                                ],
                            )?;
                        }
                    }
                }
                let filter_out = git_result(
                    git,
                    &repo,
                    &[
                        "config",
                        "--name-only",
                        "--get-regexp",
                        r"^filter\..*\.(smudge|process|required)$",
                    ],
                )?;
                if filter_out.code < 0 {
                    return Err(Error::plain(format!(
                        "git config --name-only --get-regexp ended without an exit code, {}",
                        git_detail(&filter_out)
                    )));
                }
                if filter_out.code != 0
                    && !(filter_out.code == 1 && filter_out.stdout.trim().is_empty())
                {
                    return Err(Error::plain(format!(
                        "git config --name-only --get-regexp failed with exit {}, {}",
                        filter_out.code,
                        git_detail(&filter_out)
                    )));
                }
                if filter_out.code == 0 {
                    let mut filter_names = BTreeSet::new();
                    for raw_line in filter_out.stdout.lines() {
                        let key = raw_line.trim_end_matches(&['\r', '\n'][..]);
                        let Some(after_prefix) = key.strip_prefix("filter.") else {
                            continue;
                        };
                        for suffix in [".smudge", ".process", ".required"] {
                            if let Some(name) = after_prefix.strip_suffix(suffix) {
                                if !name.is_empty() {
                                    filter_names.insert(name.to_string());
                                }
                            }
                        }
                    }
                    for name in filter_names {
                        git_checked(
                            git,
                            &repo,
                            &["config", &format!("filter.{name}.smudge"), ""],
                        )?;
                        git_checked(
                            git,
                            &repo,
                            &["config", &format!("filter.{name}.process"), ""],
                        )?;
                        git_checked(
                            git,
                            &repo,
                            &["config", &format!("filter.{name}.required"), "false"],
                        )?;
                    }
                }
                git_checked(
                    git,
                    &repo,
                    &[
                        OsStr::new("-c"),
                        hooks_cfg_os.as_os_str(),
                        OsStr::new("checkout"),
                        OsStr::new("-q"),
                        OsStr::new("--detach"),
                        OsStr::new(&format!("refs/heads/{base_branch}")),
                    ],
                )?;
                Ok(())
            })();
            let _ = fs::remove_dir_all(&tmp_hooks);
            clone_and_detach?;
            let empty_hooks = repo.join(EMPTY_HOOKS_NAME);
            if empty_hooks.exists() || empty_hooks.symlink_metadata().is_ok() {
                return Err(Error::plain(format!(
                    "source repository tracks reserved path {}, which switchyard reserves for hook isolation",
                    EMPTY_HOOKS_NAME
                )));
            }
            fs::create_dir(&empty_hooks).map_err(|exc| Error::Io(exc.to_string()))?;
            let canonical_hooks =
                fs::canonicalize(&empty_hooks).map_err(|exc| Error::Io(exc.to_string()))?;
            git_checked(
                git,
                &repo,
                &[
                    OsStr::new("config"),
                    OsStr::new("core.hooksPath"),
                    canonical_hooks.as_os_str(),
                ],
            )?;
            if git_result(git, &repo, &["remote", "get-url", "origin"])?.code == 0 {
                git_checked(git, &repo, &["remote", "remove", "origin"])?;
            }
            let all_refs = git_checked(
                git,
                &repo,
                &[
                    "for-each-ref",
                    "--format=%(refname)",
                    "refs/remotes/",
                    "refs/heads/",
                ],
            )?;
            for refname in all_refs
                .lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
            {
                let should_delete = refname.starts_with("refs/remotes/")
                    || refname
                        .strip_prefix("refs/heads/")
                        .is_some_and(is_switchyard_branch_name);
                if should_delete {
                    git_checked(git, &repo, &["update-ref", "-d", refname])?;
                }
            }
            if !planned_seeds.is_empty() {
                created_seed_dir = true;
            }
            let seed_files = populate_seed_dir(&stack, &planned_seeds)?;
            verify_base_branch_seed_casing(git, &repo, &base_branch, &planned_seeds)?;
            save_config(
                &stack,
                &StackConfig {
                    version: CONFIG_VERSION,
                    base_branch,
                    source_repo: Some(source_str),
                    probe_ports: options.probe_ports,
                    env_template,
                    seed_files,
                },
            )?;
        } else if let Some(base_branch) = &options.branch {
            fs::create_dir_all(&repo).map_err(|exc| Error::Io(exc.to_string()))?;
            git_checked(
                git,
                &stack,
                &[
                    OsStr::new("init"),
                    OsStr::new("-q"),
                    OsStr::new("-b"),
                    OsStr::new(base_branch),
                    repo.as_os_str(),
                ],
            )?;
            git_checked(
                git,
                &repo,
                &["config", "user.email", "switchyard@example.invalid"],
            )?;
            git_checked(git, &repo, &["config", "user.name", "switchyard"])?;
            fs::write(
                repo.join("README.md"),
                "Synthetic stack repository created by switchyard init.\n",
            )
            .map_err(|exc| Error::Io(exc.to_string()))?;
            git_checked(git, &repo, &["add", "README.md"])?;
            git_checked(
                git,
                &repo,
                &["commit", "-q", "-m", "Initialise the stack repository"],
            )?;
            git_checked(
                git,
                &repo,
                &[
                    "checkout",
                    "-q",
                    "--detach",
                    &format!("refs/heads/{base_branch}"),
                ],
            )?;
            save_config(
                &stack,
                &StackConfig {
                    version: CONFIG_VERSION,
                    base_branch: base_branch.clone(),
                    source_repo: None,
                    probe_ports: options.probe_ports,
                    env_template,
                    seed_files: Vec::new(),
                },
            )?;
        } else {
            fs::create_dir_all(&repo).map_err(|exc| Error::Io(exc.to_string()))?;
            git_checked(
                git,
                &stack,
                &[
                    OsStr::new("init"),
                    OsStr::new("-q"),
                    OsStr::new("-b"),
                    OsStr::new("main"),
                    repo.as_os_str(),
                ],
            )?;
            git_checked(
                git,
                &repo,
                &["config", "user.email", "switchyard@example.invalid"],
            )?;
            git_checked(git, &repo, &["config", "user.name", "switchyard"])?;
            fs::write(
                repo.join("README.md"),
                "Synthetic stack repository created by switchyard init.\n",
            )
            .map_err(|exc| Error::Io(exc.to_string()))?;
            git_checked(git, &repo, &["add", "README.md"])?;
            git_checked(
                git,
                &repo,
                &["commit", "-q", "-m", "Initialise the stack repository"],
            )?;
            if options.probe_ports || env_template.is_some() {
                save_config(
                    &stack,
                    &StackConfig {
                        version: CONFIG_VERSION,
                        base_branch: DEFAULT_BASE_BRANCH.to_string(),
                        source_repo: None,
                        probe_ports: options.probe_ports,
                        env_template,
                        seed_files: Vec::new(),
                    },
                )?;
            }
        }
        fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)
            .map_err(|exc| Error::Io(exc.to_string()))?;
        let data = Registry {
            version: REGISTRY_VERSION,
            port_pool: pool,
            claims: BTreeMap::new(),
            waits: Vec::new(),
            wait_claim_ttls: BTreeMap::new(),
        };
        save_registry(&stack, &data)?;
        Ok(pool)
    })();
    match attempt {
        Ok(pool) => Ok(pool),
        Err(exc) => {
            let mut created: Vec<PathBuf> = watched
                .iter()
                .zip(preexisting.iter())
                .filter(|(_, already)| !**already)
                .map(|(path, _)| path.clone())
                .collect();
            if created_seed_dir {
                created.insert(0, seed_dir);
            }
            let problems = remove_created(&created);
            if !problems.is_empty() {
                return Err(Error::plain(format!(
                    "init of the stack at {} failed, {}, and the partial stack \
                     could not be fully removed, {}",
                    stack.display(),
                    exc.message(),
                    problems.join(", ")
                )));
            }
            match exc {
                Error::Io(detail) => Err(stack_create_error(&stack, &detail)),
                other => Err(other),
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SpanShortage {
    Pool,
    HostPortsBusy,
}

fn taken_slots(data: &Registry) -> BTreeSet<i64> {
    let pool = &data.port_pool;
    let mut taken = BTreeSet::new();
    for record in data.claims.values() {
        let first = (record.port_start - pool.start) / pool.range_size;
        let last = (record.port_end - pool.start) / pool.range_size;
        for index in first..=last {
            taken.insert(index);
        }
    }
    taken
}

fn slot_ports_free(pool: &Pool, slot: i64, prober: &dyn PortProber) -> bool {
    let start = pool.start + slot * pool.range_size;
    let end = start + pool.range_size - 1;
    for port in start..=end {
        let Ok(port_u16) = u16::try_from(port) else {
            return false;
        };
        if !prober.is_port_free(port_u16) {
            return false;
        }
    }
    true
}

/// The first run of consecutive free ranges of the given length,
/// as its first port and its last port. A draw is made whole or
/// not at all, so a pool where single ranges stand free but no run
/// of the needed length stands free furnishes nothing here.
fn free_run(data: &Registry, ranges: i64) -> Option<(i64, i64)> {
    let pool = &data.port_pool;
    if ranges < 1 || ranges > pool.range_count {
        return None;
    }
    let taken = taken_slots(data);
    let mut run: i64 = 0;
    for index in 0..pool.range_count {
        if taken.contains(&index) {
            run = 0;
        } else {
            run += 1;
            if run == ranges {
                let start = pool.start + (index - ranges + 1) * pool.range_size;
                let end = start + ranges * pool.range_size - 1;
                return Some((start, end));
            }
        }
    }
    None
}

fn select_span(
    data: &Registry,
    ranges: i64,
    probe_ports: bool,
    prober: &dyn PortProber,
) -> std::result::Result<(i64, i64), SpanShortage> {
    let Some(first_unprobed) = free_run(data, ranges) else {
        return Err(SpanShortage::Pool);
    };
    if !probe_ports {
        return Ok(first_unprobed);
    }
    let pool = &data.port_pool;
    let taken = taken_slots(data);
    let mut run: i64 = 0;
    let mut index: i64 = 0;
    while index < pool.range_count {
        let needed = ranges - run;
        if index + needed > pool.range_count {
            break;
        }
        if let Some(blocked_offset) = (0..needed).find(|off| taken.contains(&(index + off))) {
            run = 0;
            index += blocked_offset + 1;
            continue;
        }
        if !slot_ports_free(pool, index, prober) {
            run = 0;
            index += 1;
            continue;
        }
        run += 1;
        if run == ranges {
            let start = pool.start + (index - ranges + 1) * pool.range_size;
            let end = start + ranges * pool.range_size - 1;
            return Ok((start, end));
        }
        index += 1;
    }
    Err(SpanShortage::HostPortsBusy)
}

/// The lengths of the free runs standing in the pool, in pool
/// order, as the count of ranges each maximal run of untenanted
/// ranges holds. The scoring vignette of obligation SY-20 states
/// these lengths and nothing else about the pool's shape.
fn free_runs(data: &Registry) -> Vec<i64> {
    let pool = &data.port_pool;
    let taken = taken_slots(data);
    let mut runs: Vec<i64> = Vec::new();
    let mut current: i64 = 0;
    for index in 0..pool.range_count {
        if taken.contains(&index) {
            if current > 0 {
                runs.push(current);
                current = 0;
            }
        } else {
            current += 1;
        }
    }
    if current > 0 {
        runs.push(current);
    }
    runs
}

fn expand_env_template_bytes(
    key: &str,
    template: &str,
    record: &Record,
    abs_worktree_bytes: &[u8],
) -> Result<Vec<u8>> {
    let port_count = (record.port_end - record.port_start + 1) as usize;
    let mut out = Vec::with_capacity(template.len() + 32);
    let mut rest = template;
    while let Some(open) = rest.find("{{") {
        out.extend_from_slice(&rest.as_bytes()[..open]);
        let after_open = &rest[open + 2..];
        let Some(close) = after_open.find("}}") else {
            return Err(Error::plain(format!(
                "env template key {key} contains unclosed '{{' placeholder"
            )));
        };
        let placeholder = &after_open[..close];
        match placeholder {
            "agent" => out.extend_from_slice(record.agent.as_bytes()),
            "branch" => out.extend_from_slice(record.branch.as_bytes()),
            "worktree" => out.extend_from_slice(record.worktree.as_bytes()),
            "worktree_abs" => out.extend_from_slice(abs_worktree_bytes),
            "database" => out.extend_from_slice(record.database.as_bytes()),
            "port_start" => out.extend_from_slice(record.port_start.to_string().as_bytes()),
            "port_end" => out.extend_from_slice(record.port_end.to_string().as_bytes()),
            "port_count" => out.extend_from_slice(port_count.to_string().as_bytes()),
            other => {
                if let Some(idx) = parse_env_port_placeholder_index(other) {
                    if idx >= port_count {
                        let noun = if port_count == 1 { "port" } else { "ports" };
                        return Err(Error::plain(format!(
                            "env template key {key} references {{{{port_{idx}}}}}, which exceeds the claimed span of {port_count} {noun}"
                        )));
                    }
                    let port_val = record.port_start + idx as i64;
                    out.extend_from_slice(port_val.to_string().as_bytes());
                    rest = &after_open[close + 2..];
                    continue;
                }
                return Err(Error::plain(format!(
                    "env template key {key} contains unknown placeholder '{{{{{other}}}}}'"
                )));
            }
        }
        rest = &after_open[close + 2..];
    }
    out.extend_from_slice(rest.as_bytes());
    if out.iter().any(|&b| b == b'\n' || b == b'\r' || b == 0) {
        return Err(Error::plain(format!(
            "env template key {key} expanded to forbidden newline or control bytes"
        )));
    }
    Ok(out)
}

fn push_env_kv(buf: &mut Vec<u8>, key: &str, value: &[u8]) {
    buf.extend_from_slice(key.as_bytes());
    buf.push(b'=');
    buf.extend_from_slice(value);
    buf.push(b'\n');
}

fn env_bytes(
    record: &Record,
    abs_worktree_bytes: &[u8],
    env_template: Option<&[EnvTemplateEntry]>,
) -> Result<Vec<u8>> {
    let port_count = (record.port_end - record.port_start + 1) as usize;
    let mut port_override: Option<Vec<u8>> = None;
    let mut db_url_override: Option<Vec<u8>> = None;
    let mut sqlite_override: Option<Vec<u8>> = None;
    let mut custom_lines: Vec<(String, Vec<u8>)> = Vec::new();

    if let Some(entries) = env_template {
        for entry in entries {
            let expanded =
                expand_env_template_bytes(&entry.key, &entry.template, record, abs_worktree_bytes)?;
            match entry.key.as_str() {
                "PORT" => port_override = Some(expanded),
                "DATABASE_URL" => db_url_override = Some(expanded),
                "SQLITE_PATH" => sqlite_override = Some(expanded),
                _ => custom_lines.push((entry.key.clone(), expanded)),
            }
        }
    }

    let mut buf = Vec::with_capacity(512);
    buf.extend_from_slice(b"# Written by switchyard. This file dies with the worktree.\n");
    push_env_kv(&mut buf, "SWITCHYARD_AGENT", record.agent.as_bytes());
    push_env_kv(&mut buf, "SWITCHYARD_BRANCH", record.branch.as_bytes());
    push_env_kv(&mut buf, "SWITCHYARD_WORKTREE", record.worktree.as_bytes());
    push_env_kv(
        &mut buf,
        "SWITCHYARD_PORT_START",
        record.port_start.to_string().as_bytes(),
    );
    push_env_kv(
        &mut buf,
        "SWITCHYARD_PORT_END",
        record.port_end.to_string().as_bytes(),
    );
    match port_override {
        Some(val) => push_env_kv(&mut buf, "PORT", &val),
        None => push_env_kv(&mut buf, "PORT", record.port_start.to_string().as_bytes()),
    }
    push_env_kv(&mut buf, "SWITCHYARD_DATABASE", record.database.as_bytes());
    match db_url_override {
        Some(val) => push_env_kv(&mut buf, "DATABASE_URL", &val),
        None => {
            let default_db_url = format!(
                "postgres://127.0.0.1:{}/{}",
                record.port_start, record.database
            );
            push_env_kv(&mut buf, "DATABASE_URL", default_db_url.as_bytes());
        }
    }
    push_env_kv(&mut buf, "SWITCHYARD_WORKTREE_ABS", abs_worktree_bytes);
    push_env_kv(
        &mut buf,
        "SWITCHYARD_PORT_COUNT",
        port_count.to_string().as_bytes(),
    );
    let indexed_cap = port_count.min(ENV_PORT_VAR_CAP);
    for offset in 0..indexed_cap {
        let key = format!("SWITCHYARD_PORT_{offset}");
        let port = record.port_start + offset as i64;
        push_env_kv(&mut buf, &key, port.to_string().as_bytes());
    }
    match sqlite_override {
        Some(val) => push_env_kv(&mut buf, "SQLITE_PATH", &val),
        None => {
            let mut default_sqlite = Vec::with_capacity(abs_worktree_bytes.len() + 16);
            default_sqlite.extend_from_slice(abs_worktree_bytes);
            default_sqlite.extend_from_slice(b"/.switchyard.db");
            push_env_kv(&mut buf, "SQLITE_PATH", &default_sqlite);
        }
    }
    for (key, val) in custom_lines {
        push_env_kv(&mut buf, &key, &val);
    }
    Ok(buf)
}

fn publish_atomic_sibling_file(
    parent: &Path,
    dest: &Path,
    tmp_prefix: &str,
    mode: u32,
    bytes: &[u8],
    label: &str,
) -> Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let fail = |exc: io::Error| {
        Error::plain(format!(
            "{label} at {} cannot be written, {exc}",
            dest.display()
        ))
    };
    let mut attempt = 0;
    let (tmp, mut file) = loop {
        attempt += 1;
        let candidate = parent.join(format!("{tmp_prefix}{}", random_suffix()));
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode)
            .open(&candidate)
        {
            Ok(file) => break (candidate, file),
            Err(exc) if exc.kind() == io::ErrorKind::AlreadyExists && attempt < 8 => continue,
            Err(exc) => return Err(fail(exc)),
        }
    };
    let staged = (|| -> io::Result<()> {
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp, dest)
    })();
    if let Err(exc) = staged {
        let _ = fs::remove_file(&tmp);
        return Err(fail(exc));
    }
    Ok(())
}

fn write_env_file(
    stack: &Path,
    env_rel: &str,
    record: &Record,
    env_template: Option<&[EnvTemplateEntry]>,
) -> Result<()> {
    let path = stack.join(env_rel);
    if let Ok(meta) = path.symlink_metadata() {
        if !meta.file_type().is_file() {
            return Err(Error::plain(format!(
                "the env file at {} cannot be written because a non-regular entry already stands there",
                path.display()
            )));
        }
    }
    let Some(parent) = path.parent() else {
        return Err(Error::plain(format!(
            "the env file at {} has no parent directory",
            path.display()
        )));
    };
    let abs_worktree = resolve_path(&stack.join(&record.worktree));
    let abs_worktree_bytes = abs_worktree.as_os_str().as_bytes();
    if abs_worktree_bytes
        .iter()
        .any(|&b| b == b'\n' || b == b'\r' || b == 0)
    {
        return Err(Error::plain(format!(
            "the env file at {} cannot be written because the worktree path contains a newline or control byte",
            path.display()
        )));
    }
    let rendered = env_bytes(record, abs_worktree_bytes, env_template)?;
    publish_atomic_sibling_file(parent, &path, ".tmp-env-", 0o600, &rendered, "the env file")
}

fn write_seed_files(stack: &Path, worktree: &Path, seed_files: &[SeedFile]) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    if seed_files.is_empty() {
        return Ok(());
    }
    let seed_root = stack.join(SEED_DIR_NAME);
    let root_meta = seed_root.symlink_metadata().map_err(|exc| {
        Error::plain(format!(
            "seed directory at {} cannot be read, {exc}",
            seed_root.display()
        ))
    })?;
    if root_meta.file_type().is_symlink() || !root_meta.file_type().is_dir() {
        return Err(Error::plain(format!(
            "seed directory at {} is not a real directory",
            seed_root.display()
        )));
    }
    let wt_meta = worktree.symlink_metadata().map_err(|exc| {
        Error::plain(format!(
            "worktree directory at {} cannot be inspected, {exc}",
            worktree.display()
        ))
    })?;
    if wt_meta.file_type().is_symlink() || !wt_meta.file_type().is_dir() {
        return Err(Error::plain(format!(
            "worktree directory at {} is not a real directory",
            worktree.display()
        )));
    }

    let mut exact_case_cache: BTreeMap<PathBuf, BTreeSet<std::ffi::OsString>> = BTreeMap::new();
    for seed in seed_files {
        let label = format!("seed file {}", py_repr(&seed.path));
        let src_cursor = verify_symlink_free_seed_source(
            &seed_root,
            &seed.path,
            &label,
            Some(&mut exact_case_cache),
        )?;
        let (bytes, src_meta) =
            read_bounded_regular_file(&src_cursor, SEED_FILE_MAX_BYTES, &label)?;
        let actual_sha = sha256_hex(&bytes);
        if actual_sha != seed.sha256 {
            return Err(Error::plain(format!(
                "seed file {} at {} fails SHA-256 verification",
                py_repr(&seed.path),
                src_cursor.display()
            )));
        }
        let executable = (src_meta.permissions().mode() & 0o100) != 0;

        let parts: Vec<&str> = seed.path.split('/').collect();
        let mut dst_dir = worktree.to_path_buf();
        for parent in &parts[..parts.len() - 1] {
            dst_dir.push(parent);
            match dst_dir.symlink_metadata() {
                Ok(meta) => {
                    if meta.file_type().is_symlink() {
                        return Err(Error::plain(format!(
                            "seed file {} cannot be written because parent {} in worktree is a symlink",
                            py_repr(&seed.path),
                            dst_dir.display()
                        )));
                    }
                    if !meta.file_type().is_dir() {
                        return Err(Error::plain(format!(
                            "seed file {} cannot be written because parent {} in worktree is not a directory",
                            py_repr(&seed.path),
                            dst_dir.display()
                        )));
                    }
                }
                Err(exc) if exc.kind() == io::ErrorKind::NotFound => {
                    fs::create_dir(&dst_dir).map_err(|e| {
                        Error::plain(format!(
                            "seed file {} parent directory {} cannot be created, {e}",
                            py_repr(&seed.path),
                            dst_dir.display()
                        ))
                    })?;
                }
                Err(exc) => {
                    return Err(Error::plain(format!(
                        "seed file {} parent directory {} cannot be inspected, {exc}",
                        py_repr(&seed.path),
                        dst_dir.display()
                    )));
                }
            }
        }

        let dest = dst_dir.join(parts[parts.len() - 1]);
        match dest.symlink_metadata() {
            Ok(meta) if meta.file_type().is_symlink() || !meta.file_type().is_file() => {
                return Err(Error::plain(format!(
                    "seed file {} cannot be written because a non-regular entry already stands at {}",
                    py_repr(&seed.path),
                    dest.display()
                )));
            }
            Ok(_) => {}
            Err(exc) if exc.kind() == io::ErrorKind::NotFound => {}
            Err(exc) => {
                return Err(Error::plain(format!(
                    "seed file {} destination {} cannot be inspected, {exc}",
                    py_repr(&seed.path),
                    dest.display()
                )));
            }
        }

        let mode = if executable { 0o700 } else { 0o600 };
        publish_atomic_sibling_file(&dst_dir, &dest, ".tmp-seed-", mode, &bytes, &label)?;
    }
    Ok(())
}

fn require_committed_head(git: &dyn GitRunner, repo: &Path) -> Result<()> {
    let result = git_result(git, repo, &["rev-parse", "--verify", "--quiet", "HEAD"])?;
    if result.code == 0 {
        return Ok(());
    }
    let detail = git_detail(&result);
    if result.code > 0 && detail.is_empty() {
        return Err(Error::plain(format!(
            "the stack repository at {} has no commits yet, \
             so no claim can branch from it",
            repo.display()
        )));
    }
    Err(Error::plain(format!(
        "the stack repository at {} has a head that could not be read, {}",
        repo.display(),
        detail
    )))
}

/// Best effort removal of whatever a failed claim created.
///
/// The branch is deleted whether or not the worktree add reported
/// success, because git creates the branch inside the add command
/// itself, so a failed add can still leave a branch behind that
/// would block every later claim for the agent. It is deleted only
/// when this claim attempt created it. A branch that already stood
/// in the repository before the attempt is not the claim's to
/// remove, and it is left standing with whatever commits it
/// carries. The worktree is removed only when it carries the .git
/// file of a real worktree, so a directory that was already in the
/// way is left untouched. Returns a list of problem descriptions,
/// empty when everything was removed or never existed.
pub fn rollback_claim(
    git: &dyn GitRunner,
    repo: &Path,
    worktree: &Path,
    branch: &str,
    branch_preexisted: bool,
) -> Vec<String> {
    let mut problems = Vec::new();
    if worktree.join(".git").exists() {
        match git_result(
            git,
            repo,
            &[
                OsStr::new("worktree"),
                OsStr::new("remove"),
                OsStr::new("--force"),
                worktree.as_os_str(),
            ],
        ) {
            Ok(result) if result.code == 0 => {}
            Ok(result) => problems.push(format!(
                "the worktree at {} could not be removed, {}",
                worktree.display(),
                git_detail(&result)
            )),
            Err(exc) => problems.push(format!(
                "the worktree at {} could not be removed, {}",
                worktree.display(),
                exc.message()
            )),
        }
    }
    if !branch_preexisted {
        match git_result(git, repo, &["branch", "--list", branch]) {
            Ok(listed) if listed.code == 0 && !listed.stdout.trim().is_empty() => {
                match git_result(git, repo, &["branch", "-D", branch]) {
                    Ok(result) if result.code == 0 => {}
                    Ok(result) => problems.push(format!(
                        "the branch {branch} could not be deleted, {}",
                        git_detail(&result)
                    )),
                    Err(exc) => problems.push(format!(
                        "the branch {branch} could not be deleted, {}",
                        exc.message()
                    )),
                }
            }
            Ok(listed) if listed.code == 0 => {}
            Ok(listed) => problems.push(format!(
                "the branch {branch} could not be checked, {}",
                git_detail(&listed)
            )),
            Err(exc) => problems.push(format!(
                "the branch {branch} could not be checked, {}",
                exc.message()
            )),
        }
    }
    problems
}

/// Allocate a worktree, a branch, a port range, a database, an env
/// file.
///
/// The whole check and set runs under the stack lock, and the
/// registry is loaded only after the lock is held, so a racing
/// process can never act on a stale read.
pub fn claim(stack: &Path, agent: &str) -> Result<Record> {
    claim_with(stack, agent, &ProcessGit, &save_registry)
}

/// Allocate a plain claim with per-call options such as
/// `--probe-ports`, under obligation SY-30.
pub fn claim_with_options(stack: &Path, agent: &str, options: ClaimOptions) -> Result<Record> {
    claim_with_prober(stack, agent, options, &LoopbackProber)
}

/// Allocate a plain claim with per-call `probe_ports` and lease
/// `ttl` options, returning any `SY-25` furnishing failures from a
/// lazy expired-claim sweep alongside the allocated `Record`.
pub fn claim_with_call_options(
    stack: &Path,
    agent: &str,
    options: ClaimCallOptions,
) -> Result<(Record, Vec<FurnishingFailure>)> {
    claim_with_call_full(
        stack,
        agent,
        options,
        &ProcessGit,
        &LoopbackProber,
        &save_registry,
    )
}

/// Allocate a plain claim with an explicit `PortProber` seam, under
/// obligation SY-30.
pub fn claim_with_prober(
    stack: &Path,
    agent: &str,
    options: ClaimOptions,
    prober: &dyn PortProber,
) -> Result<Record> {
    claim_with_full(stack, agent, options, &ProcessGit, prober, &save_registry)
}

/// Refuse a claim lease duration outside `1..=MAX_TTL_SECONDS`,
/// under obligation SY-32.
pub fn validate_required_ttl(ttl: i64) -> Result<()> {
    if !(1..=MAX_TTL_SECONDS).contains(&ttl) {
        return Err(Error::plain(format!(
            "a claim lease ttl must be between 1 and {MAX_TTL_SECONDS} seconds, not {ttl}"
        )));
    }
    Ok(())
}

/// Refuse an optional claim lease duration outside
/// `1..=MAX_TTL_SECONDS`, under obligation SY-32.
pub fn validate_ttl(ttl: Option<i64>) -> Result<()> {
    if let Some(seconds) = ttl {
        validate_required_ttl(seconds)?;
    }
    Ok(())
}

/// Refuse a blocking poll interval outside `MIN_POLL_MS..=MAX_POLL_MS`,
/// under obligation SY-33.
pub fn validate_poll_ms(poll_ms: u64) -> Result<()> {
    if !(MIN_POLL_MS..=MAX_POLL_MS).contains(&poll_ms) {
        return Err(Error::plain(format!(
            "poll_ms must be between {MIN_POLL_MS} and {MAX_POLL_MS} milliseconds, not {poll_ms}"
        )));
    }
    Ok(())
}

/// Format one `FurnishingFailure` in the canonical `SY-25` wording
/// shared by CLI error notes, `release --json`, and Python
/// `release_with_report`.
pub fn format_furnishing_failure(failure: &FurnishingFailure) -> String {
    format!(
        "the wait of agent {} was skipped, furnishing it failed, {}",
        failure.agent, failure.message
    )
}

/// The opening every claim shape shares once the stack stands
/// resolved and the agent name checked, in the landed order. The
/// lock is taken, the registry loaded under it, and the stack
/// repository verified. The standing claim check stands apart
/// because the third phase of a routed claim records that refusal
/// before it returns it, where the other shapes return it bare.
fn claim_prologue(
    stack: &Path,
    git: &dyn GitRunner,
) -> Result<(Locked, Registry, Option<StackConfig>)> {
    let lock = locked(stack)?;
    let data = load_registry(stack)?;
    let config = load_config(stack)?;
    verify_own_repo(git, stack)?;
    Ok((lock, data, config))
}

/// The refusal of a claim whose agent already holds a claim in
/// the stack, in the one wording every claim shape returns it in.
fn standing_claim_error(agent: &str) -> Error {
    Error::plain(format!("agent {agent} already holds a claim in this stack"))
}

/// The standing position check of obligation SY-19, where an
/// agent holding a claim or a wait refuses as duplicate under
/// the one refusal and the one wording. Every claim shape takes
/// this check, because an agent standing in both the claims and
/// the waits of one document is a shape the reader refuses as
/// corrupt, and no claim shape may publish it.
fn refuse_standing_position(data: &Registry, agent: &str) -> Result<()> {
    if data.claims.contains_key(agent) || data.waits.iter().any(|wait| wait.agent == agent) {
        return Err(standing_claim_error(agent));
    }
    Ok(())
}

/// Refuse a wait bound that is not a positive number of seconds,
/// before anything is read or recorded, in every waiting entry
/// point, under obligation SY-17.
fn validate_wait_bound(wait_for: Option<i64>) -> Result<()> {
    if let Some(bound) = wait_for {
        if bound <= 0 {
            return Err(Error::plain(format!(
                "a wait bound must be a positive number of seconds, not {bound}"
            )));
        }
    }
    Ok(())
}

/// The queue full refusal of obligation SY-17, naming the
/// bound, in the one wording every claim shape returns it in.
fn queue_full_error() -> Error {
    Error::plain(format!(
        "the wait queue is full, at most {QUEUE_BOUND} waits may stand in one stack"
    ))
}

/// Refuse a waiting claim where the queue already stands at the
/// bound of obligation SY-17, with a message naming the bound.
fn refuse_queue_full(data: &Registry) -> Result<()> {
    if data.waits.len() >= QUEUE_BOUND {
        return Err(queue_full_error());
    }
    Ok(())
}

struct ClaimExpiryLine {
    agent: String,
    branch: String,
    claimed_at: String,
    expired_at: String,
    expires_at: String,
    port_start: i64,
    port_end: i64,
    quarantined_to: Option<String>,
}

impl ClaimExpiryLine {
    fn fields(&self) -> serde_json::Map<String, serde_json::Value> {
        let mut obj = serde_json::Map::new();
        obj.insert("agent".to_string(), self.agent.clone().into());
        obj.insert("branch".to_string(), self.branch.clone().into());
        obj.insert("claimed_at".to_string(), self.claimed_at.clone().into());
        obj.insert("event".to_string(), "expired".into());
        obj.insert("expired_at".to_string(), self.expired_at.clone().into());
        obj.insert("expires_at".to_string(), self.expires_at.clone().into());
        obj.insert("port_end".to_string(), self.port_end.into());
        obj.insert("port_start".to_string(), self.port_start.into());
        obj.insert(
            "quarantined_to".to_string(),
            match &self.quarantined_to {
                Some(rel) => rel.clone().into(),
                None => serde_json::Value::Null,
            },
        );
        obj
    }
}

fn append_claim_expiries(stack: &Path, lines: &[ClaimExpiryLine]) -> Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    if lines.is_empty() {
        return Ok(());
    }
    let path = stack.join(CLAIMS_LOG_NAME);
    if let Ok(meta) = path.symlink_metadata() {
        if meta.file_type().is_symlink() || !meta.file_type().is_file() {
            return Err(Error::plain(format!(
                "the claims log at {} is not a regular file",
                path.display()
            )));
        }
    }
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&path)
        .map_err(|exc| {
            Error::plain(format!(
                "the claims log at {} cannot be opened, {exc}",
                path.display()
            ))
        })?;
    for entry in lines {
        let rendered = serde_json::Value::Object(entry.fields()).to_string();
        file.write_all(rendered.as_bytes())
            .and_then(|()| file.write_all(b"\n"))
            .map_err(|exc| {
                Error::plain(format!(
                    "the claims log at {} cannot be written, {exc}",
                    path.display()
                ))
            })?;
    }
    file.sync_all().map_err(|exc| {
        Error::plain(format!(
            "the claims log at {} cannot be synced, {exc}",
            path.display()
        ))
    })
}

fn prune_single_missing_worktree(
    git: &dyn GitRunner,
    repo: &Path,
    wt_path: &Path,
    active_worktree_paths: &BTreeSet<PathBuf>,
) -> Result<()> {
    let all_prunable = prunable_worktrees(git, repo)?;
    let any_active_prunable = all_prunable
        .iter()
        .any(|p| active_worktree_paths.contains(&resolve_path(p)));
    if any_active_prunable {
        let mut target_set = BTreeSet::new();
        target_set.insert(resolve_path(wt_path));
        prune_targeted_orphan_worktrees(repo, &target_set, active_worktree_paths);
        Ok(())
    } else {
        git_checked(git, repo, &["worktree", "prune"]).map(|_| ())
    }
}

fn is_expired_worktree_clean(
    git: &dyn GitRunner,
    stack: &Path,
    repo: &Path,
    wt_path: &Path,
    branch: &str,
    seed_files: &[SeedFile],
) -> bool {
    if !worktree_belongs_to_repo(git, wt_path, repo) {
        return false;
    }
    let expected_ref = format!("refs/heads/{branch}");
    let Ok(sym) = git_result(git, wt_path, &["symbolic-ref", "--quiet", "HEAD"]) else {
        return false;
    };
    let sym_ref = std::str::from_utf8(trim_line_endings(&sym.stdout_bytes)).ok();
    if sym.code != 0 || sym_ref != Some(expected_ref.as_str()) {
        return false;
    }
    let Ok(branch_check) = git_result(
        git,
        repo,
        &["rev-parse", "--verify", "--quiet", &expected_ref],
    ) else {
        return false;
    };
    if branch_check.code != 0 {
        return false;
    }
    match wt_path.join(".switchyard.db").symlink_metadata() {
        Err(exc) if exc.kind() == io::ErrorKind::NotFound => {}
        _ => return false,
    }
    match wt_path.join(ENV_NAME).symlink_metadata() {
        Err(exc) if exc.kind() == io::ErrorKind::NotFound => {}
        Ok(meta) if meta.file_type().is_file() && !meta.file_type().is_symlink() => {}
        _ => return false,
    }
    matches!(
        worktree_has_unsaved_changes(git, stack, wt_path, true, seed_files),
        Ok(false)
    )
}

fn ensure_real_expired_dir(stack: &Path) -> Result<PathBuf> {
    let expired_root = stack.join(EXPIRED_DIR_NAME);
    match expired_root.symlink_metadata() {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                return Err(Error::plain(format!(
                    "expired quarantine path at {} is not a real directory",
                    expired_root.display()
                )));
            }
        }
        Err(exc) if exc.kind() == io::ErrorKind::NotFound => {
            fs::create_dir(&expired_root).map_err(|e| {
                Error::plain(format!(
                    "expired quarantine directory at {} cannot be created, {e}",
                    expired_root.display()
                ))
            })?;
        }
        Err(exc) => {
            return Err(Error::plain(format!(
                "expired quarantine path at {} cannot be inspected, {exc}",
                expired_root.display()
            )));
        }
    }
    Ok(expired_root)
}

fn next_quarantine_destination(
    expired_root: &Path,
    agent: &str,
    instant: &str,
) -> Result<(String, PathBuf)> {
    let unix_ms = stamp_micros(instant)
        .map(|us| us.div_euclid(1_000))
        .unwrap_or(0);
    let base_name = format!("{agent}-{unix_ms}");
    let mut suffix: u64 = 0;
    loop {
        let candidate_name = if suffix == 0 {
            base_name.clone()
        } else {
            format!("{base_name}-{suffix}")
        };
        let candidate_path = expired_root.join(&candidate_name);
        match candidate_path.symlink_metadata() {
            Err(exc) if exc.kind() == io::ErrorKind::NotFound => {
                return Ok((
                    format!("{EXPIRED_DIR_NAME}/{candidate_name}"),
                    candidate_path,
                ));
            }
            Ok(_) => {
                suffix += 1;
            }
            Err(exc) => {
                return Err(Error::plain(format!(
                    "quarantine candidate at {} cannot be inspected, {exc}",
                    candidate_path.display()
                )));
            }
        }
    }
}

/// Sweep expired claims on disk and in `data.claims` (without yet
/// running `serve_offers` or publishing), preserving
/// `refs/heads/switchyard/<agent>` in `<stack>/repo` and quarantining
/// any non-clean worktree into `<stack>/expired/<agent>-<unix_ms>`,
/// under obligation SY-32.
fn sweep_expired_claims_fs(
    data: &mut Registry,
    stack: &Path,
    instant: &str,
    config: Option<&StackConfig>,
    git: &dyn GitRunner,
) -> Result<Vec<ClaimExpiryLine>> {
    let expired_records: Vec<Record> = data
        .claims
        .values()
        .filter(|rec| claim_expired(rec, instant))
        .cloned()
        .collect();
    if expired_records.is_empty() {
        return Ok(Vec::new());
    }

    let worktrees_root = stack.join(WORKTREES_NAME);
    match worktrees_root.symlink_metadata() {
        Ok(meta) if meta.file_type().is_symlink() || !meta.file_type().is_dir() => {
            return Err(Error::plain(format!(
                "worktrees path at {} is not a real directory",
                worktrees_root.display()
            )));
        }
        Ok(_) => {}
        Err(exc) if exc.kind() == io::ErrorKind::NotFound => {}
        Err(exc) => {
            return Err(Error::plain(format!(
                "worktrees path at {} cannot be inspected, {exc}",
                worktrees_root.display()
            )));
        }
    }
    for rec in &expired_records {
        let wt_path = stack.join(&rec.worktree);
        if let Ok(meta) = wt_path.symlink_metadata() {
            if meta.file_type().is_symlink() {
                return Err(Error::plain(format!(
                    "worktree path at {} is a symbolic link and will not be traversed",
                    wt_path.display()
                )));
            }
        }
    }
    let expired_check = stack.join(EXPIRED_DIR_NAME);
    match expired_check.symlink_metadata() {
        Ok(meta) if meta.file_type().is_symlink() || !meta.file_type().is_dir() => {
            return Err(Error::plain(format!(
                "expired quarantine path at {} is not a real directory",
                expired_check.display()
            )));
        }
        Ok(_) => {}
        Err(exc) if exc.kind() == io::ErrorKind::NotFound => {}
        Err(exc) => {
            return Err(Error::plain(format!(
                "expired quarantine path at {} cannot be inspected, {exc}",
                expired_check.display()
            )));
        }
    }
    let log_check = stack.join(CLAIMS_LOG_NAME);
    if let Ok(meta) = log_check.symlink_metadata() {
        if meta.file_type().is_symlink() || !meta.file_type().is_file() {
            return Err(Error::plain(format!(
                "the claims log at {} is not a regular file",
                log_check.display()
            )));
        }
    }

    let repo = stack.join(REPO_NAME);
    let seed_files = config.map(|cfg| cfg.seed_files.as_slice()).unwrap_or(&[]);
    let remaining_active_worktrees: BTreeSet<PathBuf> = data
        .claims
        .values()
        .filter(|rec| !claim_expired(rec, instant))
        .map(|rec| resolve_path(&stack.join(&rec.worktree)))
        .collect();

    let mut lines = Vec::with_capacity(expired_records.len());
    for rec in expired_records {
        let wt_path = stack.join(&rec.worktree);
        let quarantined_to = match wt_path.symlink_metadata() {
            Err(exc) if exc.kind() == io::ErrorKind::NotFound => {
                prune_single_missing_worktree(git, &repo, &wt_path, &remaining_active_worktrees)?;
                None
            }
            Err(exc) => {
                return Err(Error::plain(format!(
                    "worktree path at {} cannot be inspected, {exc}",
                    wt_path.display()
                )));
            }
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(Error::plain(format!(
                    "worktree path at {} is a symbolic link and will not be traversed",
                    wt_path.display()
                )));
            }
            Ok(meta)
                if meta.file_type().is_dir()
                    && is_expired_worktree_clean(
                        git,
                        stack,
                        &repo,
                        &wt_path,
                        &rec.branch,
                        seed_files,
                    ) =>
            {
                let removed = git_result(
                    git,
                    &repo,
                    &[
                        OsStr::new("worktree"),
                        OsStr::new("remove"),
                        OsStr::new("--force"),
                        wt_path.as_os_str(),
                    ],
                )?;
                if removed.code != 0 {
                    if !wt_path.exists() {
                        prune_single_missing_worktree(
                            git,
                            &repo,
                            &wt_path,
                            &remaining_active_worktrees,
                        )?;
                    } else if removed.code < 0 {
                        return Err(Error::plain(format!(
                            "git worktree remove --force {} ended without an exit code, {}",
                            wt_path.display(),
                            git_detail(&removed)
                        )));
                    } else {
                        return Err(Error::plain(format!(
                            "git worktree remove --force {} failed with exit {}, {}",
                            wt_path.display(),
                            removed.code,
                            git_detail(&removed)
                        )));
                    }
                }
                None
            }
            Ok(_) => {
                let expired_root = ensure_real_expired_dir(stack)?;
                let (rel_dest, abs_dest) =
                    next_quarantine_destination(&expired_root, &rec.agent, instant)?;
                fs::rename(&wt_path, &abs_dest).map_err(|exc| {
                    Error::plain(format!(
                        "dirty expired worktree at {} cannot be quarantined to {}, {exc}",
                        wt_path.display(),
                        abs_dest.display()
                    ))
                })?;
                if let Ok(dir_handle) = fs::File::open(&expired_root) {
                    let _ = dir_handle.sync_all();
                }
                if let Ok(wt_handle) = fs::File::open(&worktrees_root) {
                    let _ = wt_handle.sync_all();
                }
                prune_single_missing_worktree(git, &repo, &wt_path, &remaining_active_worktrees)?;
                Some(rel_dest)
            }
        };
        data.claims.remove(&rec.agent);
        lines.push(ClaimExpiryLine {
            agent: rec.agent,
            branch: rec.branch,
            claimed_at: rec.claimed_at,
            expired_at: instant.to_string(),
            expires_at: rec.expires_at.unwrap_or_default(),
            port_start: rec.port_start,
            port_end: rec.port_end,
            quarantined_to,
        });
    }
    Ok(lines)
}

/// Sweep expired claims and expired waits for a claim-side phase:
/// when one or more claims expired, runs `serve_offers` so standing
/// waits get first dibs on freed ranges, appends `switchyard-claims.jsonl`
/// and `switchyard-queue.jsonl` lines, and publishes `data` immediately;
/// when zero claims expired, sweeps expired waits in memory only so
/// refusing operations touch nothing on disk (`SY-22`).
#[allow(clippy::too_many_arguments)]
fn sweep_claims_and_waits_for_claim(
    data: &mut Registry,
    stack: &Path,
    instant: &str,
    config: Option<&StackConfig>,
    lock: &Locked,
    git: &dyn GitRunner,
    prober: &dyn PortProber,
    saver: &dyn Fn(&Path, &Registry) -> Result<()>,
) -> Result<(Vec<Wait>, Vec<FurnishingFailure>)> {
    let claim_lines = sweep_expired_claims_fs(data, stack, instant, config, git)?;
    let expired_waits = sweep_expired(data, instant);
    if claim_lines.is_empty() {
        return Ok((expired_waits, Vec::new()));
    }
    let failures = publish_expired_claim_sweep_only(
        data,
        stack,
        instant,
        None,
        &claim_lines,
        &expired_waits,
        config,
        lock,
        git,
        prober,
        saver,
    )?;
    Ok((Vec::new(), failures))
}

fn claim_with(
    stack: &Path,
    agent: &str,
    git: &dyn GitRunner,
    saver: &dyn Fn(&Path, &Registry) -> Result<()>,
) -> Result<Record> {
    claim_with_full(
        stack,
        agent,
        ClaimOptions::default(),
        git,
        &LoopbackProber,
        saver,
    )
}

fn claim_with_full(
    stack: &Path,
    agent: &str,
    options: ClaimOptions,
    git: &dyn GitRunner,
    prober: &dyn PortProber,
    saver: &dyn Fn(&Path, &Registry) -> Result<()>,
) -> Result<Record> {
    claim_with_call_full(stack, agent, options.into(), git, prober, saver).map(|(rec, _)| rec)
}

fn claim_with_call_full(
    stack: &Path,
    agent: &str,
    options: ClaimCallOptions,
    git: &dyn GitRunner,
    prober: &dyn PortProber,
    saver: &dyn Fn(&Path, &Registry) -> Result<()>,
) -> Result<(Record, Vec<FurnishingFailure>)> {
    claim_call_core(stack, agent, 1, options, git, prober, saver)
}

/// The one feeding body of the non-waiting claim shapes, the
/// plain claim at draw 1 and the profiled claim at the draw of
/// its profile. It resolves the stack, validates the agent and
/// the time to live, takes the claim prologue, sweeps the
/// expired claims and waits, refuses a standing position, and
/// hands the shared allocation attempt its bundle with the
/// draw the caller settled.
fn claim_call_core(
    stack: &Path,
    agent: &str,
    draw: i64,
    options: ClaimCallOptions,
    git: &dyn GitRunner,
    prober: &dyn PortProber,
    saver: &dyn Fn(&Path, &Registry) -> Result<()>,
) -> Result<(Record, Vec<FurnishingFailure>)> {
    let stack = resolve_path(stack);
    validate_agent_name(agent)?;
    validate_ttl(options.ttl)?;
    let (lock, mut data, config) = claim_prologue(&stack, git)?;
    let instant = now_stamp();
    let (expired, failures) = sweep_claims_and_waits_for_claim(
        &mut data,
        &stack,
        &instant,
        config.as_ref(),
        &lock,
        git,
        prober,
        saver,
    )?;
    refuse_standing_position(&data, agent)?;
    let record = allocate_locked(AllocParts {
        stack: &stack,
        agent,
        draw,
        ttl: options.ttl,
        config: config.as_ref(),
        probe_ports: options.probe_ports,
        preselected_span: None,
        prober,
        data,
        lock: &lock,
        git,
        saver,
        routing: None,
        expired,
        instant,
    })?;
    Ok((record, failures))
}

/// The inputs of the shared allocation attempt, bundled because
/// the attempt is the one path every claim shape takes and its
/// inputs name one another badly as a bare argument list.
struct AllocParts<'a> {
    stack: &'a Path,
    agent: &'a str,
    draw: i64,
    ttl: Option<i64>,
    config: Option<&'a StackConfig>,
    probe_ports: bool,
    preselected_span: Option<(i64, i64)>,
    prober: &'a dyn PortProber,
    data: Registry,
    lock: &'a Locked,
    git: &'a dyn GitRunner,
    saver: &'a dyn Fn(&Path, &Registry) -> Result<()>,
    routing: Option<&'a RoutingLine>,
    /// The waits the caller's sweep removed from the loaded
    /// registry, whose leavings the queue log records in the same
    /// act as this allocation's publish, under obligation SY-22.
    expired: Vec<Wait>,
    /// The one instant of the locked act, which the claim record
    /// carries as its claimed_at.
    instant: String,
}

/// One furnished claim built inside a caller's registry, with
/// the side effects of the landed allocation attempt standing
/// done and the claim standing in the caller's map, for the
/// caller to publish. The branch preexistence flag rides along
/// because a rollback needs it.
struct Furnished {
    record: Record,
    branch_preexisted: bool,
}

/// Roll a failed furnishing back, returning the bare error where
/// the rollback completed and the landed combined message where
/// it did not.
fn rollback_or_report(
    git: &dyn GitRunner,
    repo: &Path,
    record: &Record,
    branch_preexisted: bool,
    exc: Error,
) -> Error {
    let worktree = repo
        .parent()
        .map(|stack| stack.join(&record.worktree))
        .unwrap_or_default();
    let problems = rollback_claim(git, repo, &worktree, &record.branch, branch_preexisted);
    if problems.is_empty() {
        exc
    } else {
        Error::plain(format!(
            "the claim for {} failed, {}, and rolling it back was incomplete, {}",
            record.agent,
            exc.message(),
            problems.join(", ")
        ))
    }
}

fn plain_span_error(draw: i64, shortage: SpanShortage) -> Error {
    match (draw, shortage) {
        (1, SpanShortage::Pool) => {
            Error::plain("the port pool is exhausted, every range is held")
        }
        (_, SpanShortage::Pool) => Error::plain(format!(
            "the port pool cannot furnish a draw of {draw} consecutive ranges"
        )),
        (1, SpanShortage::HostPortsBusy) => Error::plain(
            "cannot furnish claim, host loopback ports are occupied across every free range in the port pool",
        ),
        (_, SpanShortage::HostPortsBusy) => Error::plain(format!(
            "cannot furnish a draw of {draw} consecutive ranges, host loopback ports are occupied across every free candidate span in the port pool"
        )),
    }
}

/// Furnish one claim inside a loaded registry whose lock the
/// caller holds, performing the landed allocation side effects
/// without publishing. The pool refusals are the landed
/// messages, and the record carries the instant the caller
/// names, which is the instant of the locked act the claim
/// stands in. A failure rolls the furnishing itself back and
/// returns the error, and the caller publishes nothing.
#[allow(clippy::too_many_arguments)]
fn furnish_claim(
    data: &mut Registry,
    stack: &Path,
    agent: &str,
    draw: i64,
    ttl: Option<i64>,
    config: Option<&StackConfig>,
    probe_ports: bool,
    preselected_span: Option<(i64, i64)>,
    prober: &dyn PortProber,
    claimed_at: &str,
    git: &dyn GitRunner,
) -> Result<Furnished> {
    let (port_start, port_end) = match preselected_span {
        Some(span) => span,
        None => {
            let effective_probe = probe_ports || config.is_some_and(|cfg| cfg.probe_ports);
            select_span(data, draw, effective_probe, prober)
                .map_err(|shortage| plain_span_error(draw, shortage))?
        }
    };
    furnish_claim_on_span(
        data,
        stack,
        agent,
        (port_start, port_end),
        ttl,
        config,
        claimed_at,
        git,
    )
}

#[allow(clippy::too_many_arguments)]
fn furnish_claim_on_span(
    data: &mut Registry,
    stack: &Path,
    agent: &str,
    (port_start, port_end): (i64, i64),
    ttl: Option<i64>,
    config: Option<&StackConfig>,
    claimed_at: &str,
    git: &dyn GitRunner,
) -> Result<Furnished> {
    let expires_at = ttl
        .map(|seconds| add_seconds_to_stamp(claimed_at, seconds))
        .transpose()?;
    let base_branch = effective_base_branch(config);
    let env_template = config.and_then(|cfg| cfg.env_template.as_deref());
    let seed_files = config.map(|cfg| cfg.seed_files.as_slice()).unwrap_or(&[]);
    let repo = stack.join(REPO_NAME);
    let branch = branch_name(agent);
    let worktree_rel = worktree_name(agent);
    let worktree = stack.join(&worktree_rel);
    let env_rel = format!("{worktree_rel}/{ENV_NAME}");
    let record = Record {
        agent: agent.to_string(),
        branch: branch.clone(),
        worktree: worktree_rel,
        port_start,
        port_end,
        database: database_name(agent),
        env_file: env_rel.clone(),
        claimed_at: claimed_at.to_string(),
        expires_at,
    };
    let listed = git_result(git, &repo, &["branch", "--list", &branch])?;
    let branch_preexisted = listed.code == 0 && !listed.stdout.trim().is_empty();
    let attempt = (|| -> Result<()> {
        require_committed_head(git, &repo)?;
        if branch_preexisted {
            return Err(Error::plain(format!(
                "branch {branch} already exists in the stack repository, \
                 delete or merge it before claiming {agent} again"
            )));
        }
        let base_ref = format!("refs/heads/{base_branch}");
        let base_check = git_result(git, &repo, &["rev-parse", "--verify", "--quiet", &base_ref])?;
        if base_check.code != 0 {
            return Err(Error::plain(format!(
                "base branch {base_branch} does not exist in the stack repository at {}",
                repo.display()
            )));
        }
        git_checked(
            git,
            &repo,
            &[
                OsStr::new("worktree"),
                OsStr::new("add"),
                OsStr::new("-b"),
                OsStr::new(&branch),
                worktree.as_os_str(),
                OsStr::new(&base_ref),
            ],
        )?;
        git_checked(
            git,
            &repo,
            &["rev-parse", "--verify", &format!("refs/heads/{branch}")],
        )?;
        write_seed_files(stack, &worktree, seed_files)?;
        write_env_file(stack, &env_rel, &record, env_template)?;
        data.claims.insert(agent.to_string(), record.clone());
        Ok(())
    })();
    match attempt {
        Ok(()) => Ok(Furnished {
            record,
            branch_preexisted,
        }),
        Err(exc) => Err(rollback_or_report(
            git,
            &repo,
            &record,
            branch_preexisted,
            exc,
        )),
    }
}

/// The shared allocation attempt, run with the stack lock held and
/// the registry loaded and the standing claim check already made.
///
/// A draw of one range is the claim Round 1 landed. A larger draw
/// takes that many consecutive ranges for a profiled or routed
/// claim, and the record carries the start of the first range it
/// drew and the end of the last in the landed record shape. When a
/// routing line stands, it is appended to the routing log after
/// the allocation is built and immediately before the registry
/// publish, as obligation SY-15 fixes the order, and the queue
/// lines of the caller's sweep stand before the routing line in
/// the same act, under obligation SY-23.
fn allocate_locked(parts: AllocParts) -> Result<Record> {
    let AllocParts {
        stack,
        agent,
        draw,
        ttl,
        config,
        probe_ports,
        preselected_span,
        prober,
        mut data,
        lock,
        git,
        saver,
        routing,
        expired,
        instant,
    } = parts;
    let furnished = furnish_claim(
        &mut data,
        stack,
        agent,
        draw,
        ttl,
        config,
        probe_ports,
        preselected_span,
        prober,
        &instant,
        git,
    )?;
    let attempt = (|| -> Result<()> {
        append_leavings(stack, &instant, "expired", &expired, None)?;
        if let Some(line) = routing {
            line.append(stack)?;
        }
        lock.verify_current()?;
        saver(stack, &data)?;
        Ok(())
    })();
    match attempt {
        Ok(()) => Ok(furnished.record),
        Err(exc) => Err(rollback_or_report(
            git,
            &stack.join(REPO_NAME),
            &furnished.record,
            furnished.branch_preexisted,
            exc,
        )),
    }
}

/// What a release did, of obligation SY-21 and SY-22. A release
/// of an agent holding a claim returns the claim it released, and
/// a release of an agent holding only a wait cancels that wait
/// and returns it.
#[derive(Debug, Clone, PartialEq)]
pub enum ReleaseOutcome {
    Claim(Record),
    Wait(Wait),
}

/// One wait a release skipped because furnishing it failed,
/// with the failure the furnishing returned after it rolled
/// itself back, under obligation SY-25. A wait skipped because
/// its draw did not stand free is not one of these, because
/// SY-21 names that skip in the offer rule itself, and the trace
/// of SY-25 exists to separate the two skips.
#[derive(Debug, Clone, PartialEq)]
pub struct FurnishingFailure {
    pub agent: String,
    pub message: String,
}

/// What serving the standing waits in a release returns, the
/// waits furnished in offer order and the port span each
/// furnished claim took, keyed by agent, and the furnishing
/// failures the offers met, in offer order.
type OfferOutcome = (
    Vec<Wait>,
    BTreeMap<String, (i64, i64)>,
    Vec<Furnished>,
    Vec<FurnishingFailure>,
);

/// Serve the standing waits of a release whose claim's removal
/// already stands computed in the registry, in offer order, under
/// obligations SY-21 and SY-30.
fn serve_offers(
    data: &mut Registry,
    stack: &Path,
    explicit_instant: Option<&str>,
    config: Option<&StackConfig>,
    git: &dyn GitRunner,
    prober: &dyn PortProber,
) -> Result<OfferOutcome> {
    let effective_probe = config.is_some_and(|cfg| cfg.probe_ports);
    let mut furnished: Vec<Wait> = Vec::new();
    let mut offers: Vec<Furnished> = Vec::new();
    let mut spans: BTreeMap<String, (i64, i64)> = BTreeMap::new();
    let mut failures: Vec<FurnishingFailure> = Vec::new();
    let live_offer_stamp;
    let offer_instant = match explicit_instant {
        Some(stamp) => stamp,
        None => {
            live_offer_stamp = now_stamp();
            live_offer_stamp.as_str()
        }
    };
    for wait in offer_order(&data.waits) {
        let draw = settled_draw(&wait.profile);
        let Ok(span) = select_span(data, draw, effective_probe, prober) else {
            continue;
        };
        let wait_ttl = data.wait_claim_ttls.get(&wait.agent).map(|&n| n as i64);
        let done = match furnish_claim_on_span(
            data,
            stack,
            &wait.agent,
            span,
            wait_ttl,
            config,
            offer_instant,
            git,
        ) {
            Ok(done) => done,
            Err(exc) => {
                failures.push(FurnishingFailure {
                    agent: wait.agent.clone(),
                    message: exc.message().to_string(),
                });
                continue;
            }
        };
        spans.insert(
            wait.agent.clone(),
            (done.record.port_start, done.record.port_end),
        );
        furnished.push(wait);
        offers.push(done);
    }
    if !furnished.is_empty() {
        let done: BTreeSet<&str> = furnished.iter().map(|wait| wait.agent.as_str()).collect();
        for agent_done in &done {
            data.wait_claim_ttls.remove(*agent_done);
        }
        data.waits
            .retain(|wait| !done.contains(wait.agent.as_str()));
    }
    Ok((furnished, spans, offers, failures))
}

/// Roll back every offer a release furnished, when a step after
/// the offers fails before the release publishes. Each
/// furnishing is undone through the landed rollback, and the
/// error returned is the failure itself where every rollback
/// completed and a report of the incompleteness where one did
/// not, in the shape rollback_or_report already speaks.
fn rollback_offers(git: &dyn GitRunner, stack: &Path, offers: &[Furnished], exc: Error) -> Error {
    let repo = stack.join(REPO_NAME);
    let mut problems = Vec::new();
    for offer in offers {
        problems.extend(rollback_claim(
            git,
            &repo,
            &stack.join(&offer.record.worktree),
            &offer.record.branch,
            offer.branch_preexisted,
        ));
    }
    if problems.is_empty() {
        exc
    } else {
        Error::plain(format!(
            "the release failed, {}, and rolling its offers back was incomplete, {}",
            exc.message(),
            problems.join(", ")
        ))
    }
}

fn seed_file_stands_unmodified(
    worktree: &Path,
    seed_root: &Path,
    rel: &str,
    expected_sha256: &str,
) -> Result<Option<bool>> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let parts: Vec<&str> = rel.split('/').collect();
    let mut cursor = worktree.to_path_buf();
    for (idx, part) in parts.iter().enumerate() {
        cursor.push(part);
        let is_leaf = idx + 1 == parts.len();
        match cursor.symlink_metadata() {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Ok(Some(false));
                }
                if is_leaf {
                    if !meta.file_type().is_file() || meta.len() > SEED_FILE_MAX_BYTES {
                        return Ok(Some(false));
                    }
                    let Ok(seed_meta) = seed_root.join(rel).symlink_metadata() else {
                        return Ok(Some(false));
                    };
                    if seed_meta.file_type().is_symlink() || !seed_meta.file_type().is_file() {
                        return Ok(Some(false));
                    }
                    let wt_exec = (meta.permissions().mode() & 0o100) != 0;
                    let seed_exec = (seed_meta.permissions().mode() & 0o100) != 0;
                    if wt_exec != seed_exec {
                        return Ok(Some(false));
                    }
                    let Ok(file) = fs::OpenOptions::new()
                        .read(true)
                        .custom_flags(libc::O_NOFOLLOW)
                        .open(&cursor)
                    else {
                        return Ok(Some(false));
                    };
                    let mut bytes = Vec::new();
                    if file
                        .take(SEED_FILE_MAX_BYTES + 1)
                        .read_to_end(&mut bytes)
                        .is_err()
                        || (bytes.len() as u64) > SEED_FILE_MAX_BYTES
                    {
                        return Ok(Some(false));
                    }
                    return Ok(Some(sha256_hex(&bytes) == expected_sha256));
                } else if !meta.file_type().is_dir() {
                    return Ok(Some(false));
                }
            }
            Err(exc) if exc.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(exc) => {
                return Err(Error::plain(format!(
                    "worktree entry at {} cannot be inspected, {exc}",
                    cursor.display()
                )));
            }
        }
    }
    Ok(None)
}

fn ignored_dir_holds_only_unmodified_seeds(
    worktree: &Path,
    seed_root: &Path,
    rel_dir_no_slash: &str,
    seed_map: &BTreeMap<&str, &str>,
) -> Result<bool> {
    let dir_path = worktree.join(rel_dir_no_slash);
    let meta = dir_path.symlink_metadata().map_err(|exc| {
        Error::plain(format!(
            "worktree directory at {} cannot be inspected, {exc}",
            dir_path.display()
        ))
    })?;
    if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
        return Ok(false);
    }
    let entries = fs::read_dir(&dir_path).map_err(|exc| {
        Error::plain(format!(
            "worktree directory at {} cannot be read, {exc}",
            dir_path.display()
        ))
    })?;
    let mut saw_any = false;
    for entry in entries {
        saw_any = true;
        let entry = entry.map_err(|exc| {
            Error::plain(format!(
                "worktree directory at {} cannot be read, {exc}",
                dir_path.display()
            ))
        })?;
        let name_os = entry.file_name();
        let Some(name_str) = name_os.to_str() else {
            return Ok(false);
        };
        let child_rel = format!("{rel_dir_no_slash}/{name_str}");
        let child_meta = entry.path().symlink_metadata().map_err(|exc| {
            Error::plain(format!(
                "worktree entry at {} cannot be inspected, {exc}",
                entry.path().display()
            ))
        })?;
        if child_meta.file_type().is_symlink() {
            return Ok(false);
        }
        if child_meta.file_type().is_dir() {
            let prefix = format!("{child_rel}/");
            if !seed_map.keys().any(|k| k.starts_with(&prefix)) {
                return Ok(false);
            }
            if !ignored_dir_holds_only_unmodified_seeds(worktree, seed_root, &child_rel, seed_map)?
            {
                return Ok(false);
            }
        } else if child_meta.file_type().is_file() {
            let Some(&expected_sha) = seed_map.get(child_rel.as_str()) else {
                return Ok(false);
            };
            if seed_file_stands_unmodified(worktree, seed_root, &child_rel, expected_sha)?
                != Some(true)
            {
                return Ok(false);
            }
        } else {
            return Ok(false);
        }
    }
    Ok(saw_any)
}

fn porcelain_z_has_non_env_entries(
    worktree: &Path,
    seed_root: &Path,
    bytes: &[u8],
    include_ignored: bool,
    seed_map: &BTreeMap<&str, &str>,
) -> Result<bool> {
    let mut at = 0;
    while at < bytes.len() {
        let Some(nul_offset) = bytes[at..].iter().position(|&b| b == 0) else {
            return Ok(true);
        };
        let entry = &bytes[at..at + nul_offset];
        at += nul_offset + 1;
        if entry.len() < 4 || entry[2] != b' ' {
            return Ok(true);
        }
        let x = entry[0];
        let y = entry[1];
        let path = &entry[3..];
        if x == b'R' || x == b'C' {
            return Ok(true);
        }
        let is_benign_env = path == ENV_NAME.as_bytes()
            && (matches!((x, y), (b'?', b'?') | (b' ', b'M'))
                || (include_ignored && (x, y) == (b'!', b'!')));
        if is_benign_env {
            continue;
        }
        let Ok(path_str) = std::str::from_utf8(path) else {
            return Ok(true);
        };
        if let Some(&expected_sha) = seed_map.get(path_str) {
            let allowed_status = matches!((x, y), (b'?', b'?') | (b' ', b'M'))
                || (include_ignored && (x, y) == (b'!', b'!'));
            if allowed_status
                && seed_file_stands_unmodified(worktree, seed_root, path_str, expected_sha)?
                    == Some(true)
            {
                continue;
            }
            return Ok(true);
        }
        if include_ignored && (x, y) == (b'!', b'!') && path_str.ends_with('/') {
            let trimmed = &path_str[..path_str.len() - 1];
            if seed_map.keys().any(|k| k.starts_with(path_str))
                && ignored_dir_holds_only_unmodified_seeds(worktree, seed_root, trimmed, seed_map)?
            {
                continue;
            }
        }
        return Ok(true);
    }
    Ok(false)
}

fn worktree_belongs_to_repo(git: &dyn GitRunner, worktree: &Path, repo: &Path) -> bool {
    if !worktree
        .symlink_metadata()
        .is_ok_and(|meta| meta.file_type().is_dir())
    {
        return false;
    }
    if !worktree
        .join(".git")
        .symlink_metadata()
        .is_ok_and(|meta| meta.file_type().is_file())
    {
        return false;
    }
    let Ok(top) = git_result(
        git,
        worktree,
        &["-c", "core.quotePath=false", "rev-parse", "--show-toplevel"],
    ) else {
        return false;
    };
    if top.code != 0 {
        return false;
    }
    let top_path = Path::new(OsStr::from_bytes(trim_line_endings(&top.stdout_bytes)));
    if resolve_path(top_path) != resolve_path(worktree) {
        return false;
    }
    let Ok(git_dir_out) = git_result(
        git,
        worktree,
        &["-c", "core.quotePath=false", "rev-parse", "--git-dir"],
    ) else {
        return false;
    };
    if git_dir_out.code != 0 {
        return false;
    }
    let printed_git_dir = PathBuf::from(OsStr::from_bytes(trim_line_endings(
        &git_dir_out.stdout_bytes,
    )));
    let git_dir = resolve_path(&if printed_git_dir.is_absolute() {
        printed_git_dir
    } else {
        worktree.join(printed_git_dir)
    });
    let Ok(common) = git_result(
        git,
        worktree,
        &[
            "-c",
            "core.quotePath=false",
            "rev-parse",
            "--git-common-dir",
        ],
    ) else {
        return false;
    };
    if common.code != 0 {
        return false;
    }
    let printed_common = PathBuf::from(OsStr::from_bytes(trim_line_endings(&common.stdout_bytes)));
    let common_dir = resolve_path(&if printed_common.is_absolute() {
        printed_common
    } else {
        worktree.join(printed_common)
    });
    git_dir != common_dir && common_dir == resolve_path(&repo.join(".git"))
}

fn collect_nested_git_dirs(dir: &Path, root: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    let entries = fs::read_dir(dir).map_err(|exc| {
        Error::plain(format!(
            "worktree directory at {} cannot be read, {exc}",
            dir.display()
        ))
    })?;
    for entry in entries {
        let entry = entry.map_err(|exc| {
            Error::plain(format!(
                "worktree directory at {} cannot be read, {exc}",
                dir.display()
            ))
        })?;
        let name = entry.file_name();
        let path = entry.path();
        if dir == root && name == OsStr::new(".git") {
            continue;
        }
        if name == OsStr::new(".git") {
            if let Ok(rel_parent) = dir.strip_prefix(root) {
                out.push(rel_parent.to_path_buf());
            }
            continue;
        }
        let meta = path.symlink_metadata().map_err(|exc| {
            Error::plain(format!(
                "worktree entry at {} cannot be inspected, {exc}",
                path.display()
            ))
        })?;
        if meta.file_type().is_dir() {
            collect_nested_git_dirs(&path, root, out)?;
        }
    }
    Ok(())
}

fn tracked_gitlinks(git: &dyn GitRunner, worktree: &Path) -> Result<BTreeSet<PathBuf>> {
    let out = git_result(git, worktree, &["ls-files", "--stage", "-z"])?;
    if out.code < 0 {
        return Err(Error::plain(format!(
            "git ls-files in {} ended without an exit code, {}",
            worktree.display(),
            git_detail(&out)
        )));
    }
    if out.code != 0 {
        return Err(Error::plain(format!(
            "git ls-files in {} failed with exit {}, {}",
            worktree.display(),
            out.code,
            git_detail(&out)
        )));
    }
    let mut links = BTreeSet::new();
    for entry in out.stdout_bytes.split(|&b| b == 0) {
        if entry.is_empty() {
            continue;
        }
        if let Some(tab) = entry.iter().position(|&b| b == b'\t') {
            if entry[..tab].starts_with(b"160000 ") {
                links.insert(PathBuf::from(OsStr::from_bytes(&entry[tab + 1..])));
            }
        }
    }
    Ok(links)
}

fn worktree_has_unsaved_changes(
    git: &dyn GitRunner,
    stack: &Path,
    worktree: &Path,
    include_ignored: bool,
    seed_files: &[SeedFile],
) -> Result<bool> {
    let seed_root = stack.join(SEED_DIR_NAME);
    let seed_map: BTreeMap<&str, &str> = seed_files
        .iter()
        .map(|seed| (seed.path.as_str(), seed.sha256.as_str()))
        .collect();
    for seed in seed_files {
        if seed_file_stands_unmodified(worktree, &seed_root, &seed.path, &seed.sha256)?
            == Some(false)
        {
            return Ok(true);
        }
    }
    let status_args: &[&str] = if include_ignored {
        &[
            "--no-optional-locks",
            "status",
            "--porcelain=v1",
            "-z",
            "-uall",
            "--ignore-submodules=none",
            "--ignored=matching",
        ]
    } else {
        &[
            "--no-optional-locks",
            "status",
            "--porcelain=v1",
            "-z",
            "-uall",
            "--ignore-submodules=none",
        ]
    };
    let out = git_result(git, worktree, status_args)?;
    if out.code < 0 {
        return Err(Error::plain(format!(
            "git status in {} ended without an exit code, {}",
            worktree.display(),
            git_detail(&out)
        )));
    }
    if out.code != 0 {
        return Err(Error::plain(format!(
            "git status in {} failed with exit {}, {}",
            worktree.display(),
            out.code,
            git_detail(&out)
        )));
    }
    if porcelain_z_has_non_env_entries(
        worktree,
        &seed_root,
        &out.stdout_bytes,
        include_ignored,
        &seed_map,
    )? {
        return Ok(true);
    }
    let mut nested = Vec::new();
    collect_nested_git_dirs(worktree, worktree, &mut nested)?;
    if !nested.is_empty() {
        let gitlinks = tracked_gitlinks(git, worktree)?;
        for rel in nested {
            if !gitlinks.contains(&rel) {
                return Ok(true);
            }
            let sub = worktree.join(&rel);
            let head = git_result(git, &sub, &["rev-parse", "--verify", "--quiet", "HEAD"])?;
            if head.code != 0 {
                return Ok(true);
            }
            let sub_status = git_result(git, &sub, status_args)?;
            if sub_status.code != 0 || !sub_status.stdout_bytes.is_empty() {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn commits_ahead_of_base_oid(
    git: &dyn GitRunner,
    repo: &Path,
    base_branch: &str,
    target_rev: &str,
) -> Result<u64> {
    let range = format!("refs/heads/{base_branch}..{target_rev}");
    let out = git_checked(git, repo, &["rev-list", "--count", &range])?;
    out.trim().parse::<u64>().map_err(|exc| {
        Error::plain(format!(
            "git rev-list --count {range} returned an unreadable count, {exc}"
        ))
    })
}

fn commits_ahead_of_base(
    git: &dyn GitRunner,
    repo: &Path,
    base_branch: &str,
    branch: &str,
) -> Result<u64> {
    commits_ahead_of_base_oid(git, repo, base_branch, &format!("refs/heads/{branch}"))
}

/// Return every resource a claim holds and remove its record, or
/// cancel the wait of an agent who holds only a wait, under
/// obligations SY-21 and SY-22. The sweep of expired waits stands
/// at the head of the operation, after validation and before any
/// other queue decision, and the release and the sweep and every
/// offer the release makes publish in the one rename.
pub fn release(stack: &Path, agent: &str) -> Result<ReleaseOutcome> {
    release_with(stack, agent, &ProcessGit, &save_registry)
}

/// Release an agent with optional `--keep-branch` and `--safe`
/// modes, under obligation SY-28.
pub fn release_with_options(
    stack: &Path,
    agent: &str,
    options: ReleaseOptions,
) -> Result<ReleaseOutcome> {
    Ok(release_report_with_options_and_git(
        stack,
        agent,
        options,
        &ProcessGit,
        &LoopbackProber,
        &save_registry,
    )?
    .outcome)
}

fn release_with(
    stack: &Path,
    agent: &str,
    git: &dyn GitRunner,
    saver: &dyn Fn(&Path, &Registry) -> Result<()>,
) -> Result<ReleaseOutcome> {
    Ok(release_report_with(stack, agent, git, saver)?.outcome)
}

/// What a release did, with the furnishing failures its offers
/// met standing beside the outcome, under obligation SY-25. A
/// release that met no furnishing failure carries an empty list,
/// and a release that cancelled a wait carries an empty list,
/// because a cancellation makes no offers.
#[derive(Debug, Clone, PartialEq)]
pub struct ReleaseReport {
    /// The outcome the plain release returns.
    pub outcome: ReleaseOutcome,
    /// Whether `--keep-branch` stood and `refs/heads/<branch>`
    /// stands in `<stack>/repo` at release completion.
    pub branch_kept: bool,
    /// The waits the offers skipped because furnishing them
    /// failed, in offer order.
    pub furnishing_failures: Vec<FurnishingFailure>,
}

/// Return every resource a claim holds as release does, and
/// report the furnishing failures its offers met beside the
/// outcome, for callers that print them. The release performed
/// is the one release performs, and this entry point adds no
/// behaviour of its own.
pub fn release_report(stack: &Path, agent: &str) -> Result<ReleaseReport> {
    release_report_with(stack, agent, &ProcessGit, &save_registry)
}

/// Release an agent with optional `--keep-branch` and `--safe`
/// modes and return the full `ReleaseReport`, under obligations
/// SY-25 and SY-28.
pub fn release_report_with_options(
    stack: &Path,
    agent: &str,
    options: ReleaseOptions,
) -> Result<ReleaseReport> {
    release_report_with_options_and_git(
        stack,
        agent,
        options,
        &ProcessGit,
        &LoopbackProber,
        &save_registry,
    )
}

/// Release an agent with an explicit `PortProber` seam for
/// `serve_offers`, under obligation SY-30.
pub fn release_report_with_prober(
    stack: &Path,
    agent: &str,
    options: ReleaseOptions,
    prober: &dyn PortProber,
) -> Result<ReleaseReport> {
    release_report_with_options_and_git(stack, agent, options, &ProcessGit, prober, &save_registry)
}

fn release_report_with(
    stack: &Path,
    agent: &str,
    git: &dyn GitRunner,
    saver: &dyn Fn(&Path, &Registry) -> Result<()>,
) -> Result<ReleaseReport> {
    release_report_with_options_and_git(
        stack,
        agent,
        ReleaseOptions::default(),
        git,
        &LoopbackProber,
        saver,
    )
}

std::thread_local! {
    static CLI_SWEEP_CAPTURE: std::cell::RefCell<Option<Vec<FurnishingFailure>>> =
        const { std::cell::RefCell::new(None) };
}

pub(crate) struct SweepFailureCapture;

impl SweepFailureCapture {
    pub(crate) fn start() -> Self {
        CLI_SWEEP_CAPTURE.with(|cell| *cell.borrow_mut() = Some(Vec::new()));
        SweepFailureCapture
    }
}

impl Drop for SweepFailureCapture {
    fn drop(&mut self) {
        CLI_SWEEP_CAPTURE.with(|cell| *cell.borrow_mut() = None);
    }
}

pub(crate) fn clear_captured_sweep_failures() {
    CLI_SWEEP_CAPTURE.with(|cell| {
        if let Some(buf) = cell.borrow_mut().as_mut() {
            buf.clear();
        }
    });
}

pub(crate) fn take_captured_sweep_failures() -> Vec<FurnishingFailure> {
    CLI_SWEEP_CAPTURE.with(|cell| {
        cell.borrow_mut()
            .as_mut()
            .map(std::mem::take)
            .unwrap_or_default()
    })
}

#[allow(clippy::too_many_arguments)]
fn publish_expired_claim_sweep_only(
    data: &mut Registry,
    stack: &Path,
    instant: &str,
    explicit_instant: Option<&str>,
    claim_lines: &[ClaimExpiryLine],
    expired_waits: &[Wait],
    config: Option<&StackConfig>,
    lock: &Locked,
    git: &dyn GitRunner,
    prober: &dyn PortProber,
    saver: &dyn Fn(&Path, &Registry) -> Result<()>,
) -> Result<Vec<FurnishingFailure>> {
    if claim_lines.is_empty() {
        return Ok(Vec::new());
    }
    let (furnished, spans, offers, failures) =
        serve_offers(data, stack, explicit_instant, config, git, prober)?;
    let published = (|| -> Result<()> {
        append_claim_expiries(stack, claim_lines)?;
        let digests = recover_leaving_digests(stack, &[expired_waits, furnished.as_slice()]);
        append_leavings_with_digests(stack, instant, "expired", expired_waits, None, &digests)?;
        append_leavings_with_digests(
            stack,
            instant,
            "furnished",
            &furnished,
            Some(&spans),
            &digests,
        )?;
        lock.verify_current()?;
        saver(stack, data)?;
        Ok(())
    })();
    if let Err(exc) = published {
        return Err(rollback_offers(git, stack, &offers, exc));
    }
    if !failures.is_empty() {
        CLI_SWEEP_CAPTURE.with(|cell| {
            if let Some(buf) = cell.borrow_mut().as_mut() {
                buf.extend(failures.iter().cloned());
            }
        });
    }
    Ok(failures)
}

fn release_report_with_options_and_git(
    stack: &Path,
    agent: &str,
    options: ReleaseOptions,
    git: &dyn GitRunner,
    prober: &dyn PortProber,
    saver: &dyn Fn(&Path, &Registry) -> Result<()>,
) -> Result<ReleaseReport> {
    let stack = resolve_path(stack);
    validate_agent_name(agent)?;
    let repo = stack.join(REPO_NAME);
    let lock = locked(&stack)?;
    let mut data = load_registry(&stack)?;
    let config = load_config(&stack)?;
    verify_own_repo(git, &stack)?;
    let base_branch = effective_base_branch(config.as_ref()).to_string();
    let seed_files = config
        .as_ref()
        .map(|cfg| cfg.seed_files.as_slice())
        .unwrap_or(&[]);
    let instant = now_stamp();
    let claim_lines = sweep_expired_claims_fs(&mut data, &stack, &instant, config.as_ref(), git)?;
    let expired = sweep_expired(&mut data, &instant);
    if let Some(record) = data.claims.get(agent).cloned() {
        let worktree = stack.join(&record.worktree);
        if options.safe {
            let safe_check = (|| -> Result<()> {
                if !worktree_belongs_to_repo(git, &worktree, &repo) {
                    return Err(Error::plain(format!(
                        "safe release of {agent} refused, worktree at {} is missing or invalid",
                        worktree.display()
                    )));
                }
                let expected_ref = format!("refs/heads/{}", record.branch);
                let sym = git_result(git, &worktree, &["symbolic-ref", "--quiet", "HEAD"])?;
                let sym_ref = std::str::from_utf8(trim_line_endings(&sym.stdout_bytes)).ok();
                if sym.code != 0 || sym_ref != Some(expected_ref.as_str()) {
                    return Err(Error::plain(format!(
                        "safe release of {agent} refused, worktree at {} is not on branch {}",
                        worktree.display(),
                        record.branch
                    )));
                }
                let branch_check = git_result(
                    git,
                    &repo,
                    &["rev-parse", "--verify", "--quiet", &expected_ref],
                )?;
                if branch_check.code != 0 {
                    return Err(Error::plain(format!(
                        "safe release of {agent} refused, branch {} does not resolve in {}",
                        record.branch,
                        repo.display()
                    )));
                }
                if worktree_has_unsaved_changes(git, &stack, &worktree, false, seed_files)? {
                    return Err(Error::plain(format!(
                        "safe release of {agent} refused, worktree at {} has uncommitted or untracked changes",
                        worktree.display()
                    )));
                }
                if !options.keep_branch {
                    let ahead = commits_ahead_of_base(git, &repo, &base_branch, &record.branch)?;
                    if ahead > 0 {
                        let noun = if ahead == 1 { "commit" } else { "commits" };
                        return Err(Error::plain(format!(
                            "safe release of {agent} refused, branch {} has {ahead} unmerged {noun} ahead of {base_branch}, pass --keep-branch to preserve the branch",
                            record.branch
                        )));
                    }
                }
                Ok(())
            })();
            if let Err(safe_err) = safe_check {
                let _ = publish_expired_claim_sweep_only(
                    &mut data,
                    &stack,
                    &instant,
                    None,
                    &claim_lines,
                    &expired,
                    config.as_ref(),
                    &lock,
                    git,
                    prober,
                    saver,
                )?;
                return Err(safe_err);
            }
        }
        if worktree.exists() {
            git_checked(
                git,
                &repo,
                &[
                    OsStr::new("worktree"),
                    OsStr::new("remove"),
                    OsStr::new("--force"),
                    worktree.as_os_str(),
                ],
            )?;
        } else {
            git_checked(git, &repo, &["worktree", "prune"])?;
        }
        let branch_kept = if options.keep_branch {
            let full_ref = format!("refs/heads/{}", record.branch);
            git_result(git, &repo, &["rev-parse", "--verify", "--quiet", &full_ref])?.code == 0
        } else {
            let listed = git_checked(git, &repo, &["branch", "--list", &record.branch])?;
            if !listed.trim().is_empty() {
                git_checked(git, &repo, &["branch", "-D", &record.branch])?;
            }
            false
        };
        data.claims.remove(agent);
        let (furnished, spans, offers, failures) =
            serve_offers(&mut data, &stack, None, config.as_ref(), git, prober)?;
        let published = (|| -> Result<()> {
            append_claim_expiries(&stack, &claim_lines)?;
            let digests =
                recover_leaving_digests(&stack, &[expired.as_slice(), furnished.as_slice()]);
            append_leavings_with_digests(&stack, &instant, "expired", &expired, None, &digests)?;
            append_leavings_with_digests(
                &stack,
                &instant,
                "furnished",
                &furnished,
                Some(&spans),
                &digests,
            )?;
            lock.verify_current()?;
            saver(&stack, &data)?;
            Ok(())
        })();
        if let Err(exc) = published {
            return Err(rollback_offers(git, &stack, &offers, exc));
        }
        return Ok(ReleaseReport {
            outcome: ReleaseOutcome::Claim(record),
            branch_kept,
            furnishing_failures: failures,
        });
    }
    if let Some(wait) = data.waits.iter().find(|wait| wait.agent == agent).cloned() {
        data.waits.retain(|standing| standing.agent != agent);
        data.wait_claim_ttls.remove(agent);
        let (furnished, spans, offers, failures) = if !claim_lines.is_empty() {
            serve_offers(&mut data, &stack, None, config.as_ref(), git, prober)?
        } else {
            (Vec::new(), BTreeMap::new(), Vec::new(), Vec::new())
        };
        let published = (|| -> Result<()> {
            append_claim_expiries(&stack, &claim_lines)?;
            let digests = recover_leaving_digests(
                &stack,
                &[
                    expired.as_slice(),
                    std::slice::from_ref(&wait),
                    furnished.as_slice(),
                ],
            );
            append_leavings_with_digests(&stack, &instant, "expired", &expired, None, &digests)?;
            append_leavings_with_digests(
                &stack,
                &instant,
                "cancelled",
                std::slice::from_ref(&wait),
                None,
                &digests,
            )?;
            append_leavings_with_digests(
                &stack,
                &instant,
                "furnished",
                &furnished,
                Some(&spans),
                &digests,
            )?;
            lock.verify_current()?;
            saver(&stack, &data)?;
            Ok(())
        })();
        if let Err(exc) = published {
            return Err(rollback_offers(git, &stack, &offers, exc));
        }
        return Ok(ReleaseReport {
            outcome: ReleaseOutcome::Wait(wait),
            branch_kept: false,
            furnishing_failures: failures,
        });
    }
    let _ = publish_expired_claim_sweep_only(
        &mut data,
        &stack,
        &instant,
        None,
        &claim_lines,
        &expired,
        config.as_ref(),
        &lock,
        git,
        prober,
        saver,
    )?;
    Err(Error::plain(format!(
        "agent {agent} holds no claim in this stack"
    )))
}

fn prunable_worktrees(git: &dyn GitRunner, repo: &Path) -> Result<Vec<PathBuf>> {
    let out = git_result(git, repo, &["worktree", "list", "--porcelain", "-z"])?;
    if out.code < 0 {
        return Err(Error::plain(format!(
            "git worktree list --porcelain -z ended without an exit code, {}",
            git_detail(&out)
        )));
    }
    if out.code != 0 {
        return Err(Error::plain(format!(
            "git worktree list --porcelain -z failed with exit {}, {}",
            out.code,
            git_detail(&out)
        )));
    }
    let mut prunable = Vec::new();
    let mut current_path: Option<PathBuf> = None;
    let mut current_prunable = false;
    for field in out.stdout_bytes.split(|&b| b == 0) {
        if field.is_empty() {
            if let Some(path) = current_path.take() {
                if current_prunable {
                    prunable.push(path);
                }
            }
            current_prunable = false;
            continue;
        }
        if let Some(rest) = field.strip_prefix(b"worktree ") {
            current_path = Some(PathBuf::from(OsStr::from_bytes(rest)));
        } else if field == b"prunable" || field.starts_with(b"prunable ") {
            current_prunable = true;
        }
    }
    if let Some(path) = current_path {
        if current_prunable {
            prunable.push(path);
        }
    }
    Ok(prunable)
}

fn checked_out_switchyard_branches(git: &dyn GitRunner, repo: &Path) -> Result<BTreeSet<String>> {
    let out = git_result(git, repo, &["worktree", "list", "--porcelain", "-z"])?;
    if out.code < 0 {
        return Err(Error::plain(format!(
            "git worktree list --porcelain -z ended without an exit code, {}",
            git_detail(&out)
        )));
    }
    if out.code != 0 {
        return Err(Error::plain(format!(
            "git worktree list --porcelain -z failed with exit {}, {}",
            out.code,
            git_detail(&out)
        )));
    }
    let mut branches = BTreeSet::new();
    let mut current_branch: Option<String> = None;
    let mut current_prunable = false;
    for field in out.stdout_bytes.split(|&b| b == 0) {
        if field.is_empty() {
            if let Some(branch) = current_branch.take() {
                if !current_prunable {
                    branches.insert(branch);
                }
            }
            current_prunable = false;
            continue;
        }
        if let Some(rest) = field.strip_prefix(b"branch refs/heads/") {
            if let Ok(short) = std::str::from_utf8(rest) {
                if short.starts_with("switchyard/") {
                    current_branch = Some(short.to_string());
                }
            }
        } else if field == b"prunable" || field.starts_with(b"prunable ") {
            current_prunable = true;
        }
    }
    if let Some(branch) = current_branch {
        if !current_prunable {
            branches.insert(branch);
        }
    }
    Ok(branches)
}

fn prune_targeted_orphan_worktrees(
    repo: &Path,
    orphan_set: &BTreeSet<PathBuf>,
    active_set: &BTreeSet<PathBuf>,
) {
    let admin_root = repo.join(".git").join("worktrees");
    let Ok(entries) = fs::read_dir(&admin_root) else {
        return;
    };
    for entry in entries.flatten() {
        let admin_dir = entry.path();
        if !admin_dir
            .symlink_metadata()
            .is_ok_and(|meta| meta.file_type().is_dir())
        {
            continue;
        }
        if admin_dir.join("locked").symlink_metadata().is_ok() {
            continue;
        }
        let Ok(raw_bytes) = fs::read(admin_dir.join("gitdir")) else {
            continue;
        };
        let raw_path = PathBuf::from(OsStr::from_bytes(trim_line_endings(&raw_bytes)));
        let full_gitdir = if raw_path.is_absolute() {
            raw_path
        } else {
            admin_dir.join(raw_path)
        };
        let Some(wt_dir) = full_gitdir.parent() else {
            continue;
        };
        let resolved_wt = resolve_path(wt_dir);
        if orphan_set.contains(&resolved_wt)
            && !active_set.contains(&resolved_wt)
            && !resolved_wt.exists()
        {
            let _ = fs::remove_dir_all(&admin_dir);
        }
    }
}

fn orphan_worktree_head_is_safe(
    git: &dyn GitRunner,
    worktree: &Path,
    repo: &Path,
    base_branch: &str,
) -> bool {
    let Ok(head) = git_result(git, worktree, &["rev-parse", "--verify", "--quiet", "HEAD"]) else {
        return false;
    };
    if head.code != 0 {
        return false;
    }
    if let Ok(sym) = git_result(git, worktree, &["symbolic-ref", "--quiet", "HEAD"]) {
        if sym.code == 0 {
            if let Ok(sym_ref) = std::str::from_utf8(trim_line_endings(&sym.stdout_bytes)) {
                if let Some(sub) = sym_ref.strip_prefix("refs/heads/switchyard/") {
                    if !sub.is_empty()
                        && git_result(git, repo, &["rev-parse", "--verify", "--quiet", sym_ref])
                            .is_ok_and(|res| res.code == 0)
                    {
                        return true;
                    }
                }
            }
        }
    }
    let range = format!("refs/heads/{base_branch}..HEAD");
    match git_result(git, worktree, &["rev-list", "--count", &range]) {
        Ok(out) if out.code == 0 => out.stdout.trim().parse::<u64>() == Ok(0),
        _ => false,
    }
}

fn is_stale_temp_name(name: &str) -> bool {
    name.starts_with(".tmp-")
        || name.starts_with(&format!("{REGISTRY_NAME}.tmp-"))
        || name.starts_with(&format!("{CONFIG_NAME}.tmp-"))
}

fn dir_is_empty(path: &Path) -> bool {
    match fs::read_dir(path) {
        Ok(mut entries) => entries.next().is_none(),
        Err(_) => false,
    }
}

/// Audit stack health under `switchyard.lock` and optionally repair
/// clean orphan residue when `fix` is true, under obligation SY-29.
pub fn doctor(stack: &Path, fix: bool) -> Result<DoctorReport> {
    doctor_with_options(
        stack,
        DoctorOptions {
            fix,
            prune_expired: false,
        },
    )
    .map(|outcome| outcome.report)
}

/// Audit stack health with optional `--fix` and `--prune-expired`
/// actions, under obligations SY-29 and SY-32.
pub fn doctor_with_options(stack: &Path, options: DoctorOptions) -> Result<DoctorOutcome> {
    doctor_with(stack, options, &ProcessGit, &LoopbackProber, &save_registry)
}

fn inspect_or_prune_expired_dir(
    stack: &Path,
    prune_expired: bool,
) -> Result<(Vec<String>, Vec<String>)> {
    let expired_root = stack.join(EXPIRED_DIR_NAME);
    match expired_root.symlink_metadata() {
        Err(exc) if exc.kind() == io::ErrorKind::NotFound => return Ok((Vec::new(), Vec::new())),
        Err(exc) => {
            return Err(Error::plain(format!(
                "expired quarantine path at {} cannot be inspected, {exc}",
                expired_root.display()
            )));
        }
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                return Err(Error::plain(format!(
                    "expired quarantine path at {} is not a real directory",
                    expired_root.display()
                )));
            }
        }
    }
    let mut entries: Vec<fs::DirEntry> = fs::read_dir(&expired_root)
        .map_err(|exc| {
            Error::plain(format!(
                "expired quarantine directory at {} cannot be read, {exc}",
                expired_root.display()
            ))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(|exc| {
            Error::plain(format!(
                "expired quarantine directory at {} cannot be read, {exc}",
                expired_root.display()
            ))
        })?;
    entries.sort_by_key(|entry| entry.file_name());
    if !prune_expired {
        let quarantined = entries
            .into_iter()
            .map(|entry| format!("{EXPIRED_DIR_NAME}/{}", entry.file_name().to_string_lossy()))
            .collect();
        return Ok((quarantined, Vec::new()));
    }
    let mut pruned = Vec::with_capacity(entries.len());
    for entry in entries {
        let path = entry.path();
        let meta = path.symlink_metadata().map_err(|exc| {
            Error::plain(format!(
                "quarantined entry at {} cannot be inspected, {exc}",
                path.display()
            ))
        })?;
        if meta.file_type().is_dir() && !meta.file_type().is_symlink() {
            fs::remove_dir_all(&path).map_err(|exc| {
                Error::plain(format!(
                    "quarantined directory at {} cannot be removed, {exc}",
                    path.display()
                ))
            })?;
        } else {
            fs::remove_file(&path).map_err(|exc| {
                Error::plain(format!(
                    "quarantined entry at {} cannot be removed, {exc}",
                    path.display()
                ))
            })?;
        }
        pruned.push(format!(
            "{EXPIRED_DIR_NAME}/{}",
            entry.file_name().to_string_lossy()
        ));
    }
    fs::remove_dir(&expired_root).map_err(|exc| {
        Error::plain(format!(
            "expired quarantine directory at {} cannot be removed, {exc}",
            expired_root.display()
        ))
    })?;
    if let Ok(stack_handle) = fs::File::open(stack) {
        let _ = stack_handle.sync_all();
    }
    Ok((Vec::new(), pruned))
}

fn doctor_with(
    stack: &Path,
    options: DoctorOptions,
    git: &dyn GitRunner,
    prober: &dyn PortProber,
    saver: &dyn Fn(&Path, &Registry) -> Result<()>,
) -> Result<DoctorOutcome> {
    let fix = options.fix;
    let mutating = options.fix || options.prune_expired;
    let stack = resolve_path(stack);
    let lock = locked_for_doctor(&stack, mutating)?;
    let mut data = load_registry(&stack)?;
    let config = load_config(&stack)?;
    verify_own_repo(git, &stack)?;
    let repo = stack.join(REPO_NAME);
    require_committed_head(git, &repo)?;
    let base_branch = effective_base_branch(config.as_ref());
    let base_ref = format!("refs/heads/{base_branch}");
    let base_check = git_result(git, &repo, &["rev-parse", "--verify", "--quiet", &base_ref])?;
    if base_check.code != 0 {
        return Err(Error::plain(format!(
            "base branch {base_branch} does not exist in the stack repository at {}",
            repo.display()
        )));
    }
    let mut furnishing_failures = Vec::new();
    let mut pruned_expired = Vec::new();
    if mutating {
        if let Some(held) = &lock {
            held.verify_current()?;
            if options.prune_expired {
                let (_, pruned) = inspect_or_prune_expired_dir(&stack, true)?;
                pruned_expired = pruned;
            }
            if fix {
                let instant = now_stamp();
                let claim_lines =
                    sweep_expired_claims_fs(&mut data, &stack, &instant, config.as_ref(), git)?;
                let expired_waits = sweep_expired(&mut data, &instant);
                if !claim_lines.is_empty() {
                    furnishing_failures = publish_expired_claim_sweep_only(
                        &mut data,
                        &stack,
                        &instant,
                        None,
                        &claim_lines,
                        &expired_waits,
                        config.as_ref(),
                        held,
                        git,
                        prober,
                        saver,
                    )?;
                } else if !expired_waits.is_empty() {
                    append_leavings(&stack, &instant, "expired", &expired_waits, None)?;
                    held.verify_current()?;
                    saver(&stack, &data)?;
                }
            }
        }
    }

    let mut issues: Vec<DoctorIssue> = Vec::new();
    let mut kept_branches: Vec<String> = Vec::new();
    let repo_resolved = resolve_path(&repo);
    let active_worktree_paths: BTreeSet<PathBuf> = data
        .claims
        .values()
        .map(|record| resolve_path(&stack.join(&record.worktree)))
        .collect();

    // 1. missing_worktree: active claims whose worktree directory does not exist.
    for (agent, record) in &data.claims {
        if !stack.join(&record.worktree).is_dir() {
            issues.push(DoctorIssue {
                kind: "missing_worktree".to_string(),
                target: record.worktree.clone(),
                detail: format!(
                    "active claim {agent} is missing worktree directory {}",
                    record.worktree
                ),
                fixed: false,
            });
        }
    }

    // 2. prunable_worktree: stale prunable git worktree entries for no active claim.
    let all_prunable = prunable_worktrees(git, &repo)?;
    let any_active_prunable = all_prunable
        .iter()
        .any(|wt_path| active_worktree_paths.contains(&resolve_path(wt_path)));
    let mut orphan_prunable: Vec<(String, PathBuf)> = all_prunable
        .into_iter()
        .filter_map(|wt_path| {
            let resolved = resolve_path(&wt_path);
            if resolved == repo_resolved || active_worktree_paths.contains(&resolved) {
                return None;
            }
            let target = match resolved.strip_prefix(&stack) {
                Ok(rel) => rel.to_string_lossy().into_owned(),
                Err(_) => wt_path.to_string_lossy().into_owned(),
            };
            Some((target, resolved))
        })
        .collect();
    orphan_prunable.sort_by(|a, b| a.0.cmp(&b.0));
    if !orphan_prunable.is_empty() {
        let orphan_set: BTreeSet<PathBuf> =
            orphan_prunable.iter().map(|(_, p)| p.clone()).collect();
        let remaining_prunable: BTreeSet<PathBuf> = if fix {
            if any_active_prunable {
                prune_targeted_orphan_worktrees(&repo, &orphan_set, &active_worktree_paths);
            } else {
                let _ = git_result(git, &repo, &["worktree", "prune"])?;
            }
            prunable_worktrees(git, &repo)?
                .into_iter()
                .map(|p| resolve_path(&p))
                .collect()
        } else {
            orphan_set
        };
        for (target, resolved) in orphan_prunable {
            let was_fixed = fix && !remaining_prunable.contains(&resolved);
            issues.push(DoctorIssue {
                kind: "prunable_worktree".to_string(),
                target: target.clone(),
                detail: format!("stale prunable git worktree entry for {target}"),
                fixed: was_fixed,
            });
        }
    }

    // 3. orphan_worktree_dir / dirty_orphan_worktree under <stack>/worktrees.
    let seed_files = config
        .as_ref()
        .map(|cfg| cfg.seed_files.as_slice())
        .unwrap_or(&[]);
    let worktrees_root = stack.join(WORKTREES_NAME);
    if worktrees_root.is_dir() {
        let mut entries: Vec<fs::DirEntry> = fs::read_dir(&worktrees_root)
            .map_err(|exc| {
                Error::plain(format!(
                    "worktrees directory at {} cannot be read, {exc}",
                    worktrees_root.display()
                ))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|exc| {
                Error::plain(format!(
                    "worktrees directory at {} cannot be read, {exc}",
                    worktrees_root.display()
                ))
            })?;
        entries.sort_by_key(|entry| entry.file_name());
        for entry in entries {
            let name = entry.file_name().to_string_lossy().into_owned();
            if data.claims.contains_key(&name) {
                continue;
            }
            let rel_target = format!("{WORKTREES_NAME}/{name}");
            let entry_path = entry.path();
            let Ok(meta) = entry_path.symlink_metadata() else {
                continue;
            };
            if meta.is_dir() && !meta.file_type().is_symlink() {
                if worktree_belongs_to_repo(git, &entry_path, &repo) {
                    match worktree_has_unsaved_changes(git, &stack, &entry_path, true, seed_files) {
                        Ok(false)
                            if orphan_worktree_head_is_safe(
                                git,
                                &entry_path,
                                &repo,
                                base_branch,
                            ) =>
                        {
                            let mut was_fixed = false;
                            if fix {
                                let removed = git_result(
                                    git,
                                    &repo,
                                    &[
                                        OsStr::new("worktree"),
                                        OsStr::new("remove"),
                                        OsStr::new("--force"),
                                        entry_path.as_os_str(),
                                    ],
                                )?;
                                if removed.code == 0 {
                                    was_fixed = true;
                                }
                            }
                            issues.push(DoctorIssue {
                                kind: "orphan_worktree_dir".to_string(),
                                target: rel_target.clone(),
                                detail: format!(
                                    "unclaimed clean worktree directory at {rel_target}"
                                ),
                                fixed: was_fixed,
                            });
                        }
                        Ok(false) => {
                            issues.push(DoctorIssue {
                                kind: "dirty_orphan_worktree".to_string(),
                                target: rel_target.clone(),
                                detail: format!(
                                    "unclaimed worktree directory at {rel_target} holds detached or unreferenced commits ahead of {base_branch}"
                                ),
                                fixed: false,
                            });
                        }
                        Ok(true) | Err(_) => {
                            issues.push(DoctorIssue {
                                kind: "dirty_orphan_worktree".to_string(),
                                target: rel_target.clone(),
                                detail: format!(
                                    "unclaimed worktree directory at {rel_target} holds uncommitted, untracked, or ignored changes"
                                ),
                                fixed: false,
                            });
                        }
                    }
                } else if entry_path.join(".git").symlink_metadata().is_err()
                    && dir_is_empty(&entry_path)
                {
                    let was_fixed = fix && fs::remove_dir(&entry_path).is_ok();
                    issues.push(DoctorIssue {
                        kind: "orphan_worktree_dir".to_string(),
                        target: rel_target.clone(),
                        detail: format!("unclaimed empty worktree directory at {rel_target}"),
                        fixed: was_fixed,
                    });
                } else {
                    issues.push(DoctorIssue {
                        kind: "dirty_orphan_worktree".to_string(),
                        target: rel_target.clone(),
                        detail: format!(
                            "unclaimed directory at {rel_target} holds untracked files"
                        ),
                        fixed: false,
                    });
                }
            } else {
                issues.push(DoctorIssue {
                    kind: "dirty_orphan_worktree".to_string(),
                    target: rel_target.clone(),
                    detail: format!("unclaimed entry at {rel_target}"),
                    fixed: false,
                });
            }
        }
    }

    // 4. orphan_branch (0 ahead of base_branch) vs kept_branch (> 0 ahead of base_branch).
    let checked_out_branches = if fix {
        checked_out_switchyard_branches(git, &repo)?
    } else {
        BTreeSet::new()
    };
    let refs_out = git_checked(
        git,
        &repo,
        &[
            "for-each-ref",
            "--format=%(refname)",
            "refs/heads/switchyard/",
        ],
    )?;
    let mut switchyard_branches: Vec<String> = refs_out
        .lines()
        .filter_map(|line| {
            line.trim_end_matches(&['\r', '\n'][..])
                .strip_prefix("refs/heads/")
                .map(str::to_string)
        })
        .collect();
    switchyard_branches.sort();
    let claimed_branches: BTreeSet<&str> = data
        .claims
        .values()
        .map(|record| record.branch.as_str())
        .collect();
    for short_branch in switchyard_branches {
        if claimed_branches.contains(short_branch.as_str()) {
            continue;
        }
        let full_ref = format!("refs/heads/{short_branch}");
        let rev_out = git_result(git, &repo, &["rev-parse", "--verify", "--quiet", &full_ref])?;
        if rev_out.code != 0 {
            continue;
        }
        let oid = String::from_utf8_lossy(trim_line_endings(&rev_out.stdout_bytes)).into_owned();
        let ahead = commits_ahead_of_base_oid(git, &repo, base_branch, &oid)?;
        if ahead > 0 {
            kept_branches.push(short_branch);
        } else {
            let mut was_fixed = false;
            if fix && !checked_out_branches.contains(short_branch.as_str()) {
                let deleted = git_result(git, &repo, &["update-ref", "-d", &full_ref, &oid])?;
                if deleted.code == 0 {
                    was_fixed = true;
                }
            }
            issues.push(DoctorIssue {
                kind: "orphan_branch".to_string(),
                target: short_branch.clone(),
                detail: format!(
                    "unclaimed branch {short_branch} has 0 commits ahead of {base_branch}"
                ),
                fixed: was_fixed,
            });
        }
    }

    // 5. stale_temp_file: any .tmp-* entry in <stack> while holding switchyard.lock.
    let mut stack_entries: Vec<fs::DirEntry> = fs::read_dir(&stack)
        .map_err(|exc| {
            Error::plain(format!(
                "stack directory at {} cannot be read, {exc}",
                stack.display()
            ))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(|exc| {
            Error::plain(format!(
                "stack directory at {} cannot be read, {exc}",
                stack.display()
            ))
        })?;
    stack_entries.sort_by_key(|entry| entry.file_name());
    for entry in stack_entries {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !is_stale_temp_name(&name) {
            continue;
        }
        let entry_path = entry.path();
        let mut was_fixed = false;
        if fix {
            if let Ok(meta) = entry_path.symlink_metadata() {
                let ft = meta.file_type();
                if (ft.is_file() || ft.is_symlink()) && fs::remove_file(&entry_path).is_ok() {
                    was_fixed = true;
                }
            }
        }
        issues.push(DoctorIssue {
            kind: "stale_temp_file".to_string(),
            target: name.clone(),
            detail: format!("stale temporary file {name} in stack root"),
            fixed: was_fixed,
        });
    }

    let (quarantined_worktrees, _) = inspect_or_prune_expired_dir(&stack, false)?;

    let _ = &lock;
    let fixed_count = issues.iter().filter(|issue| issue.fixed).count();
    let ok = issues.iter().all(|issue| issue.fixed);
    Ok(DoctorOutcome {
        report: DoctorReport {
            ok,
            fixed: fixed_count,
            issues,
            kept_branches,
            quarantined_worktrees,
            pruned_expired,
        },
        furnishing_failures,
    })
}

/// Renew a standing claim's lease to `now + ttl_seconds`, sweeping
/// expired claims and waits first, under obligation SY-32.
pub fn renew_claim(stack: &Path, agent: &str, ttl_seconds: i64) -> Result<RenewReport> {
    renew_claim_with(
        stack,
        agent,
        ttl_seconds,
        None,
        &ProcessGit,
        &LoopbackProber,
        &save_registry,
    )
}

/// Renew a standing claim's lease at a caller-supplied operation
/// instant (test seam mirroring `SY-22` instant pinning).
pub fn renew_claim_at(
    stack: &Path,
    agent: &str,
    ttl_seconds: i64,
    instant: &str,
) -> Result<RenewReport> {
    renew_claim_with(
        stack,
        agent,
        ttl_seconds,
        Some(instant),
        &ProcessGit,
        &LoopbackProber,
        &save_registry,
    )
}

fn renew_claim_with(
    stack: &Path,
    agent: &str,
    ttl_seconds: i64,
    explicit_instant: Option<&str>,
    git: &dyn GitRunner,
    prober: &dyn PortProber,
    saver: &dyn Fn(&Path, &Registry) -> Result<()>,
) -> Result<RenewReport> {
    let stack = resolve_path(stack);
    validate_agent_name(agent)?;
    validate_required_ttl(ttl_seconds)?;
    let (lock, mut data, config) = claim_prologue(&stack, git)?;
    let instant = match explicit_instant {
        Some(stamp) => {
            if !is_valid_timestamp(stamp) {
                return Err(Error::plain(format!(
                    "invalid operation instant {}",
                    py_repr(stamp)
                )));
            }
            stamp.to_string()
        }
        None => now_stamp(),
    };
    let just_expired = data
        .claims
        .get(agent)
        .is_some_and(|rec| claim_expired(rec, &instant));
    let claim_lines = sweep_expired_claims_fs(&mut data, &stack, &instant, config.as_ref(), git)?;
    let expired_waits = sweep_expired(&mut data, &instant);
    let failures = if !claim_lines.is_empty() {
        publish_expired_claim_sweep_only(
            &mut data,
            &stack,
            &instant,
            explicit_instant,
            &claim_lines,
            &expired_waits,
            config.as_ref(),
            &lock,
            git,
            prober,
            saver,
        )?
    } else {
        Vec::new()
    };
    let Some(existing) = data.claims.get(agent).cloned() else {
        if just_expired {
            return Err(Error::plain(format!(
                "agent {agent} holds no claim in this stack, its lease already expired"
            )));
        }
        return Err(Error::plain(format!(
            "agent {agent} holds no claim in this stack"
        )));
    };
    let expires_at = add_seconds_to_stamp(&instant, ttl_seconds)?;
    if stamp_micros(&expires_at) < stamp_micros(&existing.claimed_at) {
        return Err(Error::plain(format!(
            "cannot renew claim for {agent}, computed expires_at {expires_at} stands earlier than claimed_at {}",
            existing.claimed_at
        )));
    }
    let mut updated = existing;
    updated.expires_at = Some(expires_at.clone());
    data.claims.insert(agent.to_string(), updated.clone());
    if claim_lines.is_empty() {
        append_leavings(&stack, &instant, "expired", &expired_waits, None)?;
    }
    lock.verify_current()?;
    saver(&stack, &data)?;
    Ok(RenewReport {
        agent: agent.to_string(),
        expires_at,
        record: updated,
        furnishing_failures: failures,
    })
}

/// Inspect one agent's status read-only without sweeping expired
/// claims or waits, under obligation SY-34.
pub fn agent_status(stack: &Path, agent: &str) -> Result<AgentStatus> {
    agent_status_with(stack, agent, &ProcessGit)
}

fn agent_status_with(stack: &Path, agent: &str, git: &dyn GitRunner) -> Result<AgentStatus> {
    let stack = resolve_path(stack);
    validate_agent_name(agent)?;
    let lock = locked_for_doctor(&stack, false)?;
    let data = load_registry(&stack)?;
    let config = load_config(&stack)?;
    verify_own_repo(git, &stack)?;
    let repo = stack.join(REPO_NAME);
    require_committed_head(git, &repo)?;
    let base_branch = effective_base_branch(config.as_ref());
    let seed_files = config
        .as_ref()
        .map(|cfg| cfg.seed_files.as_slice())
        .unwrap_or(&[]);

    if let Some(record) = data.claims.get(agent).cloned() {
        let base_ref = format!("refs/heads/{base_branch}");
        let claim_ref = format!("refs/heads/{}", record.branch);
        let base_ok =
            git_result(git, &repo, &["rev-parse", "--verify", "--quiet", &base_ref])?.code == 0;
        let claim_ok = git_result(
            git,
            &repo,
            &["rev-parse", "--verify", "--quiet", &claim_ref],
        )?
        .code
            == 0;
        let ahead_commits = if base_ok && claim_ok {
            Some(commits_ahead_of_base(
                git,
                &repo,
                base_branch,
                &record.branch,
            )?)
        } else {
            None
        };
        let worktree = stack.join(&record.worktree);
        let dirty = if !worktree_belongs_to_repo(git, &worktree, &repo) {
            None
        } else {
            let sym = git_result(git, &worktree, &["symbolic-ref", "--quiet", "HEAD"])?;
            let sym_ref = std::str::from_utf8(trim_line_endings(&sym.stdout_bytes)).ok();
            if sym.code != 0 || sym_ref != Some(claim_ref.as_str()) || !claim_ok {
                Some(true)
            } else {
                Some(worktree_has_unsaved_changes(
                    git, &stack, &worktree, false, seed_files,
                )?)
            }
        };
        let _ = &lock;
        return Ok(AgentStatus {
            agent: agent.to_string(),
            status: StatusKind::Claimed,
            record: Some(record),
            wait: None,
            dirty,
            ahead_commits,
        });
    }
    if let Some(wait) = data.waits.iter().find(|w| w.agent == agent).cloned() {
        let _ = &lock;
        return Ok(AgentStatus {
            agent: agent.to_string(),
            status: StatusKind::Waiting,
            record: None,
            wait: Some(wait),
            dirty: None,
            ahead_commits: None,
        });
    }
    let _ = &lock;
    Ok(AgentStatus {
        agent: agent.to_string(),
        status: StatusKind::Absent,
        record: None,
        wait: None,
        dirty: None,
        ahead_commits: None,
    })
}

/// Cancel a pending wait for `agent` under `switchyard.lock` while
/// leaving any already-furnished live claim and worktree untouched,
/// under obligation SY-33.
pub fn cancel_wait_only(stack: &Path, agent: &str) -> Result<CancelWaitOutcome> {
    let (step, _) = poll_wait_step(stack, agent, true)?;
    Ok(match step {
        PollWaitStep::Claimed(record) => CancelWaitOutcome::Claimed(record),
        PollWaitStep::Cancelled(wait) => CancelWaitOutcome::Cancelled(wait),
        PollWaitStep::Gone => CancelWaitOutcome::Absent,
        PollWaitStep::StillWaiting => {
            unreachable!("interrupted poll_wait_step never stays waiting")
        }
    })
}

/// Execute one under-lock wakeup step of a blocking wait (`--wait --block`),
/// checking first whether `agent` already stands in `claims`, sweeping
/// expired claims and waits, and cancelling a pending wait when
/// `interrupted` is true, under obligation SY-33.
pub fn poll_wait_step(
    stack: &Path,
    agent: &str,
    interrupted: bool,
) -> Result<(PollWaitStep, Vec<FurnishingFailure>)> {
    poll_wait_step_with(
        stack,
        agent,
        interrupted,
        None,
        &ProcessGit,
        &LoopbackProber,
        &save_registry,
    )
}

fn poll_wait_step_with(
    stack: &Path,
    agent: &str,
    interrupted: bool,
    explicit_instant: Option<&str>,
    git: &dyn GitRunner,
    prober: &dyn PortProber,
    saver: &dyn Fn(&Path, &Registry) -> Result<()>,
) -> Result<(PollWaitStep, Vec<FurnishingFailure>)> {
    let stack = resolve_path(stack);
    validate_agent_name(agent)?;
    let (lock, mut data, config) = claim_prologue(&stack, git)?;
    if let Some(record) = data.claims.get(agent).cloned() {
        return Ok((PollWaitStep::Claimed(record), Vec::new()));
    }
    let instant = match explicit_instant {
        Some(stamp) => stamp.to_string(),
        None => now_stamp(),
    };
    let claim_lines = sweep_expired_claims_fs(&mut data, &stack, &instant, config.as_ref(), git)?;
    let expired_waits = sweep_expired(&mut data, &instant);
    let (furnished, spans, offers, failures) = if !claim_lines.is_empty() {
        serve_offers(
            &mut data,
            &stack,
            explicit_instant,
            config.as_ref(),
            git,
            prober,
        )?
    } else {
        (Vec::new(), BTreeMap::new(), Vec::new(), Vec::new())
    };
    if let Some(record) = data.claims.get(agent).cloned() {
        let published = (|| -> Result<()> {
            append_claim_expiries(&stack, &claim_lines)?;
            let digests =
                recover_leaving_digests(&stack, &[expired_waits.as_slice(), furnished.as_slice()]);
            append_leavings_with_digests(
                &stack,
                &instant,
                "expired",
                &expired_waits,
                None,
                &digests,
            )?;
            append_leavings_with_digests(
                &stack,
                &instant,
                "furnished",
                &furnished,
                Some(&spans),
                &digests,
            )?;
            lock.verify_current()?;
            saver(&stack, &data)?;
            Ok(())
        })();
        if let Err(exc) = published {
            return Err(rollback_offers(git, &stack, &offers, exc));
        }
        return Ok((PollWaitStep::Claimed(record), failures));
    }
    if interrupted {
        if let Some(wait) = data.waits.iter().find(|w| w.agent == agent).cloned() {
            data.waits.retain(|w| w.agent != agent);
            data.wait_claim_ttls.remove(agent);
            let published = (|| -> Result<()> {
                append_claim_expiries(&stack, &claim_lines)?;
                let digests = recover_leaving_digests(
                    &stack,
                    &[
                        expired_waits.as_slice(),
                        furnished.as_slice(),
                        std::slice::from_ref(&wait),
                    ],
                );
                append_leavings_with_digests(
                    &stack,
                    &instant,
                    "expired",
                    &expired_waits,
                    None,
                    &digests,
                )?;
                append_leavings_with_digests(
                    &stack,
                    &instant,
                    "furnished",
                    &furnished,
                    Some(&spans),
                    &digests,
                )?;
                append_leavings_with_digests(
                    &stack,
                    &instant,
                    "cancelled",
                    std::slice::from_ref(&wait),
                    None,
                    &digests,
                )?;
                lock.verify_current()?;
                saver(&stack, &data)?;
                Ok(())
            })();
            if let Err(exc) = published {
                return Err(rollback_offers(git, &stack, &offers, exc));
            }
            return Ok((PollWaitStep::Cancelled(wait), failures));
        }
        if !claim_lines.is_empty() || !expired_waits.is_empty() {
            let published = (|| -> Result<()> {
                append_claim_expiries(&stack, &claim_lines)?;
                let digests = recover_leaving_digests(
                    &stack,
                    &[expired_waits.as_slice(), furnished.as_slice()],
                );
                append_leavings_with_digests(
                    &stack,
                    &instant,
                    "expired",
                    &expired_waits,
                    None,
                    &digests,
                )?;
                append_leavings_with_digests(
                    &stack,
                    &instant,
                    "furnished",
                    &furnished,
                    Some(&spans),
                    &digests,
                )?;
                lock.verify_current()?;
                saver(&stack, &data)?;
                Ok(())
            })();
            if let Err(exc) = published {
                return Err(rollback_offers(git, &stack, &offers, exc));
            }
        }
        return Ok((PollWaitStep::Gone, failures));
    }
    if !claim_lines.is_empty() || !expired_waits.is_empty() {
        let published = (|| -> Result<()> {
            append_claim_expiries(&stack, &claim_lines)?;
            let digests =
                recover_leaving_digests(&stack, &[expired_waits.as_slice(), furnished.as_slice()]);
            append_leavings_with_digests(
                &stack,
                &instant,
                "expired",
                &expired_waits,
                None,
                &digests,
            )?;
            append_leavings_with_digests(
                &stack,
                &instant,
                "furnished",
                &furnished,
                Some(&spans),
                &digests,
            )?;
            lock.verify_current()?;
            saver(&stack, &data)?;
            Ok(())
        })();
        if let Err(exc) = published {
            return Err(rollback_offers(git, &stack, &offers, exc));
        }
    }
    if data.waits.iter().any(|w| w.agent == agent) {
        Ok((PollWaitStep::StillWaiting, failures))
    } else {
        Ok((PollWaitStep::Gone, failures))
    }
}

/// The standing waits in offer order, derived only from the
/// registry, under obligation SY-24. The list takes no lock and
/// sweeps nothing, because expiry is evaluated on access by the
/// operations that publish, and a reader changes nothing.
pub fn list_waits(stack: &Path) -> Result<Vec<Wait>> {
    let stack = resolve_path(stack);
    let data = load_registry(&stack)?;
    let _ = load_config(&stack)?;
    Ok(offer_order(&data.waits))
}

/// The offer order of obligation SY-21. Scored waits stand
/// before scoreless waits, scored waits order by score
/// descending with ties by arrival, and scoreless waits order by
/// arrival, where arrival is the order of the recorded list.
pub fn offer_order(waits: &[Wait]) -> Vec<Wait> {
    let mut scored: Vec<Wait> = waits
        .iter()
        .filter(|wait| wait.score.is_some())
        .cloned()
        .collect();
    scored.sort_by_key(|wait| std::cmp::Reverse(wait.score));
    let scoreless: Vec<Wait> = waits
        .iter()
        .filter(|wait| wait.score.is_none())
        .cloned()
        .collect();
    scored.extend(scoreless);
    scored
}

/// Return the recorded claims sorted by agent, reading nothing
/// else.
pub fn list_claims(stack: &Path) -> Result<Vec<Record>> {
    let stack = resolve_path(stack);
    let data = load_registry(&stack)?;
    let _ = load_config(&stack)?;
    Ok(data.claims.values().cloned().collect())
}

/// One declared allocation profile of obligation SY-12.
///
/// The profiles are constants of the library and of the contract,
/// declared once for every stack. They live in neither registry
/// state nor claim parameters, because the choice set is the
/// doctrine the routing prompt states, and a judge whose choices
/// change from stack to stack or from caller to caller is a judge
/// applying a doctrine nobody recorded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Profile {
    Lean,
    Standard,
    Roomy,
}

impl Profile {
    pub fn name(&self) -> &'static str {
        match self {
            Profile::Lean => "lean",
            Profile::Standard => "standard",
            Profile::Roomy => "roomy",
        }
    }

    /// The draw of the profile, in whole ranges of the recorded
    /// pool. A plain claim draws one range, as the lean profile
    /// does, while remaining different in kind, because a plain
    /// claim names no profile and none is inferred for it.
    pub fn draw(&self) -> i64 {
        match self {
            Profile::Lean => 1,
            Profile::Standard => 2,
            Profile::Roomy => 4,
        }
    }

    pub fn from_name(name: &str) -> Option<Profile> {
        PROFILES
            .iter()
            .find(|profile| profile.name() == name)
            .copied()
    }
}

/// The declared profiles, in the order the contract names them.
pub const PROFILES: [Profile; 3] = [Profile::Lean, Profile::Standard, Profile::Roomy];

/// Resolve a caller supplied profile name to a declared profile,
/// refusing a name outside the declared set the way the init
/// command refuses a pool number that is not positive.
pub fn profile_named(name: &str) -> Result<Profile> {
    Profile::from_name(name).ok_or_else(|| {
        Error::plain(format!(
            "unknown profile {name}, the declared profiles are lean and standard and roomy"
        ))
    })
}

/// The seam a model is consulted through, moving text only.
///
/// A transport receives the exact request document the library
/// built and returns the reply body as text, and the library alone
/// classifies that text under the grammar of obligation SY-16, so
/// a recorded reply and a live reply and a broken reply are all
/// judged by the one reader. The error text is the detail of the
/// failure, which the classification records only as the transport
/// class.
pub trait JudgeTransport {
    fn consult(&self, request: &str) -> std::result::Result<String, String>;
}

/// A transport that answers from recorded replies, keyed by the
/// SHA-256 digest of the exact request document.
///
/// A request with no recorded reply is a transport failure of its
/// own recorded kind, so a test that drifts from its fixtures
/// fails as a named transport event and never as a silent landing
/// on a default it did not pin.
pub struct FixtureTransport {
    replies: std::collections::BTreeMap<String, String>,
}

impl FixtureTransport {
    pub fn new(replies: std::collections::BTreeMap<String, String>) -> FixtureTransport {
        FixtureTransport { replies }
    }

    pub fn from_pairs(pairs: impl IntoIterator<Item = (String, String)>) -> FixtureTransport {
        FixtureTransport {
            replies: pairs.into_iter().collect(),
        }
    }
}

impl JudgeTransport for FixtureTransport {
    fn consult(&self, request: &str) -> std::result::Result<String, String> {
        let digest = sha256_hex(request.as_bytes());
        self.replies
            .get(&digest)
            .cloned()
            .ok_or_else(|| format!("no recorded reply for the request digest {digest}"))
    }
}

/// The SHA-256 digest of a byte string, as lowercase hex.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// The counting doctrine the routing question carries, stated in
/// so many words because a judge applies the doctrine the prompt
/// states and does not supply one left implicit.
const ROUTING_INSTRUCTIONS: &str = "The question asks the judge to choose the allocation profile for one job from its description. Count only the processes the job itself runs at the same time that each need a port of their own. A process that runs but binds no port does not count. Duration is not footprint, and urgency is not footprint, and data volume is not footprint. A database the job connects to does not count, and neither does any service the job merely talks to. Work that other agents claim for themselves does not count. Enumerations govern, so copies and shards and tenants and replicas and auxiliaries each count when each needs its own port. The lean profile is for a count of at most two. The standard profile is for a count of three to twelve. The roomy profile is for a count of more than twelve. Where the description does not determine the count, the answer is the none of these label, and a guess is a wrong answer. Answer with exactly one of the listed options.";

const ROUTING_FRAMING: &str = "A furnishing tool has been asked to size one claim from a job description.\nThe judge is to apply the counting doctrine of the question to the description below and to nothing else.\nThe answer sizes a port allocation and performs no allocation itself.";

const ROUTING_CLOSING: &str = "The labels are lean and standard and roomy and other. Lean covers a count of at most two, standard covers a count of three to twelve, and roomy covers a count of more than twelve, and other is the answer where the description does not determine the count.";

/// The state text of a routing request, a pure function of the
/// description and of nothing else. No agent name and no stack
/// fact and no pool state enter it, so the same description always
/// builds the same state and the digest in the routing log
/// identifies the judged bytes exactly.
fn routing_state(description: &str) -> String {
    format!("{ROUTING_FRAMING}\n\n{description}\n\n{ROUTING_CLOSING}")
}

/// Build the exact request document a routed claim hands to a
/// transport, as one canonical JSON line naming the pinned model.
pub fn routing_request(description: &str) -> String {
    let mut criteria = serde_json::Map::new();
    criteria.insert(
        "lean".to_string(),
        "The job runs at most two processes at the same time that each need a port of their own."
            .into(),
    );
    criteria.insert(
        "other".to_string(),
        "None of the listed options is the correct decision, because the description leaves the count undetermined."
            .into(),
    );
    criteria.insert(
        "roomy".to_string(),
        "The job runs more than twelve processes at the same time that each need a port of their own."
            .into(),
    );
    criteria.insert(
        "standard".to_string(),
        "The job runs three to twelve processes at the same time that each need a port of their own."
            .into(),
    );
    let mut question = serde_json::Map::new();
    question.insert("criteria".to_string(), criteria.into());
    question.insert("instructions".to_string(), ROUTING_INSTRUCTIONS.into());
    question.insert("type".to_string(), "choice".into());
    let mut questions = serde_json::Map::new();
    questions.insert(ROUTING_QUESTION.to_string(), question.into());
    let mut document = serde_json::Map::new();
    document.insert("model".to_string(), ROUTING_MODEL.into());
    document.insert("questions".to_string(), questions.into());
    document.insert("state".to_string(), routing_state(description).into());
    serde_json::to_string(&serde_json::Value::Object(document)).unwrap()
}

fn jval_f64(value: &JVal) -> Option<f64> {
    match value {
        JVal::Int(number) => Some(*number as f64),
        JVal::UInt(number) => Some(*number as f64),
        JVal::Float(number) if number.is_finite() => Some(*number),
        _ => None,
    }
}

/// What a reply body classifies as under the grammar of SY-16.
enum Consultation {
    Verdict(Profile, f64),
    LowConfidence(Profile, f64),
    Abstention(f64),
    Silence,
    Malformed,
}

/// The outcome of the reply grammar walk the two classifiers
/// share, before either maps it onto its own shapes: the reply
/// stood silent, or it stood malformed, or it chose one of the
/// labels with the confidence its probabilities carry for it.
enum ChoiceWalk {
    Silence,
    Malformed,
    Chosen(String, f64),
}

/// Walk one reply body under the grammar of obligation SY-16,
/// for the question and the label set the caller names. The
/// walk returns silence on an empty body and on a document
/// carrying no answer for the question, and malformed on a
/// document that does not parse, on a repeated key, on an
/// answer that is not an object, on a choice outside the label
/// set, on a probabilities object carrying anything but exactly
/// the labels, and on a probability outside the range 0 to 1.
/// The confidence of a choice is the probability of the chosen
/// label read from the probabilities map, and a confidence field
/// the reply also carries is never read, because the wire
/// evidence recorded in the Round 3 amendment preamble shows it
/// is a separate measurement.
fn classify_choice(body: &str, question: &str, labels: &[&str]) -> ChoiceWalk {
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return ChoiceWalk::Silence;
    }
    let data: JVal = match serde_json::from_str(trimmed) {
        Ok(value) => value,
        Err(_) => return ChoiceWalk::Malformed,
    };
    if first_duplicate_key(&data).is_some() {
        return ChoiceWalk::Malformed;
    }
    let entry = match data
        .get("answers")
        .and_then(|answers| answers.get(question))
    {
        Some(entry) => entry,
        None => return ChoiceWalk::Silence,
    };
    if !matches!(entry, JVal::Obj(_)) {
        return ChoiceWalk::Malformed;
    }
    let choice = match entry.get("choice").and_then(JVal::as_str) {
        Some(choice) if labels.contains(&choice) => choice.to_string(),
        _ => return ChoiceWalk::Malformed,
    };
    let probabilities = match entry.get("probabilities") {
        Some(probabilities @ JVal::Obj(pairs)) if exact_keys(pairs, labels) => probabilities,
        _ => return ChoiceWalk::Malformed,
    };
    let mut confidence = 0.0_f64;
    for label in labels {
        match probabilities.get(label).and_then(jval_f64) {
            Some(number) if (0.0..=1.0).contains(&number) => {
                if *label == choice {
                    confidence = number;
                }
            }
            _ => return ChoiceWalk::Malformed,
        }
    }
    ChoiceWalk::Chosen(choice, confidence)
}

/// Classify one reply body.
fn classify_reply(body: &str) -> Consultation {
    match classify_choice(body, ROUTING_QUESTION, &VERDICT_LABELS) {
        ChoiceWalk::Silence => Consultation::Silence,
        ChoiceWalk::Malformed => Consultation::Malformed,
        ChoiceWalk::Chosen(choice, confidence) => {
            if choice == "other" {
                Consultation::Abstention(confidence)
            } else {
                let profile = Profile::from_name(&choice).unwrap();
                if confidence >= LOW_CONFIDENCE_THRESHOLD {
                    Consultation::Verdict(profile, confidence)
                } else {
                    Consultation::LowConfidence(profile, confidence)
                }
            }
        }
    }
}

/// Refuse a description no consultation may read, an empty or all
/// whitespace text or one past the stated bound, before any
/// consultation and before any allocation.
fn validate_description(description: &str) -> Result<()> {
    if description.trim().is_empty() {
        return Err(Error::plain("the job description is empty"));
    }
    if description.len() > DESCRIPTION_MAX_BYTES {
        return Err(Error::plain(format!(
            "the job description is past the bound of {DESCRIPTION_MAX_BYTES} bytes"
        )));
    }
    Ok(())
}

/// The fallback vocabulary the routing log records, of
/// obligations SY-14 and SY-15, typed so the classes the log may
/// carry are checked by the compiler rather than spelled as bare
/// strings at each site that records one. The name of a class is
/// the word the log carries for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fallback {
    None,
    LowConfidence,
    Abstention,
    Silence,
    Malformed,
    Transport,
    NoTransport,
    NoConsultation,
}

impl Fallback {
    fn name(&self) -> &'static str {
        match self {
            Fallback::None => "none",
            Fallback::LowConfidence => "low confidence",
            Fallback::Abstention => "abstention",
            Fallback::Silence => "silence",
            Fallback::Malformed => "malformed",
            Fallback::Transport => "transport",
            Fallback::NoTransport => "no transport",
            Fallback::NoConsultation => "no consultation",
        }
    }
}

/// Append one built log line to the log under the stack,
/// opening the log with create and append, writing the line
/// and its newline in two writes, and mapping an open failure
/// and a write failure to the refusals the log's own name
/// speaks. The routing log of obligation SY-15 and the queue
/// log of obligation SY-23 share this one mechanism, and the
/// two logs differ only in the fields their lines carry,
/// which each line builds for itself before it calls here.
fn append_log_line(
    stack: &Path,
    fields: serde_json::Map<String, serde_json::Value>,
    log_name: &str,
    prose_name: &str,
) -> Result<()> {
    let text = serde_json::Value::Object(fields);
    let path = stack.join(log_name);
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .map_err(|exc| {
            Error::plain(format!(
                "the {prose_name} log at {} cannot be opened, {exc}",
                path.display()
            ))
        })?;
    file.write_all(text.to_string().as_bytes())
        .and_then(|()| file.write_all(b"\n"))
        .map_err(|exc| {
            Error::plain(format!(
                "the {prose_name} log at {} cannot be written, {exc}",
                path.display()
            ))
        })
}

/// One line of the routing log of obligation SY-15, carrying the
/// fields that obligation names and no others.
struct RoutingLine {
    agent: String,
    description: String,
    model: Option<String>,
    verdict: Option<String>,
    confidence: Option<f64>,
    fallback: Fallback,
    allocated: Option<String>,
    refusal: Option<String>,
}

impl RoutingLine {
    /// A line for one routed claim, standing with the fields
    /// every outcome shares and the outcome fields at their null
    /// defaults, for the caller to fill with the outcome it
    /// records.
    fn new(agent: &str, description: &str, model: Option<String>) -> RoutingLine {
        RoutingLine {
            agent: agent.to_string(),
            description: description.to_string(),
            model,
            verdict: None,
            confidence: None,
            fallback: Fallback::None,
            allocated: None,
            refusal: None,
        }
    }

    /// A line for one routed claim whose consultation stands
    /// behind it, standing with the consultation's verdict and
    /// confidence and fallback filled, for the caller to add the
    /// one outcome field its own seat records.
    fn from_consultation(
        agent: &str,
        description: &str,
        model: Option<String>,
        verdict: Option<String>,
        confidence: Option<f64>,
        fallback: Fallback,
    ) -> RoutingLine {
        let mut line = RoutingLine::new(agent, description, model);
        line.verdict = verdict;
        line.confidence = confidence;
        line.fallback = fallback;
        line
    }

    fn append(&self, stack: &Path) -> Result<()> {
        append_log_line(stack, self.fields(), ROUTING_LOG_NAME, "routing")
    }

    fn fields(&self) -> serde_json::Map<String, serde_json::Value> {
        let mut line = serde_json::Map::new();
        line.insert("agent".to_string(), self.agent.clone().into());
        line.insert(
            "allocated".to_string(),
            match &self.allocated {
                Some(profile) => profile.clone().into(),
                None => serde_json::Value::Null,
            },
        );
        line.insert("at".to_string(), now_stamp().into());
        line.insert(
            "confidence".to_string(),
            match self.confidence {
                Some(number) => serde_json::json!(number),
                None => serde_json::Value::Null,
            },
        );
        line.insert(
            "description_bytes".to_string(),
            (self.description.len() as i64).into(),
        );
        line.insert(
            "description_sha256".to_string(),
            sha256_hex(self.description.as_bytes()).into(),
        );
        line.insert("fallback".to_string(), self.fallback.name().into());
        line.insert(
            "model".to_string(),
            match &self.model {
                Some(model) => model.clone().into(),
                None => serde_json::Value::Null,
            },
        );
        line.insert(
            "refusal".to_string(),
            match &self.refusal {
                Some(class) => class.clone().into(),
                None => serde_json::Value::Null,
            },
        );
        line.insert(
            "verdict".to_string(),
            match &self.verdict {
                Some(label) => label.clone().into(),
                None => serde_json::Value::Null,
            },
        );
        line
    }
}

/// One line of the queue log of obligation SY-23, carrying the
/// fields that obligation names and no others. The log is
/// evidence, not state, and no command reads it to decide
/// anything.
struct QueueLine {
    at: String,
    kind: &'static str,
    agent: String,
    profile: String,
    request_sha256: Option<String>,
    request_bytes: Option<usize>,
    score: Option<i64>,
    confidence: Option<f64>,
    model: Option<String>,
    fallback: String,
    ports: Option<(i64, i64)>,
}

impl QueueLine {
    /// A line for one wait leaving or joining, carrying the
    /// wait's own recorded fields. A joining line carries the
    /// digest of the scoring request the library built for the
    /// wait, and a leaving line leaves the digest fields to the
    /// caller to recover from the wait's joining line, because
    /// the vignette the request was built from no longer stands
    /// when the wait leaves.
    fn for_wait(at: &str, kind: &'static str, wait: &Wait) -> QueueLine {
        QueueLine {
            at: at.to_string(),
            kind,
            agent: wait.agent.clone(),
            profile: wait.profile.clone(),
            request_sha256: None,
            request_bytes: None,
            score: wait.score,
            confidence: wait.confidence,
            model: wait.model.clone(),
            fallback: wait.fallback.clone(),
            ports: None,
        }
    }

    fn append(&self, stack: &Path) -> Result<()> {
        append_log_line(stack, self.fields(), QUEUE_LOG_NAME, "queue")
    }

    fn fields(&self) -> serde_json::Map<String, serde_json::Value> {
        let mut line = serde_json::Map::new();
        line.insert("agent".to_string(), self.agent.clone().into());
        line.insert("at".to_string(), self.at.clone().into());
        line.insert(
            "confidence".to_string(),
            match self.confidence {
                Some(number) => serde_json::json!(number),
                None => serde_json::Value::Null,
            },
        );
        line.insert("fallback".to_string(), self.fallback.clone().into());
        line.insert("kind".to_string(), self.kind.into());
        line.insert(
            "model".to_string(),
            match &self.model {
                Some(model) => model.clone().into(),
                None => serde_json::Value::Null,
            },
        );
        line.insert(
            "ports".to_string(),
            match self.ports {
                Some((start, end)) => serde_json::json!([start, end]),
                None => serde_json::Value::Null,
            },
        );
        line.insert("profile".to_string(), self.profile.clone().into());
        line.insert(
            "request_bytes".to_string(),
            match self.request_bytes {
                Some(count) => (count as i64).into(),
                None => serde_json::Value::Null,
            },
        );
        line.insert(
            "request_sha256".to_string(),
            match &self.request_sha256 {
                Some(digest) => digest.clone().into(),
                None => serde_json::Value::Null,
            },
        );
        line.insert(
            "score".to_string(),
            match self.score {
                Some(level) => level.into(),
                None => serde_json::Value::Null,
            },
        );
        line
    }
}

/// The width of one chunk of the backwards scan of the queue
/// log, in bytes.
const QUEUE_SCAN_CHUNK: u64 = 64 * 1024;

/// The digest and byte count each standing wait's joining line
/// recorded in the queue log, keyed by agent, best effort. A
/// leaving line carries the digest of the exact scoring request
/// bytes the library built for the wait, and the registry record
/// carries no digest, so a leaving operation recovers the pair
/// from the wait's own joining line. Reading the log to complete
/// a later evidence line decides nothing, because no allocation
/// and no refusal and no ordering and no expiry ever consults
/// it, and where the log or the joining line does not stand the
/// leaving line carries the digest fields as null rather than a
/// fabricated digest.
///
/// The recovery scans the log backwards in chunks and decides
/// only the agents the caller names, stopping as soon as each
/// of them stands decided, so its cost runs with the distance
/// back to the furthest joining line of a leaving wait and not
/// with the size of the log. Scanning backwards settles the same
/// outcomes a forward scan settled, because the nearest line to
/// the end that can decide an agent is the last line a forward
/// scan would have let stand for it. The scan reads bytes rather
/// than a string, and a line carrying invalid UTF-8 is skipped
/// where a whole string read would have failed closed to an
/// empty map; the difference reaches only the digest fields of
/// a leaving line, which decide nothing, and the library's own
/// writer never produces such a line.
fn queued_digests(stack: &Path, wanted: &BTreeSet<&str>) -> BTreeMap<String, (String, usize)> {
    let mut digests: BTreeMap<String, (String, usize)> = BTreeMap::new();
    if wanted.is_empty() {
        return digests;
    }
    let path = stack.join(QUEUE_LOG_NAME);
    let Ok(mut file) = fs::File::open(&path) else {
        return digests;
    };
    let Ok(metadata) = file.metadata() else {
        return digests;
    };
    let mut decided: BTreeSet<String> = BTreeSet::new();
    let mut position = metadata.len();
    let mut head: Vec<u8> = Vec::new();
    while position > 0 && decided.len() < wanted.len() {
        let start = position.saturating_sub(QUEUE_SCAN_CHUNK);
        if file.seek(SeekFrom::Start(start)).is_err() {
            return digests;
        }
        let mut region = vec![0_u8; (position - start) as usize];
        if file.read_exact(&mut region).is_err() {
            return digests;
        }
        region.extend_from_slice(&head);
        position = start;
        let mut lines: Vec<&[u8]> = region.split(|byte| *byte == b'\n').collect();
        head = if position == 0 {
            Vec::new()
        } else {
            lines.remove(0).to_vec()
        };
        for line in lines.iter().rev() {
            if decided.len() == wanted.len() {
                break;
            }
            decide_queue_line(line, wanted, &mut decided, &mut digests);
        }
    }
    digests
}

/// Decide one named agent's digest pair from one queue log
/// line, where the scan reads the log backwards and the line is
/// the nearest to the end that can decide the agent. A queued
/// line carrying both the digest and the byte count decides
/// with that pair, a line of any other kind decides that the
/// pair stands gone, and a queued line missing either field, a
/// line with no kind, and a line that does not parse decide
/// nothing, each the outcome the forward scan settled.
fn decide_queue_line(
    line: &[u8],
    wanted: &BTreeSet<&str>,
    decided: &mut BTreeSet<String>,
    digests: &mut BTreeMap<String, (String, usize)>,
) {
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(line) else {
        return;
    };
    let Some(agent) = value.get("agent").and_then(|field| field.as_str()) else {
        return;
    };
    if !wanted.contains(agent) || decided.contains(agent) {
        return;
    }
    match value.get("kind").and_then(|field| field.as_str()) {
        Some("queued") => {
            let digest = value
                .get("request_sha256")
                .and_then(|field| field.as_str())
                .map(str::to_string);
            let bytes = value
                .get("request_bytes")
                .and_then(|field| field.as_u64())
                .map(|count| count as usize);
            if let (Some(digest), Some(bytes)) = (digest, bytes) {
                digests.insert(agent.to_string(), (digest, bytes));
                decided.insert(agent.to_string());
            }
        }
        Some(_) => {
            decided.insert(agent.to_string());
        }
        None => {}
    }
}

/// Recover the request digest pairs of every leaving wait of
/// one act in one backwards scan of the queue log, over the
/// union of the act's leaving lists. The recovery decides each
/// agent on its own, from the line nearest the end of the log
/// that can decide it, so the union scan answers the same pair
/// for an agent as the scan of that agent's own list answers.
/// The lists of one act never name one agent twice: the expired
/// list is the partition fn sweep_expired removed from the
/// registry before fn serve_offers drew the furnished list from
/// the waits that remained, and a cancelled wait stands in no
/// other list of its act, so no leaving line an earlier append
/// of the act writes can decide a later list's agent.
fn recover_leaving_digests(stack: &Path, lists: &[&[Wait]]) -> BTreeMap<String, (String, usize)> {
    let wanted: BTreeSet<&str> = lists
        .iter()
        .flat_map(|list| list.iter().map(|wait| wait.agent.as_str()))
        .collect();
    queued_digests(stack, &wanted)
}

/// Append the leaving lines of one locked act to the queue log,
/// in the order the waits stand in the given list, carrying the
/// furnished span where the act furnished the wait and each
/// wait's request digest pair from the recovered map the act
/// hands in, recovered once for the whole act by
/// fn recover_leaving_digests.
fn append_leavings_with_digests(
    stack: &Path,
    at: &str,
    kind: &'static str,
    waits: &[Wait],
    furnished_spans: Option<&BTreeMap<String, (i64, i64)>>,
    digests: &BTreeMap<String, (String, usize)>,
) -> Result<()> {
    if waits.is_empty() {
        return Ok(());
    }
    for wait in waits {
        let mut line = QueueLine::for_wait(at, kind, wait);
        if let Some((digest, bytes)) = digests.get(&wait.agent) {
            line.request_sha256 = Some(digest.clone());
            line.request_bytes = Some(*bytes);
        }
        if let Some(spans) = furnished_spans {
            line.ports = spans.get(&wait.agent).copied();
        }
        line.append(stack)?;
    }
    Ok(())
}

/// Append the leaving lines of one locked act to the queue log,
/// in the order the waits stand in the given list, recovering
/// each wait's request digest from its joining line and carrying
/// the furnished span where the act furnished the wait. The
/// recovering form serves the acts that append one list; an act
/// appending more than one list recovers once over the union of
/// its lists through fn recover_leaving_digests and appends
/// through fn append_leavings_with_digests.
fn append_leavings(
    stack: &Path,
    at: &str,
    kind: &'static str,
    waits: &[Wait],
    furnished_spans: Option<&BTreeMap<String, (i64, i64)>>,
) -> Result<()> {
    if waits.is_empty() {
        return Ok(());
    }
    let wanted: BTreeSet<&str> = waits.iter().map(|wait| wait.agent.as_str()).collect();
    let digests = queued_digests(stack, &wanted);
    append_leavings_with_digests(stack, at, kind, waits, furnished_spans, &digests)
}

/// Settle the profile of a routed claim from its consultation, in
/// the second phase of the envelope of obligation SY-13, outside
/// the stack lock. Returns the settled profile and the verdict
/// label and the confidence and the fallback class the routing log
/// records, where the fallback is Fallback::None exactly when the
/// verdict decided.
fn settle(
    description: &str,
    default_profile: Profile,
    transport: Option<&dyn JudgeTransport>,
) -> (Profile, Option<String>, Option<f64>, Fallback) {
    let transport = match transport {
        None => return (default_profile, None, None, Fallback::NoTransport),
        Some(transport) => transport,
    };
    let request = routing_request(description);
    let body = match transport.consult(&request) {
        Ok(body) => body,
        Err(_) => return (default_profile, None, None, Fallback::Transport),
    };
    match classify_reply(&body) {
        Consultation::Verdict(profile, confidence) => (
            profile,
            Some(profile.name().to_string()),
            Some(confidence),
            Fallback::None,
        ),
        Consultation::LowConfidence(profile, confidence) => (
            default_profile,
            Some(profile.name().to_string()),
            Some(confidence),
            Fallback::LowConfidence,
        ),
        Consultation::Abstention(confidence) => (
            default_profile,
            Some("other".to_string()),
            Some(confidence),
            Fallback::Abstention,
        ),
        Consultation::Silence => (default_profile, None, None, Fallback::Silence),
        Consultation::Malformed => (default_profile, None, None, Fallback::Malformed),
    }
}

/// The scoring question of obligation SY-20, which the same
/// judge command answers beside the routing question, the two
/// distinguished by the request document each receives.
pub const SCORING_QUESTION: &str = "score";

/// The eleven declared labels of the scoring question, the ten
/// score levels and the no score label the grammar of SY-20
/// names.
pub const SCORE_LABELS: [&str; 11] = ["1", "2", "3", "4", "5", "6", "7", "8", "9", "10", "other"];

const SCORING_INSTRUCTIONS: &str = "The question asks the judge to score one waiting request for preference when port ranges free up, on a scale of ten levels where the tenth is the strongest preference the scale states. Score from the counted facts and nothing else. A request whose draw can be met only by a long run of ranges that rarely stands free scores toward the top. A request whose draw the next small release can furnish scores toward the bottom. The more requests already waiting for the same draw, the higher this request scores. A request carrying a wait bound scores higher as its bound runs shorter against the number already waiting. The description may raise or lower the score only through facts it states as numerals, and a quality the description merely evokes is not a fact and moves the score not at all. Where the counted facts do not determine a preference, the answer is the no score label, and a guess is a wrong answer. The score was taken when the request joined the queue and measures contention at that moment. Answer with exactly one of the listed options.";

const SCORING_FRAMING: &str = "A furnishing tool holds a queue of requests waiting for port ranges.\nThe judge is to score the one waiting request the counted facts below describe, for preference when ranges free up, applying the doctrine of the question to those facts and to nothing else.\nThe score orders the queue and performs no allocation itself.";

const SCORING_CLOSING: &str = "The labels are 1 and 2 and 3 and 4 and 5 and 6 and 7 and 8 and 9 and 10 and other. The levels run from the weakest preference at 1 to the strongest at 10, and other is the no score label, the answer where the counted facts do not determine a preference.";

/// The state text of one scoring request, the vignette of
/// obligation SY-20. The text is a pure function of the settled
/// profile, the waits already standing, the free runs of the
/// pool, the wait bound, and the description, and of nothing
/// else, so no agent name and no stack path and no standing
/// claim and no earlier score ever enters a request.
fn scoring_state(
    settled: &str,
    draw: i64,
    standing: &[Wait],
    runs: &[i64],
    wait_for: Option<i64>,
    description: Option<&str>,
) -> String {
    let mut count_one = 0;
    let mut count_two = 0;
    let mut count_four = 0;
    for wait in standing {
        match settled_draw(&wait.profile) {
            1 => count_one += 1,
            2 => count_two += 1,
            _ => count_four += 1,
        }
    }
    let runs_text = if runs.is_empty() {
        "No run stands free in the pool.".to_string()
    } else {
        let listed: Vec<String> = runs.iter().map(i64::to_string).collect();
        format!(
            "The free runs standing in the pool, in ranges, are {}.",
            listed.join(" and ")
        )
    };
    let bound_text = match wait_for {
        Some(bound) => format!("The request carries a wait bound of {bound} seconds."),
        None => "The request carries no wait bound.".to_string(),
    };
    let description_text = match description {
        Some(text) => text.to_string(),
        None => {
            "The request carries no description and stands on its counted facts alone.".to_string()
        }
    };
    format!(
        "{SCORING_FRAMING}\n\nThe request that waits settled on the {settled} profile, a draw of {draw} ranges.\nWaits already standing, {}. Standing for a draw of 1 range, {count_one}. Standing for a draw of 2 ranges, {count_two}. Standing for a draw of 4 ranges, {count_four}.\n{runs_text}\n{bound_text}\n\n{description_text}\n\n{SCORING_CLOSING}",
        standing.len()
    )
}

/// Build the scoring request document for one waiting claim, in
/// the shape of the routing request document, pinning the model
/// of obligation SY-20 and carrying the vignette as its state.
pub fn scoring_request(
    settled: &str,
    draw: i64,
    standing: &[Wait],
    runs: &[i64],
    wait_for: Option<i64>,
    description: Option<&str>,
) -> String {
    let criteria_text = [
        ("1", "The bottom of the scale, a request the next small release can furnish, standing under no contention worth the name."),
        ("2", "The bottom band, a request a small release can furnish, standing under light contention."),
        ("3", "The top of the bottom band, a request a modest release can furnish, standing under some contention."),
        ("4", "The bottom of the middle band, a request whose draw wants more than the next small release, standing under ordinary contention."),
        ("5", "The middle of the scale, a request whose draw and contention stand in balance."),
        ("6", "The middle band, a request whose draw or whose contention stands above the ordinary."),
        ("7", "The top of the middle band, a request whose draw is hard to furnish or whose contention stands heavy."),
        ("8", "The bottom of the top band, a request whose draw only a long run can furnish, or one standing under heavy contention."),
        ("9", "The top band, a request whose draw rarely stands free, standing under heavy contention."),
        ("10", "The strongest preference the scale states, a request whose draw can be met only by a long run that rarely stands free, standing under the heaviest contention."),
        ("other", "The no score label, the answer where the counted facts leave the preference undetermined."),
    ];
    let mut criteria = serde_json::Map::new();
    for (label, text) in criteria_text {
        criteria.insert(label.to_string(), text.into());
    }
    let mut question = serde_json::Map::new();
    question.insert("criteria".to_string(), criteria.into());
    question.insert("instructions".to_string(), SCORING_INSTRUCTIONS.into());
    question.insert("type".to_string(), "choice".into());
    let mut questions = serde_json::Map::new();
    questions.insert(SCORING_QUESTION.to_string(), question.into());
    let mut document = serde_json::Map::new();
    document.insert("model".to_string(), ROUTING_MODEL.into());
    document.insert("questions".to_string(), questions.into());
    document.insert(
        "state".to_string(),
        scoring_state(settled, draw, standing, runs, wait_for, description).into(),
    );
    serde_json::to_string(&serde_json::Value::Object(document)).unwrap()
}

/// What a scoring reply body classifies as under the grammar of
/// SY-20.
enum ScoreConsultation {
    Score(i64, f64),
    LowConfidence,
    Abstention,
    Silence,
    Malformed,
}

/// Classify one scoring reply body. The grammar is the routing
/// grammar's, one JSON object carrying one answer for the
/// scoring question, whose choice names one of the eleven
/// declared labels and whose probabilities carry exactly those
/// eleven labels each standing in the range 0 to 1.
fn classify_score(body: &str) -> ScoreConsultation {
    match classify_choice(body, SCORING_QUESTION, &SCORE_LABELS) {
        ChoiceWalk::Silence => ScoreConsultation::Silence,
        ChoiceWalk::Malformed => ScoreConsultation::Malformed,
        ChoiceWalk::Chosen(choice, confidence) => {
            if choice == "other" {
                ScoreConsultation::Abstention
            } else if confidence >= LOW_CONFIDENCE_THRESHOLD {
                ScoreConsultation::Score(choice.parse().unwrap(), confidence)
            } else {
                ScoreConsultation::LowConfidence
            }
        }
    }
}

/// The outcome of the one scoring consultation of a wait, the
/// score and its confidence where one stands and the fallback
/// class of obligation SY-20 where none does, carried as the
/// typed class so the word a wait records is spelled once, at
/// the class's own seat (SY-A29).
struct ScoreOutcome {
    score: Option<i64>,
    confidence: Option<f64>,
    fallback: Fallback,
    model: Option<String>,
}

/// Score one waiting claim through the transport seam of
/// obligation SY-16, outside the stack lock. With no transport
/// configured the wait records no score under the no transport
/// class and carries a null model name, and every fallback class
/// leaves the wait scoreless.
fn settle_score(transport: Option<&dyn JudgeTransport>, request: &str) -> ScoreOutcome {
    let transport = match transport {
        None => {
            return ScoreOutcome {
                score: None,
                confidence: None,
                fallback: Fallback::NoTransport,
                model: None,
            }
        }
        Some(transport) => transport,
    };
    let model = Some(ROUTING_MODEL.to_string());
    let body = match transport.consult(request) {
        Ok(body) => body,
        Err(_) => {
            return ScoreOutcome {
                score: None,
                confidence: None,
                fallback: Fallback::Transport,
                model,
            }
        }
    };
    match classify_score(&body) {
        ScoreConsultation::Score(level, confidence) => ScoreOutcome {
            score: Some(level),
            confidence: Some(confidence),
            fallback: Fallback::None,
            model,
        },
        ScoreConsultation::LowConfidence => ScoreOutcome {
            score: None,
            confidence: None,
            fallback: Fallback::LowConfidence,
            model,
        },
        ScoreConsultation::Abstention => ScoreOutcome {
            score: None,
            confidence: None,
            fallback: Fallback::Abstention,
            model,
        },
        ScoreConsultation::Silence => ScoreOutcome {
            score: None,
            confidence: None,
            fallback: Fallback::Silence,
            model,
        },
        ScoreConsultation::Malformed => ScoreOutcome {
            score: None,
            confidence: None,
            fallback: Fallback::Malformed,
            model,
        },
    }
}

/// Allocate a claim under a named declared profile, with no
/// consultation at all, by the same path a plain claim takes with
/// the draw of the profile.
pub fn claim_profile(stack: &Path, agent: &str, profile: Profile) -> Result<Record> {
    claim_profile_with(stack, agent, profile, &ProcessGit, &save_registry)
}

/// Allocate a profiled claim with per-call options such as
/// `--probe-ports`, under obligation SY-30.
pub fn claim_profile_with_options(
    stack: &Path,
    agent: &str,
    profile: Profile,
    options: ClaimOptions,
) -> Result<Record> {
    claim_profile_with_prober(stack, agent, profile, options, &LoopbackProber)
}

/// Allocate a profiled claim with per-call `probe_ports` and lease
/// `ttl` options, returning any `SY-25` furnishing failures from a
/// lazy expired-claim sweep alongside the allocated `Record`.
pub fn claim_profile_with_call_options(
    stack: &Path,
    agent: &str,
    profile: Profile,
    options: ClaimCallOptions,
) -> Result<(Record, Vec<FurnishingFailure>)> {
    claim_profile_with_call_full(
        stack,
        agent,
        profile,
        options,
        &ProcessGit,
        &LoopbackProber,
        &save_registry,
    )
}

/// Allocate a profiled claim with an explicit `PortProber` seam, under
/// obligation SY-30.
pub fn claim_profile_with_prober(
    stack: &Path,
    agent: &str,
    profile: Profile,
    options: ClaimOptions,
    prober: &dyn PortProber,
) -> Result<Record> {
    claim_profile_with_full(
        stack,
        agent,
        profile,
        options,
        &ProcessGit,
        prober,
        &save_registry,
    )
}

fn claim_profile_with(
    stack: &Path,
    agent: &str,
    profile: Profile,
    git: &dyn GitRunner,
    saver: &dyn Fn(&Path, &Registry) -> Result<()>,
) -> Result<Record> {
    claim_profile_with_full(
        stack,
        agent,
        profile,
        ClaimOptions::default(),
        git,
        &LoopbackProber,
        saver,
    )
}

fn claim_profile_with_full(
    stack: &Path,
    agent: &str,
    profile: Profile,
    options: ClaimOptions,
    git: &dyn GitRunner,
    prober: &dyn PortProber,
    saver: &dyn Fn(&Path, &Registry) -> Result<()>,
) -> Result<Record> {
    claim_profile_with_call_full(stack, agent, profile, options.into(), git, prober, saver)
        .map(|(rec, _)| rec)
}

fn claim_profile_with_call_full(
    stack: &Path,
    agent: &str,
    profile: Profile,
    options: ClaimCallOptions,
    git: &dyn GitRunner,
    prober: &dyn PortProber,
    saver: &dyn Fn(&Path, &Registry) -> Result<()>,
) -> Result<(Record, Vec<FurnishingFailure>)> {
    claim_call_core(stack, agent, profile.draw(), options, git, prober, saver)
}

/// Allocate a claim whose profile a model settles from a job
/// description, inside the three phase envelope of obligation
/// SY-13.
///
/// The first phase settles every refusal that does not depend on
/// the verdict under the stack lock and spends no call. The
/// consultation then takes place outside the lock, on the
/// description alone. The third phase takes the lock again and
/// checks the settled profile furnishable against the registry as
/// it then stands, and a verdict naming a profile that cannot be
/// furnished refuses naming the profile, because the declared
/// default is the landing for a consultation that failed to decide
/// and never for a stack that failed to furnish.
pub fn claim_routed(
    stack: &Path,
    agent: &str,
    description: &str,
    default_profile: Profile,
    transport: Option<&dyn JudgeTransport>,
) -> Result<Record> {
    claim_routed_with(
        stack,
        agent,
        description,
        default_profile,
        transport,
        &ProcessGit,
        &save_registry,
    )
}

/// Allocate a routed claim with per-call options such as
/// `--probe-ports`, under obligation SY-30.
pub fn claim_routed_with_options(
    stack: &Path,
    agent: &str,
    description: &str,
    default_profile: Profile,
    transport: Option<&dyn JudgeTransport>,
    options: ClaimOptions,
) -> Result<Record> {
    claim_routed_with_full(
        stack,
        agent,
        description,
        default_profile,
        transport,
        options,
        &ProcessGit,
        &LoopbackProber,
        &save_registry,
    )
}

/// Allocate a routed claim with per-call `probe_ports` and lease
/// `ttl` options, returning any `SY-25` furnishing failures from a
/// lazy expired-claim sweep alongside the allocated `Record`.
pub fn claim_routed_with_call_options(
    stack: &Path,
    agent: &str,
    description: &str,
    default_profile: Profile,
    transport: Option<&dyn JudgeTransport>,
    options: ClaimCallOptions,
) -> Result<(Record, Vec<FurnishingFailure>)> {
    claim_routed_with_call_full(
        stack,
        agent,
        description,
        default_profile,
        transport,
        options,
        &ProcessGit,
        &LoopbackProber,
        &save_registry,
    )
}

/// Append the routing line of a routed claim refused under the
/// lock again in the third phase of the envelope of obligation
/// SY-13, after its consultation stood. The line carries the
/// verdict and the confidence the consultation returned and the
/// refusal class SY-15 names for the refusal, and allocates
/// nothing. The refusal itself returns through the caller, so an
/// append failure stands in its place, as it does for the pool
/// refusal of the first phase.
#[allow(clippy::too_many_arguments)]
fn refuse_after_consultation(
    stack: &Path,
    agent: &str,
    description: &str,
    model: &Option<String>,
    verdict: &Option<String>,
    confidence: Option<f64>,
    fallback: Fallback,
    refusal: &str,
) -> Result<()> {
    let mut line = RoutingLine::from_consultation(
        agent,
        description,
        model.clone(),
        verdict.clone(),
        confidence,
        fallback,
    );
    line.refusal = Some(refusal.to_string());
    line.append(stack)
}

fn claim_routed_with(
    stack: &Path,
    agent: &str,
    description: &str,
    default_profile: Profile,
    transport: Option<&dyn JudgeTransport>,
    git: &dyn GitRunner,
    saver: &dyn Fn(&Path, &Registry) -> Result<()>,
) -> Result<Record> {
    claim_routed_with_full(
        stack,
        agent,
        description,
        default_profile,
        transport,
        ClaimOptions::default(),
        git,
        &LoopbackProber,
        saver,
    )
}

#[allow(clippy::too_many_arguments)]
fn claim_routed_with_full(
    stack: &Path,
    agent: &str,
    description: &str,
    default_profile: Profile,
    transport: Option<&dyn JudgeTransport>,
    options: ClaimOptions,
    git: &dyn GitRunner,
    prober: &dyn PortProber,
    saver: &dyn Fn(&Path, &Registry) -> Result<()>,
) -> Result<Record> {
    claim_routed_with_call_full(
        stack,
        agent,
        description,
        default_profile,
        transport,
        options.into(),
        git,
        prober,
        saver,
    )
    .map(|(rec, _)| rec)
}

#[allow(clippy::too_many_arguments)]
fn claim_routed_with_call_full(
    stack: &Path,
    agent: &str,
    description: &str,
    default_profile: Profile,
    transport: Option<&dyn JudgeTransport>,
    options: ClaimCallOptions,
    git: &dyn GitRunner,
    prober: &dyn PortProber,
    saver: &dyn Fn(&Path, &Registry) -> Result<()>,
) -> Result<(Record, Vec<FurnishingFailure>)> {
    let stack = resolve_path(stack);
    validate_agent_name(agent)?;
    validate_ttl(options.ttl)?;
    let model = transport.map(|_| ROUTING_MODEL.to_string());
    let mut all_failures = Vec::new();
    {
        let (lock, mut data, config) = claim_prologue(&stack, git)?;
        let phase_instant = now_stamp();
        let non_expired_standing = data
            .claims
            .get(agent)
            .is_some_and(|rec| !claim_expired(rec, &phase_instant))
            || data
                .waits
                .iter()
                .any(|w| w.agent == agent && !wait_expired(w, &phase_instant));
        if non_expired_standing && validate_description(description).is_err() {
            return Err(standing_claim_error(agent));
        }
        validate_description(description)?;
        let (_, failures_p1) = sweep_claims_and_waits_for_claim(
            &mut data,
            &stack,
            &phase_instant,
            config.as_ref(),
            &lock,
            git,
            prober,
            saver,
        )?;
        all_failures.extend(failures_p1);
        refuse_standing_position(&data, agent)?;
        let effective_probe =
            options.probe_ports || config.as_ref().is_some_and(|cfg| cfg.probe_ports);
        let any_unprobed = PROFILES
            .iter()
            .any(|profile| free_run(&data, profile.draw()).is_some());
        if !any_unprobed
            || (effective_probe
                && !PROFILES
                    .iter()
                    .any(|profile| select_span(&data, profile.draw(), true, prober).is_ok()))
        {
            let mut line = RoutingLine::new(agent, description, model.clone());
            line.fallback = Fallback::NoConsultation;
            line.refusal = Some("pool".to_string());
            line.append(&stack)?;
            return Err(Error::plain(if !any_unprobed {
                "the port pool is exhausted, no declared profile can be furnished"
            } else {
                "no declared profile can be furnished, host loopback ports are occupied across every free range in the port pool"
            }));
        }
        drop(lock);
    }
    let (settled, verdict, confidence, fallback) = settle(description, default_profile, transport);
    let lock = locked(&stack)?;
    let mut data = match load_registry(&stack) {
        Ok(data) => data,
        Err(exc) => {
            refuse_after_consultation(
                &stack,
                agent,
                description,
                &model,
                &verdict,
                confidence,
                fallback,
                "corrupt",
            )?;
            return Err(exc);
        }
    };
    let config = load_config(&stack)?;
    if let Err(exc) = verify_own_repo(git, &stack) {
        refuse_after_consultation(
            &stack,
            agent,
            description,
            &model,
            &verdict,
            confidence,
            fallback,
            "repo",
        )?;
        return Err(exc);
    }
    let instant = now_stamp();
    let (expired, failures_p3) = sweep_claims_and_waits_for_claim(
        &mut data,
        &stack,
        &instant,
        config.as_ref(),
        &lock,
        git,
        prober,
        saver,
    )?;
    all_failures.extend(failures_p3);
    if data.claims.contains_key(agent) || data.waits.iter().any(|wait| wait.agent == agent) {
        refuse_after_consultation(
            &stack,
            agent,
            description,
            &model,
            &verdict,
            confidence,
            fallback,
            "duplicate",
        )?;
        return Err(standing_claim_error(agent));
    }
    let effective_probe = options.probe_ports || config.as_ref().is_some_and(|cfg| cfg.probe_ports);
    let span = match select_span(&data, settled.draw(), effective_probe, prober) {
        Ok(span) => span,
        Err(shortage) => {
            let mut line = RoutingLine::from_consultation(
                agent,
                description,
                model.clone(),
                verdict.clone(),
                confidence,
                fallback,
            );
            line.refusal = Some("pool".to_string());
            line.append(&stack)?;
            return Err(Error::plain(match (fallback == Fallback::None, shortage) {
                (true, SpanShortage::Pool) => format!(
                    "profile {} cannot be furnished, its draw does not stand free in the port pool",
                    settled.name()
                ),
                (false, SpanShortage::Pool) => format!(
                    "the default profile {} cannot be furnished, its draw does not stand free in the port pool",
                    settled.name()
                ),
                (true, SpanShortage::HostPortsBusy) => format!(
                    "profile {} cannot be furnished, host loopback ports are occupied across every free candidate span in the port pool",
                    settled.name()
                ),
                (false, SpanShortage::HostPortsBusy) => format!(
                    "the default profile {} cannot be furnished, host loopback ports are occupied across every free candidate span in the port pool",
                    settled.name()
                ),
            }));
        }
    };
    let mut line =
        RoutingLine::from_consultation(agent, description, model, verdict, confidence, fallback);
    line.allocated = Some(settled.name().to_string());
    let record = allocate_locked(AllocParts {
        stack: &stack,
        agent,
        draw: settled.draw(),
        ttl: options.ttl,
        config: config.as_ref(),
        probe_ports: options.probe_ports,
        preselected_span: Some(span),
        prober,
        data,
        lock: &lock,
        git,
        saver,
        routing: Some(&line),
        expired,
        instant,
    })?;
    Ok((record, all_failures))
}

/// What a waiting claim did, of obligation SY-17. A waiting
/// claim whose settled draw stands free allocates exactly as
/// without the option and returns the claim record, and a
/// waiting claim whose draw does not stand free records a wait
/// and returns the wait record, creating no worktree and no
/// branch and no database and no env file and taking no port
/// span.
#[derive(Debug, Clone, PartialEq)]
pub enum ClaimOutcome {
    Claim(Record),
    Wait(Wait),
}

/// Allocate a plain claim that waits where its draw does not
/// stand free, under the waiting envelope of obligation SY-19.
/// The transport answers the scoring question of obligation
/// SY-20 where the claim waits and is consulted for nothing
/// where the claim allocates.
pub fn claim_waiting(
    stack: &Path,
    agent: &str,
    wait_for: Option<i64>,
    transport: Option<&dyn JudgeTransport>,
) -> Result<ClaimOutcome> {
    claim_waiting_with(
        stack,
        agent,
        wait_for,
        transport,
        &ProcessGit,
        &save_registry,
    )
}

/// Allocate a plain waiting claim with per-call options such as
/// `--probe-ports`, under obligations SY-19 and SY-30.
pub fn claim_waiting_with_options(
    stack: &Path,
    agent: &str,
    wait_for: Option<i64>,
    transport: Option<&dyn JudgeTransport>,
    options: ClaimOptions,
) -> Result<ClaimOutcome> {
    claim_waiting_with_call_options(stack, agent, wait_for, transport, options.into())
        .map(|(out, _)| out)
}

/// Allocate a plain waiting claim with per-call `probe_ports` and
/// lease `ttl` options, returning any `SY-25` furnishing failures
/// from lazy expired-claim sweeps alongside `ClaimOutcome`.
pub fn claim_waiting_with_call_options(
    stack: &Path,
    agent: &str,
    wait_for: Option<i64>,
    transport: Option<&dyn JudgeTransport>,
    options: ClaimCallOptions,
) -> Result<(ClaimOutcome, Vec<FurnishingFailure>)> {
    claim_waiting_core(
        stack,
        agent,
        "plain",
        1,
        None,
        wait_for,
        transport,
        options,
        &ProcessGit,
        &LoopbackProber,
        &save_registry,
    )
}

fn claim_waiting_with(
    stack: &Path,
    agent: &str,
    wait_for: Option<i64>,
    transport: Option<&dyn JudgeTransport>,
    git: &dyn GitRunner,
    saver: &dyn Fn(&Path, &Registry) -> Result<()>,
) -> Result<ClaimOutcome> {
    claim_waiting_core(
        stack,
        agent,
        "plain",
        1,
        None,
        wait_for,
        transport,
        ClaimCallOptions::default(),
        git,
        &LoopbackProber,
        saver,
    )
    .map(|(out, _)| out)
}

/// Allocate a claim under a named declared profile that waits
/// where its draw does not stand free. The transport answers
/// the scoring question of obligation SY-20 where the claim
/// waits and is consulted for nothing where the claim
/// allocates.
pub fn claim_profile_waiting(
    stack: &Path,
    agent: &str,
    profile: Profile,
    wait_for: Option<i64>,
    transport: Option<&dyn JudgeTransport>,
) -> Result<ClaimOutcome> {
    claim_profile_waiting_with(
        stack,
        agent,
        profile,
        wait_for,
        transport,
        &ProcessGit,
        &save_registry,
    )
}

/// Allocate a profiled waiting claim with per-call options such as
/// `--probe-ports`, under obligations SY-19 and SY-30.
pub fn claim_profile_waiting_with_options(
    stack: &Path,
    agent: &str,
    profile: Profile,
    wait_for: Option<i64>,
    transport: Option<&dyn JudgeTransport>,
    options: ClaimOptions,
) -> Result<ClaimOutcome> {
    claim_profile_waiting_with_call_options(
        stack,
        agent,
        profile,
        wait_for,
        transport,
        options.into(),
    )
    .map(|(out, _)| out)
}

/// Allocate a profiled waiting claim with per-call `probe_ports` and
/// lease `ttl` options, returning any `SY-25` furnishing failures
/// from lazy expired-claim sweeps alongside `ClaimOutcome`.
pub fn claim_profile_waiting_with_call_options(
    stack: &Path,
    agent: &str,
    profile: Profile,
    wait_for: Option<i64>,
    transport: Option<&dyn JudgeTransport>,
    options: ClaimCallOptions,
) -> Result<(ClaimOutcome, Vec<FurnishingFailure>)> {
    claim_waiting_core(
        stack,
        agent,
        profile.name(),
        profile.draw(),
        None,
        wait_for,
        transport,
        options,
        &ProcessGit,
        &LoopbackProber,
        &save_registry,
    )
}

#[allow(clippy::too_many_arguments)]
fn claim_profile_waiting_with(
    stack: &Path,
    agent: &str,
    profile: Profile,
    wait_for: Option<i64>,
    transport: Option<&dyn JudgeTransport>,
    git: &dyn GitRunner,
    saver: &dyn Fn(&Path, &Registry) -> Result<()>,
) -> Result<ClaimOutcome> {
    claim_waiting_core(
        stack,
        agent,
        profile.name(),
        profile.draw(),
        None,
        wait_for,
        transport,
        ClaimCallOptions::default(),
        git,
        &LoopbackProber,
        saver,
    )
    .map(|(out, _)| out)
}

/// The waiting envelope of obligation SY-19 for a claim whose
/// settled profile and draw already stand determined, the plain
/// and profiled shapes. The first phase runs under the lock and
/// spends no call, the scoring consultation runs outside the
/// lock, and the third phase takes the lock again and allocates
/// or records the wait against the registry as it then stands.
#[allow(clippy::too_many_arguments)]
fn claim_waiting_core(
    stack: &Path,
    agent: &str,
    settled: &str,
    draw: i64,
    description: Option<&str>,
    wait_for: Option<i64>,
    transport: Option<&dyn JudgeTransport>,
    options: ClaimCallOptions,
    git: &dyn GitRunner,
    prober: &dyn PortProber,
    saver: &dyn Fn(&Path, &Registry) -> Result<()>,
) -> Result<(ClaimOutcome, Vec<FurnishingFailure>)> {
    let stack = resolve_path(stack);
    validate_agent_name(agent)?;
    validate_wait_bound(wait_for)?;
    validate_ttl(options.ttl)?;
    let mut all_failures = Vec::new();
    let (phase1, f1) = waiting_phase(
        &stack,
        agent,
        draw,
        options.ttl,
        None,
        options.probe_ports,
        git,
        prober,
        saver,
    )?;
    all_failures.extend(f1);
    let snapshot = match phase1 {
        WaitingPhase::Allocated(record) => return Ok((ClaimOutcome::Claim(record), all_failures)),
        WaitingPhase::Standing(standing) => {
            (standing.data.waits.clone(), free_runs(&standing.data))
        }
    };
    let request = scoring_request(
        settled,
        draw,
        &snapshot.0,
        &snapshot.1,
        wait_for,
        description,
    );
    let outcome = settle_score(transport, &request);
    let (phase3, f3) = waiting_phase(
        &stack,
        agent,
        draw,
        options.ttl,
        None,
        options.probe_ports,
        git,
        prober,
        saver,
    )?;
    all_failures.extend(f3);
    let standing = match phase3 {
        WaitingPhase::Allocated(record) => return Ok((ClaimOutcome::Claim(record), all_failures)),
        WaitingPhase::Standing(standing) => standing,
    };
    let wait = record_wait(
        &stack,
        standing,
        agent,
        settled,
        wait_for,
        options.ttl,
        &request,
        outcome,
        None,
        saver,
    )?;
    Ok((ClaimOutcome::Wait(wait), all_failures))
}

/// The registry as one under-lock phase of a waiting envelope
/// leaves it where the settled draw did not stand free, carried
/// out of the phase under its lock, with the instant of the
/// phase and the waits its sweep expired, for the caller to
/// build its scoring request from or to record its wait into.
struct WaitingStanding {
    lock: Locked,
    data: Registry,
    instant: String,
    expired: Vec<Wait>,
}

/// The settled outcome of one under-lock phase of a waiting
/// envelope, the claim where the phase allocated and the
/// standing registry where it did not.
enum WaitingPhase {
    Allocated(Record),
    Standing(WaitingStanding),
}

/// The settled profile and the consultation record a routed
/// waiting phase carries beside the claim itself, from which
/// the phase builds the routing line its refusal and allocation
/// paths append. An unrouted phase carries none, and appends no
/// line.
struct RoutedContext<'a> {
    description: &'a str,
    settled: Profile,
    model: &'a Option<String>,
    verdict: &'a Option<String>,
    confidence: Option<f64>,
    fallback: Fallback,
}

/// One under-lock phase of the waiting envelope of SY-19, the
/// one phase every under-lock phase of both waiting paths runs:
/// the unrouted core on both sides of its scoring consultation,
/// and the routed path as the allocation recheck after the
/// routing consultation and as the third phase after the scoring
/// consultation. The phase takes the lock and loads the registry
/// and verifies the stack repository and sweeps expired waits
/// and makes the standing check and the queue bound check and
/// the allocation check, in the landed order. Where the claim
/// is routed, every refusal appends its routing line before it
/// returns, under SY-15. Where the settled draw stands free the
/// phase allocates from that point exactly as the same claim
/// allocates without the wait option and returns the claim, and
/// where it does not the phase returns the standing registry.
#[allow(clippy::too_many_arguments)]
fn waiting_phase(
    stack: &Path,
    agent: &str,
    draw: i64,
    ttl: Option<i64>,
    routed: Option<&RoutedContext<'_>>,
    probe_ports: bool,
    git: &dyn GitRunner,
    prober: &dyn PortProber,
    saver: &dyn Fn(&Path, &Registry) -> Result<()>,
) -> Result<(WaitingPhase, Vec<FurnishingFailure>)> {
    let lock = locked(stack)?;
    let mut data = match load_registry(stack) {
        Ok(data) => data,
        Err(exc) => {
            if let Some(routed) = routed {
                refuse_after_consultation(
                    stack,
                    agent,
                    routed.description,
                    routed.model,
                    routed.verdict,
                    routed.confidence,
                    routed.fallback,
                    "corrupt",
                )?;
            }
            return Err(exc);
        }
    };
    let config = load_config(stack)?;
    if let Err(exc) = verify_own_repo(git, stack) {
        if let Some(routed) = routed {
            refuse_after_consultation(
                stack,
                agent,
                routed.description,
                routed.model,
                routed.verdict,
                routed.confidence,
                routed.fallback,
                "repo",
            )?;
        }
        return Err(exc);
    }
    let instant = now_stamp();
    let (expired, failures) = sweep_claims_and_waits_for_claim(
        &mut data,
        stack,
        &instant,
        config.as_ref(),
        &lock,
        git,
        prober,
        saver,
    )?;
    if let Err(exc) = refuse_standing_position(&data, agent) {
        if let Some(routed) = routed {
            refuse_after_consultation(
                stack,
                agent,
                routed.description,
                routed.model,
                routed.verdict,
                routed.confidence,
                routed.fallback,
                "duplicate",
            )?;
        }
        return Err(exc);
    }
    if let Err(exc) = refuse_queue_full(&data) {
        if let Some(routed) = routed {
            let mut line = RoutingLine::from_consultation(
                agent,
                routed.description,
                routed.model.clone(),
                routed.verdict.clone(),
                routed.confidence,
                routed.fallback,
            );
            line.refusal = Some("queue full".to_string());
            line.append(stack)?;
        }
        return Err(exc);
    }
    let effective_probe = probe_ports || config.as_ref().is_some_and(|cfg| cfg.probe_ports);
    if let Ok(span) = select_span(&data, draw, effective_probe, prober) {
        let line = routed.map(|routed| {
            let mut line = RoutingLine::from_consultation(
                agent,
                routed.description,
                routed.model.clone(),
                routed.verdict.clone(),
                routed.confidence,
                routed.fallback,
            );
            line.allocated = Some(routed.settled.name().to_string());
            line
        });
        let record = allocate_locked(AllocParts {
            stack,
            agent,
            draw,
            ttl,
            config: config.as_ref(),
            probe_ports,
            preselected_span: Some(span),
            prober,
            data,
            lock: &lock,
            git,
            saver,
            routing: line.as_ref(),
            expired,
            instant,
        })?;
        return Ok((WaitingPhase::Allocated(record), failures));
    }
    Ok((
        WaitingPhase::Standing(WaitingStanding {
            lock,
            data,
            instant,
            expired,
        }),
        failures,
    ))
}

/// Record one wait against the standing registry a waiting
/// phase left, the tail both waiting paths end in.
#[allow(clippy::too_many_arguments)]
fn record_wait(
    stack: &Path,
    standing: WaitingStanding,
    agent: &str,
    profile: &str,
    wait_for: Option<i64>,
    ttl: Option<i64>,
    request: &str,
    outcome: ScoreOutcome,
    queued_line: Option<RoutingLine>,
    saver: &dyn Fn(&Path, &Registry) -> Result<()>,
) -> Result<Wait> {
    let WaitingStanding {
        lock,
        mut data,
        instant,
        expired,
    } = standing;
    let wait = Wait {
        agent: agent.to_string(),
        profile: profile.to_string(),
        recorded_at: instant.clone(),
        wait_for,
        score: outcome.score,
        confidence: outcome.confidence,
        model: outcome.model,
        fallback: outcome.fallback.name().to_string(),
    };
    let mut line = QueueLine::for_wait(&instant, "queued", &wait);
    line.request_sha256 = Some(sha256_hex(request.as_bytes()));
    line.request_bytes = Some(request.len());
    line.append(stack)?;
    append_leavings(stack, &instant, "expired", &expired, None)?;
    if let Some(line) = queued_line {
        line.append(stack)?;
    }
    data.waits.push(wait.clone());
    if let Some(seconds) = ttl {
        data.wait_claim_ttls
            .insert(agent.to_string(), seconds as u64);
    } else {
        data.wait_claim_ttls.remove(agent);
    }
    lock.verify_current()?;
    saver(stack, &data)?;
    Ok(wait)
}

/// Allocate a routed claim that waits where its settled draw
/// does not stand free, under the waiting envelope of obligation
/// SY-19. A routed claim refused in the first phase because no
/// declared profile could be furnished settles for waiting
/// purposes on its declared default and proceeds to wait without
/// a routing consultation, and its routing line carries the no
/// consultation fallback word. Once the routing consultation
/// settles the draw, the allocation check is made again under
/// the lock before any scoring consultation, so a claim whose
/// settled draw stands free allocates without being scored.
#[allow(clippy::too_many_arguments)]
pub fn claim_routed_waiting(
    stack: &Path,
    agent: &str,
    description: &str,
    default_profile: Profile,
    wait_for: Option<i64>,
    transport: Option<&dyn JudgeTransport>,
) -> Result<ClaimOutcome> {
    claim_routed_waiting_with(
        stack,
        agent,
        description,
        default_profile,
        wait_for,
        transport,
        &ProcessGit,
        &save_registry,
    )
}

/// Allocate a routed waiting claim with per-call options such as
/// `--probe-ports`, under obligations SY-19 and SY-30.
#[allow(clippy::too_many_arguments)]
pub fn claim_routed_waiting_with_options(
    stack: &Path,
    agent: &str,
    description: &str,
    default_profile: Profile,
    wait_for: Option<i64>,
    transport: Option<&dyn JudgeTransport>,
    options: ClaimOptions,
) -> Result<ClaimOutcome> {
    claim_routed_waiting_with_call_options(
        stack,
        agent,
        description,
        default_profile,
        wait_for,
        transport,
        options.into(),
    )
    .map(|(out, _)| out)
}

/// Allocate a routed waiting claim with per-call `probe_ports` and
/// lease `ttl` options, returning any `SY-25` furnishing failures
/// from lazy expired-claim sweeps alongside `ClaimOutcome`.
#[allow(clippy::too_many_arguments)]
pub fn claim_routed_waiting_with_call_options(
    stack: &Path,
    agent: &str,
    description: &str,
    default_profile: Profile,
    wait_for: Option<i64>,
    transport: Option<&dyn JudgeTransport>,
    options: ClaimCallOptions,
) -> Result<(ClaimOutcome, Vec<FurnishingFailure>)> {
    claim_routed_waiting_with_call_full(
        stack,
        agent,
        description,
        default_profile,
        wait_for,
        transport,
        options,
        &ProcessGit,
        &LoopbackProber,
        &save_registry,
    )
}

#[allow(clippy::too_many_arguments)]
fn claim_routed_waiting_with(
    stack: &Path,
    agent: &str,
    description: &str,
    default_profile: Profile,
    wait_for: Option<i64>,
    transport: Option<&dyn JudgeTransport>,
    git: &dyn GitRunner,
    saver: &dyn Fn(&Path, &Registry) -> Result<()>,
) -> Result<ClaimOutcome> {
    claim_routed_waiting_with_call_full(
        stack,
        agent,
        description,
        default_profile,
        wait_for,
        transport,
        ClaimCallOptions::default(),
        git,
        &LoopbackProber,
        saver,
    )
    .map(|(out, _)| out)
}

#[allow(clippy::too_many_arguments)]
fn claim_routed_waiting_with_call_full(
    stack: &Path,
    agent: &str,
    description: &str,
    default_profile: Profile,
    wait_for: Option<i64>,
    transport: Option<&dyn JudgeTransport>,
    options: ClaimCallOptions,
    git: &dyn GitRunner,
    prober: &dyn PortProber,
    saver: &dyn Fn(&Path, &Registry) -> Result<()>,
) -> Result<(ClaimOutcome, Vec<FurnishingFailure>)> {
    let stack = resolve_path(stack);
    validate_agent_name(agent)?;
    validate_wait_bound(wait_for)?;
    validate_ttl(options.ttl)?;
    let model = transport.map(|_| ROUTING_MODEL.to_string());
    let mut all_failures = Vec::new();
    let mut pre_settled: Option<Profile> = None;
    {
        let (lock, mut data, config) = claim_prologue(&stack, git)?;
        let instant = now_stamp();
        let non_expired_standing = data
            .claims
            .get(agent)
            .is_some_and(|rec| !claim_expired(rec, &instant))
            || data
                .waits
                .iter()
                .any(|w| w.agent == agent && !wait_expired(w, &instant));
        if non_expired_standing && validate_description(description).is_err() {
            return Err(standing_claim_error(agent));
        }
        validate_description(description)?;
        let (_, failures_p1) = sweep_claims_and_waits_for_claim(
            &mut data,
            &stack,
            &instant,
            config.as_ref(),
            &lock,
            git,
            prober,
            saver,
        )?;
        all_failures.extend(failures_p1);
        refuse_standing_position(&data, agent)?;
        refuse_queue_full(&data)?;
        let effective_probe =
            options.probe_ports || config.as_ref().is_some_and(|cfg| cfg.probe_ports);
        if !PROFILES
            .iter()
            .any(|profile| select_span(&data, profile.draw(), effective_probe, prober).is_ok())
        {
            pre_settled = Some(default_profile);
        }
    }
    let (settled, verdict, confidence, fallback) = match pre_settled {
        Some(profile) => (profile, None, None, Fallback::NoConsultation),
        None => settle(description, default_profile, transport),
    };
    let routed = RoutedContext {
        description,
        settled,
        model: &model,
        verdict: &verdict,
        confidence,
        fallback,
    };
    let (phase_post_route, failures_p2) = waiting_phase(
        &stack,
        agent,
        settled.draw(),
        options.ttl,
        Some(&routed),
        options.probe_ports,
        git,
        prober,
        saver,
    )?;
    all_failures.extend(failures_p2);
    let snapshot = match phase_post_route {
        WaitingPhase::Allocated(record) => return Ok((ClaimOutcome::Claim(record), all_failures)),
        WaitingPhase::Standing(standing) => {
            (standing.data.waits.clone(), free_runs(&standing.data))
        }
    };
    let request = scoring_request(
        settled.name(),
        settled.draw(),
        &snapshot.0,
        &snapshot.1,
        wait_for,
        Some(description),
    );
    let outcome = settle_score(transport, &request);
    let (phase_post_score, failures_p3) = waiting_phase(
        &stack,
        agent,
        settled.draw(),
        options.ttl,
        Some(&routed),
        options.probe_ports,
        git,
        prober,
        saver,
    )?;
    all_failures.extend(failures_p3);
    let standing = match phase_post_score {
        WaitingPhase::Allocated(record) => return Ok((ClaimOutcome::Claim(record), all_failures)),
        WaitingPhase::Standing(standing) => standing,
    };
    let mut routing_line =
        RoutingLine::from_consultation(agent, description, model, verdict, confidence, fallback);
    routing_line.refusal = Some("queued".to_string());
    let wait = record_wait(
        &stack,
        standing,
        agent,
        settled.name(),
        wait_for,
        options.ttl,
        &request,
        outcome,
        Some(routing_line),
        saver,
    )?;
    Ok((ClaimOutcome::Wait(wait), all_failures))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fabricated_env() -> Vec<(String, String)> {
        let mut vars: Vec<(String, String)> = GIT_LOCATION_VARIABLES
            .iter()
            .chain(GIT_CONFIG_VARIABLES.iter())
            .map(|name| (name.to_string(), "/elsewhere".to_string()))
            .collect();
        for name in [
            "GIT_CONFIG_KEY_0",
            "GIT_CONFIG_VALUE_0",
            "GIT_CONFIG_KEY_12",
            "GIT_CONFIG_VALUE_12",
        ] {
            vars.push((name.to_string(), "steered".to_string()));
        }
        vars.push((
            "SWITCHYARD_UNRELATED_MARKER".to_string(),
            "kept".to_string(),
        ));
        vars
    }

    #[test]
    fn the_git_helper_scrubs_location_variables() {
        let env = git_env_from(fabricated_env());
        for name in GIT_LOCATION_VARIABLES {
            assert!(!env.iter().any(|(key, _)| key == name), "{name}");
        }
        assert!(env
            .iter()
            .any(|(key, value)| key == "SWITCHYARD_UNRELATED_MARKER" && value == "kept"));
    }

    #[test]
    fn the_git_helper_scrubs_config_variables_and_numbered_pairs() {
        let env = git_env_from(fabricated_env());
        for name in GIT_CONFIG_VARIABLES {
            assert!(!env.iter().any(|(key, _)| key == name), "{name}");
        }
        for name in [
            "GIT_CONFIG_KEY_0",
            "GIT_CONFIG_VALUE_0",
            "GIT_CONFIG_KEY_12",
            "GIT_CONFIG_VALUE_12",
        ] {
            assert!(!env.iter().any(|(key, _)| key == name), "{name}");
        }
        assert!(env
            .iter()
            .any(|(key, value)| key == "SWITCHYARD_UNRELATED_MARKER" && value == "kept"));
    }

    // The two scrub pins above build their fixture and their
    // expectations from the constants they guard, so a name
    // added to either list or dropped from either list moves
    // the fixture and the expectation together and passes both
    // pins whole. This pin carries the membership as literals,
    // so a name added, dropped, or renamed in either list
    // fails against words standing in the pin itself. It also
    // carries GIT_CONFIG_GLOBAL, which stands in neither list,
    // and asserts the name passes the filter with its value
    // standing, the passage the harness seats its own global
    // configuration through.
    #[test]
    fn the_git_scrub_lists_carry_their_pinned_membership() {
        assert_eq!(
            GIT_LOCATION_VARIABLES,
            [
                "GIT_DIR",
                "GIT_WORK_TREE",
                "GIT_INDEX_FILE",
                "GIT_OBJECT_DIRECTORY",
                "GIT_ALTERNATE_OBJECT_DIRECTORIES",
                "GIT_NAMESPACE",
            ]
        );
        assert_eq!(
            GIT_CONFIG_VARIABLES,
            [
                "GIT_COMMON_DIR",
                "GIT_CONFIG",
                "GIT_CONFIG_PARAMETERS",
                "GIT_CONFIG_COUNT",
                "GIT_CEILING_DIRECTORIES",
                "GIT_DISCOVERY_ACROSS_FILESYSTEM",
            ]
        );
        let env = git_env_from([(
            "GIT_CONFIG_GLOBAL".to_string(),
            "/fixture/gitconfig".to_string(),
        )]);
        assert!(env
            .iter()
            .any(|(key, value)| key == "GIT_CONFIG_GLOBAL" && value == "/fixture/gitconfig"));
    }

    #[test]
    fn a_git_call_that_times_out_is_a_clean_error() {
        let dir = std::env::temp_dir().join(format!(
            "switchyard-unit-test-{}-slow-git",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let fake_bin = dir.join("bin");
        fs::create_dir_all(&fake_bin).unwrap();
        // The fake git is staged under a temporary name and
        // renamed into place, so the spawn can never race the
        // writer still holding the file open.
        let staged_git = fake_bin.join("git.staged");
        fs::write(&staged_git, "#!/bin/sh\nsleep 10\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&staged_git, fs::Permissions::from_mode(0o755)).unwrap();
        let fake_git = fake_bin.join("git");
        fs::rename(&staged_git, &fake_git).unwrap();
        let real_git = dir.join("repo");
        fs::create_dir_all(&real_git).unwrap();
        let env = vec![(
            "PATH".to_string(),
            format!("{}:/usr/bin:/bin", fake_bin.display()),
        )];
        let result = run_git(
            &real_git,
            &[OsStr::new("status")],
            &env,
            Duration::from_secs(1),
        );
        let _ = fs::remove_dir_all(&dir);
        let error = result.expect_err("the sleeping git must time out");
        assert_eq!(error.exit_code(), 1);
        assert!(
            error.message().contains("did not finish within 1 seconds"),
            "{}",
            error.message()
        );
    }

    #[test]
    fn a_git_call_that_times_out_stops_the_descendants_too() {
        let dir = std::env::temp_dir().join(format!(
            "switchyard-unit-test-{}-slow-git-descendant",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let fake_bin = dir.join("bin");
        fs::create_dir_all(&fake_bin).unwrap();
        let heartbeat = dir.join("heartbeat");
        // The fake git backgrounds a loop that appends to a
        // heartbeat file five times a second, and then waits, so
        // the timeout stops git while its descendant stands. A
        // kill of git alone leaves the loop appending, and this
        // test fails against it; the group kill stops the loop,
        // and the heartbeat stands still.
        let staged_git = fake_bin.join("git.staged");
        fs::write(
            &staged_git,
            format!(
                "#!/bin/sh\nwhile true; do echo tick >> {}; sleep 0.2; done &\nwait\n",
                heartbeat.display()
            ),
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&staged_git, fs::Permissions::from_mode(0o755)).unwrap();
        let fake_git = fake_bin.join("git");
        fs::rename(&staged_git, &fake_git).unwrap();
        let real_git = dir.join("repo");
        fs::create_dir_all(&real_git).unwrap();
        let env = vec![(
            "PATH".to_string(),
            format!("{}:/usr/bin:/bin", fake_bin.display()),
        )];
        // Recorded correction under SY-26 for macOS gate parity: on
        // macOS under parallel test load, kernel validation of a
        // freshly written script in temp_dir on first execve can
        // take slightly over one second after posix_spawn returns,
        // so a three-second bound gives the background loop time to
        // start ticking before the timeout stops the process group.
        let result = run_git(
            &real_git,
            &[OsStr::new("status")],
            &env,
            Duration::from_secs(3),
        );
        let error = result.expect_err("the sleeping git must time out");
        assert!(
            error.message().contains("did not finish within 3 seconds"),
            "{}",
            error.message()
        );
        std::thread::sleep(Duration::from_millis(300));
        let settled = fs::metadata(&heartbeat).unwrap().len();
        std::thread::sleep(Duration::from_millis(1500));
        let later = fs::metadata(&heartbeat).unwrap().len();
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(
            settled, later,
            "the descendant of the timed out git kept running"
        );
    }

    #[test]
    fn a_git_call_whose_descendant_holds_a_pipe_open_times_out_and_stops_the_group() {
        use std::os::unix::fs::PermissionsExt;
        for (tag, body_fn) in [
            (
                "stdout-held",
                (|hb: &Path| {
                    format!(
                        "#!/bin/sh\nwhile true; do echo tick >> {0}; sleep 0.2; done &\nwhile [ ! -s {0} ]; do sleep 0.02; done\nexit 0\n",
                        hb.display()
                    )
                }) as fn(&Path) -> String,
            ),
            (
                "stderr-held",
                (|hb: &Path| {
                    format!(
                        "#!/bin/sh\n(exec >/dev/null; while true; do echo tick >> {0}; sleep 0.2; done) &\nwhile [ ! -s {0} ]; do sleep 0.02; done\nexit 0\n",
                        hb.display()
                    )
                }) as fn(&Path) -> String,
            ),
        ] {
            let dir = std::env::temp_dir().join(format!(
                "switchyard-unit-test-{}-git-pipe-{tag}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            let fake_bin = dir.join("bin");
            fs::create_dir_all(&fake_bin).unwrap();
            let heartbeat = dir.join("heartbeat");
            let staged_git = fake_bin.join("git.staged");
            fs::write(&staged_git, body_fn(&heartbeat)).unwrap();
            fs::set_permissions(&staged_git, fs::Permissions::from_mode(0o755)).unwrap();
            let fake_git = fake_bin.join("git");
            fs::rename(&staged_git, &fake_git).unwrap();
            let real_git = dir.join("repo");
            fs::create_dir_all(&real_git).unwrap();
            let env = vec![(
                "PATH".to_string(),
                format!("{}:/usr/bin:/bin", fake_bin.display()),
            )];
            let started = Instant::now();
            let result = run_git(
                &real_git,
                &[OsStr::new("status")],
                &env,
                Duration::from_secs(3),
            );
            let elapsed = started.elapsed();
            assert!(
                elapsed < Duration::from_secs(8),
                "{tag} ran {elapsed:?} past its bound"
            );
            let error = result.expect_err("the held git pipe must time out");
            assert_eq!(error.exit_code(), 1, "{tag}");
            assert!(
                error
                    .message()
                    .contains("did not finish within 3 seconds and was stopped"),
                "{tag}: {}",
                error.message()
            );
            std::thread::sleep(Duration::from_millis(300));
            let settled = fs::metadata(&heartbeat).unwrap().len();
            std::thread::sleep(Duration::from_millis(1500));
            let later = fs::metadata(&heartbeat).unwrap().len();
            let _ = fs::remove_dir_all(&dir);
            assert_eq!(
                settled, later,
                "{tag}: the pipe holding descendant kept running"
            );
        }
    }

    /// A git seam answering every call with one staged output,
    /// so a pin can stage a git outcome no real repository
    /// offers, a git ended by a signal among them.
    struct StagedGit {
        code: i32,
        stdout: &'static str,
        stderr: &'static str,
    }

    impl GitRunner for StagedGit {
        fn result(&self, _repo: &Path, _args: &[&OsStr]) -> Result<GitOutput> {
            Ok(GitOutput {
                code: self.code,
                stdout_bytes: self.stdout.as_bytes().to_vec(),
                stdout: self.stdout.to_string(),
                stderr: self.stderr.to_string(),
            })
        }
    }

    /// SY-P35. A git ended by a signal carries the runner's
    /// sentinel code below zero and never exited, so the checked
    /// form names the ending rather than printing an exit that
    /// never happened. The pin fails on the standing form, which
    /// answers the signal case with the exit sentence and the
    /// sentinel as its number, and on any form that drops the
    /// captured detail or rewords the real exit sentence.
    #[test]
    fn a_git_ended_by_a_signal_answers_without_an_exit_code() {
        let repo = Path::new("/staged/repo");
        let ended = StagedGit {
            code: -1,
            stdout: "",
            stderr: "the staged git was killed",
        };
        let error =
            git_checked(&ended, repo, &["status"]).expect_err("the checked git must refuse");
        assert_eq!(
            error.message(),
            "git status ended without an exit code, the staged git was killed"
        );
        let refused = StagedGit {
            code: 128,
            stdout: "",
            stderr: "the staged git refused",
        };
        let error =
            git_checked(&refused, repo, &["status"]).expect_err("the checked git must refuse");
        assert_eq!(
            error.message(),
            "git status failed with exit 128, the staged git refused"
        );
        let clean = StagedGit {
            code: 0,
            stdout: "the staged output",
            stderr: "",
        };
        assert_eq!(
            git_checked(&clean, repo, &["status"]).unwrap(),
            "the staged output"
        );
    }

    /// A git seam whose runner itself fails, so a pin can stage
    /// the form where git could not be started or could not be
    /// waited on at all.
    struct BrokenGit;

    impl GitRunner for BrokenGit {
        fn result(&self, _repo: &Path, _args: &[&OsStr]) -> Result<GitOutput> {
            Err(Error::plain("the git runner is broken in this test"))
        }
    }

    /// SY-P36. The committed head probe answers its no commits
    /// sentence only where the probe ran, refused, and left no
    /// detail of its own, the one case that establishes it. The
    /// pin fails on the standing form, which answers every
    /// refusal of the probe with that one sentence, and on any
    /// form that drops the detail the speaking probe left.
    #[test]
    fn a_head_probe_refusal_without_detail_answers_no_commits() {
        let silent = StagedGit {
            code: 1,
            stdout: "",
            stderr: "",
        };
        let error = require_committed_head(&silent, Path::new("/staged/repo"))
            .expect_err("a repository without commits must refuse");
        assert_eq!(
            error.message(),
            "the stack repository at /staged/repo has no commits yet, so no claim can branch from it"
        );
    }

    /// SY-P36. A probe that ran and spoke leaves a head that
    /// could not be read rather than a repository without
    /// commits, and its refusal carries what git said. The pin
    /// fails on the standing form, which answers this case with
    /// the no commits sentence and discards the detail.
    #[test]
    fn a_head_probe_refusal_with_detail_names_the_unreadable_head() {
        let speaking = StagedGit {
            code: 128,
            stdout: "",
            stderr: "fatal: the staged repository is damaged",
        };
        let error = require_committed_head(&speaking, Path::new("/staged/repo"))
            .expect_err("an unreadable head must refuse");
        assert_eq!(
            error.message(),
            "the stack repository at /staged/repo has a head that could not be read, fatal: the staged repository is damaged"
        );
    }

    /// SY-P36. A probe ended by a signal carries the sentinel
    /// code below zero, and a repository whose git died may hold
    /// any number of commits. The pin fails on the standing
    /// form, which answers this case with the no commits
    /// sentence.
    #[test]
    fn a_head_probe_ended_by_a_signal_names_the_unreadable_head() {
        let ended = StagedGit {
            code: -1,
            stdout: "",
            stderr: "the staged git was killed",
        };
        let error = require_committed_head(&ended, Path::new("/staged/repo"))
            .expect_err("a probe ended by a signal must refuse");
        assert_eq!(
            error.message(),
            "the stack repository at /staged/repo has a head that could not be read, the staged git was killed"
        );
    }

    /// SY-P36. Where the runner itself fails, no probe ran and
    /// no refusal of git stands to judge, so the seat returns
    /// the runner failure as its own rather than dressing it as
    /// a repository without commits. The pin fails on any form
    /// that maps the runner error onto the no commits sentence.
    #[test]
    fn a_head_probe_runner_error_returns_as_its_own_failure() {
        let error = require_committed_head(&BrokenGit, Path::new("/staged/repo"))
            .expect_err("a broken runner must refuse");
        assert_eq!(error.message(), "the git runner is broken in this test");
    }

    /// SY-P157. The seed casing read of the base branch prints
    /// its result code inside its failure sentence, the shape
    /// SY-P35 repaired at the checked seat, so a git ended by a
    /// signal there answered with an exit that never happened.
    /// The pin fails on the standing form, which answers the
    /// signal case with the exit sentence and the sentinel as
    /// its number, and on any form that drops the captured
    /// detail or rewords the real exit sentence.
    #[test]
    fn a_seed_casing_ls_tree_ended_by_a_signal_answers_without_an_exit_code() {
        let planned = vec![PlannedSeed {
            path: "dir/file.txt".to_string(),
            bytes: Vec::new(),
            sha256: String::new(),
            executable: false,
        }];
        let repo = Path::new("/staged/repo");
        let ended = StagedGit {
            code: -1,
            stdout: "",
            stderr: "the staged git was killed",
        };
        let error = verify_base_branch_seed_casing(&ended, repo, "main", &planned)
            .expect_err("the seed casing read must refuse");
        assert_eq!(
            error.message(),
            "git ls-tree on refs/heads/main ended without an exit code, the staged git was killed"
        );
        let refused = StagedGit {
            code: 128,
            stdout: "",
            stderr: "the staged git refused",
        };
        let error = verify_base_branch_seed_casing(&refused, repo, "main", &planned)
            .expect_err("the seed casing read must refuse");
        assert_eq!(
            error.message(),
            "git ls-tree on refs/heads/main failed with exit 128, the staged git refused"
        );
    }

    /// A git seam staging one outcome for the smudge filter
    /// probe of an init from a source repository and delegating
    /// every other call to the real git, so a pin can drive the
    /// init to that probe and stage the one outcome no real
    /// repository offers.
    struct FilterProbeGit {
        code: i32,
        stderr: &'static str,
    }

    impl GitRunner for FilterProbeGit {
        fn result(&self, repo: &Path, args: &[&OsStr]) -> Result<GitOutput> {
            if args.len() >= 3
                && args[0] == OsStr::new("config")
                && args[1] == OsStr::new("--name-only")
                && args[2] == OsStr::new("--get-regexp")
            {
                return Ok(GitOutput {
                    code: self.code,
                    stdout_bytes: Vec::new(),
                    stdout: String::new(),
                    stderr: self.stderr.to_string(),
                });
            }
            ProcessGit.result(repo, args)
        }
    }

    fn staged_source_repo(dir: &Path) -> PathBuf {
        let src = dir.join("source");
        fs::create_dir_all(&src).unwrap();
        git_checked(&ProcessGit, &src, &["init", "-q", "-b", "trunk"]).unwrap();
        git_checked(
            &ProcessGit,
            &src,
            &["config", "user.email", "synthetic@example.invalid"],
        )
        .unwrap();
        git_checked(&ProcessGit, &src, &["config", "user.name", "synthetic"]).unwrap();
        fs::write(src.join("README.md"), "Synthetic trunk readme.\n").unwrap();
        git_checked(&ProcessGit, &src, &["add", "README.md"]).unwrap();
        git_checked(&ProcessGit, &src, &["commit", "-q", "-m", "Initial commit"]).unwrap();
        src
    }

    /// SY-P157. The smudge filter probe of an init from a
    /// source repository prints its result code inside its
    /// failure sentence, the shape SY-P35 repaired at the
    /// checked seat, so a git ended by a signal there answered
    /// with an exit that never happened. The pin fails on the
    /// standing form, which answers the signal case with the
    /// exit sentence and the sentinel as its number, and on any
    /// form that drops the captured detail or rewords the real
    /// exit sentence.
    #[test]
    fn an_init_filter_probe_ended_by_a_signal_answers_without_an_exit_code() {
        let dir = std::env::temp_dir().join(format!(
            "switchyard-unit-test-{}-filter-probe-signal",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let src = staged_source_repo(&dir);
        let options = InitOptions {
            from_repo: Some(src),
            ..InitOptions::default()
        };
        let ended = FilterProbeGit {
            code: -1,
            stderr: "the staged git was killed",
        };
        let error = init_stack_with_options_and_git(
            &dir.join("stack-ended"),
            26000,
            5,
            4,
            &options,
            &ended,
        )
        .expect_err("an init whose filter probe git was killed must refuse");
        assert_eq!(
            error.message(),
            "git config --name-only --get-regexp ended without an exit code, the staged git was killed"
        );
        let refused = FilterProbeGit {
            code: 128,
            stderr: "the staged git refused",
        };
        let error = init_stack_with_options_and_git(
            &dir.join("stack-refused"),
            26000,
            5,
            4,
            &options,
            &refused,
        )
        .expect_err("an init whose filter probe git refused must refuse");
        assert_eq!(
            error.message(),
            "git config --name-only --get-regexp failed with exit 128, the staged git refused"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// A git seam staging one outcome for the worktree remove
    /// call of the expired claim sweep and delegating every
    /// other call to the real git, so a pin can drive the sweep
    /// to that call and stage the one outcome no real
    /// repository offers.
    struct WorktreeRemoveGit {
        code: i32,
        stderr: &'static str,
    }

    impl GitRunner for WorktreeRemoveGit {
        fn result(&self, repo: &Path, args: &[&OsStr]) -> Result<GitOutput> {
            if args.len() >= 2
                && args[0] == OsStr::new("worktree")
                && args[1] == OsStr::new("remove")
            {
                return Ok(GitOutput {
                    code: self.code,
                    stdout_bytes: Vec::new(),
                    stdout: String::new(),
                    stderr: self.stderr.to_string(),
                });
            }
            ProcessGit.result(repo, args)
        }
    }

    fn sweep_error_over_staged_remove(dir: &Path, git: &dyn GitRunner) -> (String, PathBuf) {
        let stack = dir.join("stack");
        init_stack(&stack, 26000, 5, 4).unwrap();
        claim(&stack, "alpha").unwrap();
        let mut data = load_registry(&stack).unwrap();
        let rec = data
            .claims
            .get_mut("alpha")
            .expect("the staged claim is recorded");
        rec.expires_at = Some(rec.claimed_at.clone());
        let instant = rec.claimed_at.clone();
        let wt_path = stack.join(&rec.worktree);
        let error = match sweep_expired_claims_fs(&mut data, &stack, &instant, None, git) {
            Ok(_) => panic!("a sweep whose remove git failed must refuse"),
            Err(error) => error,
        };
        (error.message().to_string(), wt_path)
    }

    /// SY-P157. The worktree remove of the expired claim sweep
    /// prints its result code inside its failure sentence, the
    /// shape SY-P35 repaired at the checked seat, so a git
    /// ended by a signal there answered with an exit that never
    /// happened where the worktree still stands. The pin fails
    /// on the standing form, which answers the signal case with
    /// the exit sentence and the sentinel as its number, and on
    /// any form that drops the captured detail or rewords the
    /// real exit sentence.
    #[test]
    fn a_sweep_remove_ended_by_a_signal_answers_without_an_exit_code() {
        let base = std::env::temp_dir().join(format!(
            "switchyard-unit-test-{}-sweep-remove",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        let ended = WorktreeRemoveGit {
            code: -1,
            stderr: "the staged git was killed",
        };
        let (message, wt_path) = sweep_error_over_staged_remove(&base.join("ended"), &ended);
        assert_eq!(
            message,
            format!(
                "git worktree remove --force {} ended without an exit code, the staged git was killed",
                wt_path.display()
            )
        );
        let refused = WorktreeRemoveGit {
            code: 128,
            stderr: "the staged git refused",
        };
        let (message, wt_path) = sweep_error_over_staged_remove(&base.join("refused"), &refused);
        assert_eq!(
            message,
            format!(
                "git worktree remove --force {} failed with exit 128, the staged git refused",
                wt_path.display()
            )
        );
        let _ = fs::remove_dir_all(&base);
    }

    /// SY-P157. The gitlink read of a worktree prints its
    /// result code inside its failure sentence, the shape
    /// SY-P35 repaired at the checked seat, so a git ended by a
    /// signal there answered with an exit that never happened.
    /// The pin fails on the standing form, which answers the
    /// signal case with the exit sentence and the sentinel as
    /// its number, and on any form that drops the captured
    /// detail or rewords the real exit sentence.
    #[test]
    fn a_gitlink_read_ended_by_a_signal_answers_without_an_exit_code() {
        let worktree = Path::new("/staged/repo");
        let ended = StagedGit {
            code: -1,
            stdout: "",
            stderr: "the staged git was killed",
        };
        let error = tracked_gitlinks(&ended, worktree).expect_err("the gitlink read must refuse");
        assert_eq!(
            error.message(),
            "git ls-files in /staged/repo ended without an exit code, the staged git was killed"
        );
        let refused = StagedGit {
            code: 128,
            stdout: "",
            stderr: "the staged git refused",
        };
        let error = tracked_gitlinks(&refused, worktree).expect_err("the gitlink read must refuse");
        assert_eq!(
            error.message(),
            "git ls-files in /staged/repo failed with exit 128, the staged git refused"
        );
    }

    /// SY-P157. The doctor status read of a worktree prints
    /// its result code inside its failure sentence, the shape
    /// SY-P35 repaired at the checked seat, so a git ended by a
    /// signal there answered with an exit that never happened.
    /// The pin fails on the standing form, which answers the
    /// signal case with the exit sentence and the sentinel as
    /// its number, and on any form that drops the captured
    /// detail or rewords the real exit sentence.
    #[test]
    fn a_doctor_status_read_ended_by_a_signal_answers_without_an_exit_code() {
        let stack = Path::new("/staged/stack");
        let worktree = Path::new("/staged/worktree");
        let ended = StagedGit {
            code: -1,
            stdout: "",
            stderr: "the staged git was killed",
        };
        let error = worktree_has_unsaved_changes(&ended, stack, worktree, false, &[])
            .expect_err("the doctor status read must refuse");
        assert_eq!(
            error.message(),
            "git status in /staged/worktree ended without an exit code, the staged git was killed"
        );
        let refused = StagedGit {
            code: 128,
            stdout: "",
            stderr: "the staged git refused",
        };
        let error = worktree_has_unsaved_changes(&refused, stack, worktree, false, &[])
            .expect_err("the doctor status read must refuse");
        assert_eq!(
            error.message(),
            "git status in /staged/worktree failed with exit 128, the staged git refused"
        );
    }

    /// SY-P157. The prunable worktree read prints its result
    /// code inside its failure sentence, the shape SY-P35
    /// repaired at the checked seat, so a git ended by a
    /// signal there answered with an exit that never happened.
    /// The pin fails on the standing form, which answers the
    /// signal case with the exit sentence and the sentinel as
    /// its number, and on any form that drops the captured
    /// detail or rewords the real exit sentence.
    #[test]
    fn a_prunable_list_ended_by_a_signal_answers_without_an_exit_code() {
        let repo = Path::new("/staged/repo");
        let ended = StagedGit {
            code: -1,
            stdout: "",
            stderr: "the staged git was killed",
        };
        let error =
            prunable_worktrees(&ended, repo).expect_err("the prunable worktree read must refuse");
        assert_eq!(
            error.message(),
            "git worktree list --porcelain -z ended without an exit code, the staged git was killed"
        );
        let refused = StagedGit {
            code: 128,
            stdout: "",
            stderr: "the staged git refused",
        };
        let error =
            prunable_worktrees(&refused, repo).expect_err("the prunable worktree read must refuse");
        assert_eq!(
            error.message(),
            "git worktree list --porcelain -z failed with exit 128, the staged git refused"
        );
    }

    /// SY-P157. The checked out branch read prints its result
    /// code inside its failure sentence, the shape SY-P35
    /// repaired at the checked seat, so a git ended by a signal
    /// there answered with an exit that never happened. The pin
    /// fails on the standing form, which answers the signal
    /// case with the exit sentence and the sentinel as its
    /// number, and on any form that drops the captured detail
    /// or rewords the real exit sentence.
    #[test]
    fn a_branch_list_ended_by_a_signal_answers_without_an_exit_code() {
        let repo = Path::new("/staged/repo");
        let ended = StagedGit {
            code: -1,
            stdout: "",
            stderr: "the staged git was killed",
        };
        let error = checked_out_switchyard_branches(&ended, repo)
            .expect_err("the checked out branch read must refuse");
        assert_eq!(
            error.message(),
            "git worktree list --porcelain -z ended without an exit code, the staged git was killed"
        );
        let refused = StagedGit {
            code: 128,
            stdout: "",
            stderr: "the staged git refused",
        };
        let error = checked_out_switchyard_branches(&refused, repo)
            .expect_err("the checked out branch read must refuse");
        assert_eq!(
            error.message(),
            "git worktree list --porcelain -z failed with exit 128, the staged git refused"
        );
    }

    struct ErroringListGit;

    impl GitRunner for ErroringListGit {
        fn result(&self, repo: &Path, args: &[&OsStr]) -> Result<GitOutput> {
            if args.len() >= 2 && args[0] == "branch" && args[1] == "--list" {
                return Err(Error::plain("the branch listing is broken in this test"));
            }
            ProcessGit.result(repo, args)
        }
    }

    struct FailingListGit;

    impl GitRunner for FailingListGit {
        fn result(&self, repo: &Path, args: &[&OsStr]) -> Result<GitOutput> {
            if args.len() >= 2 && args[0] == "branch" && args[1] == "--list" {
                return Ok(GitOutput {
                    code: 128,
                    stdout_bytes: Vec::new(),
                    stdout: String::new(),
                    stderr: "the branch listing is broken in this test".to_string(),
                });
            }
            ProcessGit.result(repo, args)
        }
    }

    #[test]
    fn a_rollback_whose_branch_probe_errors_reports_the_problem() {
        let dir = std::env::temp_dir().join(format!(
            "switchyard-unit-test-{}-rollback-probe-error",
            std::process::id()
        ));
        let problems = rollback_claim(
            &ErroringListGit,
            &dir,
            &dir.join("worktree"),
            "switchyard/alpha",
            false,
        );
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(problems[0].contains("switchyard/alpha"), "{problems:?}");
        assert!(problems[0].contains("could not be checked"), "{problems:?}");
        assert!(
            problems[0].contains("the branch listing is broken in this test"),
            "{problems:?}"
        );
    }

    #[test]
    fn a_rollback_whose_branch_probe_fails_reports_the_problem() {
        let dir = std::env::temp_dir().join(format!(
            "switchyard-unit-test-{}-rollback-probe-failure",
            std::process::id()
        ));
        let problems = rollback_claim(
            &FailingListGit,
            &dir,
            &dir.join("worktree"),
            "switchyard/alpha",
            false,
        );
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(problems[0].contains("switchyard/alpha"), "{problems:?}");
        assert!(problems[0].contains("could not be checked"), "{problems:?}");
        assert!(
            problems[0].contains("the branch listing is broken in this test"),
            "{problems:?}"
        );
    }

    struct BusyBranchGit;

    impl GitRunner for BusyBranchGit {
        fn result(&self, repo: &Path, args: &[&OsStr]) -> Result<GitOutput> {
            if args.len() >= 2 && args[0] == "branch" && args[1] == "-D" {
                return Ok(GitOutput {
                    code: 1,
                    stdout_bytes: Vec::new(),
                    stdout: String::new(),
                    stderr: "the branch is busy".to_string(),
                });
            }
            ProcessGit.result(repo, args)
        }
    }

    #[test]
    fn a_failed_claim_reports_an_incomplete_rollback() {
        let dir = std::env::temp_dir().join(format!(
            "switchyard-unit-test-{}-rollback",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let stack = dir.join("stack");
        init_stack(
            &stack,
            DEFAULT_PORT_START as i128,
            DEFAULT_RANGE_SIZE as i128,
            DEFAULT_RANGE_COUNT as i128,
        )
        .unwrap();
        let broken_save = |_: &Path, _: &Registry| -> Result<()> {
            Err(Error::plain("the registry write is broken in this test"))
        };
        let error = claim_with(&stack, "alpha", &BusyBranchGit, &broken_save)
            .expect_err("the claim must fail when the save fails");
        let _ = fs::remove_dir_all(&dir);
        let message = error.message().to_string();
        assert!(
            message.contains("rolling it back was incomplete"),
            "{message}"
        );
        assert!(message.contains("could not be deleted"), "{message}");
    }

    /// The settlement pin of SY-A5, on the saver seam of
    /// SY-A35. A release whose publish fails at its save step,
    /// after the released claim's worktree and branch already
    /// stand removed, leaves the claim's record standing in the
    /// registry over the deleted git state, its furnished
    /// offers rolled back and the wait standing. The retry of
    /// the same release heals the state whole: it takes the
    /// missing worktree prune path, skips the missing branch,
    /// furnishes the wait exactly once, and publishes. The pin
    /// passes on the behaviour as it stands by design, because
    /// the behaviour is the settlement's claim, and it fails on
    /// the plausible wrong repairs, a retry that refuses a
    /// missing worktree or a missing branch, a release that
    /// publishes its record removal ahead of its offers, or a
    /// rollback that leaves a furnished offer standing.
    #[test]
    fn a_release_whose_publish_fails_leaves_a_record_the_retry_heals() {
        let (dir, stack) = unit_stack("release-save-fails");
        claim(&stack, "holder").unwrap();
        claim(&stack, "filler").unwrap();
        let waited = claim_waiting(&stack, "waiter", None, None).unwrap();
        assert!(matches!(waited, ClaimOutcome::Wait(_)));
        let error = release_report_with(&stack, "holder", &ProcessGit, &failing_saver)
            .expect_err("the staged save must fail the release after its offers");
        assert!(
            error.message().contains("staged to fail"),
            "{}",
            error.message()
        );
        let data = load_registry(&stack).unwrap();
        assert!(data.claims.contains_key("holder"));
        assert!(data.claims.contains_key("filler"));
        assert!(!data.claims.contains_key("waiter"));
        assert_eq!(data.waits.len(), 1);
        assert_eq!(data.waits[0].agent, "waiter");
        assert!(!stack.join("worktrees/holder").exists());
        assert!(!stack.join("worktrees/waiter").exists());
        let listing =
            git_result(&ProcessGit, &stack.join(REPO_NAME), &["branch", "--list"]).unwrap();
        assert!(
            !listing.stdout.contains("switchyard/holder"),
            "{}",
            listing.stdout
        );
        assert!(
            !listing.stdout.contains("switchyard/waiter"),
            "{}",
            listing.stdout
        );
        match release(&stack, "holder").unwrap() {
            ReleaseOutcome::Claim(record) => assert_eq!(record.agent, "holder"),
            ReleaseOutcome::Wait(_) => panic!("the retry must release the claim"),
        }
        let data = load_registry(&stack).unwrap();
        assert!(!data.claims.contains_key("holder"));
        assert!(data.waits.is_empty());
        let furnished = data
            .claims
            .get("waiter")
            .expect("the retry furnishes the standing wait");
        assert_eq!((furnished.port_start, furnished.port_end), (20000, 20009));
        assert!(stack.join("worktrees/waiter").is_dir());
        assert!(!stack.join("worktrees/holder").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn timestamps_the_format_writes_parse_and_garbage_does_not() {
        assert!(is_valid_timestamp(&now_stamp()));
        assert!(is_valid_timestamp("2026-11-02T00:00:00+00:00"));
        assert!(is_valid_timestamp("2026-11-02"));
        assert!(!is_valid_timestamp("not a timestamp"));
        assert!(!is_valid_timestamp("2026-13-02T00:00:00+00:00"));
        assert!(!is_valid_timestamp("2026-02-30T00:00:00+00:00"));
        assert!(!is_valid_timestamp(""));
    }

    #[test]
    fn a_replaced_lock_file_fails_the_identity_check() {
        let dir = std::env::temp_dir().join(format!(
            "switchyard-unit-test-{}-lock-identity",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let stack = dir.join("stack");
        init_stack(
            &stack,
            DEFAULT_PORT_START as i128,
            DEFAULT_RANGE_SIZE as i128,
            DEFAULT_RANGE_COUNT as i128,
        )
        .unwrap();
        let held = locked(&stack).unwrap();
        held.verify_current()
            .expect("the lock just taken names the file it holds");
        fs::remove_file(stack.join(LOCK_NAME)).unwrap();
        fs::write(stack.join(LOCK_NAME), "").unwrap();
        let error = held
            .verify_current()
            .expect_err("a replaced lock file is a different file");
        drop(held);
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(error.exit_code(), 1);
        assert!(
            error
                .message()
                .contains("is not the file this command locked"),
            "{}",
            error.message()
        );
    }

    /// A git seam staging the lock tamper from the repair brief.
    /// On the first worktree add it deletes the lock file under
    /// the in flight claim and runs a second claim to completion,
    /// the way a racing claim against a fresh lock file and the
    /// not yet saved registry would.
    struct LockReplacingGit {
        stack: PathBuf,
        fired: std::cell::Cell<bool>,
    }

    impl GitRunner for LockReplacingGit {
        fn result(&self, repo: &Path, args: &[&OsStr]) -> Result<GitOutput> {
            if !self.fired.get()
                && args.first() == Some(&OsStr::new("worktree"))
                && args.get(1) == Some(&OsStr::new("add"))
            {
                self.fired.set(true);
                fs::remove_file(self.stack.join(LOCK_NAME)).unwrap();
                claim(&self.stack, "beta")
                    .expect("the nested claim completes against the fresh lock");
            }
            ProcessGit.result(repo, args)
        }
    }

    #[test]
    fn a_claim_whose_lock_was_replaced_fails_loudly_and_rolls_back() {
        let dir = std::env::temp_dir().join(format!(
            "switchyard-unit-test-{}-lock-replaced",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let stack = dir.join("stack");
        init_stack(&stack, 26000, 5, 4).unwrap();
        let git = LockReplacingGit {
            stack: stack.clone(),
            fired: std::cell::Cell::new(false),
        };
        let error = claim_with(&stack, "alpha", &git, &save_registry)
            .expect_err("the claim under a replaced lock must fail");
        assert_eq!(error.exit_code(), 1);
        assert!(
            error
                .message()
                .contains("is not the file this command locked"),
            "{}",
            error.message()
        );
        let data = load_registry(&stack).unwrap();
        assert_eq!(data.claims.len(), 1);
        let beta = data
            .claims
            .get("beta")
            .expect("only the second claim is recorded");
        assert_eq!((beta.port_start, beta.port_end), (26000, 26004));
        assert!(stack.join("worktrees/beta").is_dir());
        assert!(!stack.join("worktrees/alpha").exists());
        let listing =
            git_result(&ProcessGit, &stack.join(REPO_NAME), &["branch", "--list"]).unwrap();
        assert!(
            listing.stdout.contains("switchyard/beta"),
            "{}",
            listing.stdout
        );
        assert!(
            !listing.stdout.contains("switchyard/alpha"),
            "{}",
            listing.stdout
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_init_beside_a_standing_claim_refuses_and_changes_nothing() {
        let dir = std::env::temp_dir().join(format!(
            "switchyard-unit-test-{}-init-claim",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let stack = dir.join("stack");
        fs::create_dir_all(&stack).unwrap();
        // A root holding only a lock file is the shape a racing
        // or crashed init leaves at the claim: the lock file
        // stands and no registry does. Before the claim, an init
        // here succeeded and built the stack around the standing
        // file; against the claim it must refuse and change
        // nothing.
        fs::write(stack.join(LOCK_NAME), "").unwrap();
        let error = init_stack(&stack, 20000, 10, 16)
            .expect_err("an init beside a standing claim must refuse");
        assert!(
            error
                .message()
                .contains("another init of the same stack is in progress"),
            "{}",
            error.message()
        );
        assert!(stack.join(LOCK_NAME).is_file());
        assert!(!stack.join(REGISTRY_NAME).exists());
        let names: Vec<String> = fs::read_dir(&stack)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec![LOCK_NAME.to_string()]);
        let _ = fs::remove_dir_all(&dir);
    }

    /// A git seam staging the init race of finding SY-A2. On the
    /// outer init's first git call it runs a second init of the
    /// same stack, and the outer init's commit call is staged to
    /// fail, so the outer init rolls back after the second init
    /// has run its course.
    struct RacingInitGit {
        stack: PathBuf,
        fired: std::cell::Cell<bool>,
        nested: std::cell::RefCell<Option<std::result::Result<(), String>>>,
    }

    impl GitRunner for RacingInitGit {
        fn result(&self, repo: &Path, args: &[&OsStr]) -> Result<GitOutput> {
            if !self.fired.get() && args.first() == Some(&OsStr::new("init")) {
                self.fired.set(true);
                let nested = init_stack_with(&self.stack, 20000, 10, 16, &ProcessGit)
                    .map(|_| ())
                    .map_err(|error| error.message().to_string());
                *self.nested.borrow_mut() = Some(nested);
            }
            if args.first() == Some(&OsStr::new("commit")) {
                return Ok(GitOutput {
                    code: 1,
                    stdout_bytes: Vec::new(),
                    stdout: String::new(),
                    stderr: "the commit is staged to fail".to_string(),
                });
            }
            ProcessGit.result(repo, args)
        }
    }

    #[test]
    fn an_init_racing_another_init_is_refused_at_the_claim() {
        let dir = std::env::temp_dir().join(format!(
            "switchyard-unit-test-{}-init-race",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let stack = dir.join("stack");
        let git = RacingInitGit {
            stack: stack.clone(),
            fired: std::cell::Cell::new(false),
            nested: std::cell::RefCell::new(None),
        };
        let error = init_stack_with(&stack, 20000, 10, 16, &git)
            .expect_err("the staged commit failure must fail the outer init");
        assert!(
            error.message().contains("the commit is staged to fail"),
            "{}",
            error.message()
        );
        // The nested init met the outer init's claim and refused
        // there. Before the claim stood, the nested init in this
        // staging refused at the repo path check instead, with a
        // message naming that path, because the outer attempt
        // has already created the repo path when the seam fires;
        // and a second init that started before the first one
        // created anything completed, and the first init's
        // rollback then removed the stack it had built. The
        // assertion on the claim's own message fails against
        // the code before the claim.
        let nested_error = git
            .nested
            .borrow()
            .as_ref()
            .expect("the nested init ran")
            .as_ref()
            .expect_err("the nested init must refuse at the claim")
            .clone();
        assert!(
            nested_error.contains("another init of the same stack is in progress"),
            "{nested_error}"
        );
        // The outer init's rollback removed its claim with the
        // rest of what it made, so the root is gone and a fresh
        // init succeeds on the ground the race ran over.
        assert!(!stack.exists(), "the failed init left the root standing");
        init_stack(&stack, 20000, 10, 16).unwrap();
        let data = load_registry(&stack).unwrap();
        assert_eq!(data.port_pool.start, 20000);
        let _ = fs::remove_dir_all(&dir);
    }

    /// The gate of SY-A3. A shape the validator refuses returns
    /// None from stamp_micros rather than an instant computed
    /// past the refusal, one shape for each range the validator
    /// checks and one for the colonless basic time its grammar
    /// does not carry. Every shape below computed an instant on
    /// the code before the gate, so each assertion fails there
    /// for the real reason.
    #[test]
    fn stamp_micros_refuses_every_shape_the_validator_refuses() {
        for shape in [
            "2026-13-02T10:00:00Z",
            "2026-11-32T10:00:00Z",
            "2026-02-30T10:00:00Z",
            "2026-11-02T24:00:00Z",
            "2026-11-02T10:60:00Z",
            "2026-11-02T10:00:60Z",
            "2026-11-02T10:00:00+24:00",
            "20261102T100000",
        ] {
            assert!(!is_valid_timestamp(shape), "{shape}");
            assert_eq!(stamp_micros(shape), None, "{shape}");
        }
    }

    #[test]
    fn stamp_micros_reads_every_shape_the_validator_accepts() {
        let whole = stamp_micros("2026-11-02T10:00:00Z").unwrap();
        for shape in [
            "2026-11-02T10:00:00+00:00",
            "2026-11-02T10:00:00.000Z",
            "2026-11-02T10:00Z",
            "2026-11-02T10:00",
            "2026-11-02T10",
            "2026-11-02T12:00+02",
            "2026-11-02T12:00:00+02:00",
            "2026-11-02T12:00:30+02:00:30",
            "2026-11-02T05:00-05:00",
            "2026-11-02T05:00:00-0500",
            "20261102T10:00:00Z",
        ] {
            assert!(is_valid_timestamp(shape), "{shape}");
            assert_eq!(stamp_micros(shape), Some(whole), "{shape}");
        }
        // The no separator basic shape the SY-A4 examination
        // settled: a basic date run into a basic time with no
        // separator character is refused by both readers, the
        // validator at its separator step and stamp_micros at
        // its offset match, so neither computes an instant for
        // it. The pin passes on the code as it stands by design
        // and fails on the plausible wrong repairs, a validator
        // loosened to accept the shape or a reader taught to
        // compute its instant.
        assert!(!is_valid_timestamp("20261102100000"));
        assert_eq!(stamp_micros("20261102100000"), None);
        assert_eq!(
            stamp_micros("2026-11-02"),
            Some(days_from_civil(2026, 11, 2) as i128 * 86_400_000_000)
        );
    }

    /// A registry save staged to fail, for the queue log bound
    /// pins below. The appends of SY-23 stand before the publish,
    /// so a claim driven with this saver leaves its queue lines
    /// standing for state that was never published.
    fn failing_saver(_stack: &Path, _data: &Registry) -> Result<()> {
        Err(Error::plain("the save is staged to fail in this test"))
    }

    /// The long fraction of SY-A41. A fraction past six digits
    /// computes the micros of its first six digits, exactly as
    /// the standing division computed them, and a fraction far
    /// past the width an i128 accumulation holds computes them
    /// too, where the standing accumulation overflowed. The
    /// grammar stands unchanged, so the validator still accepts
    /// the shape, and the expiry comparison answers by the
    /// truncated instant.
    #[test]
    fn stamp_micros_truncates_a_long_fraction_without_overflow() {
        let nines = format!("2026-11-02T10:00:00.{}Z", "9".repeat(50));
        assert!(is_valid_timestamp(&nines));
        assert_eq!(
            stamp_micros(&nines),
            stamp_micros("2026-11-02T10:00:00.999999Z")
        );
        let zeros = format!("2026-11-02T10:00:00.{}Z", "0".repeat(50));
        assert!(is_valid_timestamp(&zeros));
        assert_eq!(stamp_micros(&zeros), stamp_micros("2026-11-02T10:00:00Z"));
        let wait = Wait {
            agent: "waiter".to_string(),
            profile: "plain".to_string(),
            recorded_at: nines,
            wait_for: Some(1),
            score: None,
            confidence: None,
            model: None,
            fallback: "none".to_string(),
        };
        assert!(!wait_expired(&wait, "2026-11-02T10:00:01Z"));
        assert!(wait_expired(&wait, "2026-11-02T10:00:02Z"));
    }

    fn read_queue_lines(stack: &Path) -> Vec<serde_json::Value> {
        let text = fs::read_to_string(stack.join(QUEUE_LOG_NAME)).unwrap();
        text.lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    fn unit_stack(tag: &str) -> (PathBuf, PathBuf) {
        let dir =
            std::env::temp_dir().join(format!("switchyard-unit-test-{}-{tag}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let stack = dir.join("stack");
        init_stack(&stack, 20000, 10, 2).unwrap();
        (dir, stack)
    }

    /// The bound the Round 5 amendment records beside SY-23,
    /// first half. A publish that fails after its appends leaves
    /// the queued line standing, and the leftover line changes no
    /// later outcome, and where the wait later joins in truth and
    /// leaves, its leaving line recovers the digest of its own
    /// genuine joining line and never the leftover's.
    #[test]
    fn a_leftover_queued_line_yields_to_the_genuine_joining_line() {
        let (dir, stack) = unit_stack("leftover-queued");
        claim(&stack, "holder-0").unwrap();
        claim(&stack, "holder-1").unwrap();
        let error = claim_waiting_with(&stack, "w1", None, None, &ProcessGit, &failing_saver)
            .expect_err("the staged save must fail after the append");
        assert!(
            error.message().contains("staged to fail"),
            "{}",
            error.message()
        );
        let data = load_registry(&stack).unwrap();
        assert!(data.waits.is_empty());
        let lines = read_queue_lines(&stack);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0]["kind"], "queued");
        assert_eq!(lines[0]["agent"], "w1");
        let leftover_digest = lines[0]["request_sha256"].as_str().unwrap().to_string();
        assert_eq!(
            lines[0]["request_bytes"],
            serde_json::json!(scoring_request("plain", 1, &[], &[], None, None).len())
        );
        // Stand a roomy wait, so the vignette of the genuine
        // attempt counts a standing wait the leftover attempt
        // never saw. The pool stays full, so the genuine
        // attempt waits as well, on its own request bytes.
        let freed = claim_profile_waiting(&stack, "w0", Profile::Roomy, None, None).unwrap();
        assert!(matches!(freed, ClaimOutcome::Wait(_)));
        let before = load_registry(&stack).unwrap();
        let genuine_request =
            scoring_request("plain", 1, &before.waits, &free_runs(&before), None, None);
        let genuine_digest = sha256_hex(genuine_request.as_bytes());
        assert_ne!(genuine_digest, leftover_digest);
        let waited = claim_waiting(&stack, "w1", None, None).unwrap();
        assert!(matches!(waited, ClaimOutcome::Wait(_)));
        release(&stack, "holder-0").unwrap();
        let lines = read_queue_lines(&stack);
        let furnished: Vec<&serde_json::Value> = lines
            .iter()
            .filter(|line| line["kind"] == "furnished" && line["agent"] == "w1")
            .collect();
        assert_eq!(furnished.len(), 1);
        assert_eq!(
            furnished[0]["request_sha256"],
            serde_json::json!(genuine_digest)
        );
        let data = load_registry(&stack).unwrap();
        assert!(data.claims.contains_key("w1"));
        assert_eq!(data.waits.len(), 1);
        assert_eq!(data.waits[0].agent, "w0");
        let _ = fs::remove_dir_all(&dir);
    }

    /// The bound the Round 5 amendment records beside SY-23,
    /// second half. A leftover leaving line, appended by an act
    /// whose publish then failed, for a wait that still stands,
    /// removes that wait's digest from the recovery of SY-23, so
    /// the genuine leaving line of that wait carries its digest
    /// fields as null rather than as a digest it did not
    /// recover, and no outcome of any act changes for it.
    #[test]
    fn a_leftover_leaving_line_costs_the_genuine_leaving_line_its_digest() {
        let (dir, stack) = unit_stack("leftover-leaving");
        claim(&stack, "holder-0").unwrap();
        claim(&stack, "holder-1").unwrap();
        let waited = claim_waiting(&stack, "w1", Some(60), None).unwrap();
        assert!(matches!(waited, ClaimOutcome::Wait(_)));
        let lines = read_queue_lines(&stack);
        assert_eq!(lines.len(), 1);
        let digest = lines[0]["request_sha256"].as_str().unwrap().to_string();
        // Move the wait's recorded instant behind its bound, so
        // the next act sweeps it as expired.
        let path = stack.join(REGISTRY_NAME);
        let text = fs::read_to_string(&path).unwrap();
        let mut document: serde_json::Value = serde_json::from_str(&text).unwrap();
        document["waits"][0]["recorded_at"] = "2026-11-02T00:00:00+00:00".into();
        fs::write(
            &path,
            serde_json::to_string_pretty(&document).unwrap() + "\n",
        )
        .unwrap();
        // An act whose sweep appends the expired line and whose
        // publish then fails, leaving the line standing for a
        // wait the registry still holds.
        let error = claim_waiting_with(&stack, "w2", None, None, &ProcessGit, &failing_saver)
            .expect_err("the staged save must fail after the appends");
        assert!(
            error.message().contains("staged to fail"),
            "{}",
            error.message()
        );
        let data = load_registry(&stack).unwrap();
        assert_eq!(data.waits.len(), 1);
        assert_eq!(data.waits[0].agent, "w1");
        let lines = read_queue_lines(&stack);
        let leftover: Vec<&serde_json::Value> = lines
            .iter()
            .filter(|line| line["kind"] == "expired" && line["agent"] == "w1")
            .collect();
        assert_eq!(leftover.len(), 1);
        assert_eq!(leftover[0]["request_sha256"], serde_json::json!(digest));
        // The genuine leaving, in a later release. The second
        // wait was never published, so it stands nowhere, and a
        // fresh claim by its agent takes the freed range at
        // once, which is the outcome the leftover lines were
        // never going to change.
        let outcome = release(&stack, "holder-0").unwrap();
        assert!(matches!(outcome, ReleaseOutcome::Claim(_)));
        let data = load_registry(&stack).unwrap();
        assert!(!data.claims.contains_key("holder-0"));
        assert!(data.waits.is_empty());
        let record = claim(&stack, "w2").unwrap();
        assert_eq!((record.port_start, record.port_end), (20000, 20009));
        let lines = read_queue_lines(&stack);
        let expired: Vec<&serde_json::Value> = lines
            .iter()
            .filter(|line| line["kind"] == "expired" && line["agent"] == "w1")
            .collect();
        assert_eq!(expired.len(), 2);
        assert_eq!(
            expired[1]["request_sha256"],
            serde_json::Value::Null,
            "{expired:?}"
        );
        assert_eq!(expired[1]["request_bytes"], serde_json::Value::Null);
        let _ = fs::remove_dir_all(&dir);
    }

    /// The digest recovery of SY-A6 decides from the end of the
    /// log. A queued line carrying no byte count decides nothing,
    /// a torn final line decides nothing, and a leaving line
    /// standing nearer the end than the joining line settles the
    /// pair as gone, each the outcome the forward scan settled.
    #[test]
    fn the_digest_recovery_decides_from_the_end_of_the_log() {
        let (dir, stack) = unit_stack("digest-reverse");
        let mut lines: Vec<String> = Vec::new();
        lines.push(format!(
            "{{\"agent\":\"w2\",\"kind\":\"queued\",\"request_sha256\":\"{}\",\"request_bytes\":5}}",
            "f".repeat(64)
        ));
        lines.push(
            "{\"agent\":\"w2\",\"kind\":\"expired\",\"request_sha256\":null,\"request_bytes\":null}"
                .to_string(),
        );
        lines.push(format!(
            "{{\"agent\":\"w1\",\"kind\":\"queued\",\"request_sha256\":\"{}\",\"request_bytes\":111}}",
            "a".repeat(64)
        ));
        for index in 0..50 {
            lines.push(format!(
                "{{\"agent\":\"other-{index}\",\"kind\":\"queued\",\"request_sha256\":\"{}\",\"request_bytes\":222}}",
                "b".repeat(64)
            ));
        }
        lines
            .push("{\"agent\":\"w1\",\"kind\":\"queued\",\"request_sha256\":\"cccc\"}".to_string());
        let mut text = lines.join("\n");
        text.push('\n');
        text.push_str("{\"agent\":\"w1\",\"kind\":\"que");
        fs::write(stack.join(QUEUE_LOG_NAME), text).unwrap();
        let wanted: BTreeSet<&str> = ["w1", "w2"].into_iter().collect();
        let digests = queued_digests(&stack, &wanted);
        assert_eq!(digests.len(), 1);
        assert_eq!(digests["w1"], ("a".repeat(64), 111));
        let _ = fs::remove_dir_all(&dir);
    }

    /// The digest recovery crosses chunk boundaries: a joining
    /// line standing at the head of a log longer than one scan
    /// chunk still decides its agent, with more than a chunk of
    /// later lines for other agents standing behind it.
    #[test]
    fn the_digest_recovery_crosses_chunk_boundaries() {
        let (dir, stack) = unit_stack("digest-chunks");
        let mut text = format!(
            "{{\"agent\":\"w1\",\"kind\":\"queued\",\"request_sha256\":\"{}\",\"request_bytes\":7}}\n",
            "d".repeat(64)
        );
        let filler = format!(
            "{{\"agent\":\"filler\",\"kind\":\"queued\",\"request_sha256\":\"{}\",\"request_bytes\":1}}\n",
            "e".repeat(64)
        );
        while text.len() < 70_000 {
            text.push_str(&filler);
        }
        fs::write(stack.join(QUEUE_LOG_NAME), text).unwrap();
        let wanted: BTreeSet<&str> = ["w1"].into_iter().collect();
        let digests = queued_digests(&stack, &wanted);
        assert_eq!(digests.len(), 1);
        assert_eq!(digests["w1"], ("d".repeat(64), 7));
        let _ = fs::remove_dir_all(&dir);
    }

    /// The first fit search of SY-A44 over a fragmented pool.
    /// Claims stand on slots 0, 2, and 5 of eight, so the free
    /// runs stand as slot 1 alone, slots 3 and 4, and slots 6
    /// and 7, and the search answers the first run that reaches
    /// each draw and refuses the draws no run reaches. The pin
    /// passes against the search as it stood, the repair being
    /// behavior identical; its work is to fail against a search
    /// that returns a later run or a longer run, or one that
    /// miscounts at the pool's end.
    #[test]
    fn free_run_finds_the_first_run_in_a_fragmented_pool() {
        let dir = std::env::temp_dir().join(format!(
            "switchyard-unit-test-{}-free-run",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let stack = dir.join("stack");
        init_stack(&stack, 20000, 10, 8).unwrap();
        for index in 0..6 {
            claim(&stack, &format!("holder-{index}")).unwrap();
        }
        release(&stack, "holder-1").unwrap();
        release(&stack, "holder-3").unwrap();
        release(&stack, "holder-4").unwrap();
        let data = load_registry(&stack).unwrap();
        assert_eq!(free_run(&data, 1), Some((20010, 20019)));
        assert_eq!(free_run(&data, 2), Some((20030, 20049)));
        assert_eq!(free_run(&data, 3), None);
        assert_eq!(free_run(&data, 8), None);
        release(&stack, "holder-0").unwrap();
        release(&stack, "holder-2").unwrap();
        release(&stack, "holder-5").unwrap();
        let data = load_registry(&stack).unwrap();
        assert_eq!(free_run(&data, 8), Some((20000, 20079)));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_registry_orders_sync_file_before_rename_and_sync_dir_and_preserves_plants() {
        use std::cell::{Cell, RefCell};

        struct RecordingOps {
            events: RefCell<Vec<&'static str>>,
            suffix_calls: Cell<usize>,
            fail_sync_file: bool,
            fail_sync_dir_check: PathBuf,
            before_bytes: Vec<u8>,
        }

        impl PublishOps for RecordingOps {
            fn draw_suffix(&self) -> String {
                let call = self.suffix_calls.get();
                self.suffix_calls.set(call + 1);
                if call == 0 {
                    "planted".to_string()
                } else {
                    format!("fresh-{call}")
                }
            }

            fn sync_file(&self, file: &fs::File) -> io::Result<()> {
                self.events.borrow_mut().push("sync_file");
                assert_eq!(
                    fs::read(self.fail_sync_dir_check.join(REGISTRY_NAME)).unwrap(),
                    self.before_bytes,
                    "sync_file must run before rename replaces the registry"
                );
                if self.fail_sync_file {
                    return Err(io::Error::other("staged sync_file failure"));
                }
                file.sync_all()
            }

            fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
                self.events.borrow_mut().push("rename");
                fs::rename(from, to)
            }

            fn sync_dir(&self, stack: &Path) {
                self.events.borrow_mut().push("sync_dir");
                assert_ne!(
                    fs::read(stack.join(REGISTRY_NAME)).unwrap(),
                    self.before_bytes,
                    "sync_dir must run after rename has published the new registry"
                );
                if let Ok(dir) = fs::File::open(stack) {
                    let _ = dir.sync_all();
                }
            }
        }

        let (dir, stack) = unit_stack("save-seam");
        let planted = stack.join(format!("{REGISTRY_NAME}.tmp-planted"));
        fs::write(&planted, b"planted sentinel\n").unwrap();
        let before_bytes = fs::read(stack.join(REGISTRY_NAME)).unwrap();
        let mut updated = load_registry(&stack).unwrap();
        updated.port_pool.range_count = 4;

        let failing_ops = RecordingOps {
            events: RefCell::new(Vec::new()),
            suffix_calls: Cell::new(0),
            fail_sync_file: true,
            fail_sync_dir_check: stack.clone(),
            before_bytes: before_bytes.clone(),
        };
        let error = save_registry_with_ops(&stack, &updated, &failing_ops)
            .expect_err("sync_file failure must abort publication");
        assert!(
            error.message().contains("staged sync_file failure"),
            "{}",
            error.message()
        );
        assert_eq!(*failing_ops.events.borrow(), vec!["sync_file"]);
        assert_eq!(fs::read(stack.join(REGISTRY_NAME)).unwrap(), before_bytes);
        assert_eq!(
            fs::read(&planted).unwrap(),
            b"planted sentinel\n",
            "AlreadyExists retry must never remove a file save_registry did not create"
        );
        for entry in fs::read_dir(&stack).unwrap() {
            let name = entry.unwrap().file_name().to_string_lossy().into_owned();
            if name != format!("{REGISTRY_NAME}.tmp-planted") {
                assert!(!name.contains(".tmp-"), "leftover temp file: {name}");
            }
        }

        let good_ops = RecordingOps {
            events: RefCell::new(Vec::new()),
            suffix_calls: Cell::new(0),
            fail_sync_file: false,
            fail_sync_dir_check: stack.clone(),
            before_bytes,
        };
        save_registry_with_ops(&stack, &updated, &good_ops).unwrap();
        assert_eq!(
            *good_ops.events.borrow(),
            vec!["sync_file", "rename", "sync_dir"]
        );
        assert_eq!(load_registry(&stack).unwrap().port_pool.range_count, 4);
        assert_eq!(fs::read(&planted).unwrap(), b"planted sentinel\n");
        for entry in fs::read_dir(&stack).unwrap() {
            let name = entry.unwrap().file_name().to_string_lossy().into_owned();
            if name != format!("{REGISTRY_NAME}.tmp-planted") {
                assert!(!name.contains(".tmp-"), "leftover temp file: {name}");
            }
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn select_span_skips_probing_isolated_short_free_slots() {
        use std::cell::RefCell;

        struct RecordingProber {
            probed: RefCell<Vec<u16>>,
        }

        impl PortProber for RecordingProber {
            fn is_port_free(&self, port: u16) -> bool {
                self.probed.borrow_mut().push(port);
                true
            }
        }

        let (dir, stack) = unit_stack("select-span-short-gap");
        init_stack(&stack.join("sub"), 20_000, 4, 4).unwrap();
        let sub = stack.join("sub");
        // Occupy slot 1 (20004..=20007), leaving isolated 1-slot gap [0] and 2-slot run [2, 3].
        let mut reg = load_registry(&sub).unwrap();
        reg.claims.insert(
            "holder".to_string(),
            Record {
                agent: "holder".to_string(),
                branch: "switchyard/holder".to_string(),
                worktree: "worktrees/holder".to_string(),
                port_start: 20_004,
                port_end: 20_007,
                database: "switchyard_holder".to_string(),
                env_file: "worktrees/holder/.env.switchyard".to_string(),
                claimed_at: "2026-11-27T00:00:00+00:00".to_string(),
                // Mechanical consequence of SY-32: Record carries optional expires_at, None for unbounded claims.
                expires_at: None,
            },
        );
        let prober = RecordingProber {
            probed: RefCell::new(Vec::new()),
        };
        let span = select_span(&reg, 2, true, &prober).unwrap();
        assert_eq!(span, (20_008, 20_015));
        assert_eq!(
            *prober.probed.borrow(),
            (20_008..=20_015).collect::<Vec<u16>>()
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn ipv6_bind_error_means_disabled_distinguishes_disabled_family_from_in_use_errors() {
        assert!(ipv6_bind_error_means_disabled(&io::Error::new(
            io::ErrorKind::AddrNotAvailable,
            "ipv6 loopback disabled"
        )));
        assert!(ipv6_bind_error_means_disabled(
            &io::Error::from_raw_os_error(libc::EADDRNOTAVAIL)
        ));
        assert!(ipv6_bind_error_means_disabled(
            &io::Error::from_raw_os_error(libc::EAFNOSUPPORT)
        ));
        assert!(ipv6_bind_error_means_disabled(
            &io::Error::from_raw_os_error(libc::EPROTONOSUPPORT)
        ));

        assert!(!ipv6_bind_error_means_disabled(&io::Error::new(
            io::ErrorKind::AddrInUse,
            "port bound"
        )));
        assert!(!ipv6_bind_error_means_disabled(
            &io::Error::from_raw_os_error(libc::EADDRINUSE)
        ));
        assert!(!ipv6_bind_error_means_disabled(&io::Error::new(
            io::ErrorKind::PermissionDenied,
            "permission denied"
        )));
        assert!(!ipv6_bind_error_means_disabled(
            &io::Error::from_raw_os_error(libc::EACCES)
        ));
    }
}
