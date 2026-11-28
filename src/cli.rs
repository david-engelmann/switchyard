//! Command line interface for switchyard.
//!
//! One stack per directory, eight commands. Init creates the stack,
//! claim allocates (with optional lease ttl and optional blocking
//! wait), renew extends a standing claim lease, list shows who holds
//! what, release returns everything, status inspects one agent,
//! doctor audits and optionally repairs stack health, and completions
//! prints shell completion scripts.

use std::ffi::{OsStr, OsString};
use std::io::{Read, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::{
    active_child_group, agent_status, claim_profile_waiting_with_call_options,
    claim_profile_with_call_options, claim_routed_waiting_with_call_options,
    claim_routed_with_call_options, claim_waiting_with_call_options, claim_with_call_options,
    doctor_with_options, format_furnishing_failure, init_stack_with_options, list_claims,
    list_waits, load_config, poll_wait_step, profile_named, record_json_value,
    release_report_with_options, renew_claim, resolve_path, wait_json_value, AgentStatus,
    ClaimCallOptions, ClaimOutcome, DoctorOptions, DoctorReport, FurnishingFailure, InitOptions,
    JudgeTransport, PollWaitStep, Pool, Record, ReleaseOptions, ReleaseOutcome, StatusKind, Wait,
    DEFAULT_BASE_BRANCH, DEFAULT_POLL_MS, DEFAULT_PORT_START, DEFAULT_RANGE_COUNT,
    DEFAULT_RANGE_SIZE, JUDGE_TIMEOUT_SECONDS, MAX_POLL_MS, MAX_TTL_SECONDS, MIN_POLL_MS,
};

const COMMANDS: [&str; 8] = [
    "init",
    "claim",
    "renew",
    "list",
    "release",
    "status",
    "doctor",
    "completions",
];

const SHELLS: [&str; 3] = ["bash", "zsh", "fish"];

const USAGE_LINE: &str =
    "usage: switchyard [-h] [-V] [-j] [--stack PATH] {init,claim,renew,list,release,status,doctor,completions} ...";

const HELP: &str = "usage: switchyard [-h] [-V] [-j] [--stack PATH] {init,claim,renew,list,release,status,doctor,completions} ...

Give every parallel agent its own branch, port range, database, and
env file with one command.

commands:
  init         create a stack root with a repository and a registry
  claim        allocate a worktree, a range, a database, and an env file
  renew        extend the lease ttl of a standing claim
  list         print who holds what, derived only from the registry
  release      return every resource an agent holds
  status       inspect one agent's claim or wait state read-only
  doctor       audit stack health and optionally repair orphan residue
  completions  print shell completion script for bash, zsh, or fish

global options:
  -h, --help               print this help message and exit
  -V, --version            print switchyard version and exit
  -j, --json               emit single-line machine-readable JSON output
  --stack PATH             the stack root the command works on, or
                           falls back to SWITCHYARD_STACK when set

init options:
  --port-start PORT        the first port of the pool, 20000 by
                           default
  --range-size COUNT       the ports in one range, 10 by default
  --range-count COUNT      the ranges in the pool, 16 by default
  --from PATH              clone a local git repository offline into
                           the stack repository
  --branch NAME            base branch for claims, resolved from the
                           source HEAD by default or main without --from
  --probe-ports            probe 127.0.0.1 and ::1 before allocating a
                           port span, recorded in switchyard-config.json
  --env-template FILE      validate and record KEY=TEMPLATE lines for
                           .env.switchyard in switchyard-config.json

claim options:
  --profile NAME           allocate under a declared profile, one of
                           lean, standard, or roomy, with no consultation
  --describe TEXT          route the claim by a job description the
                           pinned decision model judges
  --default-profile NAME   the profile a routed claim lands on when the
                           consultation does not decide, required
                           beside --describe
  --judge-command PROGRAM  the one program a claim consults, named
                           beside --describe for the routing question
                           or beside --wait for the scoring question
  --judge-arg VALUE        one argument passed to --judge-command,
                           repeatable in order beside --judge-command
  --wait                   record a wait in the queue where the draw
                           does not stand free instead of refusing,
                           creating nothing and taking no port span
  --wait-for SECONDS       bound the wait by a positive number of
                           seconds, named beside --wait
  --block                  poll until a waiting claim is furnished,
                           timed out, or interrupted, beside --wait
  --poll-ms MS             poll interval in milliseconds from 50 to
                           5000, 200 by default, beside --block
  --ttl SECONDS            bound the claim lease from 1 to 31536000
                           seconds
  --probe-ports            probe 127.0.0.1 and ::1 before allocating a
                           port span for this claim

renew options:
  --ttl SECONDS            new lease duration from 1 to 31536000
                           seconds, required on renew

list options:
  --queue                  print the standing waits in offer order
                           instead of the claims table

release options:
  --keep-branch            preserve refs/heads/switchyard/<agent> when
                           releasing a claim
  --safe                   refuse to release a dirty or detached claim,
                           or unmerged commits unless --keep-branch stands

doctor options:
  --fix                    remove clean orphan worktrees, zero-ahead
                           orphan branches, prunable entries, and stale
                           temporary files
  --prune-expired          remove quarantined worktrees under
                           <stack>/expired

completions arguments:
  {bash,zsh,fish}          target shell for completion output

A judge command is spawned with any --judge-arg arguments in the order
they were given. It receives the request document as one line on its
standard input and answers with the reply document on its standard
output, inside a deadline of 30 seconds. A
judge command that cannot be started, or whose request cannot be
written, or that answers nothing usable, or that runs past the
deadline leaves the claim on its declared default, and the routing
log records the landing. The same program answers the scoring
question of a waiting claim, from a request document that names that
question, and a waiting claim the judge cannot score records its
wait with no score.
";

struct Args {
    command: String,
    agent: Option<String>,
    shell: Option<String>,
    stack: PathBuf,
    json: bool,
    port_start: i128,
    range_size: i128,
    range_count: i128,
    from_repo: Option<PathBuf>,
    branch: Option<OsString>,
    probe_ports: bool,
    env_template: Option<PathBuf>,
    describe: Option<String>,
    default_profile: Option<String>,
    profile: Option<String>,
    judge_command: Option<OsString>,
    judge_args: Vec<OsString>,
    wait: bool,
    wait_for: Option<i128>,
    block: bool,
    poll_ms: Option<u64>,
    ttl: Option<i64>,
    queue: bool,
    keep_branch: bool,
    safe: bool,
    fix: bool,
    prune_expired: bool,
}

enum Parsed {
    Run(Box<Args>),
    Exit(i32),
}

fn int_option(option: &str, value: &str) -> std::result::Result<i128, String> {
    match parse_int(value) {
        Some(number) => Ok(number),
        None => Err(format!("argument {option}: invalid int value: '{value}'")),
    }
}

fn parse_int(text: &str) -> Option<i128> {
    match text.parse::<i128>() {
        Ok(value) => Some(value),
        Err(_) => {
            let (sign, digits) = match text.strip_prefix('-') {
                Some(rest) => (-1i128, rest),
                None => (1i128, text.strip_prefix('+').unwrap_or(text)),
            };
            if !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit()) {
                Some(sign * i128::MAX)
            } else {
                None
            }
        }
    }
}

fn parse_ttl_value(value_text: &str) -> std::result::Result<i64, String> {
    match parse_int(value_text) {
        Some(number) if (1..=i128::from(MAX_TTL_SECONDS)).contains(&number) => Ok(number as i64),
        Some(number) if number > 0 => Err(format!(
            "argument --ttl: a claim lease ttl cannot stand past {MAX_TTL_SECONDS} seconds, not '{value_text}'"
        )),
        Some(_) => Err(format!(
            "argument --ttl: a claim lease ttl must be between 1 and {MAX_TTL_SECONDS} seconds, not '{value_text}'"
        )),
        None => Err(format!("argument --ttl: invalid int value: '{value_text}'")),
    }
}

fn parse_poll_ms_value(value_text: &str) -> std::result::Result<u64, String> {
    match parse_int(value_text) {
        Some(number)
            if (i128::from(MIN_POLL_MS)..=i128::from(MAX_POLL_MS)).contains(&number) =>
        {
            Ok(number as u64)
        }
        Some(_) => Err(format!(
            "argument --poll-ms: poll interval must be between {MIN_POLL_MS} and {MAX_POLL_MS} milliseconds, not '{value_text}'"
        )),
        None => Err(format!(
            "argument --poll-ms: invalid int value: '{value_text}'"
        )),
    }
}

fn output_error(exc: std::io::Error) -> crate::Error {
    crate::Error::Plain(format!("the command's output could not be written, {exc}"))
}

fn print_help(out: &mut dyn Write, err: &mut dyn Write) -> Parsed {
    match write!(out, "{HELP}") {
        Ok(()) => Parsed::Exit(0),
        Err(exc) => {
            let _ = writeln!(err, "error: {}", output_error(exc).message());
            Parsed::Exit(1)
        }
    }
}

fn print_version(out: &mut dyn Write, err: &mut dyn Write) -> Parsed {
    match writeln!(out, "switchyard {}", env!("CARGO_PKG_VERSION")) {
        Ok(()) => Parsed::Exit(0),
        Err(exc) => {
            let _ = writeln!(err, "error: {}", output_error(exc).message());
            Parsed::Exit(1)
        }
    }
}

fn print_json(out: &mut dyn Write, value: &serde_json::Value) -> std::io::Result<()> {
    writeln!(out, "{value}")
}

fn print_furnishing_failures(
    err: &mut dyn Write,
    failures: &[FurnishingFailure],
) -> std::io::Result<()> {
    crate::clear_captured_sweep_failures();
    for failure in failures {
        writeln!(err, "note: {}", format_furnishing_failure(failure))?;
    }
    Ok(())
}

fn is_known_claim_option(bytes: &[u8]) -> bool {
    let head = match bytes.iter().position(|&b| b == b'=') {
        Some(eq) if bytes.starts_with(b"--") => &bytes[..eq],
        _ => bytes,
    };
    matches!(
        head,
        b"-h"
            | b"--help"
            | b"-V"
            | b"--version"
            | b"--json"
            | b"--stack"
            | b"--describe"
            | b"--default-profile"
            | b"--profile"
            | b"--judge-command"
            | b"--judge-arg"
            | b"--wait"
            | b"--wait-for"
            | b"--block"
            | b"--poll-ms"
            | b"--ttl"
            | b"--probe-ports"
    )
}

fn is_short_global_flag(bytes: &[u8]) -> bool {
    matches!(bytes, b"-h" | b"-V" | b"-j")
}

fn split_long_inline(raw: &OsString) -> (String, Option<OsString>) {
    let raw_bytes = raw.as_os_str().as_bytes();
    let token = raw.to_string_lossy();
    match raw_bytes
        .iter()
        .position(|&b| b == b'=')
        .filter(|_| raw_bytes.starts_with(b"--"))
    {
        Some(eq) => match std::str::from_utf8(&raw_bytes[..eq]) {
            Ok(name) => (
                name.to_string(),
                Some(OsString::from_vec(raw_bytes[eq + 1..].to_vec())),
            ),
            Err(_) => (token.into_owned(), None),
        },
        None => (token.into_owned(), None),
    }
}

fn parse_with_env(
    args: &[OsString],
    env_stack: Option<&OsStr>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> std::result::Result<Parsed, String> {
    if args.is_empty() {
        return Err("the following arguments are required: command".to_string());
    }
    if args.len() == 1 && (args[0] == "-V" || args[0] == "--version") {
        return Ok(print_version(out, err));
    }
    if args.len() == 1 && (args[0] == "-h" || args[0] == "--help") {
        return Ok(print_help(out, err));
    }

    let mut json = false;
    let mut stack: Option<PathBuf> = None;
    let mut index = 0;

    // Parse optional global flags before the subcommand.
    let mut saw_help = false;
    while index < args.len() {
        let raw = &args[index];
        let raw_bytes = raw.as_os_str().as_bytes();
        if raw == "-V" || raw == "--version" {
            return Err(format!(
                "argument {}: cannot be combined with other arguments",
                raw.to_string_lossy()
            ));
        }
        if raw == "-h" || raw == "--help" {
            saw_help = true;
            index += 1;
            continue;
        }
        if raw == "-j" || raw == "--json" {
            json = true;
            index += 1;
            continue;
        }
        let (option, inline_value) = split_long_inline(raw);
        if option == "--stack" {
            let value = match inline_value {
                Some(v) => v,
                None => {
                    let next = args.get(index + 1);
                    let accepted = match next {
                        Some(c) => {
                            let cb = c.as_os_str().as_bytes();
                            !cb.starts_with(b"--") && !is_short_global_flag(cb)
                        }
                        None => false,
                    };
                    if accepted {
                        index += 1;
                        next.unwrap().clone()
                    } else {
                        return Err("argument --stack: expected one argument".to_string());
                    }
                }
            };
            stack = Some(PathBuf::from(value));
            index += 1;
            continue;
        }
        if raw_bytes.starts_with(b"-") {
            return Err(format!("unrecognized arguments: {}", raw.to_string_lossy()));
        }
        break;
    }

    if saw_help && json {
        return Err("argument --json: cannot combine with -h/--help".to_string());
    }

    let Some(cmd_raw) = args.get(index) else {
        if saw_help {
            return Ok(print_help(out, err));
        }
        return Err("the following arguments are required: command".to_string());
    };
    let cmd_lossy = cmd_raw.to_string_lossy();
    let command = match cmd_raw.to_str() {
        Some(name) if COMMANDS.contains(&name) => name.to_string(),
        _ => {
            return Err(format!(
                "invalid choice: '{cmd_lossy}' (choose from 'init', 'claim', 'renew', 'list', 'release', 'status', 'doctor', 'completions')"
            ));
        }
    };
    index += 1;

    if command == "completions" {
        if json {
            return Err("argument --json: completions does not take --json".to_string());
        }
        if stack.is_some() {
            return Err("unrecognized arguments: --stack".to_string());
        }
        let mut shell: Option<String> = None;
        while index < args.len() {
            let raw = &args[index];
            let raw_bytes = raw.as_os_str().as_bytes();
            let token = raw.to_string_lossy();
            if raw == "-V" || raw == "--version" {
                return Err(format!(
                    "argument {token}: cannot be combined with other arguments"
                ));
            }
            if raw == "-j" || raw == "--json" {
                return Err("argument --json: completions does not take --json".to_string());
            }
            if raw == "-h" || raw == "--help" {
                saw_help = true;
                index += 1;
                continue;
            }
            if raw_bytes.starts_with(b"-") {
                return Err(format!("unrecognized arguments: {token}"));
            }
            if shell.is_none() {
                match raw.to_str() {
                    Some(s) if SHELLS.contains(&s) => shell = Some(s.to_string()),
                    _ => {
                        return Err(format!(
                            "invalid choice: '{token}' (choose from 'bash', 'zsh', 'fish')"
                        ))
                    }
                }
                index += 1;
                continue;
            }
            return Err(format!("unrecognized arguments: {token}"));
        }
        if saw_help {
            return Ok(print_help(out, err));
        }
        let Some(shell) = shell else {
            return Err("the following arguments are required: shell".to_string());
        };
        return Ok(Parsed::Run(Box::new(Args {
            command,
            agent: None,
            shell: Some(shell),
            stack: PathBuf::new(),
            json: false,
            port_start: DEFAULT_PORT_START as i128,
            range_size: DEFAULT_RANGE_SIZE as i128,
            range_count: DEFAULT_RANGE_COUNT as i128,
            from_repo: None,
            branch: None,
            probe_ports: false,
            env_template: None,
            describe: None,
            default_profile: None,
            profile: None,
            judge_command: None,
            judge_args: Vec::new(),
            wait: false,
            wait_for: None,
            block: false,
            poll_ms: None,
            ttl: None,
            queue: false,
            keep_branch: false,
            safe: false,
            fix: false,
            prune_expired: false,
        })));
    }

    let mut agent: Option<String> = None;
    let mut port_start: i128 = DEFAULT_PORT_START as i128;
    let mut range_size: i128 = DEFAULT_RANGE_SIZE as i128;
    let mut range_count: i128 = DEFAULT_RANGE_COUNT as i128;
    let mut from_repo: Option<PathBuf> = None;
    let mut branch: Option<OsString> = None;
    let mut probe_ports = false;
    let mut env_template: Option<PathBuf> = None;
    let mut describe: Option<String> = None;
    let mut default_profile: Option<String> = None;
    let mut profile: Option<String> = None;
    let mut judge_command: Option<OsString> = None;
    let mut judge_args: Vec<OsString> = Vec::new();
    let mut wait = false;
    let mut wait_for: Option<i128> = None;
    let mut block = false;
    let mut poll_ms: Option<u64> = None;
    let mut ttl: Option<i64> = None;
    let mut queue = false;
    let mut keep_branch = false;
    let mut safe = false;
    let mut fix = false;
    let mut prune_expired = false;

    while index < args.len() {
        let raw = &args[index];
        let raw_bytes = raw.as_os_str().as_bytes();
        let token = raw.to_string_lossy();
        if raw == "-V" || raw == "--version" {
            return Err(format!(
                "argument {token}: cannot be combined with other arguments"
            ));
        }
        if raw == "-h" || raw == "--help" {
            if json {
                return Err("argument --json: cannot combine with -h/--help".to_string());
            }
            saw_help = true;
            index += 1;
            continue;
        }
        if raw == "-j" || raw == "--json" {
            if saw_help {
                return Err("argument --json: cannot combine with -h/--help".to_string());
            }
            json = true;
            index += 1;
            continue;
        }
        if raw == "--probe-ports" && (command == "init" || command == "claim") {
            probe_ports = true;
            index += 1;
            continue;
        }
        if raw == "--wait" && command == "claim" {
            wait = true;
            index += 1;
            continue;
        }
        if raw == "--block" && command == "claim" {
            block = true;
            index += 1;
            continue;
        }
        if raw == "--queue" && command == "list" {
            queue = true;
            index += 1;
            continue;
        }
        if raw == "--keep-branch" && command == "release" {
            keep_branch = true;
            index += 1;
            continue;
        }
        if raw == "--safe" && command == "release" {
            safe = true;
            index += 1;
            continue;
        }
        if raw == "--fix" && command == "doctor" {
            fix = true;
            index += 1;
            continue;
        }
        if raw == "--prune-expired" && command == "doctor" {
            prune_expired = true;
            index += 1;
            continue;
        }
        let (option, inline_value) = split_long_inline(raw);
        let known_option = matches!(
            option.as_str(),
            "--stack"
                | "--port-start"
                | "--range-size"
                | "--range-count"
                | "--from"
                | "--branch"
                | "--env-template"
        ) && (option == "--stack" || command == "init")
            || matches!(
                option.as_str(),
                "--describe"
                    | "--default-profile"
                    | "--profile"
                    | "--judge-command"
                    | "--judge-arg"
                    | "--wait-for"
                    | "--poll-ms"
            ) && command == "claim"
            || option == "--ttl" && (command == "claim" || command == "renew");
        if known_option {
            let value = match inline_value {
                Some(value) => value,
                None => {
                    let next = args.get(index + 1);
                    let accepted = match next {
                        Some(candidate) if option == "--judge-arg" => {
                            !is_known_claim_option(candidate.as_os_str().as_bytes())
                        }
                        Some(candidate) => {
                            let cb = candidate.as_os_str().as_bytes();
                            !cb.starts_with(b"--") && !is_short_global_flag(cb)
                        }
                        None => false,
                    };
                    if accepted {
                        index += 1;
                        next.unwrap().clone()
                    } else {
                        return Err(format!("argument {option}: expected one argument"));
                    }
                }
            };
            match option.as_str() {
                "--stack" => stack = Some(PathBuf::from(value)),
                "--port-start" => port_start = int_option(&option, &value.to_string_lossy())?,
                "--range-size" => range_size = int_option(&option, &value.to_string_lossy())?,
                "--range-count" => range_count = int_option(&option, &value.to_string_lossy())?,
                "--from" => from_repo = Some(PathBuf::from(value)),
                "--branch" => branch = Some(value),
                "--env-template" => env_template = Some(PathBuf::from(value)),
                "--describe" => {
                    describe = Some(match value.into_string() {
                        Ok(text) => text,
                        Err(_) => {
                            return Err(
                                "argument --describe: the job description is not valid UTF-8"
                                    .to_string(),
                            )
                        }
                    });
                }
                "--default-profile" => default_profile = Some(value.to_string_lossy().into_owned()),
                "--profile" => profile = Some(value.to_string_lossy().into_owned()),
                "--judge-command" => judge_command = Some(value),
                "--judge-arg" => judge_args.push(value),
                "--wait-for" => {
                    let value_text = value.to_string_lossy();
                    wait_for = Some(match parse_int(&value_text) {
                        Some(number) if number > 0 && i64::try_from(number).is_ok() => number,
                        Some(number) if number > 0 => {
                            return Err(format!(
                                "argument --wait-for: a wait bound cannot stand past {} seconds, not '{value_text}'",
                                i64::MAX
                            ))
                        }
                        Some(_) => {
                            return Err(format!(
                                "argument --wait-for: a wait bound is a positive number of seconds, not '{value_text}'"
                            ))
                        }
                        None => {
                            return Err(format!(
                                "argument --wait-for: invalid int value: '{value_text}'"
                            ))
                        }
                    })
                }
                "--poll-ms" => {
                    poll_ms = Some(parse_poll_ms_value(&value.to_string_lossy())?);
                }
                "--ttl" => {
                    ttl = Some(parse_ttl_value(&value.to_string_lossy())?);
                }
                _ => unreachable!(),
            }
            index += 1;
            continue;
        }
        if raw_bytes.starts_with(b"-") && raw_bytes.len() > 1 {
            return Err(format!("unrecognized arguments: {token}"));
        }
        if matches!(command.as_str(), "claim" | "renew" | "release" | "status") && agent.is_none() {
            agent = Some(token.into_owned());
            index += 1;
            continue;
        }
        return Err(format!("unrecognized arguments: {token}"));
    }

    if saw_help {
        return Ok(print_help(out, err));
    }

    let stack = match stack {
        Some(stack) => stack,
        None => match env_stack {
            Some(raw) if !raw.is_empty() => PathBuf::from(raw),
            _ => return Err("the following arguments are required: --stack".to_string()),
        },
    };
    if matches!(command.as_str(), "claim" | "renew" | "release" | "status") && agent.is_none() {
        return Err("the following arguments are required: agent".to_string());
    }
    if command == "renew" && ttl.is_none() {
        return Err("the following arguments are required: --ttl".to_string());
    }
    if command == "claim" {
        if profile.is_some() && describe.is_some() {
            return Err(
                "argument --profile: a claim takes either --profile or --describe, not both"
                    .to_string(),
            );
        }
        if describe.is_none() && default_profile.is_some() {
            return Err(
                "argument --default-profile: a routed claim takes --describe beside it".to_string(),
            );
        }
        if !judge_args.is_empty() && judge_command.is_none() {
            return Err(
                "argument --judge-arg: a judge argument takes --judge-command beside it"
                    .to_string(),
            );
        }
        if describe.is_none() && !wait && judge_command.is_some() {
            return Err(
                "argument --judge-command: a judge command takes --describe or --wait beside it"
                    .to_string(),
            );
        }
        if wait_for.is_some() && !wait {
            return Err("argument --wait-for: a wait bound takes --wait beside it".to_string());
        }
        if block && !wait {
            return Err("argument --block: --block takes --wait beside it".to_string());
        }
        if poll_ms.is_some() && !block {
            return Err("argument --poll-ms: --poll-ms takes --block beside it".to_string());
        }
        if let Some(description) = &describe {
            if default_profile.is_none() {
                return Err(
                    "argument --describe: a routed claim requires --default-profile".to_string(),
                );
            }
            if description.trim().is_empty() {
                return Err("argument --describe: the job description is empty".to_string());
            }
        }
    }
    Ok(Parsed::Run(Box::new(Args {
        command,
        agent,
        shell: None,
        stack,
        json,
        port_start,
        range_size,
        range_count,
        from_repo,
        branch,
        probe_ports,
        env_template,
        describe,
        default_profile,
        profile,
        judge_command,
        judge_args,
        wait,
        wait_for,
        block,
        poll_ms,
        ttl,
        queue,
        keep_branch,
        safe,
        fix,
        prune_expired,
    })))
}

struct SubprocessTransport {
    program: OsString,
    args: Vec<OsString>,
}

impl JudgeTransport for SubprocessTransport {
    fn consult(&self, request: &str) -> std::result::Result<String, String> {
        run_judge_command(&self.program, &self.args, request)
    }
}

fn run_judge_command(
    program: &OsStr,
    args: &[OsString],
    request: &str,
) -> std::result::Result<String, String> {
    run_judge_command_within(
        program,
        args,
        request,
        Duration::from_secs(JUDGE_TIMEOUT_SECONDS),
    )
}

fn run_judge_command_within(
    program: &OsStr,
    args: &[OsString],
    request: &str,
    timeout: Duration,
) -> std::result::Result<String, String> {
    let display = Path::new(program).display();
    let deadline = Instant::now() + timeout;
    let mut command = Command::new(program);
    command
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0);
    let mut child = crate::spawn_with_etxtbsy_retry(&mut command)
        .map_err(|exc| format!("the judge command {display} could not be started, {exc}"))?;
    let pid = child.id();
    let group_guard = crate::ActiveChildGuard::new(pid);
    let mut stdin = child.stdin.take().unwrap();
    let payload = request.as_bytes().to_vec();
    let (writer_out, writer_in) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let written = stdin
            .write_all(&payload)
            .and_then(|()| stdin.write_all(b"\n"));
        drop(stdin);
        let _ = writer_out.send(written);
    });
    let mut stdout = child.stdout.take().unwrap();
    let (reader_out, reader_in) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let read = stdout.read_to_end(&mut bytes);
        let _ = reader_out.send((read, bytes));
    });
    let wait_budget = deadline.saturating_duration_since(Instant::now());
    let status = match crate::await_child(child, wait_budget, &group_guard) {
        crate::ChildWait::Exited(status) => status,
        crate::ChildWait::TimedOut => {
            return Err(format!(
                "the judge command {display} did not finish inside the deadline of {} seconds",
                timeout.as_secs()
            ));
        }
        crate::ChildWait::Failed(exc) => {
            return Err(format!(
                "the judge command {display} could not be waited on, {exc}"
            ));
        }
    };
    if !status.success() {
        return Err(format!("the judge command {display} exited with {status}"));
    }
    let remaining = deadline.saturating_duration_since(Instant::now());
    match writer_in.recv_timeout(remaining) {
        Ok(Ok(())) => {}
        Ok(Err(_)) => {
            return Err(format!(
                "the request could not be written to the judge command {display}"
            ));
        }
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
            crate::kill_group(pid);
            return Err(format!(
                "the judge command {display} did not finish inside the deadline of {} seconds",
                timeout.as_secs()
            ));
        }
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
            return Err("the judge writer thread failed".to_string());
        }
    }
    let remaining = deadline.saturating_duration_since(Instant::now());
    let (read, bytes) = match reader_in.recv_timeout(remaining) {
        Ok(carried) => carried,
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
            crate::kill_group(pid);
            return Err(format!(
                "the judge command {display} did not finish inside the deadline of {} seconds",
                timeout.as_secs()
            ));
        }
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
            return Err("the judge reader thread failed".to_string());
        }
    };
    read.map_err(|exc| {
        format!("the reply of the judge command {display} could not be read, {exc}")
    })?;
    String::from_utf8(bytes)
        .map_err(|_| format!("the reply of the judge command {display} is not text"))
}

fn wait_bound(parsed: &Args) -> Option<i64> {
    parsed
        .wait_for
        .map(|value| i64::try_from(value).unwrap_or_else(|_| unreachable!()))
}

static BLOCK_INTERRUPTED: AtomicBool = AtomicBool::new(false);
static BLOCK_GOT_SIGTERM: AtomicBool = AtomicBool::new(false);

extern "C" fn block_signal_handler(signal: i32) {
    if signal == libc::SIGTERM {
        BLOCK_GOT_SIGTERM.store(true, Ordering::SeqCst);
    }
    BLOCK_INTERRUPTED.store(true, Ordering::SeqCst);
    forward_to_active_child(signal);
}

fn interrupted_signal() -> Option<(i32, &'static str)> {
    if BLOCK_INTERRUPTED.load(Ordering::SeqCst) {
        if BLOCK_GOT_SIGTERM.load(Ordering::SeqCst) {
            Some((143, "SIGTERM"))
        } else {
            Some((130, "SIGINT"))
        }
    } else {
        None
    }
}

struct BlockingSignalGuard;

impl BlockingSignalGuard {
    fn install() -> Self {
        BLOCK_INTERRUPTED.store(false, Ordering::SeqCst);
        BLOCK_GOT_SIGTERM.store(false, Ordering::SeqCst);
        unsafe {
            let mut act: libc::sigaction = std::mem::zeroed();
            act.sa_sigaction = block_signal_handler as *const () as libc::sighandler_t;
            libc::sigemptyset(&mut act.sa_mask);
            act.sa_flags = 0;
            libc::sigaction(libc::SIGINT, &act, std::ptr::null_mut());
            libc::sigaction(libc::SIGTERM, &act, std::ptr::null_mut());
        }
        BlockingSignalGuard
    }
}

impl Drop for BlockingSignalGuard {
    fn drop(&mut self) {
        install_signal_forwarding();
    }
}

fn nanosleep_interruptible(poll_ms: u64) {
    let mut remaining_ms = poll_ms;
    while remaining_ms > 0 && interrupted_signal().is_none() {
        let slice_ms = remaining_ms.min(50);
        let req = libc::timespec {
            tv_sec: (slice_ms / 1000) as libc::time_t,
            tv_nsec: ((slice_ms % 1000) * 1_000_000) as libc::c_long,
        };
        let rc = unsafe { libc::nanosleep(&req, std::ptr::null_mut()) };
        if rc != 0 {
            break;
        }
        remaining_ms -= slice_ms;
    }
}

fn emit_claimed(out: &mut dyn Write, record: &Record, json: bool) -> std::io::Result<()> {
    if json {
        let mut map = serde_json::Map::new();
        map.insert("claim".to_string(), record_json_value(record));
        map.insert("outcome".to_string(), "claimed".into());
        print_json(out, &serde_json::Value::Object(map))
    } else {
        print_claim(out, record)
    }
}

fn emit_outcome(out: &mut dyn Write, outcome: &ClaimOutcome, json: bool) -> std::io::Result<()> {
    match outcome {
        ClaimOutcome::Claim(record) => emit_claimed(out, record, json),
        ClaimOutcome::Wait(wait) => {
            if json {
                let mut map = serde_json::Map::new();
                map.insert("outcome".to_string(), "waiting".into());
                map.insert("wait".to_string(), wait_json_value(wait));
                print_json(out, &serde_json::Value::Object(map))
            } else {
                print_wait(out, wait)
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn block_until_settled(
    _guard: &BlockingSignalGuard,
    stack: &Path,
    agent: &str,
    poll_ms: u64,
    json: bool,
    mut pending_failures: Vec<FurnishingFailure>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> std::result::Result<i32, crate::Error> {
    loop {
        if interrupted_signal().is_none() {
            nanosleep_interruptible(poll_ms);
        }
        let interrupted = interrupted_signal().is_some();
        let (step, failures) = match poll_wait_step(stack, agent, interrupted) {
            Ok(pair) => pair,
            Err(poll_err) => {
                let _ = print_furnishing_failures(err, &pending_failures);
                return Err(poll_err);
            }
        };
        pending_failures.extend(failures);
        match step {
            PollWaitStep::Claimed(record) => {
                emit_claimed(out, &record, json).map_err(output_error)?;
                print_furnishing_failures(err, &pending_failures).map_err(output_error)?;
                return Ok(0);
            }
            PollWaitStep::StillWaiting => continue,
            PollWaitStep::Cancelled(_) => {
                print_furnishing_failures(err, &pending_failures).map_err(output_error)?;
                let (code, sig_name) = interrupted_signal().unwrap_or((130, "SIGINT"));
                let _ = writeln!(
                    err,
                    "error: waiting claim for {agent} cancelled by {sig_name}"
                );
                return Ok(code);
            }
            PollWaitStep::Gone => {
                print_furnishing_failures(err, &pending_failures).map_err(output_error)?;
                return Err(crate::Error::plain(format!(
                    "waiting claim for {agent} is no longer queued, its wait bound expired or it was cancelled"
                )));
            }
        }
    }
}

fn run_blocking_claim<F>(
    stack: &Path,
    agent: &str,
    poll_ms: u64,
    json: bool,
    out: &mut dyn Write,
    err: &mut dyn Write,
    initial_claim: F,
) -> std::result::Result<i32, crate::Error>
where
    F: FnOnce() -> crate::Result<(ClaimOutcome, Vec<FurnishingFailure>)>,
{
    let guard = BlockingSignalGuard::install();
    match initial_claim() {
        Ok((ClaimOutcome::Claim(record), failures)) => {
            emit_claimed(out, &record, json).map_err(output_error)?;
            print_furnishing_failures(err, &failures).map_err(output_error)?;
            Ok(0)
        }
        Ok((ClaimOutcome::Wait(_), failures)) => {
            block_until_settled(&guard, stack, agent, poll_ms, json, failures, out, err)
        }
        Err(initial_err) => {
            if let Some((code, sig_name)) = interrupted_signal() {
                let pending = crate::take_captured_sweep_failures();
                let _ = print_furnishing_failures(err, &pending);
                let _ = writeln!(
                    err,
                    "error: waiting claim for {agent} cancelled by {sig_name}"
                );
                return Ok(code);
            }
            Err(initial_err)
        }
    }
}

fn claim_from_args(
    stack: &Path,
    parsed: &Args,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> std::result::Result<i32, crate::Error> {
    let agent = parsed.agent.as_deref().unwrap();
    let options = ClaimCallOptions {
        probe_ports: parsed.probe_ports,
        ttl: parsed.ttl,
    };
    let transport = parsed
        .judge_command
        .as_ref()
        .map(|program| SubprocessTransport {
            program: program.clone(),
            args: parsed.judge_args.clone(),
        });
    let transport_ref = transport
        .as_ref()
        .map(|transport| transport as &dyn JudgeTransport);
    let poll_ms = parsed.poll_ms.unwrap_or(DEFAULT_POLL_MS);
    if let Some(name) = &parsed.profile {
        let profile = profile_named(name)?;
        if parsed.wait {
            if parsed.block {
                return run_blocking_claim(stack, agent, poll_ms, parsed.json, out, err, || {
                    claim_profile_waiting_with_call_options(
                        stack,
                        agent,
                        profile,
                        wait_bound(parsed),
                        transport_ref,
                        options,
                    )
                });
            }
            let (outcome, failures) = claim_profile_waiting_with_call_options(
                stack,
                agent,
                profile,
                wait_bound(parsed),
                transport_ref,
                options,
            )?;
            emit_outcome(out, &outcome, parsed.json).map_err(output_error)?;
            print_furnishing_failures(err, &failures).map_err(output_error)?;
            return Ok(0);
        }
        let (record, failures) = claim_profile_with_call_options(stack, agent, profile, options)?;
        emit_claimed(out, &record, parsed.json).map_err(output_error)?;
        print_furnishing_failures(err, &failures).map_err(output_error)?;
        return Ok(0);
    }
    if let Some(description) = &parsed.describe {
        let default = profile_named(parsed.default_profile.as_deref().unwrap())?;
        if parsed.wait {
            if parsed.block {
                return run_blocking_claim(stack, agent, poll_ms, parsed.json, out, err, || {
                    claim_routed_waiting_with_call_options(
                        stack,
                        agent,
                        description,
                        default,
                        wait_bound(parsed),
                        transport_ref,
                        options,
                    )
                });
            }
            let (outcome, failures) = claim_routed_waiting_with_call_options(
                stack,
                agent,
                description,
                default,
                wait_bound(parsed),
                transport_ref,
                options,
            )?;
            emit_outcome(out, &outcome, parsed.json).map_err(output_error)?;
            print_furnishing_failures(err, &failures).map_err(output_error)?;
            return Ok(0);
        }
        let (record, failures) = claim_routed_with_call_options(
            stack,
            agent,
            description,
            default,
            transport_ref,
            options,
        )?;
        emit_claimed(out, &record, parsed.json).map_err(output_error)?;
        print_furnishing_failures(err, &failures).map_err(output_error)?;
        return Ok(0);
    }
    if parsed.wait {
        if parsed.block {
            return run_blocking_claim(stack, agent, poll_ms, parsed.json, out, err, || {
                claim_waiting_with_call_options(
                    stack,
                    agent,
                    wait_bound(parsed),
                    transport_ref,
                    options,
                )
            });
        }
        let (outcome, failures) = claim_waiting_with_call_options(
            stack,
            agent,
            wait_bound(parsed),
            transport_ref,
            options,
        )?;
        emit_outcome(out, &outcome, parsed.json).map_err(output_error)?;
        print_furnishing_failures(err, &failures).map_err(output_error)?;
        return Ok(0);
    }
    let (record, failures) = claim_with_call_options(stack, agent, options)?;
    emit_claimed(out, &record, parsed.json).map_err(output_error)?;
    print_furnishing_failures(err, &failures).map_err(output_error)?;
    Ok(0)
}

fn print_claim(out: &mut dyn Write, record: &Record) -> std::io::Result<()> {
    writeln!(out, "claimed {}", record.agent)?;
    writeln!(out, "branch {}", record.branch)?;
    writeln!(out, "worktree {}", record.worktree)?;
    writeln!(out, "ports {}-{}", record.port_start, record.port_end)?;
    writeln!(out, "database {}", record.database)?;
    writeln!(out, "env file {}", record.env_file)?;
    if let Some(expires_at) = &record.expires_at {
        writeln!(out, "expires_at {expires_at}")?;
    }
    Ok(())
}

fn print_wait(out: &mut dyn Write, wait: &Wait) -> std::io::Result<()> {
    writeln!(out, "waiting {}", wait.agent)?;
    writeln!(out, "profile {}", wait.profile)?;
    match (wait.score, wait.confidence) {
        (Some(score), Some(confidence)) => {
            writeln!(out, "score {score}")?;
            writeln!(out, "confidence {confidence}")?;
        }
        _ => {
            writeln!(out, "score none")?;
            writeln!(out, "fallback {}", wait.fallback)?;
        }
    }
    if let Some(bound) = wait.wait_for {
        writeln!(out, "wait bound {bound} seconds")?;
    }
    Ok(())
}

fn print_status(out: &mut dyn Write, status: &AgentStatus, json: bool) -> std::io::Result<()> {
    if json {
        let mut map = serde_json::Map::new();
        map.insert("agent".to_string(), status.agent.clone().into());
        map.insert(
            "ahead_commits".to_string(),
            match status.ahead_commits {
                Some(n) => n.into(),
                None => serde_json::Value::Null,
            },
        );
        map.insert(
            "dirty".to_string(),
            match status.dirty {
                Some(b) => b.into(),
                None => serde_json::Value::Null,
            },
        );
        map.insert(
            "record".to_string(),
            match &status.record {
                Some(rec) => record_json_value(rec),
                None => serde_json::Value::Null,
            },
        );
        map.insert("status".to_string(), status.status.as_str().into());
        map.insert(
            "wait".to_string(),
            match &status.wait {
                Some(w) => wait_json_value(w),
                None => serde_json::Value::Null,
            },
        );
        return print_json(out, &serde_json::Value::Object(map));
    }
    writeln!(out, "agent {}", status.agent)?;
    writeln!(out, "status {}", status.status.as_str())?;
    match status.status {
        StatusKind::Claimed => {
            if let Some(record) = &status.record {
                writeln!(out, "branch {}", record.branch)?;
                writeln!(out, "worktree {}", record.worktree)?;
                writeln!(out, "ports {}-{}", record.port_start, record.port_end)?;
                writeln!(out, "database {}", record.database)?;
                writeln!(out, "env file {}", record.env_file)?;
                writeln!(out, "claimed_at {}", record.claimed_at)?;
                if let Some(exp) = &record.expires_at {
                    writeln!(out, "expires_at {exp}")?;
                }
            }
            match status.dirty {
                Some(b) => writeln!(out, "dirty {b}")?,
                None => writeln!(out, "dirty unknown")?,
            }
            match status.ahead_commits {
                Some(n) => writeln!(out, "ahead_commits {n}")?,
                None => writeln!(out, "ahead_commits unknown")?,
            }
        }
        StatusKind::Waiting => {
            if let Some(wait) = &status.wait {
                writeln!(out, "profile {}", wait.profile)?;
                writeln!(out, "recorded_at {}", wait.recorded_at)?;
                match wait.score {
                    Some(score) => writeln!(out, "score {score}")?,
                    None => writeln!(out, "score none")?,
                }
                if let Some(bound) = wait.wait_for {
                    writeln!(out, "wait bound {bound} seconds")?;
                }
            }
        }
        StatusKind::Absent => {}
    }
    Ok(())
}

fn print_table(out: &mut dyn Write, records: &[Record]) -> std::io::Result<()> {
    let header: Vec<String> = ["AGENT", "BRANCH", "PORTS", "DATABASE", "WORKTREE"]
        .iter()
        .map(|cell| cell.to_string())
        .collect();
    let rows: Vec<Vec<String>> = records
        .iter()
        .map(|record| {
            vec![
                record.agent.clone(),
                record.branch.clone(),
                format!("{}-{}", record.port_start, record.port_end),
                record.database.clone(),
                record.worktree.clone(),
            ]
        })
        .collect();
    print_grid(out, &header, &rows)
}

fn print_queue_table(out: &mut dyn Write, waits: &[Wait]) -> std::io::Result<()> {
    let header: Vec<String> = ["AGENT", "PROFILE", "SCORE", "RECORDED"]
        .iter()
        .map(|cell| cell.to_string())
        .collect();
    let rows: Vec<Vec<String>> = waits
        .iter()
        .map(|wait| {
            vec![
                wait.agent.clone(),
                wait.profile.clone(),
                match wait.score {
                    Some(score) => score.to_string(),
                    None => "none".to_string(),
                },
                wait.recorded_at.clone(),
            ]
        })
        .collect();
    print_grid(out, &header, &rows)
}

fn print_grid(out: &mut dyn Write, header: &[String], rows: &[Vec<String>]) -> std::io::Result<()> {
    let mut widths: Vec<usize> = header.iter().map(|cell| cell.chars().count()).collect();
    for row in rows {
        for (index, cell) in row.iter().enumerate() {
            widths[index] = widths[index].max(cell.chars().count());
        }
    }
    let render = |cells: &[String]| -> String {
        cells
            .iter()
            .enumerate()
            .map(|(index, cell)| {
                let padding = widths[index] - cell.chars().count();
                format!("{cell}{}", " ".repeat(padding))
            })
            .collect::<Vec<_>>()
            .join("  ")
    };
    writeln!(out, "{}", render(header))?;
    for row in rows {
        writeln!(out, "{}", render(row))?;
    }
    Ok(())
}

fn doctor_json_value(report: &DoctorReport) -> serde_json::Value {
    let issues: Vec<serde_json::Value> = report
        .issues
        .iter()
        .map(|issue| {
            let mut item = serde_json::Map::new();
            item.insert("detail".to_string(), issue.detail.clone().into());
            item.insert("fixed".to_string(), issue.fixed.into());
            item.insert("kind".to_string(), issue.kind.clone().into());
            item.insert("target".to_string(), issue.target.clone().into());
            serde_json::Value::Object(item)
        })
        .collect();
    let mut map = serde_json::Map::new();
    map.insert("fixed".to_string(), (report.fixed as u64).into());
    map.insert("issues".to_string(), serde_json::Value::Array(issues));
    map.insert(
        "kept_branches".to_string(),
        serde_json::json!(report.kept_branches),
    );
    map.insert("ok".to_string(), report.ok.into());
    map.insert(
        "pruned_expired".to_string(),
        serde_json::json!(report.pruned_expired),
    );
    map.insert(
        "quarantined_worktrees".to_string(),
        serde_json::json!(report.quarantined_worktrees),
    );
    serde_json::Value::Object(map)
}

fn print_doctor(out: &mut dyn Write, report: &DoctorReport, json: bool) -> std::io::Result<()> {
    if json {
        print_json(out, &doctor_json_value(report))?;
        return out.flush();
    }
    if report.ok {
        writeln!(out, "doctor ok")?;
    } else {
        let remaining = report.issues.iter().filter(|issue| !issue.fixed).count();
        let noun = if remaining == 1 { "issue" } else { "issues" };
        writeln!(out, "doctor found {remaining} unfixed {noun}")?;
    }
    if report.fixed > 0 {
        writeln!(out, "fixed {}", report.fixed)?;
    }
    for issue in &report.issues {
        let state = if issue.fixed { "fixed" } else { "unfixed" };
        writeln!(
            out,
            "issue {} {} {} {}",
            state, issue.kind, issue.target, issue.detail
        )?;
    }
    for branch in &report.kept_branches {
        writeln!(out, "kept_branch {branch}")?;
    }
    for quarantined in &report.quarantined_worktrees {
        writeln!(out, "quarantined_worktree {quarantined}")?;
    }
    for pruned in &report.pruned_expired {
        writeln!(out, "pruned_expired {pruned}")?;
    }
    out.flush()
}

fn print_init(
    out: &mut dyn Write,
    stack: &Path,
    pool: &Pool,
    base_branch: &str,
    source_repo: Option<&str>,
    json: bool,
) -> std::io::Result<()> {
    if json {
        let mut pool_obj = serde_json::Map::new();
        pool_obj.insert("range_count".to_string(), pool.range_count.into());
        pool_obj.insert("range_size".to_string(), pool.range_size.into());
        pool_obj.insert("start".to_string(), pool.start.into());
        let mut map = serde_json::Map::new();
        map.insert("base_branch".to_string(), base_branch.into());
        map.insert("port_pool".to_string(), serde_json::Value::Object(pool_obj));
        map.insert(
            "source_repo".to_string(),
            match source_repo {
                Some(src) => src.into(),
                None => serde_json::Value::Null,
            },
        );
        map.insert(
            "stack".to_string(),
            stack.to_string_lossy().into_owned().into(),
        );
        return print_json(out, &serde_json::Value::Object(map));
    }
    writeln!(out, "initialised stack at {}", stack.display())?;
    writeln!(
        out,
        "port pool {} ranges of {} ports from {}",
        pool.range_count, pool.range_size, pool.start
    )
}

fn completion_script(shell: &str) -> &'static str {
    match shell {
        "bash" => {
            r#"_switchyard() {
    local cur prev words cword
    COMPREPLY=()
    cur="${COMP_WORDS[COMP_CWORD]}"
    prev="${COMP_WORDS[COMP_CWORD-1]}"
    local subcommands="init claim renew list release status doctor completions"
    local global_opts="-h --help -V --version -j --json --stack"
    case "${prev}" in
        --stack|--from)
            compopt -o filenames 2>/dev/null
            local IFS=$'\n'
            COMPREPLY=( $(compgen -d -- "${cur}") )
            return 0
            ;;
        --env-template|--judge-command)
            compopt -o filenames 2>/dev/null
            local IFS=$'\n'
            COMPREPLY=( $(compgen -f -- "${cur}") )
            return 0
            ;;
        --profile|--default-profile)
            COMPREPLY=( $(compgen -W "lean standard roomy" -- "${cur}") )
            return 0
            ;;
        completions)
            COMPREPLY=( $(compgen -W "bash zsh fish" -- "${cur}") )
            return 0
            ;;
    esac
    local subcmd=""
    local i=1
    while (( i < COMP_CWORD )); do
        case "${COMP_WORDS[i]}" in
            --stack)
                (( i += 2 ))
                continue
                ;;
            --stack=*)
                (( i += 1 ))
                continue
                ;;
            init|claim|renew|list|release|status|doctor|completions)
                subcmd="${COMP_WORDS[i]}"
                break
                ;;
        esac
        (( i += 1 ))
    done
    if [[ -z "${subcmd}" ]]; then
        COMPREPLY=( $(compgen -W "${subcommands} ${global_opts}" -- "${cur}") )
        return 0
    fi
    case "${subcmd}" in
        init)
            COMPREPLY=( $(compgen -W "${global_opts} --port-start --range-size --range-count --from --branch --probe-ports --env-template" -- "${cur}") )
            ;;
        claim)
            COMPREPLY=( $(compgen -W "${global_opts} --profile --describe --default-profile --judge-command --judge-arg --wait --wait-for --block --poll-ms --ttl --probe-ports" -- "${cur}") )
            ;;
        renew)
            COMPREPLY=( $(compgen -W "${global_opts} --ttl" -- "${cur}") )
            ;;
        list)
            COMPREPLY=( $(compgen -W "${global_opts} --queue" -- "${cur}") )
            ;;
        release)
            COMPREPLY=( $(compgen -W "${global_opts} --keep-branch --safe" -- "${cur}") )
            ;;
        status)
            COMPREPLY=( $(compgen -W "${global_opts}" -- "${cur}") )
            ;;
        doctor)
            COMPREPLY=( $(compgen -W "${global_opts} --fix --prune-expired" -- "${cur}") )
            ;;
        completions)
            COMPREPLY=( $(compgen -W "bash zsh fish" -- "${cur}") )
            ;;
    esac
}
complete -F _switchyard switchyard
"#
        }
        "zsh" => {
            r#"#compdef switchyard
_switchyard() {
    local -a subcommands
    subcommands=(
        'init:create a stack root with a repository and a registry'
        'claim:allocate a worktree, a range, a database, and an env file'
        'renew:extend the lease ttl of a standing claim'
        'list:print who holds what'
        'release:return every resource an agent holds'
        'status:inspect one agent state read-only'
        'doctor:audit stack health and repair orphan residue'
        'completions:print shell completion script'
    )
    _arguments -C \
        '(-h --help)'{-h,--help}'[print help]' \
        '(-V --version)'{-V,--version}'[print version]' \
        '(-j --json)'{-j,--json}'[emit JSON output]' \
        '--stack[stack root path]:path:_files -/' \
        '1:command:->cmd' \
        '*::arg:->args'
    case "$state" in
        cmd)
            _describe 'command' subcommands
            ;;
        args)
            case "$words[1]" in
                init)
                    _arguments '--stack:path:_files -/' '(-j --json)'{-j,--json} '--port-start:port:' '--range-size:size:' '--range-count:count:' '--from:repo:_files -/' '--branch:name:' '--probe-ports' '--env-template:file:_files'
                    ;;
                claim)
                    _arguments '1:agent:' '--stack:path:_files -/' '(-j --json)'{-j,--json} '--profile:profile:(lean standard roomy)' '--describe:text:' '--default-profile:profile:(lean standard roomy)' '--judge-command:cmd:_files' '*--judge-arg:arg:' '--wait' '--wait-for:seconds:' '--block' '--poll-ms:ms:' '--ttl:seconds:' '--probe-ports'
                    ;;
                renew)
                    _arguments '1:agent:' '--stack:path:_files -/' '(-j --json)'{-j,--json} '--ttl:seconds:'
                    ;;
                list)
                    _arguments '--stack:path:_files -/' '(-j --json)'{-j,--json} '--queue'
                    ;;
                release)
                    _arguments '1:agent:' '--stack:path:_files -/' '(-j --json)'{-j,--json} '--keep-branch' '--safe'
                    ;;
                status)
                    _arguments '1:agent:' '--stack:path:_files -/' '(-j --json)'{-j,--json}
                    ;;
                doctor)
                    _arguments '--stack:path:_files -/' '(-j --json)'{-j,--json} '--fix' '--prune-expired'
                    ;;
                completions)
                    _arguments '1:shell:(bash zsh fish)'
                    ;;
            esac
            ;;
    esac
}
_switchyard "$@"
"#
        }
        "fish" => {
            r#"complete -c switchyard -f
complete -c switchyard -s h -l help -d 'Print help'
complete -c switchyard -s V -l version -d 'Print version'
complete -c switchyard -s j -l json -d 'Emit JSON output'
complete -c switchyard -l stack -r -F -d 'Stack root path'
complete -c switchyard -n '__fish_use_subcommand' -a 'init claim renew list release status doctor completions'
complete -c switchyard -n '__fish_seen_subcommand_from init' -l port-start -r
complete -c switchyard -n '__fish_seen_subcommand_from init' -l range-size -r
complete -c switchyard -n '__fish_seen_subcommand_from init' -l range-count -r
complete -c switchyard -n '__fish_seen_subcommand_from init' -l from -r -F
complete -c switchyard -n '__fish_seen_subcommand_from init' -l branch -r
complete -c switchyard -n '__fish_seen_subcommand_from init claim' -l probe-ports
complete -c switchyard -n '__fish_seen_subcommand_from init' -l env-template -r -F
complete -c switchyard -n '__fish_seen_subcommand_from claim' -l profile -r -a 'lean standard roomy'
complete -c switchyard -n '__fish_seen_subcommand_from claim' -l describe -r
complete -c switchyard -n '__fish_seen_subcommand_from claim' -l default-profile -r -a 'lean standard roomy'
complete -c switchyard -n '__fish_seen_subcommand_from claim' -l judge-command -r -F
complete -c switchyard -n '__fish_seen_subcommand_from claim' -l judge-arg -r
complete -c switchyard -n '__fish_seen_subcommand_from claim' -l wait
complete -c switchyard -n '__fish_seen_subcommand_from claim' -l wait-for -r
complete -c switchyard -n '__fish_seen_subcommand_from claim' -l block
complete -c switchyard -n '__fish_seen_subcommand_from claim' -l poll-ms -r
complete -c switchyard -n '__fish_seen_subcommand_from claim renew' -l ttl -r
complete -c switchyard -n '__fish_seen_subcommand_from list' -l queue
complete -c switchyard -n '__fish_seen_subcommand_from release' -l keep-branch
complete -c switchyard -n '__fish_seen_subcommand_from release' -l safe
complete -c switchyard -n '__fish_seen_subcommand_from doctor' -l fix
complete -c switchyard -n '__fish_seen_subcommand_from doctor' -l prune-expired
complete -c switchyard -n '__fish_seen_subcommand_from completions' -a 'bash zsh fish'
"#
        }
        _ => unreachable!(),
    }
}

fn run(args: &[OsString], out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let env_stack = std::env::var_os("SWITCHYARD_STACK");
    run_with_env(args, env_stack.as_deref(), out, err)
}

fn run_with_env(
    args: &[OsString],
    env_stack: Option<&OsStr>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let _sweep_capture = crate::SweepFailureCapture::start();
    let parsed = match parse_with_env(args, env_stack, out, err) {
        Ok(Parsed::Run(parsed)) => parsed,
        Ok(Parsed::Exit(code)) => return code,
        Err(message) => {
            let _ = writeln!(err, "{USAGE_LINE}");
            let _ = writeln!(err, "switchyard: error: {message}");
            return 2;
        }
    };
    if parsed.command == "completions" {
        let script = completion_script(parsed.shell.as_deref().unwrap());
        return match write!(out, "{script}") {
            Ok(()) => 0,
            Err(exc) => {
                let _ = writeln!(err, "error: {}", output_error(exc).message());
                1
            }
        };
    }
    let stack = resolve_path(&parsed.stack);
    let result: std::result::Result<i32, crate::Error> = match parsed.command.as_str() {
        "init" => {
            let branch = match parsed.branch {
                Some(raw) => match raw.into_string() {
                    Ok(text) => Some(text),
                    Err(_) => {
                        let _ = writeln!(
                            err,
                            "error: invalid base branch, branch name is not valid UTF-8"
                        );
                        return 1;
                    }
                },
                None => None,
            };
            let options = InitOptions {
                from_repo: parsed.from_repo,
                branch,
                probe_ports: parsed.probe_ports,
                env_template: parsed.env_template,
            };
            init_stack_with_options(
                &stack,
                parsed.port_start,
                parsed.range_size,
                parsed.range_count,
                &options,
            )
            .and_then(|pool| {
                let config = load_config(&stack)?;
                let base_branch = config
                    .as_ref()
                    .map(|cfg| cfg.base_branch.as_str())
                    .unwrap_or(DEFAULT_BASE_BRANCH);
                let source_repo = config.as_ref().and_then(|cfg| cfg.source_repo.as_deref());
                print_init(out, &stack, &pool, base_branch, source_repo, parsed.json)
                    .map_err(output_error)?;
                Ok(0)
            })
        }
        "claim" => claim_from_args(&stack, &parsed, out, err),
        "renew" => renew_claim(
            &stack,
            parsed.agent.as_deref().unwrap(),
            parsed.ttl.unwrap(),
        )
        .and_then(|report| {
            if parsed.json {
                let mut map = serde_json::Map::new();
                map.insert("agent".to_string(), report.agent.into());
                map.insert("expires_at".to_string(), report.expires_at.into());
                print_json(out, &serde_json::Value::Object(map)).map_err(output_error)?;
            } else {
                writeln!(out, "renewed {}", report.agent).map_err(output_error)?;
                writeln!(out, "expires_at {}", report.expires_at).map_err(output_error)?;
            }
            print_furnishing_failures(err, &report.furnishing_failures).map_err(output_error)?;
            Ok(0)
        }),
        "list" => {
            if parsed.queue {
                list_waits(&stack).and_then(|waits| {
                    if parsed.json {
                        let items: Vec<serde_json::Value> =
                            waits.iter().map(wait_json_value).collect();
                        let mut map = serde_json::Map::new();
                        map.insert("waits".to_string(), serde_json::Value::Array(items));
                        print_json(out, &serde_json::Value::Object(map)).map_err(output_error)?;
                    } else {
                        print_queue_table(out, &waits).map_err(output_error)?;
                    }
                    Ok(0)
                })
            } else {
                list_claims(&stack).and_then(|records| {
                    if parsed.json {
                        let items: Vec<serde_json::Value> =
                            records.iter().map(record_json_value).collect();
                        let mut map = serde_json::Map::new();
                        map.insert("claims".to_string(), serde_json::Value::Array(items));
                        print_json(out, &serde_json::Value::Object(map)).map_err(output_error)?;
                    } else {
                        print_table(out, &records).map_err(output_error)?;
                    }
                    Ok(0)
                })
            }
        }
        "release" => release_report_with_options(
            &stack,
            parsed.agent.as_deref().unwrap(),
            ReleaseOptions {
                keep_branch: parsed.keep_branch,
                safe: parsed.safe,
            },
        )
        .and_then(|report| {
            if parsed.json {
                let formatted_failures: Vec<String> = report
                    .furnishing_failures
                    .iter()
                    .map(format_furnishing_failure)
                    .collect();
                let mut map = serde_json::Map::new();
                match &report.outcome {
                    ReleaseOutcome::Claim(record) => {
                        map.insert("agent".to_string(), record.agent.clone().into());
                        map.insert(
                            "furnishing_failures".to_string(),
                            serde_json::json!(formatted_failures),
                        );
                        map.insert("kept_branch".to_string(), report.branch_kept.into());
                        map.insert("outcome".to_string(), "released".into());
                        map.insert("record".to_string(), record_json_value(record));
                        map.insert("wait".to_string(), serde_json::Value::Null);
                    }
                    ReleaseOutcome::Wait(wait) => {
                        map.insert("agent".to_string(), wait.agent.clone().into());
                        map.insert(
                            "furnishing_failures".to_string(),
                            serde_json::json!(formatted_failures),
                        );
                        map.insert("kept_branch".to_string(), false.into());
                        map.insert("outcome".to_string(), "cancelled".into());
                        map.insert("record".to_string(), serde_json::Value::Null);
                        map.insert("wait".to_string(), wait_json_value(wait));
                    }
                }
                print_json(out, &serde_json::Value::Object(map)).map_err(output_error)?;
            } else {
                match &report.outcome {
                    ReleaseOutcome::Claim(record) => {
                        writeln!(out, "released {}", record.agent).map_err(output_error)?;
                        if report.branch_kept {
                            writeln!(out, "branch {} kept", record.branch).map_err(output_error)?;
                        }
                        writeln!(
                            out,
                            "ports {}-{} returned",
                            record.port_start, record.port_end
                        )
                        .map_err(output_error)?;
                    }
                    ReleaseOutcome::Wait(wait) => {
                        writeln!(out, "released {}", wait.agent).map_err(output_error)?;
                        writeln!(out, "wait cancelled").map_err(output_error)?;
                    }
                }
            }
            print_furnishing_failures(err, &report.furnishing_failures).map_err(output_error)?;
            Ok(0)
        }),
        "status" => agent_status(&stack, parsed.agent.as_deref().unwrap()).and_then(|status| {
            print_status(out, &status, parsed.json).map_err(output_error)?;
            Ok(0)
        }),
        "doctor" => doctor_with_options(
            &stack,
            DoctorOptions {
                fix: parsed.fix,
                prune_expired: parsed.prune_expired,
            },
        )
        .and_then(|outcome| {
            print_doctor(out, &outcome.report, parsed.json).map_err(output_error)?;
            print_furnishing_failures(err, &outcome.furnishing_failures).map_err(output_error)?;
            Ok(if outcome.report.ok { 0 } else { 1 })
        }),
        _ => unreachable!(),
    };
    match result {
        Ok(code) => code,
        Err(error) => {
            for failure in crate::take_captured_sweep_failures() {
                let _ = writeln!(err, "note: {}", format_furnishing_failure(&failure));
            }
            let _ = writeln!(err, "error: {}", error.message());
            error.exit_code()
        }
    }
}

fn forward_to_active_child(signal: i32) {
    let group = active_child_group();
    if group > 0 {
        unsafe {
            libc::kill(-group, signal);
        }
    }
}

extern "C" fn forward_signal(signal: i32) {
    forward_to_active_child(signal);
    unsafe {
        libc::signal(signal, libc::SIG_DFL);
        libc::raise(signal);
    }
}

fn install_signal_forwarding() {
    unsafe {
        libc::signal(
            libc::SIGINT,
            forward_signal as *const () as libc::sighandler_t,
        );
        libc::signal(
            libc::SIGTERM,
            forward_signal as *const () as libc::sighandler_t,
        );
    }
}

pub fn main() -> i32 {
    install_signal_forwarding();
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let mut out = std::io::stdout().lock();
    let mut err = std::io::stderr().lock();
    let code = run(&args, &mut out, &mut err);
    match (code, out.flush()) {
        (0, Err(exc)) => {
            let _ = writeln!(err, "error: {}", output_error(exc).message());
            let _ = err.flush();
            1
        }
        _ => {
            let _ = err.flush();
            code
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(
        args: &[OsString],
        out: &mut dyn Write,
        err: &mut dyn Write,
    ) -> std::result::Result<Parsed, String> {
        parse_with_env(args, None, out, err)
    }

    #[test]
    fn a_judge_that_times_out_takes_its_descendants_with_it() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!(
            "switchyard-cli-test-{}-judge-descendant",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let heartbeat = dir.join("heartbeat");
        // The judge backgrounds a loop that appends to a
        // heartbeat file five times a second, and then sleeps in
        // the foreground, so the deadline stops the judge while
        // its descendant stands. A kill of the judge alone leaves
        // the loop appending, and this test fails against it; the
        // group kill stops the loop, and the heartbeat stands
        // still. The script is staged under a temporary name and
        // renamed into place, the way the library's tests stage
        // their fake git, so the spawn can never race the writer
        // still holding the file open.
        let staged = dir.join("judge.staged");
        std::fs::write(
            &staged,
            format!(
                "#!/bin/sh\nwhile true; do echo tick >> {}; sleep 0.2; done &\nsleep 30\n",
                heartbeat.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o755)).unwrap();
        let program = dir.join("judge.sh");
        std::fs::rename(&staged, &program).unwrap();
        // Recorded correction under SY-26 for macOS gate parity:
        // allow a three-second bound so macOS first-exec validation
        // of a newly staged script under parallel cargo test never
        // races the background loop writing its first tick.
        let result =
            run_judge_command_within(program.as_os_str(), &[], "{}", Duration::from_secs(3));
        let error = result.expect_err("the sleeping judge must pass its deadline");
        assert!(
            error.contains("did not finish inside the deadline of 3 seconds"),
            "{error}"
        );
        std::thread::sleep(Duration::from_millis(300));
        let settled = std::fs::metadata(&heartbeat).unwrap().len();
        std::thread::sleep(Duration::from_millis(1500));
        let later = std::fs::metadata(&heartbeat).unwrap().len();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(
            settled, later,
            "the descendant of the timed out judge kept running"
        );
    }

    /// A writer whose every write fails, standing in for a
    /// closed pipe and a full device at the command's output.
    struct FailingWriter;

    impl Write for FailingWriter {
        fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
            Err(std::io::Error::other("the output is full in this test"))
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// The checked prints of SY-A33. A claim whose every output
    /// write fails still lands, because the allocation does not
    /// depend on its report, and the command exits 1 with the
    /// output refusal on its error stream. On the code before
    /// the check the writes were discarded and this run exited
    /// 0, so the pin fails there for the real reason.
    #[test]
    fn a_claim_whose_output_cannot_be_written_fails_loudly_and_still_lands() {
        let dir = std::env::temp_dir().join(format!(
            "switchyard-cli-test-{}-output-fails",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let stack = dir.join("stack");
        crate::init_stack(&stack, 20000, 10, 2).unwrap();
        let args: Vec<OsString> = vec![
            "claim".into(),
            "alpha".into(),
            "--stack".into(),
            stack.as_os_str().to_os_string(),
        ];
        let mut err: Vec<u8> = Vec::new();
        // Mechanical consequence of SY-34: call run_with_env with None so ambient SWITCHYARD_STACK in the test runner environment cannot alter this pin.
        let code = run_with_env(&args, None, &mut FailingWriter, &mut err);
        assert_eq!(code, 1);
        let text = String::from_utf8(err).unwrap();
        assert!(
            text.contains("the command's output could not be written"),
            "{text}"
        );
        let records = crate::list_claims(&stack).unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].agent, "alpha");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The help print is checked the same way: a help write
    /// that fails exits 1 with the refusal on the error stream,
    /// where the discarded write exited 0.
    #[test]
    fn a_help_whose_output_cannot_be_written_fails_loudly() {
        let args: Vec<OsString> = vec!["--help".into()];
        let mut err: Vec<u8> = Vec::new();
        // Mechanical consequence of SY-34: call run_with_env with None so ambient SWITCHYARD_STACK in the test runner environment cannot alter this pin.
        let code = run_with_env(&args, None, &mut FailingWriter, &mut err);
        assert_eq!(code, 1);
        let text = String::from_utf8(err).unwrap();
        assert!(
            text.contains("the command's output could not be written"),
            "{text}"
        );
    }

    #[test]
    fn a_version_and_completions_whose_output_cannot_be_written_fail_loudly() {
        for argv in [
            vec![OsString::from("--version")],
            vec![OsString::from("completions"), OsString::from("bash")],
        ] {
            let mut err: Vec<u8> = Vec::new();
            let code = run_with_env(&argv, None, &mut FailingWriter, &mut err);
            assert_eq!(code, 1);
            let text = String::from_utf8(err).unwrap();
            assert!(
                text.contains("the command's output could not be written"),
                "{text}"
            );
        }
    }

    #[test]
    fn a_judge_that_exits_early_leaves_no_descendant_on_the_pipe() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!(
            "switchyard-cli-test-{}-judge-early-exit",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let heartbeat = dir.join("heartbeat");
        // The judge backgrounds a loop that appends to a
        // heartbeat file five times a second, and then exits at
        // once with success. The loop inherits the reply pipe
        // and holds it open past the judge's own exit, so the
        // reply collection runs out of the deadline even though
        // the judge answered in time. A collection timeout that
        // only returned the error would leave the loop standing
        // on the pipe, and the heartbeat would keep growing;
        // the group stop at the collection deadline stops it.
        // The judge consumes its standard input before it exits,
        // the way the integration suite's judge of the same shape
        // does, because a judge that exits before the request
        // write lands fails the write instead, and the runner
        // judges the write first, so the consultation would
        // return the write error and race the deadline outcome
        // this pin asserts. The script is staged and renamed
        // into place, as the test above stages its own.
        // Recorded correction under SY-26 for macOS gate parity:
        // wait until the background loop writes its first tick
        // before the judge exits and allow a three-second bound so
        // macOS first-exec validation of the newly staged script
        // under parallel cargo test never races heartbeat creation.
        let staged = dir.join("judge.staged");
        std::fs::write(
            &staged,
            format!(
                "#!/bin/sh\nwhile true; do echo tick >> {0}; sleep 0.2; done &\nwhile [ ! -s {0} ]; do sleep 0.02; done\ncat > /dev/null\nexit 0\n",
                heartbeat.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o755)).unwrap();
        let program = dir.join("judge.sh");
        std::fs::rename(&staged, &program).unwrap();
        let result =
            run_judge_command_within(program.as_os_str(), &[], "{}", Duration::from_secs(3));
        let error = result.expect_err("the held reply pipe must pass the collection deadline");
        assert!(
            error.contains("did not finish inside the deadline of 3 seconds"),
            "{error}"
        );
        std::thread::sleep(Duration::from_millis(300));
        let settled = std::fs::metadata(&heartbeat).unwrap().len();
        std::thread::sleep(Duration::from_millis(1500));
        let later = std::fs::metadata(&heartbeat).unwrap().len();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(
            settled, later,
            "the descendant of the exited judge kept running"
        );
    }

    #[test]
    fn a_forwarded_signal_stops_the_standing_child_and_its_descendants() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!(
            "switchyard-cli-test-{}-forwarded-signal",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let heartbeat = dir.join("heartbeat");
        // A child leading its own group, backgrounding the same
        // heartbeat loop the descendant pins stage and then
        // sleeping in the foreground, recorded in the forwarding
        // registry the way a runner records its child. The
        // forward must reach the whole group: a forward aimed
        // only at the child leaves the loop appending, and this
        // test fails against it. The script is staged and renamed
        // into place, as the tests above stage theirs.
        let staged = dir.join("child.staged");
        std::fs::write(
            &staged,
            format!(
                "#!/bin/sh\nwhile true; do echo tick >> {}; sleep 0.2; done &\nsleep 30\n",
                heartbeat.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o755)).unwrap();
        let program = dir.join("child.sh");
        std::fs::rename(&staged, &program).unwrap();
        let mut child = Command::new(&program).process_group(0).spawn().unwrap();
        // Recorded correction under SY-26 for macOS gate parity:
        // wait until the background loop writes its first tick
        // before signalling, rather than assuming 500ms covers
        // macOS first-exec script validation under parallel load.
        let start_deadline = Instant::now() + Duration::from_secs(5);
        while !heartbeat.is_file() && Instant::now() < start_deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        crate::note_child_spawned(child.id());
        forward_to_active_child(libc::SIGTERM);
        let deadline = Instant::now() + Duration::from_secs(5);
        let stopped = loop {
            match child.try_wait().unwrap() {
                Some(_) => break true,
                None if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                None => break false,
            }
        };
        crate::note_child_finished(child.id());
        assert!(stopped, "the forwarded signal did not stop the child");
        std::thread::sleep(Duration::from_millis(300));
        let settled = std::fs::metadata(&heartbeat).unwrap().len();
        std::thread::sleep(Duration::from_millis(1500));
        let later = std::fs::metadata(&heartbeat).unwrap().len();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(
            settled, later,
            "the descendant of the signalled child kept running"
        );
    }

    #[test]
    fn parse_preserves_non_utf8_bytes_for_stack_and_judge_arguments() {
        let raw_stack = OsString::from_vec(b"/tmp/stack-\xff".to_vec());
        let raw_judge = OsString::from_vec(b"/tmp/judge-\xff".to_vec());
        let raw_arg_one = OsString::from_vec(b"arg-one-\xff".to_vec());
        let raw_arg_inline = OsString::from_vec(b"--judge-arg=arg-two-\xff".to_vec());
        let args = vec![
            OsString::from("claim"),
            OsString::from("alpha"),
            OsString::from("--stack"),
            raw_stack.clone(),
            OsString::from("--describe"),
            OsString::from("Run the service"),
            OsString::from("--default-profile"),
            OsString::from("lean"),
            OsString::from("--judge-command"),
            raw_judge.clone(),
            OsString::from("--judge-arg"),
            raw_arg_one.clone(),
            raw_arg_inline,
        ];
        let mut out = Vec::new();
        let mut err = Vec::new();
        let parsed = match parse(&args, &mut out, &mut err).unwrap() {
            Parsed::Run(parsed) => parsed,
            Parsed::Exit(code) => panic!("unexpected exit {code}"),
        };
        assert_eq!(parsed.stack.as_os_str(), raw_stack.as_os_str());
        assert_eq!(parsed.judge_command.as_ref(), Some(&raw_judge));
        assert_eq!(
            parsed.judge_args,
            vec![raw_arg_one, OsString::from_vec(b"arg-two-\xff".to_vec())]
        );

        let inline_args = vec![
            OsString::from("claim"),
            OsString::from("alpha"),
            OsString::from_vec(b"--stack=/tmp/inline-stack-\xff".to_vec()),
            OsString::from("--wait"),
            OsString::from_vec(b"--judge-command=/tmp/inline-judge-\xff".to_vec()),
        ];
        let parsed_inline = match parse(&inline_args, &mut out, &mut err).unwrap() {
            Parsed::Run(parsed) => parsed,
            Parsed::Exit(code) => panic!("unexpected exit {code}"),
        };
        assert_eq!(
            parsed_inline.stack.as_os_str().as_bytes(),
            b"/tmp/inline-stack-\xff"
        );
        assert_eq!(
            parsed_inline.judge_command.as_ref().unwrap().as_bytes(),
            b"/tmp/inline-judge-\xff"
        );

        let bad_describe = vec![
            OsString::from("claim"),
            OsString::from("alpha"),
            OsString::from("--stack"),
            OsString::from("/tmp/stack"),
            OsString::from("--describe"),
            OsString::from_vec(b"bad-\xff-text".to_vec()),
            OsString::from("--default-profile"),
            OsString::from("lean"),
        ];
        let error = match parse(&bad_describe, &mut out, &mut err) {
            Err(error) => error,
            Ok(_) => panic!("non UTF-8 describe must refuse"),
        };
        assert!(error.contains("not valid UTF-8"), "{error}");
    }

    #[test]
    fn parse_preserves_non_utf8_bytes_for_env_template() {
        let raw_tpl = OsString::from_vec(b"/tmp/tpl-\xff.env".to_vec());
        let args = vec![
            OsString::from("init"),
            OsString::from("--stack"),
            OsString::from("/tmp/stack"),
            OsString::from("--env-template"),
            raw_tpl.clone(),
            OsString::from("--probe-ports"),
        ];
        let mut out = Vec::new();
        let mut err = Vec::new();
        let parsed = match parse(&args, &mut out, &mut err).unwrap() {
            Parsed::Run(parsed) => parsed,
            Parsed::Exit(code) => panic!("unexpected exit {code}"),
        };
        assert!(parsed.probe_ports);
        assert_eq!(
            parsed.env_template.as_ref().map(|p| p.as_os_str()),
            Some(raw_tpl.as_os_str())
        );

        let inline_args = vec![
            OsString::from("init"),
            OsString::from("--stack"),
            OsString::from("/tmp/stack"),
            OsString::from_vec(b"--env-template=/tmp/inline-tpl-\xff.env".to_vec()),
        ];
        let parsed_inline = match parse(&inline_args, &mut out, &mut err).unwrap() {
            Parsed::Run(parsed) => parsed,
            Parsed::Exit(code) => panic!("unexpected exit {code}"),
        };
        assert_eq!(
            parsed_inline
                .env_template
                .as_ref()
                .unwrap()
                .as_os_str()
                .as_bytes(),
            b"/tmp/inline-tpl-\xff.env"
        );
    }

    #[test]
    fn parse_handles_switchyard_stack_fallback_and_global_flags_before_or_after_command() {
        let raw_env_stack = OsString::from_vec(b"/tmp/env-stack-\xff".to_vec());
        let mut out = Vec::new();
        let mut err = Vec::new();

        // Fallback to non-empty SWITCHYARD_STACK preserving raw bytes, with -j before subcommand.
        let args = vec![OsString::from("-j"), OsString::from("list")];
        let parsed = match parse_with_env(&args, Some(&raw_env_stack), &mut out, &mut err).unwrap()
        {
            Parsed::Run(parsed) => parsed,
            Parsed::Exit(code) => panic!("unexpected exit {code}"),
        };
        assert!(parsed.json);
        assert_eq!(parsed.stack.as_os_str(), raw_env_stack.as_os_str());

        // Explicit --stack before subcommand overrides SWITCHYARD_STACK.
        let override_args = vec![
            OsString::from("--stack"),
            OsString::from("/tmp/explicit"),
            OsString::from("status"),
            OsString::from("alpha"),
            OsString::from("--json"),
        ];
        let parsed_override =
            match parse_with_env(&override_args, Some(&raw_env_stack), &mut out, &mut err).unwrap()
            {
                Parsed::Run(parsed) => parsed,
                Parsed::Exit(code) => panic!("unexpected exit {code}"),
            };
        assert!(parsed_override.json);
        assert_eq!(parsed_override.stack, PathBuf::from("/tmp/explicit"));
        assert_eq!(parsed_override.agent.as_deref(), Some("alpha"));

        // Empty SWITCHYARD_STACK without --stack refuses as missing --stack.
        let empty_env = OsString::from("");
        let missing_err = match parse_with_env(
            &[OsString::from("list")],
            Some(&empty_env),
            &mut out,
            &mut err,
        ) {
            Err(msg) => msg,
            Ok(_) => panic!("empty SWITCHYARD_STACK must refuse"),
        };
        assert!(missing_err.contains("--stack"), "{missing_err}");
    }

    #[test]
    fn parse_validates_ttl_block_poll_ms_version_and_completions_combinations() {
        let mut out = Vec::new();
        let mut err = Vec::new();
        let env_stack = OsString::from("/tmp/stack");

        // -V / --version alone exits 0 and prints version.
        assert!(matches!(
            parse_with_env(&[OsString::from("-V")], None, &mut out, &mut err).unwrap(),
            Parsed::Exit(0)
        ));
        assert_eq!(
            String::from_utf8(out.clone()).unwrap(),
            format!("switchyard {}\n", env!("CARGO_PKG_VERSION"))
        );

        // Invalid combinations with -V / --json / --help / completions.
        for bad in [
            vec!["-V", "--json"],
            vec!["--json", "--help"],
            vec!["list", "--help", "--json"],
            vec!["completions"],
            vec!["completions", "powershell"],
            vec!["completions", "bash", "extra"],
            vec!["completions", "bash", "--json"],
            vec!["--json", "completions", "zsh"],
            vec!["--stack", "/tmp/s", "completions", "fish"],
            vec!["claim", "alpha", "--block"],
            vec!["claim", "alpha", "--wait", "--poll-ms", "200"],
            vec!["claim", "alpha", "--wait", "--block", "--poll-ms", "49"],
            vec!["claim", "alpha", "--wait", "--block", "--poll-ms", "5001"],
            vec!["claim", "alpha", "--wait", "--block", "--poll-ms", "abc"],
            vec!["claim", "alpha", "--ttl", "0"],
            vec!["claim", "alpha", "--ttl", "-5"],
            vec!["claim", "alpha", "--ttl", "31536001"],
            vec!["claim", "alpha", "--ttl", "abc"],
            vec!["renew", "alpha"],
            vec!["renew", "--ttl", "60"],
        ] {
            let argv: Vec<OsString> = bad.iter().map(OsString::from).collect();
            assert!(
                parse_with_env(&argv, Some(&env_stack), &mut out, &mut err).is_err(),
                "expected refusal for {bad:?}"
            );
        }

        // `--judge-arg -j` accepts `-j` as the judge argument value without enabling `--json`.
        let judge_j_argv: Vec<OsString> = [
            "claim",
            "alpha",
            "--stack",
            "/tmp/s",
            "--wait",
            "--judge-command",
            "/bin/echo",
            "--judge-arg",
            "-j",
        ]
        .iter()
        .map(OsString::from)
        .collect();
        let parsed_judge_j = match parse_with_env(&judge_j_argv, None, &mut out, &mut err).unwrap()
        {
            Parsed::Run(parsed) => parsed,
            Parsed::Exit(code) => panic!("unexpected exit {code}"),
        };
        assert!(!parsed_judge_j.json);
        assert_eq!(parsed_judge_j.judge_args, vec![OsString::from("-j")]);
    }
}
