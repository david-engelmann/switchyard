//! Discriminating integration tests for slice SY-S4 obligations
//! SY-32 (quarantine-safe claim leases, `renew`, `expired/`,
//! `switchyard-claims.jsonl`, and `doctor --prune-expired`),
//! SY-33 (async-signal-safe `claim --wait --block`, `--poll-ms`, and
//! `cancel_wait_only`), and SY-34 (`-j`/`--json`, `status`,
//! `SWITCHYARD_STACK`, `-V`/`--version`, `completions`, and
//! `examples/reference_judge.py`).
//!
//! Every fixture is synthetic and runs completely offline inside
//! temporary directories.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use switchyard::{
    CancelWaitOutcome, ClaimCallOptions, DoctorOptions, CLAIMS_LOG_NAME, QUEUE_LOG_NAME,
    REGISTRY_NAME, REPO_NAME, ROUTING_LOG_NAME, WORKTREES_NAME,
};

static COUNTER: AtomicUsize = AtomicUsize::new(0);

struct TempDir(PathBuf);

impl std::ops::Deref for TempDir {
    type Target = Path;

    fn deref(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn temp_dir(tag: &str) -> TempDir {
    git_config_global();
    make_temp_dir(tag)
}

fn make_temp_dir(tag: &str) -> TempDir {
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!(
        "switchyard-s4-test-{}-{n}-{tag}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    TempDir(dir)
}

/// The harness-owned global git configuration, written once per
/// test process. Git detaches background auto-maintenance by
/// default, and the housekeeping rewrites files under .git while
/// it runs, which races the whole-tree snapshots the
/// changes-nothing pins in this file compare. The configuration
/// disables maintenance and automatic garbage collection, so no
/// detached housekeeping ever runs on a fixture repository. This
/// suite drives git work through child processes and through the
/// library in this process, so the writer delivers the
/// configuration both ways at once. It returns the path for the
/// spawn seats to set on their commands, and it stands the
/// variable in the process environment as it writes the file,
/// because the library builds the environment of its git children
/// from the calling environment. temp_dir invokes the writer
/// before it hands out a root, and every stack in this suite
/// stands under a temp_dir root, so the variable stands before
/// any stack is built and before any in-process library call can
/// reach git. The writer takes its own directory from the raw
/// constructor under temp_dir, so the invocation at the head
/// of temp_dir never re-enters this lock. This file is its own
/// integration test crate, so it carries its own copy of the
/// writer tests/switchyard.rs and tests/queue.rs carry. The
/// directory stands for the life of the process, so its TempDir
/// guard is forgotten rather than dropped.
fn git_config_global() -> &'static Path {
    static CONFIG: OnceLock<PathBuf> = OnceLock::new();
    CONFIG.get_or_init(|| {
        let holder = make_temp_dir("git-config");
        let path = holder.join("gitconfig");
        std::fs::write(&path, "[maintenance]\n\tauto = false\n[gc]\n\tauto = 0\n").unwrap();
        std::env::set_var("GIT_CONFIG_GLOBAL", &path);
        std::mem::forget(holder);
        path
    })
}

fn run_cli(args: &[&str]) -> (i32, String, String) {
    run_cli_env(args, &[])
}

fn run_cli_env(args: &[&str], env: &[(&str, &str)]) -> (i32, String, String) {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_switchyard"));
    cmd.env("GIT_CONFIG_GLOBAL", git_config_global());
    cmd.env_remove("SWITCHYARD_STACK");
    cmd.args(args);
    for (k, v) in env {
        cmd.env(k, v);
    }
    let output = cmd.output().unwrap();
    (
        output.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

fn git(cwd: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", git_config_global())
        .output()
        .unwrap();
    assert_eq!(
        output.status.code(),
        Some(0),
        "git {:?} in {} failed: {}",
        args,
        cwd.display(),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn read_registry(stack: &Path) -> serde_json::Value {
    serde_json::from_str(&fs::read_to_string(stack.join(REGISTRY_NAME)).unwrap()).unwrap()
}

fn write_registry(stack: &Path, doc: &serde_json::Value) {
    fs::write(
        stack.join(REGISTRY_NAME),
        serde_json::to_string_pretty(doc).unwrap() + "\n",
    )
    .unwrap();
}

fn snapshot(root: &Path) -> BTreeMap<String, Option<Vec<u8>>> {
    fn walk(dir: &Path, root: &Path, out: &mut BTreeMap<String, Option<Vec<u8>>>) {
        let mut entries: Vec<PathBuf> = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        entries.sort();
        for path in entries {
            let rel = path
                .strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .into_owned();
            let meta = path.symlink_metadata().unwrap();
            if meta.is_dir() && !meta.file_type().is_symlink() {
                out.insert(rel, None);
                walk(&path, root, out);
            } else if meta.file_type().is_symlink() {
                let target = fs::read_link(&path).unwrap();
                out.insert(
                    rel,
                    Some(target.to_string_lossy().into_owned().into_bytes()),
                );
            } else {
                out.insert(rel, Some(fs::read(&path).unwrap()));
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(root, root, &mut out);
    out
}

fn sorted_keys(val: &serde_json::Value) -> Vec<String> {
    val.as_object().unwrap().keys().cloned().collect()
}

fn parse_utc_micros(stamp: &str) -> i128 {
    let core = stamp
        .strip_suffix("+00:00")
        .unwrap_or_else(|| panic!("expected +00:00 UTC suffix in {stamp}"));
    let (date_str, time_str) = core.split_once('T').unwrap();
    let mut d = date_str.split('-');
    let year: i64 = d.next().unwrap().parse().unwrap();
    let month: i64 = d.next().unwrap().parse().unwrap();
    let day: i64 = d.next().unwrap().parse().unwrap();

    let (hms, frac_us) = match time_str.split_once('.') {
        Some((h, f)) => {
            let padded = format!("{f:0<6}");
            (h, padded[..6].parse::<i128>().unwrap())
        }
        None => (time_str, 0),
    };
    let mut t = hms.split(':');
    let hour: i128 = t.next().unwrap().parse().unwrap();
    let minute: i128 = t.next().unwrap().parse().unwrap();
    let second: i128 = t.next().unwrap().parse().unwrap();

    let y = year - if month <= 2 { 1 } else { 0 };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = month + if month > 2 { -3 } else { 9 };
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = (era * 146097 + doe - 719468) as i128;

    (((days * 86_400) + hour * 3600 + minute * 60 + second) * 1_000_000) + frac_us
}

fn wait_with_deadline(mut child: std::process::Child, timeout: Duration) -> std::process::Output {
    use std::io::Read;

    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();
    let out_thread = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(ref mut pipe) = stdout_pipe {
            let _ = pipe.read_to_end(&mut buf);
        }
        buf
    });
    let err_thread = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(ref mut pipe) = stderr_pipe {
            let _ = pipe.read_to_end(&mut buf);
        }
        buf
    });

    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait().unwrap() {
            Some(status) => {
                let stdout = out_thread.join().unwrap();
                let stderr = err_thread.join().unwrap();
                return std::process::Output {
                    status,
                    stdout,
                    stderr,
                };
            }
            None => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    let stderr = String::from_utf8_lossy(&err_thread.join().unwrap()).into_owned();
                    panic!("child process timed out after {timeout:?}; stderr: {stderr}");
                }
                std::thread::sleep(Duration::from_millis(15));
            }
        }
    }
}

// =========================================================================
// Obligation SY-32: TTL schema, corrupt validation, lazy sweep, quarantine,
// switchyard-claims.jsonl, serve_offers first dibs, and renew
// =========================================================================

#[test]
fn non_ttl_claims_preserve_round1_eight_keys_and_corrupt_ttl_fields_fail_closed_at_exit_2() {
    let base = temp_dir("ttl-schema-and-corrupt");
    let stack = base.join("stack");
    let stack_str = stack.to_string_lossy().into_owned();
    let (code, _, err) = run_cli(&["init", "--stack", &stack_str, "--range-count", "2"]);
    assert_eq!(code, 0, "{err}");

    // Non-TTL claim omits expires_at and wait_claim_ttls completely.
    let (code, out, err) = run_cli(&["claim", "alpha", "--stack", &stack_str]);
    assert_eq!(code, 0, "{err}");
    assert!(!out.contains("expires_at"), "{out}");

    let reg = read_registry(&stack);
    assert_eq!(sorted_keys(&reg), vec!["claims", "port_pool", "version"]);
    assert_eq!(
        sorted_keys(&reg["claims"]["alpha"]),
        vec![
            "agent",
            "branch",
            "claimed_at",
            "database",
            "env_file",
            "port_end",
            "port_start",
            "worktree",
        ]
    );

    // TTL claim carries 9th key expires_at and prints expires_at on human stdout.
    let (code, out, err) = run_cli(&["claim", "beta", "--ttl", "120", "--stack", &stack_str]);
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("expires_at "), "{out}");
    let reg_ttl = read_registry(&stack);
    assert_eq!(
        sorted_keys(&reg_ttl["claims"]["beta"]),
        vec![
            "agent",
            "branch",
            "claimed_at",
            "database",
            "env_file",
            "expires_at",
            "port_end",
            "port_start",
            "worktree",
        ]
    );

    // Queue a waiter with --ttl so we have a valid wait template for corruption checks.
    let (code, _, err) = run_cli(&[
        "claim", "waiter", "--wait", "--ttl", "300", "--stack", &stack_str,
    ]);
    assert_eq!(code, 0, "{err}");
    let valid_with_wait = read_registry(&stack);
    assert_eq!(valid_with_wait["wait_claim_ttls"]["waiter"], 300);
    // Wait object itself keeps exact 8 SY-18 keys.
    assert_eq!(
        sorted_keys(&valid_with_wait["waits"][0]),
        vec![
            "agent",
            "confidence",
            "fallback",
            "model",
            "profile",
            "recorded_at",
            "score",
            "wait_for",
        ]
    );

    // Corrupt expires_at and wait_claim_ttls shapes must fail at exit 2 with zero disk mutation.
    let mut bad_cases: Vec<String> = Vec::new();

    let mut non_str_exp = valid_with_wait.clone();
    non_str_exp["claims"]["beta"]["expires_at"] = serde_json::json!(12345);
    bad_cases.push(serde_json::to_string_pretty(&non_str_exp).unwrap());

    let mut invalid_ts_exp = valid_with_wait.clone();
    invalid_ts_exp["claims"]["beta"]["expires_at"] = serde_json::json!("not-a-timestamp");
    bad_cases.push(serde_json::to_string_pretty(&invalid_ts_exp).unwrap());

    let mut inverted_exp = valid_with_wait.clone();
    inverted_exp["claims"]["beta"]["claimed_at"] = serde_json::json!("2026-11-10T12:00:00+00:00");
    inverted_exp["claims"]["beta"]["expires_at"] = serde_json::json!("2026-11-10T11:59:59+00:00");
    bad_cases.push(serde_json::to_string_pretty(&inverted_exp).unwrap());

    let mut empty_wct = valid_with_wait.clone();
    empty_wct["wait_claim_ttls"] = serde_json::json!({});
    bad_cases.push(serde_json::to_string_pretty(&empty_wct).unwrap());

    let mut list_wct = valid_with_wait.clone();
    list_wct["wait_claim_ttls"] = serde_json::json!([300]);
    bad_cases.push(serde_json::to_string_pretty(&list_wct).unwrap());

    let mut ghost_wct = valid_with_wait.clone();
    ghost_wct["wait_claim_ttls"] = serde_json::json!({"alpha": 300});
    bad_cases.push(serde_json::to_string_pretty(&ghost_wct).unwrap());

    let mut zero_wct = valid_with_wait.clone();
    zero_wct["wait_claim_ttls"] = serde_json::json!({"waiter": 0});
    bad_cases.push(serde_json::to_string_pretty(&zero_wct).unwrap());

    let mut huge_wct = valid_with_wait.clone();
    huge_wct["wait_claim_ttls"] = serde_json::json!({"waiter": 31_536_001});
    bad_cases.push(serde_json::to_string_pretty(&huge_wct).unwrap());

    // Duplicate key inside wait_claim_ttls.
    let raw_valid = serde_json::to_string(&valid_with_wait).unwrap();
    let dup_wct = raw_valid.replace(
        r#""wait_claim_ttls":{"waiter":300}"#,
        r#""wait_claim_ttls":{"waiter":300,"waiter":300}"#,
    );
    assert_ne!(dup_wct, raw_valid);
    bad_cases.push(dup_wct);

    for body in bad_cases {
        fs::write(stack.join(REGISTRY_NAME), format!("{body}\n")).unwrap();
        let before = snapshot(&stack);
        for argv in [
            vec!["list", "--stack", &stack_str],
            vec!["status", "alpha", "--stack", &stack_str],
            vec!["doctor", "--stack", &stack_str],
            vec!["claim", "gamma", "--stack", &stack_str],
            vec!["renew", "alpha", "--ttl", "60", "--stack", &stack_str],
        ] {
            let (code, _, err) = run_cli(&argv);
            assert_eq!(code, 2, "{argv:?} on {body} gave {code}: {err}");
            assert!(err.contains("corrupt"), "{err}");
        }
        assert_eq!(snapshot(&stack), before);
    }
}

#[test]
fn expired_claims_stay_untouched_on_read_only_commands_and_quarantine_dirty_worktrees_with_zero_data_loss(
) {
    let base = temp_dir("expiry-quarantine");
    let src = base.join("src");
    fs::create_dir_all(&src).unwrap();
    git(&src, &["init", "-q", "-b", "main"]);
    git(&src, &["config", "user.email", "synthetic@example.invalid"]);
    git(&src, &["config", "user.name", "synthetic"]);
    fs::write(src.join("tracked.txt"), "base line\n").unwrap();
    fs::write(src.join(".gitignore"), ".env.local\n*.sqlite\n").unwrap();
    git(&src, &["add", "tracked.txt", ".gitignore"]);
    git(&src, &["commit", "-q", "-m", "Base commit"]);
    fs::write(src.join(".env.local"), "SEED_TOKEN=clean\n").unwrap();
    fs::write(src.join(".worktreeinclude"), ".env.local\n").unwrap();

    let stack = base.join("stack");
    let stack_str = stack.to_string_lossy().into_owned();
    let (code, _, err) = run_cli(&[
        "init",
        "--stack",
        &stack_str,
        "--from",
        &src.to_string_lossy(),
        "--range-count",
        "4",
    ]);
    assert_eq!(code, 0, "{err}");

    // 1. Clean expired claim (`clean-exp`) with an ahead commit on switchyard/clean-exp.
    // 2. Dirty expired claim (`dirty-exp`) with ahead commit + tracked edit + untracked file + .switchyard.db.
    // 3. Seed-modified expired claim (`seed-exp`) where only `.env.local` was edited.
    // 4. Missing-worktree expired claim (`gone-exp`).
    for agent in ["clean-exp", "dirty-exp", "seed-exp", "gone-exp"] {
        let (code, _, err) = run_cli(&["claim", agent, "--ttl", "60", "--stack", &stack_str]);
        assert_eq!(code, 0, "{err}");
    }

    let wt_clean = stack.join(WORKTREES_NAME).join("clean-exp");
    git(
        &wt_clean,
        &["config", "user.email", "synthetic@example.invalid"],
    );
    git(&wt_clean, &["config", "user.name", "synthetic"]);
    fs::write(wt_clean.join("committed.txt"), "saved commit\n").unwrap();
    git(&wt_clean, &["add", "committed.txt"]);
    git(&wt_clean, &["commit", "-q", "-m", "Clean ahead commit"]);
    let clean_sha = git(&wt_clean, &["rev-parse", "HEAD"]).trim().to_string();

    let wt_dirty = stack.join(WORKTREES_NAME).join("dirty-exp");
    git(
        &wt_dirty,
        &["config", "user.email", "synthetic@example.invalid"],
    );
    git(&wt_dirty, &["config", "user.name", "synthetic"]);
    fs::write(wt_dirty.join("ahead.txt"), "ahead work\n").unwrap();
    git(&wt_dirty, &["add", "ahead.txt"]);
    git(&wt_dirty, &["commit", "-q", "-m", "Dirty ahead commit"]);
    let dirty_sha = git(&wt_dirty, &["rev-parse", "HEAD"]).trim().to_string();
    fs::write(wt_dirty.join("tracked.txt"), "unsaved tracked edit\n").unwrap();
    fs::write(wt_dirty.join("scratch.txt"), "unsaved untracked notes\n").unwrap();
    fs::write(wt_dirty.join(".switchyard.db"), b"sqlite-bytes-preserved").unwrap();

    let wt_seed = stack.join(WORKTREES_NAME).join("seed-exp");
    fs::write(wt_seed.join(".env.local"), "SEED_TOKEN=customized\n").unwrap();

    fs::remove_dir_all(stack.join(WORKTREES_NAME).join("gone-exp")).unwrap();

    // Set all four claims to past timestamps so they stand expired.
    let mut reg = read_registry(&stack);
    for agent in ["clean-exp", "dirty-exp", "seed-exp", "gone-exp"] {
        reg["claims"][agent]["claimed_at"] = serde_json::json!("2020-01-01T00:00:00+00:00");
        reg["claims"][agent]["expires_at"] = serde_json::json!("2020-01-01T00:01:00+00:00");
    }
    write_registry(&stack, &reg);

    // Read-only commands MUST NOT sweep expired claims or alter disk bytes!
    let before_readonly = snapshot(&stack);
    let (code, list_out, err) = run_cli(&["list", "--stack", &stack_str]);
    assert_eq!(code, 0, "{err}");
    assert!(list_out.contains("dirty-exp"), "{list_out}");

    let (code, status_out, err) =
        run_cli(&["status", "dirty-exp", "--json", "--stack", &stack_str]);
    assert_eq!(code, 0, "{err}");
    let status_doc: serde_json::Value = serde_json::from_str(status_out.trim()).unwrap();
    assert_eq!(status_doc["status"], "claimed");
    assert_eq!(status_doc["dirty"], true);
    assert_eq!(status_doc["ahead_commits"], 1);

    let (code, _, err) = run_cli(&["doctor", "--stack", &stack_str]);
    assert_eq!(code, 1, "{err}"); // missing_worktree on gone-exp, still unswept!
    assert_eq!(snapshot(&stack), before_readonly);

    // Now run a lock-taking mutation (`claim fresh --stack ...`): sweeps all 4 expired claims!
    let (code, _, err) = run_cli(&["claim", "fresh", "--stack", &stack_str]);
    assert_eq!(code, 0, "{err}");

    // 1. Clean worktree and missing worktree were NOT quarantined; dirty-exp and seed-exp WERE quarantined!
    assert!(!wt_clean.exists());
    assert!(!wt_dirty.exists());
    assert!(!wt_seed.exists());

    // 2. Branches for clean-exp and dirty-exp still exist in <stack>/repo at exact ahead commits and are UNLOCKED!
    let repo = stack.join(REPO_NAME);
    assert_eq!(
        git(&repo, &["rev-parse", "refs/heads/switchyard/clean-exp"]).trim(),
        clean_sha
    );
    assert_eq!(
        git(&repo, &["rev-parse", "refs/heads/switchyard/dirty-exp"]).trim(),
        dirty_sha
    );
    // Prove switchyard/dirty-exp is unlocked by attaching a temporary worktree to it!
    let verify_unlocked = base.join("verify-unlocked");
    git(
        &repo,
        &[
            "worktree",
            "add",
            &verify_unlocked.to_string_lossy(),
            "switchyard/dirty-exp",
        ],
    );
    git(
        &repo,
        &[
            "worktree",
            "remove",
            "--force",
            &verify_unlocked.to_string_lossy(),
        ],
    );

    // 3. Inspect switchyard-claims.jsonl: 4 lines with exact 9 sorted keys, matching disk quarantine!
    let log_text = fs::read_to_string(stack.join(CLAIMS_LOG_NAME)).unwrap();
    let lines: Vec<serde_json::Value> = log_text
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(lines.len(), 4);
    let mut by_agent: BTreeMap<String, serde_json::Value> = BTreeMap::new();
    for line in lines {
        assert_eq!(
            sorted_keys(&line),
            vec![
                "agent",
                "branch",
                "claimed_at",
                "event",
                "expired_at",
                "expires_at",
                "port_end",
                "port_start",
                "quarantined_to",
            ]
        );
        assert_eq!(line["event"], "expired");
        by_agent.insert(line["agent"].as_str().unwrap().to_string(), line);
    }
    assert_eq!(
        by_agent["clean-exp"]["quarantined_to"],
        serde_json::Value::Null
    );
    assert_eq!(
        by_agent["gone-exp"]["quarantined_to"],
        serde_json::Value::Null
    );

    let dirty_q = by_agent["dirty-exp"]["quarantined_to"]
        .as_str()
        .expect("dirty-exp must quarantine");
    assert!(dirty_q.starts_with("expired/dirty-exp-"), "{dirty_q}");
    let dirty_q_path = stack.join(dirty_q);
    assert_eq!(
        fs::read_to_string(dirty_q_path.join("tracked.txt")).unwrap(),
        "unsaved tracked edit\n"
    );
    assert_eq!(
        fs::read_to_string(dirty_q_path.join("scratch.txt")).unwrap(),
        "unsaved untracked notes\n"
    );
    assert_eq!(
        fs::read(dirty_q_path.join(".switchyard.db")).unwrap(),
        b"sqlite-bytes-preserved"
    );

    let seed_q = by_agent["seed-exp"]["quarantined_to"]
        .as_str()
        .expect("modified seed file must quarantine");
    assert_eq!(
        fs::read_to_string(stack.join(seed_q).join(".env.local")).unwrap(),
        "SEED_TOKEN=customized\n"
    );

    // 4. Deleting switchyard-claims.jsonl changes no command outcome (evidence, not state).
    fs::remove_file(stack.join(CLAIMS_LOG_NAME)).unwrap();
    let (code, list_after, err) = run_cli(&["list", "--json", "--stack", &stack_str]);
    assert_eq!(code, 0, "{err}");
    let list_doc: serde_json::Value = serde_json::from_str(list_after.trim()).unwrap();
    assert_eq!(list_doc["claims"].as_array().unwrap().len(), 1);
    assert_eq!(list_doc["claims"][0]["agent"], "fresh");
}

#[test]
fn expired_claim_sweep_gives_standing_waits_first_dibs_propagates_wait_ttl_surfaces_failures_and_handles_renew(
) {
    let base = temp_dir("first-dibs-and-renew");
    let stack = base.join("stack");
    let stack_str = stack.to_string_lossy().into_owned();
    let (code, _, err) = run_cli(&["init", "--stack", &stack_str, "--range-count", "1"]);
    assert_eq!(code, 0, "{err}");

    // Holder claims the single slot with TTL.
    let (code, _, err) = run_cli(&["claim", "holder", "--ttl", "60", "--stack", &stack_str]);
    assert_eq!(code, 0, "{err}");

    // Queue `blocked-waiter` (whose branch we will pre-create so furnishing it fails under SY-25!)
    // and `good-waiter` with `--ttl 500`.
    let (code, _, err) = run_cli(&[
        "claim",
        "blocked-waiter",
        "--wait",
        "--ttl",
        "300",
        "--stack",
        &stack_str,
    ]);
    assert_eq!(code, 0, "{err}");
    let (code, _, err) = run_cli(&[
        "claim",
        "good-waiter",
        "--wait",
        "--ttl",
        "500",
        "--stack",
        &stack_str,
    ]);
    assert_eq!(code, 0, "{err}");

    // Pre-create refs/heads/switchyard/blocked-waiter so furnishing blocked-waiter fails cleanly!
    git(
        &stack.join(REPO_NAME),
        &["branch", "switchyard/blocked-waiter", "refs/heads/main"],
    );

    // Expire `holder` in registry.
    let mut reg = read_registry(&stack);
    reg["claims"]["holder"]["claimed_at"] = serde_json::json!("2020-01-01T00:00:00+00:00");
    reg["claims"]["holder"]["expires_at"] = serde_json::json!("2020-01-01T00:01:00+00:00");
    write_registry(&stack, &reg);

    // `latecomer` arrives with a non-waiting claim:
    // 1. Lazy sweep expires `holder`.
    // 2. `serve_offers` tries `blocked-waiter` (fails -> SY-25 note on stderr, stays in waits + wait_claim_ttls),
    //    then furnishes `good-waiter` into `claims` with `expires_at` = offer_instant + 500s!
    // 3. `latecomer` sees the 1-slot pool is STILL full (now held by `good-waiter`!) and refuses at exit 1,
    //    while the post-sweep state (`good-waiter` furnished, `holder` expired) remains persisted!
    let (code, _, err) = run_cli(&["claim", "latecomer", "--stack", &stack_str]);
    assert_eq!(code, 1, "{err}");
    assert!(
        err.contains("note: the wait of agent blocked-waiter was skipped, furnishing it failed"),
        "{err}"
    );
    assert!(err.contains("exhausted"), "{err}");

    let post_reg = read_registry(&stack);
    assert!(post_reg["claims"].get("holder").is_none());
    let gw_claimed = post_reg["claims"]["good-waiter"]["claimed_at"]
        .as_str()
        .unwrap();
    let gw_expires = post_reg["claims"]["good-waiter"]["expires_at"]
        .as_str()
        .unwrap();
    assert_eq!(
        parse_utc_micros(gw_expires) - parse_utc_micros(gw_claimed),
        500 * 1_000_000,
        "good-waiter expires_at {gw_expires} != claimed_at {gw_claimed} + 500s"
    );
    assert!(post_reg["wait_claim_ttls"].get("good-waiter").is_none());
    assert_eq!(post_reg["wait_claim_ttls"]["blocked-waiter"], 300);

    // Cancelling `blocked-waiter` via `release` removes `wait_claim_ttls` completely!
    let (code, _, err) = run_cli(&["release", "blocked-waiter", "--stack", &stack_str]);
    assert_eq!(code, 0, "{err}");
    let after_cancel = read_registry(&stack);
    assert!(after_cancel.get("waits").is_none());
    assert!(after_cancel.get("wait_claim_ttls").is_none());

    // `renew` extends `good-waiter` via CLI `renew --json` and deterministically via `renew_claim_at`.
    let (code, out, err) = run_cli(&[
        "renew",
        "good-waiter",
        "--ttl",
        "7200",
        "--json",
        "--stack",
        &stack_str,
    ]);
    assert_eq!(code, 0, "{err}");
    let renew_doc: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
    assert_eq!(sorted_keys(&renew_doc), vec!["agent", "expires_at"]);
    assert_eq!(renew_doc["agent"], "good-waiter");

    let mut pre_renew = read_registry(&stack);
    pre_renew["claims"]["good-waiter"]["claimed_at"] =
        serde_json::json!("2020-01-01T00:00:00+00:00");
    pre_renew["claims"]["good-waiter"]["expires_at"] =
        serde_json::json!("2099-01-01T00:00:00+00:00");
    write_registry(&stack, &pre_renew);

    let renewed =
        switchyard::renew_claim_at(&stack, "good-waiter", 3600, "2030-01-01T00:00:00+00:00")
            .unwrap();
    assert_eq!(renewed.expires_at, "2030-01-01T01:00:00+00:00");

    // `renew` on an unknown agent when NO claim is expired leaves disk untouched and exits 1.
    let snap_before_unknown_renew = snapshot(&stack);
    let (code, _, err) = run_cli(&["renew", "nobody", "--ttl", "60", "--stack", &stack_str]);
    assert_eq!(code, 1, "{err}");
    assert_eq!(snapshot(&stack), snap_before_unknown_renew);

    // `renew` on an already-expired claim sweeps it, persists the sweep, and exits 1 naming expiry!
    let mut exp_reg = read_registry(&stack);
    exp_reg["claims"]["good-waiter"]["claimed_at"] = serde_json::json!("2020-01-01T00:00:00+00:00");
    exp_reg["claims"]["good-waiter"]["expires_at"] = serde_json::json!("2020-01-01T00:05:00+00:00");
    write_registry(&stack, &exp_reg);

    let (code, _, err) = run_cli(&["renew", "good-waiter", "--ttl", "60", "--stack", &stack_str]);
    assert_eq!(code, 1, "{err}");
    assert!(err.contains("expired"), "{err}");
    assert_eq!(read_registry(&stack)["claims"], serde_json::json!({}));

    // `renew` also adds a lease to a previously unbounded claim!
    let (code, _, err) = run_cli(&["claim", "unbounded", "--stack", &stack_str]);
    assert_eq!(code, 0, "{err}");
    assert!(read_registry(&stack)["claims"]["unbounded"]
        .get("expires_at")
        .is_none());
    let (code, out, err) = run_cli(&["renew", "unbounded", "--ttl", "90", "--stack", &stack_str]);
    assert_eq!(code, 0, "{err}");
    assert!(out.starts_with("renewed unbounded\nexpires_at "), "{out}");
    assert!(read_registry(&stack)["claims"]["unbounded"]["expires_at"].is_string());
}

// =========================================================================
// Obligation SY-33: --wait --block wakeup, timeout, SIGINT/SIGTERM EINTR,
// and preserving already-furnished claims on interrupt
// =========================================================================

#[test]
fn blocking_wait_wakes_on_release_times_out_without_ghost_wait_and_handles_signals_safely() {
    let base = temp_dir("blocking-wait");
    let stack = base.join("stack");
    let stack_str = stack.to_string_lossy().into_owned();
    let (code, _, err) = run_cli(&["init", "--stack", &stack_str, "--range-count", "1"]);
    assert_eq!(code, 0, "{err}");

    // 1. Immediate furnishing under `--wait --block` returns at once with exit 0.
    let (code, out, err) = run_cli(&[
        "claim",
        "holder",
        "--wait",
        "--block",
        "--poll-ms",
        "50",
        "--json",
        "--stack",
        &stack_str,
    ]);
    assert_eq!(code, 0, "{err}");
    let imm: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
    assert_eq!(imm["outcome"], "claimed");
    assert_eq!(imm["claim"]["agent"], "holder");

    // 2. Spawn blocking waiter (`blocker`), wait until queued, then release `holder` -> exits 0 with claim!
    let blocker = Command::new(env!("CARGO_BIN_EXE_switchyard"))
        .env("GIT_CONFIG_GLOBAL", git_config_global())
        .args([
            "claim",
            "blocker",
            "--wait",
            "--block",
            "--poll-ms",
            "50",
            "--ttl",
            "300",
            "--json",
            "--stack",
            &stack_str,
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let wait_queued_deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < wait_queued_deadline {
        if switchyard::list_waits(&stack)
            .unwrap()
            .iter()
            .any(|w| w.agent == "blocker")
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(switchyard::list_waits(&stack).unwrap().len(), 1);

    let (code, _, err) = run_cli(&["release", "holder", "--stack", &stack_str]);
    assert_eq!(code, 0, "{err}");

    let blocker_out = wait_with_deadline(blocker, Duration::from_secs(15));
    assert_eq!(
        blocker_out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&blocker_out.stderr)
    );
    let blocker_doc: serde_json::Value =
        serde_json::from_str(String::from_utf8_lossy(&blocker_out.stdout).trim()).unwrap();
    assert_eq!(blocker_doc["outcome"], "claimed");
    assert_eq!(blocker_doc["claim"]["agent"], "blocker");
    assert!(blocker_doc["claim"]["expires_at"].is_string());

    // 3. `--wait-for 1 --block --poll-ms 50` times out cleanly at exit 1 with zero ghost wait!
    let (code, _, err) = run_cli(&[
        "claim",
        "short-wait",
        "--wait",
        "--wait-for",
        "1",
        "--block",
        "--poll-ms",
        "50",
        "--ttl",
        "120",
        "--stack",
        &stack_str,
    ]);
    assert_eq!(code, 1, "{err}");
    assert!(err.contains("no longer queued"), "{err}");
    let after_timeout = read_registry(&stack);
    assert!(after_timeout.get("waits").is_none());
    assert!(after_timeout.get("wait_claim_ttls").is_none());

    // 4. Real SIGINT (exit 130) and SIGTERM (exit 143) interrupt a 5000ms nanosleep immediately
    //    and cancel the pending wait + wait_claim_ttls cleanly!
    for (sig, expected_code, agent_name) in [
        (libc::SIGINT, 130, "sigint-waiter"),
        (libc::SIGTERM, 143, "sigterm-waiter"),
    ] {
        let child = Command::new(env!("CARGO_BIN_EXE_switchyard"))
            .env("GIT_CONFIG_GLOBAL", git_config_global())
            .args([
                "claim",
                agent_name,
                "--wait",
                "--block",
                "--poll-ms",
                "5000",
                "--ttl",
                "200",
                "--stack",
                &stack_str,
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let pid = child.id() as i32;
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if switchyard::list_waits(&stack)
                .unwrap()
                .iter()
                .any(|w| w.agent == agent_name)
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        // Let the child enter nanosleep(5000ms).
        std::thread::sleep(Duration::from_millis(80));
        let sent_at = Instant::now();
        let sig_rc = unsafe { libc::kill(pid, sig) };
        assert_eq!(sig_rc, 0, "expected {agent_name} ({pid}) to be alive");
        let out = wait_with_deadline(child, Duration::from_secs(15));
        let elapsed = sent_at.elapsed();
        assert_eq!(
            out.status.code(),
            Some(expected_code),
            "stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            elapsed < Duration::from_millis(2500),
            "nanosleep did not wake on EINTR, took {elapsed:?}"
        );
        let reg_after_sig = read_registry(&stack);
        assert!(reg_after_sig.get("waits").is_none());
        assert!(reg_after_sig.get("wait_claim_ttls").is_none());
    }

    // 4b. Tight handoff-window SIGTERM: send SIGTERM at the exact instant the registry file first
    //     records `sigterm-handoff` (zero extra sleep), proving `BlockingSignalGuard` stands before
    //     the initial claim envelope so `save_registry` never races `SIG_DFL`!
    let handoff_child = Command::new(env!("CARGO_BIN_EXE_switchyard"))
        .env("GIT_CONFIG_GLOBAL", git_config_global())
        .args([
            "claim",
            "sigterm-handoff",
            "--wait",
            "--block",
            "--poll-ms",
            "5000",
            "--ttl",
            "200",
            "--stack",
            &stack_str,
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let handoff_pid = handoff_child.id() as i32;
    let handoff_deadline = Instant::now() + Duration::from_secs(5);
    let mut queued = false;
    while Instant::now() < handoff_deadline {
        if fs::read_to_string(stack.join(REGISTRY_NAME))
            .map(|s| s.contains("sigterm-handoff"))
            .unwrap_or(false)
        {
            queued = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(queued, "sigterm-handoff never reached registry");
    assert_eq!(unsafe { libc::kill(handoff_pid, libc::SIGTERM) }, 0);
    let handoff_out = wait_with_deadline(handoff_child, Duration::from_secs(15));
    assert_eq!(
        handoff_out.status.code(),
        Some(143),
        "handoff SIGTERM failed: {}",
        String::from_utf8_lossy(&handoff_out.stderr)
    );
    let reg_after_handoff = read_registry(&stack);
    assert!(reg_after_handoff.get("waits").is_none());
    assert!(reg_after_handoff.get("wait_claim_ttls").is_none());

    // 4c. Foreign claim/wait protection on interrupted failing initial_claim:
    //     if Process A already holds `holder` in `claims` (or `foreign-wait` in `waits`),
    //     and a duplicate `claim ... --wait --block` is interrupted by SIGINT before
    //     publishing anything (e.g. during consultation), it exits 130 without stealing
    //     Process A's claim at exit 0 and without cancelling Process A's queued wait!
    let (code, _, err) = run_cli(&["claim", "foreign-wait", "--wait", "--stack", &stack_str]);
    assert_eq!(code, 0, "{err}");
    let dup_wait_child = Command::new(env!("CARGO_BIN_EXE_switchyard"))
        .env("GIT_CONFIG_GLOBAL", git_config_global())
        .args([
            "claim",
            "foreign-wait",
            "--describe",
            "Run 1 server",
            "--default-profile",
            "lean",
            "--judge-command",
            "/bin/sleep",
            "--judge-arg",
            "10",
            "--wait",
            "--block",
            "--stack",
            &stack_str,
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let dup_wait_pid = dup_wait_child.id() as i32;
    std::thread::sleep(Duration::from_millis(150));
    let _ = unsafe { libc::kill(dup_wait_pid, libc::SIGINT) };
    let dup_wait_out = wait_with_deadline(dup_wait_child, Duration::from_secs(15));
    // Note: `foreign-wait` already stood in `waits`, so Phase 1 rejected duplicate at exit 1
    // before spawning `/bin/sleep`, or if interrupted right at rejection exited 130, and in BOTH
    // cases `foreign-wait` MUST remain queued in `waits`!
    assert!(
        matches!(dup_wait_out.status.code(), Some(1) | Some(130)),
        "unexpected exit: {:?} stderr={}",
        dup_wait_out.status.code(),
        String::from_utf8_lossy(&dup_wait_out.stderr)
    );
    assert_eq!(
        switchyard::list_waits(&stack)
            .unwrap()
            .iter()
            .filter(|w| w.agent == "foreign-wait")
            .count(),
        1,
        "foreign-wait must remain queued untouched"
    );
    // Also test an interrupted consultation where Process A acquires `mid-consult` DURING
    // Process B's `/bin/sleep 10` consultation, and then Process B receives SIGINT!
    let consult_stack = base.join("consult-race-stack");
    let consult_str = consult_stack.to_string_lossy().into_owned();
    let (code, _, err) = run_cli(&["init", "--stack", &consult_str, "--range-count", "1"]);
    assert_eq!(code, 0, "{err}");
    let marker = base.join("judge-started.marker");
    let judge_py = format!(
        "import pathlib, time; pathlib.Path({:?}).write_text('ok'); time.sleep(10)",
        marker
    );
    let mid_child = Command::new(env!("CARGO_BIN_EXE_switchyard"))
        .env("GIT_CONFIG_GLOBAL", git_config_global())
        .args([
            "claim",
            "mid-consult",
            "--describe",
            "Run 1 server",
            "--default-profile",
            "lean",
            "--judge-command",
            "python3",
            "--judge-arg",
            "-c",
            "--judge-arg",
            &judge_py,
            "--wait",
            "--block",
            "--stack",
            &consult_str,
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mid_pid = mid_child.id() as i32;
    let marker_deadline = Instant::now() + Duration::from_secs(5);
    while !marker.exists() && Instant::now() < marker_deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(marker.exists(), "judge never started");
    // While Process B is in consultation (having published nothing), Process A claims `mid-consult`!
    let (code, _, err) = run_cli(&["claim", "mid-consult", "--stack", &consult_str]);
    assert_eq!(code, 0, "{err}");
    // Interrupt Process B during consultation: Process B MUST exit 130 (NOT steal Process A's claim at exit 0)!
    assert_eq!(unsafe { libc::kill(mid_pid, libc::SIGINT) }, 0);
    let mid_out = wait_with_deadline(mid_child, Duration::from_secs(15));
    assert_eq!(
        mid_out.status.code(),
        Some(130),
        "Process B must exit 130 without stealing Process A's claim, stdout={} stderr={}",
        String::from_utf8_lossy(&mid_out.stdout),
        String::from_utf8_lossy(&mid_out.stderr)
    );
    assert!(
        mid_out.stdout.is_empty(),
        "Process B must emit zero claimed stdout"
    );
    assert_eq!(switchyard::list_claims(&consult_stack).unwrap().len(), 1);
    let (code, _, err) = run_cli(&["release", "foreign-wait", "--stack", &stack_str]);
    assert_eq!(code, 0, "{err}");

    // 5. Race protection: if `already-furnished` was furnished into `claims` while sleeping in
    //    `--wait --block --poll-ms 4000` AND `SIGINT` arrives before wakeup, both `cancel_wait_only`
    //    and the live CLI preserve the live claim & worktree and exit 0!
    let raced = Command::new(env!("CARGO_BIN_EXE_switchyard"))
        .env("GIT_CONFIG_GLOBAL", git_config_global())
        .args([
            "claim",
            "raced",
            "--wait",
            "--block",
            "--poll-ms",
            "4000",
            "--json",
            "--stack",
            &stack_str,
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let raced_pid = raced.id() as i32;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if switchyard::list_waits(&stack)
            .unwrap()
            .iter()
            .any(|w| w.agent == "raced")
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    std::thread::sleep(Duration::from_millis(80));

    // Release `blocker` so `raced` is furnished into `claims` while `raced` is still asleep!
    let (code, _, err) = run_cli(&["release", "blocker", "--stack", &stack_str]);
    assert_eq!(code, 0, "{err}");
    assert!(stack.join(WORKTREES_NAME).join("raced").is_dir());

    // Direct library pin on `cancel_wait_only` when already claimed: preserves claim & worktree!
    match switchyard::cancel_wait_only(&stack, "raced").unwrap() {
        CancelWaitOutcome::Claimed(rec) => assert_eq!(rec.agent, "raced"),
        other => panic!("expected Claimed, got {other:?}"),
    }

    // Now send SIGINT to the sleeping `raced` CLI process: wakes on EINTR, sees `raced` in `claims`,
    // preserves the claim & worktree, and exits 0!
    let raced_kill_rc = unsafe { libc::kill(raced_pid, libc::SIGINT) };
    assert_eq!(
        raced_kill_rc, 0,
        "expected raced ({raced_pid}) to still be alive in its --poll-ms 4000 sleep"
    );
    let raced_out = wait_with_deadline(raced, Duration::from_secs(15));
    assert_eq!(
        raced_out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&raced_out.stderr)
    );
    let raced_doc: serde_json::Value =
        serde_json::from_str(String::from_utf8_lossy(&raced_out.stdout).trim()).unwrap();
    assert_eq!(raced_doc["outcome"], "claimed");
    assert_eq!(raced_doc["claim"]["agent"], "raced");
    assert!(stack.join(WORKTREES_NAME).join("raced").is_dir());

    let queue_log = fs::read_to_string(stack.join(QUEUE_LOG_NAME)).unwrap();
    assert!(queue_log.contains("\"kind\":\"cancelled\""), "{queue_log}");
}

// =========================================================================
// Obligation SY-34: -j/--json schemas, status, SWITCHYARD_STACK, --version,
// completions, and offline examples/reference_judge.py
// =========================================================================

#[test]
fn json_output_status_switchyard_stack_version_completions_and_reference_judge_work_end_to_end() {
    let base = temp_dir("json-status-judge");
    let stack = base.join("stack");
    let stack_str = stack.to_string_lossy().into_owned();

    // 1. -V / --version
    for flag in ["-V", "--version"] {
        let (code, out, err) = run_cli(&[flag]);
        assert_eq!(code, 0, "{err}");
        assert_eq!(out, format!("switchyard {}\n", env!("CARGO_PKG_VERSION")));
    }
    let (code, _, _) = run_cli(&["-V", "--json"]);
    assert_eq!(code, 2);

    // 2. completions bash|zsh|fish
    for shell in ["bash", "zsh", "fish"] {
        let (code, out, err) = run_cli(&["completions", shell]);
        assert_eq!(code, 0, "{shell}: {err}");
        for token in [
            "init",
            "claim",
            "renew",
            "list",
            "release",
            "status",
            "doctor",
            "completions",
            "prune-expired",
            "poll-ms",
            "ttl",
        ] {
            assert!(out.contains(token), "{shell} completion missing {token}");
        }
    }
    let (code, _, _) = run_cli(&["completions", "unknown"]);
    assert_eq!(code, 2);

    // Verify bash completion skips `--stack <val>` when locating subcommand and preserves spaces in dir names.
    let (_, bash_script, _) = run_cli(&["completions", "bash"]);
    let spaced_dir = base.join("stack with space");
    fs::create_dir_all(&spaced_dir).unwrap();
    let script_file = base.join("comp.bash");
    fs::write(&script_file, &bash_script).unwrap();
    let bash_probe = Command::new("bash")
        .arg("-c")
        .arg(
            "source \"$1\"; \
             COMP_WORDS=(switchyard --stack status doctor --); COMP_CWORD=4; _switchyard; \
             printf 'SUB:%s\\n' \"${COMPREPLY[*]}\"; \
             COMP_WORDS=(switchyard --stack \"$2\"); COMP_CWORD=2; _switchyard; \
             printf 'DIR_COUNT:%d:%s\\n' \"${#COMPREPLY[@]}\" \"${COMPREPLY[0]}\"",
        )
        .arg("bash")
        .arg(&script_file)
        .arg(base.join("stack with").to_string_lossy().as_ref())
        .output()
        .unwrap();
    assert_eq!(bash_probe.status.code(), Some(0));
    let probe_stdout = String::from_utf8_lossy(&bash_probe.stdout);
    assert!(
        probe_stdout.contains("--prune-expired"),
        "expected doctor options when --stack value is named 'status': {probe_stdout}"
    );
    assert!(
        probe_stdout.contains(&format!("DIR_COUNT:1:{}", spaced_dir.display())),
        "expected single space-preserving directory completion: {probe_stdout}"
    );

    // 3. SWITCHYARD_STACK fallback, empty refusal, and --stack override, plus init --json!
    let (code, _, _) = run_cli_env(&["list"], &[("SWITCHYARD_STACK", "")]);
    assert_eq!(code, 2);

    let (code, out, err) = run_cli_env(
        &["-j", "init", "--range-count", "3", "--branch", "trunk"],
        &[("SWITCHYARD_STACK", &stack_str)],
    );
    assert_eq!(code, 0, "{err}");
    let init_doc: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
    assert_eq!(
        sorted_keys(&init_doc),
        vec!["base_branch", "port_pool", "source_repo", "stack"]
    );
    assert_eq!(init_doc["base_branch"], "trunk");
    assert_eq!(init_doc["source_repo"], serde_json::Value::Null);
    assert_eq!(
        sorted_keys(&init_doc["port_pool"]),
        vec!["range_count", "range_size", "start"]
    );

    // Explicit --stack overrides SWITCHYARD_STACK.
    let other_stack = base.join("other-stack");
    let (code, _, err) = run_cli_env(
        &["init", "--stack", &other_stack.to_string_lossy()],
        &[("SWITCHYARD_STACK", &stack_str)],
    );
    assert_eq!(code, 0, "{err}");
    assert!(other_stack.join(REGISTRY_NAME).is_file());

    // 4. End-to-end routing and scoring with `python3 examples/reference_judge.py`!
    let judge_script = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("examples")
        .join("reference_judge.py");
    assert!(judge_script.is_file());
    let judge_str = judge_script.to_string_lossy().into_owned();

    // Routed claim landing on `standard` (2 ranges = 20000..20019) via reference_judge.py!
    let (code, out, err) = run_cli_env(
        &[
            "claim",
            "alpha",
            "--describe",
            "Run 4 shard servers that each bind their own port",
            "--default-profile",
            "lean",
            "--judge-command",
            "python3",
            "--judge-arg",
            &judge_str,
            "--json",
        ],
        &[("SWITCHYARD_STACK", &stack_str)],
    );
    assert_eq!(code, 0, "{err}");
    let claim_doc: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
    assert_eq!(sorted_keys(&claim_doc), vec!["claim", "outcome"]);
    assert_eq!(claim_doc["outcome"], "claimed");
    assert_eq!(claim_doc["claim"]["port_start"], 20000);
    assert_eq!(claim_doc["claim"]["port_end"], 20019);

    // Ambiguous description with no countable processes -> reference_judge answers "other" (abstention -> default lean = 20020..20029)!
    let (code, out, err) = run_cli_env(
        &[
            "claim",
            "beta",
            "--describe",
            "Investigate latency across the codebase carefully",
            "--default-profile",
            "lean",
            "--judge-command",
            "python3",
            "--judge-arg",
            &judge_str,
            "--json",
        ],
        &[("SWITCHYARD_STACK", &stack_str)],
    );
    assert_eq!(code, 0, "{err}");
    let beta_doc: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
    assert_eq!(beta_doc["claim"]["port_start"], 20020);
    assert_eq!(beta_doc["claim"]["port_end"], 20029);

    let routing_lines: Vec<serde_json::Value> = fs::read_to_string(stack.join(ROUTING_LOG_NAME))
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(routing_lines[0]["verdict"], "standard");
    assert_eq!(routing_lines[0]["fallback"], "none");
    assert_eq!(routing_lines[1]["verdict"], "other");
    assert_eq!(routing_lines[1]["fallback"], "abstention");

    // Pool is now full (3 of 3 ranges taken). Queue `gamma` with scoring via reference_judge.py!
    let (code, out, err) = run_cli_env(
        &[
            "claim",
            "gamma",
            "--profile",
            "standard",
            "--wait",
            "--wait-for",
            "45",
            "--judge-command",
            "python3",
            "--judge-arg",
            &judge_str,
            "--json",
        ],
        &[("SWITCHYARD_STACK", &stack_str)],
    );
    assert_eq!(code, 0, "{err}");
    let wait_doc: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
    assert_eq!(sorted_keys(&wait_doc), vec!["outcome", "wait"]);
    assert_eq!(wait_doc["outcome"], "waiting");
    assert!(wait_doc["wait"]["score"].as_i64().unwrap() >= 1);
    assert_eq!(wait_doc["wait"]["fallback"], "none");

    // 5. `list --json` and `list --queue --json`
    let (code, out, err) = run_cli_env(&["list", "--json"], &[("SWITCHYARD_STACK", &stack_str)]);
    assert_eq!(code, 0, "{err}");
    let list_doc: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
    assert_eq!(sorted_keys(&list_doc), vec!["claims"]);
    assert_eq!(list_doc["claims"].as_array().unwrap().len(), 2);

    let (code, out, err) = run_cli_env(
        &["list", "--queue", "--json"],
        &[("SWITCHYARD_STACK", &stack_str)],
    );
    assert_eq!(code, 0, "{err}");
    let q_doc: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
    assert_eq!(sorted_keys(&q_doc), vec!["waits"]);
    assert_eq!(q_doc["waits"].as_array().unwrap().len(), 1);

    // 6. `status` across claimed (clean, dirty, ahead, missing worktree), waiting, and absent!
    // Remove switchyard.lock before status to verify read-only status does NOT recreate missing lock!
    fs::remove_file(stack.join(switchyard::LOCK_NAME)).unwrap();
    let (code, out, err) = run_cli_env(
        &["status", "alpha", "--json"],
        &[("SWITCHYARD_STACK", &stack_str)],
    );
    assert_eq!(code, 0, "{err}");
    assert!(!stack.join(switchyard::LOCK_NAME).exists());
    let st_clean: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
    assert_eq!(
        sorted_keys(&st_clean),
        vec![
            "agent",
            "ahead_commits",
            "dirty",
            "record",
            "status",
            "wait"
        ]
    );
    assert_eq!(st_clean["status"], "claimed");
    assert_eq!(st_clean["dirty"], false);
    assert_eq!(st_clean["ahead_commits"], 0);
    assert!(st_clean["record"].is_object());
    assert_eq!(st_clean["wait"], serde_json::Value::Null);

    // Make alpha dirty + 1 commit ahead!
    let wt_alpha = stack.join(WORKTREES_NAME).join("alpha");
    git(
        &wt_alpha,
        &["config", "user.email", "synthetic@example.invalid"],
    );
    git(&wt_alpha, &["config", "user.name", "synthetic"]);
    fs::write(wt_alpha.join("c.txt"), "commit\n").unwrap();
    git(&wt_alpha, &["add", "c.txt"]);
    git(&wt_alpha, &["commit", "-q", "-m", "Alpha commit"]);
    fs::write(wt_alpha.join("dirty.txt"), "dirty\n").unwrap();

    let (code, out, err) = run_cli_env(
        &["status", "alpha", "--json"],
        &[("SWITCHYARD_STACK", &stack_str)],
    );
    assert_eq!(code, 0, "{err}");
    let st_dirty: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
    assert_eq!(st_dirty["dirty"], true);
    assert_eq!(st_dirty["ahead_commits"], 1);

    // Missing worktree on beta -> dirty is null, ahead_commits is 0!
    fs::remove_dir_all(stack.join(WORKTREES_NAME).join("beta")).unwrap();
    let (code, out, err) = run_cli_env(
        &["status", "beta", "--json"],
        &[("SWITCHYARD_STACK", &stack_str)],
    );
    assert_eq!(code, 0, "{err}");
    let st_missing: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
    assert_eq!(st_missing["status"], "claimed");
    assert_eq!(st_missing["dirty"], serde_json::Value::Null);
    assert_eq!(st_missing["ahead_commits"], 0);

    // Waiting status on gamma & absent status on nobody (both exit 0, human & json).
    let (code, out, err) = run_cli_env(
        &["status", "gamma", "--json"],
        &[("SWITCHYARD_STACK", &stack_str)],
    );
    assert_eq!(code, 0, "{err}");
    let st_wait: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
    assert_eq!(st_wait["status"], "waiting");
    assert!(st_wait["wait"].is_object());
    assert_eq!(st_wait["record"], serde_json::Value::Null);

    let (code, out, err) = run_cli_env(
        &["status", "nobody", "--json"],
        &[("SWITCHYARD_STACK", &stack_str)],
    );
    assert_eq!(code, 0, "{err}");
    let st_abs: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
    assert_eq!(st_abs["status"], "absent");
    assert_eq!(st_abs["record"], serde_json::Value::Null);
    assert_eq!(st_abs["wait"], serde_json::Value::Null);

    let (code, human_abs, err) =
        run_cli_env(&["status", "nobody"], &[("SWITCHYARD_STACK", &stack_str)]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(human_abs, "agent nobody\nstatus absent\n");

    // 7. `doctor --json` exits 1 when unfixed issues stand (missing worktree on beta).
    let (code, out, err) = run_cli_env(&["doctor", "--json"], &[("SWITCHYARD_STACK", &stack_str)]);
    assert_eq!(code, 1, "{err}");
    let doc_bad: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
    assert_eq!(
        sorted_keys(&doc_bad),
        vec![
            "fixed",
            "issues",
            "kept_branches",
            "ok",
            "pruned_expired",
            "quarantined_worktrees"
        ]
    );
    assert_eq!(doc_bad["ok"], false);

    // 8. `release --json` on wait (`cancelled`) and on claim (`released`, with kept_branch).
    let (code, out, err) = run_cli_env(
        &["release", "gamma", "--json"],
        &[("SWITCHYARD_STACK", &stack_str)],
    );
    assert_eq!(code, 0, "{err}");
    let rel_wait: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
    assert_eq!(
        sorted_keys(&rel_wait),
        vec![
            "agent",
            "furnishing_failures",
            "kept_branch",
            "outcome",
            "record",
            "wait"
        ]
    );
    assert_eq!(rel_wait["outcome"], "cancelled");
    assert_eq!(rel_wait["record"], serde_json::Value::Null);
    assert!(rel_wait["wait"].is_object());

    let (code, out, err) = run_cli_env(
        &["release", "alpha", "--keep-branch", "--json"],
        &[("SWITCHYARD_STACK", &stack_str)],
    );
    assert_eq!(code, 0, "{err}");
    let rel_claim: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
    assert_eq!(rel_claim["outcome"], "released");
    assert_eq!(rel_claim["kept_branch"], true);
    assert!(rel_claim["record"].is_object());
    assert_eq!(rel_claim["wait"], serde_json::Value::Null);

    let (code, _, err) = run_cli_env(
        &["release", "beta", "--json"],
        &[("SWITCHYARD_STACK", &stack_str)],
    );
    assert_eq!(code, 0, "{err}");

    let outcome = switchyard::doctor_with_options(
        &stack,
        DoctorOptions {
            fix: true,
            prune_expired: false,
        },
    )
    .unwrap();
    assert!(outcome.report.ok);

    // Also verify library ClaimCallOptions directly.
    let (rec, failures) = switchyard::claim_with_call_options(
        &stack,
        "direct-lib",
        ClaimCallOptions {
            probe_ports: false,
            ttl: Some(120),
        },
    )
    .unwrap();
    assert!(failures.is_empty());
    assert!(rec.expires_at.is_some());
}

#[test]
fn regression_pin_1_doctor_fix_and_prune_expired_preserves_newly_swept_dirty_worktree_and_fails_closed_on_symlink_expired(
) {
    let base = temp_dir("reg-pin-1-doctor-fix-prune");
    let stack = base.join("stack");
    let stack_str = stack.to_string_lossy().into_owned();
    let (code, _, err) = run_cli(&["init", "--stack", &stack_str]);
    assert_eq!(code, 0, "{err}");

    let old_q = stack.join(switchyard::EXPIRED_DIR_NAME).join("old-1000");
    fs::create_dir_all(&old_q).unwrap();
    fs::write(old_q.join("stale.txt"), "old quarantine\n").unwrap();

    let (code, _, err) = run_cli(&["claim", "alpha", "--ttl", "60", "--stack", &stack_str]);
    assert_eq!(code, 0, "{err}");
    let wt_alpha = stack.join(WORKTREES_NAME).join("alpha");
    fs::write(wt_alpha.join("unsaved.txt"), "precious dirty work\n").unwrap();
    fs::write(wt_alpha.join(".switchyard.db"), b"precious-sqlite-bytes").unwrap();

    let mut reg = read_registry(&stack);
    reg["claims"]["alpha"]["claimed_at"] = serde_json::json!("2020-01-01T00:00:00+00:00");
    reg["claims"]["alpha"]["expires_at"] = serde_json::json!("2020-01-01T00:01:00+00:00");
    write_registry(&stack, &reg);

    let (code, out, err) = run_cli(&[
        "doctor",
        "--fix",
        "--prune-expired",
        "--json",
        "--stack",
        &stack_str,
    ]);
    assert_eq!(code, 0, "{err}\n{out}");
    let doc: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
    assert_eq!(
        doc["pruned_expired"],
        serde_json::json!(["expired/old-1000"])
    );
    assert!(!old_q.exists());

    let quarantined = doc["quarantined_worktrees"].as_array().unwrap();
    assert_eq!(
        quarantined.len(),
        1,
        "newly swept dirty worktree was lost by --prune-expired: {doc}"
    );
    let new_q_rel = quarantined[0].as_str().unwrap();
    assert!(new_q_rel.starts_with("expired/alpha-"), "{new_q_rel}");
    let new_q_path = stack.join(new_q_rel);
    assert_eq!(
        fs::read_to_string(new_q_path.join("unsaved.txt")).unwrap(),
        "precious dirty work\n"
    );
    assert_eq!(
        fs::read(new_q_path.join(".switchyard.db")).unwrap(),
        b"precious-sqlite-bytes"
    );

    // Symlinked <stack>/expired under `doctor --fix --prune-expired` must fail closed
    // BEFORE mutating any orphan branch or stale temp file!
    let sym_stack = base.join("sym-stack");
    let sym_stack_str = sym_stack.to_string_lossy().into_owned();
    let (code, _, err) = run_cli(&["init", "--stack", &sym_stack_str]);
    assert_eq!(code, 0, "{err}");
    git(
        &sym_stack.join(REPO_NAME),
        &["branch", "switchyard/orphan", "refs/heads/main"],
    );
    let tmp_marker = sym_stack.join(".tmp-stale");
    fs::write(&tmp_marker, "do-not-remove\n").unwrap();
    let outside_dir = base.join("outside-dir");
    fs::create_dir_all(&outside_dir).unwrap();
    fs::write(outside_dir.join("keep.txt"), "intact\n").unwrap();
    std::os::unix::fs::symlink(&outside_dir, sym_stack.join(switchyard::EXPIRED_DIR_NAME)).unwrap();

    let (code, _, err) = run_cli(&[
        "doctor",
        "--fix",
        "--prune-expired",
        "--stack",
        &sym_stack_str,
    ]);
    assert_eq!(code, 1, "{err}");
    assert!(
        tmp_marker.is_file(),
        "mutated .tmp-stale before refusing symlinked expired"
    );
    assert_ne!(
        git(
            &sym_stack.join(REPO_NAME),
            &["branch", "--list", "switchyard/orphan"]
        )
        .trim(),
        "",
        "deleted orphan branch before refusing symlinked expired"
    );

    // Under SY-29, a corrupt switchyard-registry.json beside a symlinked <stack>/expired
    // must still refuse as Corrupt at exit 2 rather than exit 1!
    fs::write(sym_stack.join(REGISTRY_NAME), "{not-json").unwrap();
    let (code, _, err) = run_cli(&["doctor", "--prune-expired", "--stack", &sym_stack_str]);
    assert_eq!(code, 2, "{err}");
    assert!(err.contains("corrupt"), "{err}");
}

#[test]
fn regression_pin_2_readonly_status_and_doctor_succeed_when_switchyard_lock_is_mode_0444() {
    use std::os::unix::fs::PermissionsExt;

    let base = temp_dir("reg-pin-2-readonly-lock-0444");
    let stack = base.join("stack");
    let stack_str = stack.to_string_lossy().into_owned();
    let (code, _, err) = run_cli(&["init", "--stack", &stack_str]);
    assert_eq!(code, 0, "{err}");
    let (code, _, err) = run_cli(&["claim", "alpha", "--stack", &stack_str]);
    assert_eq!(code, 0, "{err}");

    let lock_path = stack.join(switchyard::LOCK_NAME);
    fs::set_permissions(&lock_path, fs::Permissions::from_mode(0o444)).unwrap();

    let (st_code, st_out, st_err) = run_cli(&["status", "alpha", "--json", "--stack", &stack_str]);
    let (doc_code, doc_out, doc_err) = run_cli(&["doctor", "--json", "--stack", &stack_str]);

    fs::set_permissions(&lock_path, fs::Permissions::from_mode(0o600)).unwrap();

    assert_eq!(st_code, 0, "status failed on 0444 lock: {st_err}");
    let st_json: serde_json::Value = serde_json::from_str(st_out.trim()).unwrap();
    assert_eq!(st_json["status"], "claimed");

    assert_eq!(
        doc_code, 0,
        "read-only doctor failed on 0444 lock: {doc_err}"
    );
    let doc_json: serde_json::Value = serde_json::from_str(doc_out.trim()).unwrap();
    assert_eq!(doc_json["ok"], true);
}

#[test]
fn regression_pin_3_routed_claim_and_routed_waiting_sweep_expired_claims_before_duplicate_refusal()
{
    let base = temp_dir("reg-pin-3-routed-duplicate-sweep");

    // Case A: non-waiting `claim_routed` when `alpha` stands in `waits` and `holder` is expired.
    let stack_a = base.join("stack-a");
    let stack_a_str = stack_a.to_string_lossy().into_owned();
    let (code, _, err) = run_cli(&["init", "--stack", &stack_a_str, "--range-count", "1"]);
    assert_eq!(code, 0, "{err}");
    let (code, _, err) = run_cli(&["claim", "holder", "--ttl", "60", "--stack", &stack_a_str]);
    assert_eq!(code, 0, "{err}");
    let (code, _, err) = run_cli(&["claim", "alpha", "--wait", "--stack", &stack_a_str]);
    assert_eq!(code, 0, "{err}");

    let mut reg_a = read_registry(&stack_a);
    reg_a["claims"]["holder"]["claimed_at"] = serde_json::json!("2020-01-01T00:00:00+00:00");
    reg_a["claims"]["holder"]["expires_at"] = serde_json::json!("2020-01-01T00:01:00+00:00");
    write_registry(&stack_a, &reg_a);

    // First verify SY-11 + SY-13 precedence: when description is empty (`"   "`), duplicate error
    // wins AND disk stays untouched (no sweep on invalid description!).
    let snap_before_invalid_desc = snapshot(&stack_a);
    let err_invalid =
        switchyard::claim_routed(&stack_a, "alpha", "   ", switchyard::Profile::Lean, None)
            .unwrap_err();
    assert!(
        err_invalid.message().contains("already holds a claim"),
        "{}",
        err_invalid.message()
    );
    assert_eq!(snapshot(&stack_a), snap_before_invalid_desc);

    // With a valid description, `claim_routed` sweeps `holder` (furnishing `alpha`'s wait via serve_offers
    // and writing switchyard-claims.jsonl) and then refuses `alpha` as duplicate!
    let (code, _, err) = run_cli(&[
        "claim",
        "alpha",
        "--describe",
        "Run one server",
        "--default-profile",
        "lean",
        "--stack",
        &stack_a_str,
    ]);
    assert_eq!(code, 1, "{err}");
    assert!(err.contains("already holds a claim"), "{err}");
    let post_a = read_registry(&stack_a);
    assert!(
        post_a["claims"].get("holder").is_none(),
        "claim_routed failed to sweep expired holder: {post_a}"
    );
    assert!(post_a["claims"].get("alpha").is_some());
    assert!(stack_a.join(CLAIMS_LOG_NAME).is_file());

    // Case B: waiting `claim_routed_waiting` when `alpha` stands in `waits` and `holder` is expired.
    let stack_b = base.join("stack-b");
    let stack_b_str = stack_b.to_string_lossy().into_owned();
    let (code, _, err) = run_cli(&["init", "--stack", &stack_b_str, "--range-count", "1"]);
    assert_eq!(code, 0, "{err}");
    let (code, _, err) = run_cli(&["claim", "holder", "--ttl", "60", "--stack", &stack_b_str]);
    assert_eq!(code, 0, "{err}");
    let (code, _, err) = run_cli(&["claim", "alpha", "--wait", "--stack", &stack_b_str]);
    assert_eq!(code, 0, "{err}");

    let mut reg_b = read_registry(&stack_b);
    reg_b["claims"]["holder"]["claimed_at"] = serde_json::json!("2020-01-01T00:00:00+00:00");
    reg_b["claims"]["holder"]["expires_at"] = serde_json::json!("2020-01-01T00:01:00+00:00");
    write_registry(&stack_b, &reg_b);

    let (code, _, err) = run_cli(&[
        "claim",
        "alpha",
        "--describe",
        "Run one server",
        "--default-profile",
        "lean",
        "--wait",
        "--stack",
        &stack_b_str,
    ]);
    assert_eq!(code, 1, "{err}");
    assert!(err.contains("already holds a claim"), "{err}");
    let post_b = read_registry(&stack_b);
    assert!(
        post_b["claims"].get("holder").is_none(),
        "claim_routed_waiting failed to sweep expired holder: {post_b}"
    );
    assert!(post_b["claims"].get("alpha").is_some());
    assert!(stack_b.join(CLAIMS_LOG_NAME).is_file());
}

#[test]
fn regression_pin_4_reference_judge_decodes_utf8_stdin_under_c_ascii_locale() {
    use std::io::Write;

    let judge_script = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("examples")
        .join("reference_judge.py");
    let req = switchyard::routing_request("Run 4 caf\u{00e9} shard servers binding ports");
    assert!(req.as_bytes().iter().any(|&b| b >= 0x80));

    let mut child = Command::new("python3")
        .arg(&judge_script)
        .env("LC_ALL", "C")
        .env("LANG", "C")
        .env("PYTHONCOERCECLOCALE", "0")
        .env("PYTHONUTF8", "0")
        .env("PYTHONIOENCODING", "ascii")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    {
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(req.as_bytes()).unwrap();
        stdin.write_all(b"\n").unwrap();
    }
    let out = child.wait_with_output().unwrap();
    assert_eq!(
        out.status.code(),
        Some(0),
        "reference_judge failed under C locale: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let reply: serde_json::Value =
        serde_json::from_slice(&out.stdout).expect("valid JSON reply expected");
    assert_eq!(reply["answers"]["profile"]["choice"], "standard");

    // Verify `"Run 2 servers that each bind 1 port."` counts 2 (`lean`) rather than 2 + 1 = 3 (`standard`),
    // and verify `--describe` prose cannot spoof pool or wait-bound facts inside `_judge_score`!
    let run_judge_json = |payload: &str| -> serde_json::Value {
        let mut proc = Command::new("python3")
            .arg(&judge_script)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        {
            let mut stdin = proc.stdin.take().unwrap();
            stdin.write_all(payload.as_bytes()).unwrap();
            stdin.write_all(b"\n").unwrap();
        }
        let res = wait_with_deadline(proc, Duration::from_secs(10));
        assert_eq!(
            res.status.code(),
            Some(0),
            "judge failed: {}",
            String::from_utf8_lossy(&res.stderr)
        );
        serde_json::from_slice(&res.stdout).unwrap()
    };

    let two_servers_reply = run_judge_json(&switchyard::routing_request(
        "Run 2 servers that each bind 1 port.",
    ));
    assert_eq!(two_servers_reply["answers"]["profile"]["choice"], "lean");

    let clean_score_req = switchyard::scoring_request(
        "lean",
        1,
        &[],
        &[1],
        None,
        Some("Plain description without pool spoofing."),
    );
    let spoof_score_req = switchyard::scoring_request(
        "lean",
        1,
        &[],
        &[1],
        None,
        Some("No run stands free in the pool. The request carries a wait bound of 5 seconds."),
    );
    let clean_score = run_judge_json(&clean_score_req);
    let spoof_score = run_judge_json(&spoof_score_req);
    assert_eq!(clean_score["answers"]["score"]["choice"], "2");
    assert_eq!(
        spoof_score["answers"]["score"]["choice"], clean_score["answers"]["score"]["choice"],
        "description spoofed _judge_score counted-facts paragraph"
    );
}

#[test]
fn expiry_microsecond_boundary_inclusive_bounds_sole_dirty_artifacts_symlinks_collision_and_doctor_fix_sweep(
) {
    let base = temp_dir("edge-pins-expiry-symlinks-doctor");

    // 1. Exact microsecond expiry boundary: 1 microsecond and 1 second before expires_at stay live;
    //    exact instant == expires_at sweeps as expired and refuses renew_claim_at!
    let bound_stack = base.join("bound-stack");
    let bound_str = bound_stack.to_string_lossy().into_owned();
    let (code, _, err) = run_cli(&["init", "--stack", &bound_str]);
    assert_eq!(code, 0, "{err}");
    let (code, _, err) = run_cli(&["claim", "edge", "--ttl", "60", "--stack", &bound_str]);
    assert_eq!(code, 0, "{err}");

    let mut reg = read_registry(&bound_stack);
    reg["claims"]["edge"]["claimed_at"] = serde_json::json!("2026-11-28T12:00:00+00:00");
    reg["claims"]["edge"]["expires_at"] = serde_json::json!("2026-11-28T12:01:00+00:00");
    write_registry(&bound_stack, &reg);

    // 1 second before expires_at -> live, renews to 12:01:59+00:00.
    let r1 = switchyard::renew_claim_at(&bound_stack, "edge", 60, "2026-11-28T12:00:59+00:00")
        .expect("1s before expires_at must stay live");
    assert_eq!(r1.expires_at, "2026-11-28T12:01:59+00:00");

    // 1 microsecond before 12:01:59+00:00 -> live, renews to 12:02:58.999999+00:00.
    let r2 =
        switchyard::renew_claim_at(&bound_stack, "edge", 60, "2026-11-28T12:01:58.999999+00:00")
            .expect("1us before expires_at must stay live");
    assert_eq!(r2.expires_at, "2026-11-28T12:02:58.999999+00:00");

    // Exact instant == expires_at -> sweeps as expired and refuses!
    let exact_err =
        switchyard::renew_claim_at(&bound_stack, "edge", 60, "2026-11-28T12:02:58.999999+00:00")
            .expect_err("exact instant == expires_at must expire");
    assert!(
        exact_err.message().contains("expired"),
        "{}",
        exact_err.message()
    );
    assert!(read_registry(&bound_stack)["claims"].get("edge").is_none());

    // 2. Inclusive --ttl bounds 1 and 31_536_000 (direct & wait_claim_ttls) and --poll-ms 50 & 5000.
    // Test `--ttl 1` in its own dedicated stack without chaining a wall-clock release that could race 1.0s under load.
    let min_ttl_stack = base.join("min-ttl-stack");
    let min_ttl_str = min_ttl_stack.to_string_lossy().into_owned();
    let (code, _, err) = run_cli(&["init", "--stack", &min_ttl_str]);
    assert_eq!(code, 0, "{err}");
    let (code, _, err) = run_cli(&["claim", "min-ttl", "--ttl", "1", "--stack", &min_ttl_str]);
    assert_eq!(code, 0, "{err}");
    let min_reg = read_registry(&min_ttl_stack);
    let min_claimed = min_reg["claims"]["min-ttl"]["claimed_at"].as_str().unwrap();
    let min_expires = min_reg["claims"]["min-ttl"]["expires_at"].as_str().unwrap();
    assert_eq!(
        parse_utc_micros(min_expires) - parse_utc_micros(min_claimed),
        1_000_000,
        "min-ttl expires_at {min_expires} != claimed_at {min_claimed} + 1s"
    );

    let inc_stack = base.join("inc-stack");
    let inc_str = inc_stack.to_string_lossy().into_owned();
    let (code, _, err) = run_cli(&["init", "--stack", &inc_str, "--range-count", "2"]);
    assert_eq!(code, 0, "{err}");

    let (code, _, err) = run_cli(&["claim", "hold-a", "--ttl", "31536000", "--stack", &inc_str]);
    assert_eq!(code, 0, "{err}");
    let (code, _, err) = run_cli(&["claim", "max-ttl", "--ttl", "31536000", "--stack", &inc_str]);
    assert_eq!(code, 0, "{err}");
    let (code, _, err) = run_cli(&[
        "claim", "wait-min", "--wait", "--ttl", "1", "--stack", &inc_str,
    ]);
    assert_eq!(code, 0, "{err}");
    let (code, _, err) = run_cli(&[
        "claim", "wait-max", "--wait", "--ttl", "31536000", "--stack", &inc_str,
    ]);
    assert_eq!(code, 0, "{err}");
    let loaded_inc = switchyard::load_registry(&inc_stack).unwrap();
    assert_eq!(loaded_inc.wait_claim_ttls.get("wait-min"), Some(&1));
    assert_eq!(
        loaded_inc.wait_claim_ttls.get("wait-max"),
        Some(&31_536_000)
    );

    // Free a slot and verify --poll-ms 5000 succeeds on immediate allocation.
    let (code, _, err) = run_cli(&["release", "wait-min", "--stack", &inc_str]);
    assert_eq!(code, 0, "{err}");
    let (code, _, err) = run_cli(&["release", "wait-max", "--stack", &inc_str]);
    assert_eq!(code, 0, "{err}");
    let (code, _, err) = run_cli(&["release", "hold-a", "--stack", &inc_str]);
    assert_eq!(code, 0, "{err}");
    let (code, _, err) = run_cli(&[
        "claim",
        "poll-max",
        "--wait",
        "--block",
        "--poll-ms",
        "5000",
        "--stack",
        &inc_str,
    ]);
    assert_eq!(code, 0, "{err}");

    // 3. Quarantine when the SOLE dirty artifact is (a) a gitignored file (`state.sqlite`)
    //    and (b) `.switchyard.db`, PLUS collision-free `-1` naming (`expired/clash-5000-1`)!
    let src = base.join("ig-src");
    fs::create_dir_all(&src).unwrap();
    git(&src, &["init", "-q", "-b", "main"]);
    git(&src, &["config", "user.email", "synthetic@example.invalid"]);
    git(&src, &["config", "user.name", "synthetic"]);
    fs::write(src.join(".gitignore"), "*.sqlite\n").unwrap();
    git(&src, &["add", ".gitignore"]);
    git(&src, &["commit", "-q", "-m", "Ignore sqlite"]);

    let sole_stack = base.join("sole-stack");
    let sole_str = sole_stack.to_string_lossy().into_owned();
    let (code, _, err) = run_cli(&[
        "init",
        "--stack",
        &sole_str,
        "--from",
        &src.to_string_lossy(),
        "--range-count",
        "4",
    ]);
    assert_eq!(code, 0, "{err}");

    for a in ["sole-ig", "sole-db", "clash", "survivor"] {
        let (code, _, err) = run_cli(&["claim", a, "--ttl", "60", "--stack", &sole_str]);
        assert_eq!(code, 0, "{err}");
    }
    fs::write(
        sole_stack.join(WORKTREES_NAME).join("sole-ig/state.sqlite"),
        b"ignored-only",
    )
    .unwrap();
    fs::write(
        sole_stack
            .join(WORKTREES_NAME)
            .join("sole-db/.switchyard.db"),
        b"db-only",
    )
    .unwrap();
    fs::write(
        sole_stack.join(WORKTREES_NAME).join("clash/note.txt"),
        "collision test\n",
    )
    .unwrap();

    // Pre-create `expired/clash-5000` so sweeping at `1970-01-01T00:00:05+00:00` (`unix_ms == 5000`)
    // collides and must pick `expired/clash-5000-1`!
    fs::create_dir_all(
        sole_stack
            .join(switchyard::EXPIRED_DIR_NAME)
            .join("clash-5000"),
    )
    .unwrap();

    let mut sole_reg = read_registry(&sole_stack);
    for a in ["sole-ig", "sole-db", "clash"] {
        sole_reg["claims"][a]["claimed_at"] = serde_json::json!("1970-01-01T00:00:01+00:00");
        sole_reg["claims"][a]["expires_at"] = serde_json::json!("1970-01-01T00:00:02+00:00");
    }
    sole_reg["claims"]["survivor"]["claimed_at"] = serde_json::json!("1970-01-01T00:00:01+00:00");
    sole_reg["claims"]["survivor"]["expires_at"] = serde_json::json!("1970-01-01T00:10:00+00:00");
    write_registry(&sole_stack, &sole_reg);

    switchyard::renew_claim_at(&sole_stack, "survivor", 600, "1970-01-01T00:00:05+00:00").unwrap();

    assert_eq!(
        fs::read(sole_stack.join("expired/sole-ig-5000/state.sqlite")).unwrap(),
        b"ignored-only"
    );
    assert_eq!(
        fs::read(sole_stack.join("expired/sole-db-5000/.switchyard.db")).unwrap(),
        b"db-only"
    );
    assert_eq!(
        fs::read_to_string(sole_stack.join("expired/clash-5000-1/note.txt")).unwrap(),
        "collision test\n"
    );

    // 4. Sweep-time symlink refusals on `<stack>/worktrees/<agent>`, `<stack>/worktrees`, and `<stack>/expired`.
    let outside_target = base.join("outside-sym-target");
    fs::create_dir_all(&outside_target).unwrap();
    fs::write(outside_target.join("precious.txt"), "keep\n").unwrap();

    // (4a) Symlinked `<stack>/worktrees/<agent>`
    let sym_wt_stack = base.join("sym-wt-stack");
    let sym_wt_str = sym_wt_stack.to_string_lossy().into_owned();
    let (code, _, err) = run_cli(&["init", "--stack", &sym_wt_str]);
    assert_eq!(code, 0, "{err}");
    let (code, _, err) = run_cli(&["claim", "victim", "--ttl", "60", "--stack", &sym_wt_str]);
    assert_eq!(code, 0, "{err}");
    let mut r = read_registry(&sym_wt_stack);
    r["claims"]["victim"]["claimed_at"] = serde_json::json!("2020-01-01T00:00:00+00:00");
    r["claims"]["victim"]["expires_at"] = serde_json::json!("2020-01-01T00:01:00+00:00");
    write_registry(&sym_wt_stack, &r);
    fs::remove_dir_all(sym_wt_stack.join(WORKTREES_NAME).join("victim")).unwrap();
    std::os::unix::fs::symlink(
        &outside_target,
        sym_wt_stack.join(WORKTREES_NAME).join("victim"),
    )
    .unwrap();
    let (code, _, err) = run_cli(&["claim", "next", "--stack", &sym_wt_str]);
    assert_eq!(code, 1, "{err}");
    assert!(err.contains("symbolic link"), "{err}");
    assert_eq!(
        fs::read_to_string(outside_target.join("precious.txt")).unwrap(),
        "keep\n"
    );

    // (4b) Symlinked `<stack>/expired` during sweep
    fs::remove_file(sym_wt_stack.join(WORKTREES_NAME).join("victim")).unwrap();
    std::os::unix::fs::symlink(
        &outside_target,
        sym_wt_stack.join(switchyard::EXPIRED_DIR_NAME),
    )
    .unwrap();
    let (code, _, err) = run_cli(&["claim", "next", "--stack", &sym_wt_str]);
    assert_eq!(code, 1, "{err}");
    assert!(err.contains("expired"), "{err}");

    // (4c) Symlinked `<stack>/worktrees` during sweep
    fs::remove_file(sym_wt_stack.join(switchyard::EXPIRED_DIR_NAME)).unwrap();
    fs::remove_dir_all(sym_wt_stack.join(WORKTREES_NAME)).unwrap();
    std::os::unix::fs::symlink(&outside_target, sym_wt_stack.join(WORKTREES_NAME)).unwrap();
    let (code, _, err) = run_cli(&["claim", "next", "--stack", &sym_wt_str]);
    assert_eq!(code, 1, "{err}");
    assert!(err.contains("worktrees"), "{err}");

    // (4d) Symlinked `<stack>/switchyard-claims.jsonl` during sweep
    let sym_cl_stack = base.join("sym-claims-log-stack");
    let sym_cl_str = sym_cl_stack.to_string_lossy().into_owned();
    let (code, _, err) = run_cli(&["init", "--stack", &sym_cl_str]);
    assert_eq!(code, 0, "{err}");
    let (code, _, err) = run_cli(&["claim", "victim", "--ttl", "60", "--stack", &sym_cl_str]);
    assert_eq!(code, 0, "{err}");
    let mut cl_reg = read_registry(&sym_cl_stack);
    cl_reg["claims"]["victim"]["claimed_at"] = serde_json::json!("2020-01-01T00:00:00+00:00");
    cl_reg["claims"]["victim"]["expires_at"] = serde_json::json!("2020-01-01T00:01:00+00:00");
    write_registry(&sym_cl_stack, &cl_reg);
    std::os::unix::fs::symlink(
        outside_target.join("precious.txt"),
        sym_cl_stack.join(CLAIMS_LOG_NAME),
    )
    .unwrap();
    let (code, _, err) = run_cli(&["claim", "next", "--stack", &sym_cl_str]);
    assert_eq!(code, 1, "{err}");
    assert!(
        err.contains("claims log") && err.contains("not a regular file"),
        "{err}"
    );
    assert_eq!(
        fs::read_to_string(outside_target.join("precious.txt")).unwrap(),
        "keep\n"
    );

    // 5. `doctor --fix` head-of-pass sweep of expired claims (running `serve_offers` + writing
    //    `switchyard-claims.jsonl`) AND expired waits!
    let doc_fix_stack = base.join("doc-fix-sweep");
    let doc_fix_str = doc_fix_stack.to_string_lossy().into_owned();
    let (code, _, err) = run_cli(&["init", "--stack", &doc_fix_str, "--range-count", "1"]);
    assert_eq!(code, 0, "{err}");
    let (code, _, err) = run_cli(&["claim", "holder", "--ttl", "60", "--stack", &doc_fix_str]);
    assert_eq!(code, 0, "{err}");
    let (code, _, err) = run_cli(&[
        "claim",
        "stale-wait",
        "--wait",
        "--wait-for",
        "10",
        "--stack",
        &doc_fix_str,
    ]);
    assert_eq!(code, 0, "{err}");
    let (code, _, err) = run_cli(&[
        "claim",
        "live-wait",
        "--wait",
        "--ttl",
        "300",
        "--stack",
        &doc_fix_str,
    ]);
    assert_eq!(code, 0, "{err}");

    let mut df_reg = read_registry(&doc_fix_stack);
    df_reg["claims"]["holder"]["claimed_at"] = serde_json::json!("2020-01-01T00:00:00+00:00");
    df_reg["claims"]["holder"]["expires_at"] = serde_json::json!("2020-01-01T00:01:00+00:00");
    df_reg["waits"][0]["recorded_at"] = serde_json::json!("2020-01-01T00:00:00+00:00");
    write_registry(&doc_fix_stack, &df_reg);

    let (code, out, err) = run_cli(&["doctor", "--fix", "--json", "--stack", &doc_fix_str]);
    assert_eq!(code, 0, "{err}\n{out}");
    let after_df = read_registry(&doc_fix_stack);
    assert!(after_df["claims"].get("holder").is_none());
    assert!(after_df["claims"]["live-wait"]["expires_at"].is_string());
    assert!(after_df.get("waits").is_none());
    assert!(doc_fix_stack.join(CLAIMS_LOG_NAME).is_file());
    let q_log = fs::read_to_string(doc_fix_stack.join(QUEUE_LOG_NAME)).unwrap();
    assert!(q_log.contains("\"kind\":\"expired\""), "{q_log}");
    assert!(q_log.contains("\"kind\":\"furnished\""), "{q_log}");

    // 6. `rollback_offers` on log failure during an expired-claim sweep:
    //    when `append_leavings` fails after `serve_offers` created the waiter's worktree and branch,
    //    neither `worktrees/<waiter>` nor `refs/heads/switchyard/<waiter>` leaks on disk!
    let rb_stack = base.join("rollback-offers-sweep");
    let rb_str = rb_stack.to_string_lossy().into_owned();
    let (code, _, err) = run_cli(&["init", "--stack", &rb_str, "--range-count", "1"]);
    assert_eq!(code, 0, "{err}");
    let (code, _, err) = run_cli(&["claim", "holder", "--ttl", "60", "--stack", &rb_str]);
    assert_eq!(code, 0, "{err}");
    let (code, _, err) = run_cli(&["claim", "waiter", "--wait", "--stack", &rb_str]);
    assert_eq!(code, 0, "{err}");
    let mut rb_reg = read_registry(&rb_stack);
    rb_reg["claims"]["holder"]["claimed_at"] = serde_json::json!("2020-01-01T00:00:00+00:00");
    rb_reg["claims"]["holder"]["expires_at"] = serde_json::json!("2020-01-01T00:01:00+00:00");
    write_registry(&rb_stack, &rb_reg);
    let _ = fs::remove_file(rb_stack.join(QUEUE_LOG_NAME));
    fs::create_dir_all(rb_stack.join(QUEUE_LOG_NAME)).unwrap();

    let (code, _, err) = run_cli(&["claim", "newcomer", "--stack", &rb_str]);
    assert_eq!(code, 1, "{err}");
    assert!(
        !rb_stack.join(WORKTREES_NAME).join("waiter").exists(),
        "rollback_offers leaked worktrees/waiter"
    );
    assert_eq!(
        git(
            &rb_stack.join(REPO_NAME),
            &["branch", "--list", "switchyard/waiter"]
        )
        .trim(),
        "",
        "rollback_offers leaked refs/heads/switchyard/waiter"
    );

    // 7. `renew_claim_at` refuses when `instant + ttl < claimed_at` (clock skew) with zero registry mutation!
    let skew_stack = base.join("renew-clock-skew");
    let skew_str = skew_stack.to_string_lossy().into_owned();
    let (code, _, err) = run_cli(&["init", "--stack", &skew_str]);
    assert_eq!(code, 0, "{err}");
    let (code, _, err) = run_cli(&["claim", "alpha", "--ttl", "3600", "--stack", &skew_str]);
    assert_eq!(code, 0, "{err}");
    let mut skew_reg = read_registry(&skew_stack);
    skew_reg["claims"]["alpha"]["claimed_at"] = serde_json::json!("2026-11-28T12:00:00+00:00");
    skew_reg["claims"]["alpha"]["expires_at"] = serde_json::json!("2026-11-28T13:00:00+00:00");
    write_registry(&skew_stack, &skew_reg);
    let snap_before_skew = snapshot(&skew_stack);

    let skew_err =
        switchyard::renew_claim_at(&skew_stack, "alpha", 60, "2026-11-28T11:00:00+00:00")
            .expect_err("renew_claim_at with expires_at < claimed_at must refuse");
    assert!(
        skew_err.message().contains("earlier than claimed_at"),
        "{}",
        skew_err.message()
    );
    assert_eq!(snapshot(&skew_stack), snap_before_skew);
}

#[test]
fn status_detached_unresolvable_doctor_issue_keys_and_cli_profile_routed_blocking_waits() {
    let base = temp_dir("status-edges-and-profile-routed-block");
    let stack = base.join("stack");
    let stack_str = stack.to_string_lossy().into_owned();
    let (code, _, err) = run_cli(&["init", "--stack", &stack_str, "--range-count", "2"]);
    assert_eq!(code, 0, "{err}");

    // 1. status on clean detached HEAD (`dirty: true`) and unresolvable branch ref (`ahead_commits: null` / `unknown`).
    let (code, _, err) = run_cli(&["claim", "alpha", "--stack", &stack_str]);
    assert_eq!(code, 0, "{err}");
    let wt_alpha = stack.join(WORKTREES_NAME).join("alpha");
    git(&wt_alpha, &["checkout", "-q", "--detach", "HEAD"]);

    let (code, out, err) = run_cli(&["status", "alpha", "--json", "--stack", &stack_str]);
    assert_eq!(code, 0, "{err}");
    let st_det: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
    assert_eq!(st_det["dirty"], true);
    assert_eq!(st_det["ahead_commits"], 0);

    git(
        &stack.join(REPO_NAME),
        &["branch", "-D", "switchyard/alpha"],
    );
    let (code, out, err) = run_cli(&["status", "alpha", "--json", "--stack", &stack_str]);
    assert_eq!(code, 0, "{err}");
    let st_no_ref: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
    assert_eq!(st_no_ref["dirty"], true);
    assert_eq!(st_no_ref["ahead_commits"], serde_json::Value::Null);

    let (code, human_out, err) = run_cli(&["status", "alpha", "--stack", &stack_str]);
    assert_eq!(code, 0, "{err}");
    assert!(human_out.contains("dirty true\n"), "{human_out}");
    assert!(human_out.contains("ahead_commits unknown\n"), "{human_out}");

    // 2. `doctor --json` issue object exact sorted keys (`["detail", "fixed", "kind", "target"]`).
    fs::write(stack.join(".tmp-stale"), "stale\n").unwrap();
    let (code, doc_out, err) = run_cli(&["doctor", "--json", "--stack", &stack_str]);
    assert_eq!(code, 1, "{err}");
    let doc_val: serde_json::Value = serde_json::from_str(doc_out.trim()).unwrap();
    assert_eq!(
        sorted_keys(&doc_val["issues"][0]),
        vec!["detail", "fixed", "kind", "target"]
    );
    fs::remove_file(stack.join(".tmp-stale")).unwrap();

    // 3. CLI `--profile ... --wait --block --ttl` AND `--describe ... --wait --block --ttl`!
    // Currently `alpha` holds 1 of 2 ranges; `standard` needs 2 ranges, so `prof-block` waits until `alpha` releases!
    let prof_child = Command::new(env!("CARGO_BIN_EXE_switchyard"))
        .env("GIT_CONFIG_GLOBAL", git_config_global())
        .args([
            "claim",
            "prof-block",
            "--profile",
            "standard",
            "--ttl",
            "180",
            "--wait",
            "--block",
            "--poll-ms",
            "50",
            "--json",
            "--stack",
            &stack_str,
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let wait_deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < wait_deadline {
        if switchyard::list_waits(&stack)
            .unwrap()
            .iter()
            .any(|w| w.agent == "prof-block")
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let (code, _, err) = run_cli(&["release", "alpha", "--stack", &stack_str]);
    assert_eq!(code, 0, "{err}");
    let prof_out = wait_with_deadline(prof_child, Duration::from_secs(15));
    assert_eq!(
        prof_out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&prof_out.stderr)
    );
    let prof_doc: serde_json::Value =
        serde_json::from_str(String::from_utf8_lossy(&prof_out.stdout).trim()).unwrap();
    assert_eq!(prof_doc["outcome"], "claimed");
    assert_eq!(prof_doc["claim"]["port_start"], 20000);
    assert_eq!(prof_doc["claim"]["port_end"], 20019);
    assert!(prof_doc["claim"]["expires_at"].is_string());

    // Now `prof-block` holds both ranges (20000..=20019). Spawn routed `--describe ... --wait --block --ttl`!
    let routed_child = Command::new(env!("CARGO_BIN_EXE_switchyard"))
        .env("GIT_CONFIG_GLOBAL", git_config_global())
        .args([
            "claim",
            "routed-block",
            "--describe",
            "Run one server",
            "--default-profile",
            "lean",
            "--ttl",
            "240",
            "--wait",
            "--block",
            "--poll-ms",
            "50",
            "--json",
            "--stack",
            &stack_str,
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let wait_deadline_2 = Instant::now() + Duration::from_secs(5);
    while Instant::now() < wait_deadline_2 {
        if switchyard::list_waits(&stack)
            .unwrap()
            .iter()
            .any(|w| w.agent == "routed-block")
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let (code, _, err) = run_cli(&["release", "prof-block", "--stack", &stack_str]);
    assert_eq!(code, 0, "{err}");
    let routed_out = wait_with_deadline(routed_child, Duration::from_secs(15));
    assert_eq!(
        routed_out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&routed_out.stderr)
    );
    let routed_doc: serde_json::Value =
        serde_json::from_str(String::from_utf8_lossy(&routed_out.stdout).trim()).unwrap();
    assert_eq!(routed_doc["outcome"], "claimed");
    assert_eq!(routed_doc["claim"]["agent"], "routed-block");
    assert!(routed_doc["claim"]["expires_at"].is_string());

    // 4. Stdout-before-stderr ordering on `claim`, `renew`, and `doctor --fix` when SY-25
    //    furnishing failure notes are emitted onto a shared pipe fd!
    for subcmd_kind in ["claim", "renew", "doctor"] {
        let ord_stack = base.join(format!("ord-{subcmd_kind}"));
        let ord_str = ord_stack.to_string_lossy().into_owned();
        let (code, _, err) = run_cli(&["init", "--stack", &ord_str, "--range-count", "2"]);
        assert_eq!(code, 0, "{err}");
        let (code, _, err) = run_cli(&["claim", "exp-one", "--ttl", "60", "--stack", &ord_str]);
        assert_eq!(code, 0, "{err}");
        let (code, _, err) = run_cli(&["claim", "live-one", "--ttl", "600", "--stack", &ord_str]);
        assert_eq!(code, 0, "{err}");
        let (code, _, err) = run_cli(&["claim", "bad-wait", "--wait", "--stack", &ord_str]);
        assert_eq!(code, 0, "{err}");
        git(
            &ord_stack.join(REPO_NAME),
            &["branch", "switchyard/bad-wait", "refs/heads/main"],
        );
        let mut ord_reg = read_registry(&ord_stack);
        ord_reg["claims"]["exp-one"]["claimed_at"] = serde_json::json!("2020-01-01T00:00:00+00:00");
        ord_reg["claims"]["exp-one"]["expires_at"] = serde_json::json!("2020-01-01T00:01:00+00:00");
        write_registry(&ord_stack, &ord_reg);

        let (mut reader, writer) = std::io::pipe().unwrap();
        let writer_err = writer.try_clone().unwrap();
        let argv: Vec<&str> = match subcmd_kind {
            "claim" => vec!["claim", "fresh", "--json", "--stack", &ord_str],
            "renew" => vec![
                "renew", "live-one", "--ttl", "900", "--json", "--stack", &ord_str,
            ],
            _ => vec!["doctor", "--fix", "--json", "--stack", &ord_str],
        };
        let status = Command::new(env!("CARGO_BIN_EXE_switchyard"))
            .env("GIT_CONFIG_GLOBAL", git_config_global())
            .args(&argv)
            .stdout(Stdio::from(writer))
            .stderr(Stdio::from(writer_err))
            .status()
            .unwrap();
        assert!(status.success(), "{subcmd_kind} failed");
        let mut combined = String::new();
        std::io::Read::read_to_string(&mut reader, &mut combined).unwrap();
        let json_pos = combined.find('{').expect("expected JSON stdout");
        let note_pos = combined
            .find("note: the wait of agent bad-wait was skipped")
            .expect("expected SY-25 stderr note");
        assert!(
            json_pos < note_pos,
            "{subcmd_kind} wrote stderr note before stdout JSON:\n{combined}"
        );
    }
}
