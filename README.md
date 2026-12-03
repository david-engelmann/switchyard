# switchyard

Switchyard furnishes isolated workspaces for parallel agents, each a worktree on its own branch with its own port range, database name, and env file, and it bounds claims with quarantine-safe leases, routes claims by job description, and queues or blocks the claims that must wait.

Switchyard is a worktree and port orchestrator carried by a Rust library (`switchyard-ai`), the `switchyard` command line, and a typed `abi3` Python package (`switchyard-ai`, imported as `switchyard`). One stack directory holds a git repository, the worktrees, and one registry file that records the port pool and every standing claim and wait. A claim creates the worktree and the branch, draws the port ranges, derives the database name, and writes the env file in one operation under one file lock, and a release or a lazy lease-expiry sweep returns freed ranges and furnishes any waiting claim those ranges can serve.

[![CI](https://github.com/david-engelmann/switchyard/actions/workflows/ci.yml/badge.svg)](https://github.com/david-engelmann/switchyard/actions/workflows/ci.yml)
[![Crates.io](https://img.shields.io/crates/v/switchyard-ai.svg)](https://crates.io/crates/switchyard-ai)
[![PyPI](https://img.shields.io/pypi/v/switchyard-ai.svg)](https://pypi.org/project/switchyard-ai/)

```
AGENT  BRANCH            PORTS        DATABASE          WORKTREE
alpha  switchyard/alpha  20000-20009  switchyard_alpha  worktrees/alpha
```

## Run it

Clone the repository, build it, and furnish two agents side by side in a fresh stack next to the clone. The plain claim draws one range of ten ports and the standard profile draws two, so the agents never share a port, a branch, or a database name.

```sh
git clone https://github.com/david-engelmann/switchyard.git
cd switchyard
cargo build --quiet
cd ..
./switchyard/target/debug/switchyard init --stack ./demo-stack > /dev/null
./switchyard/target/debug/switchyard claim alpha --stack ./demo-stack
./switchyard/target/debug/switchyard claim beta --stack ./demo-stack --profile standard
./switchyard/target/debug/switchyard list --stack ./demo-stack
```

```text
claimed alpha
branch switchyard/alpha
worktree worktrees/alpha
ports 20000-20009
database switchyard_alpha
env file worktrees/alpha/.env.switchyard
claimed beta
branch switchyard/beta
worktree worktrees/beta
ports 20010-20029
database switchyard_beta
env file worktrees/beta/.env.switchyard
AGENT  BRANCH            PORTS        DATABASE          WORKTREE       
alpha  switchyard/alpha  20000-20009  switchyard_alpha  worktrees/alpha
beta   switchyard/beta   20010-20029  switchyard_beta   worktrees/beta 
```

Each worktree carries its own `.env.switchyard` with `PORT`, `DATABASE_URL`, and one `SWITCHYARD_PORT_N` line per drawn port, up to `SWITCHYARD_PORT_39`. `./switchyard/target/debug/switchyard release alpha --stack ./demo-stack` removes the worktree and the branch and returns the range to the pool.

## Scope and boundaries

| switchyard does | switchyard does not |
|---|---|
| Create a worktree on a fresh branch, draw port ranges, derive a database name, and write an env file in one locked operation | Start, supervise, or stop any process inside the worktrees it furnishes |
| Keep every claim and wait in one registry file that `list` and `status` read back | Run a network service or share one stack beyond the callers on its filesystem |
| Queue a claim that carries `--wait` when its draw is not free, and furnish it when a release frees enough ranges | Split one claim's draw across ranges that are not all free |
| Bound claims with `--ttl` leases and sweep expired ones at the next lock-taking mutation, keeping the branch and moving a dirty worktree aside | Expire a claim on a background timer, or expire a claim that carries no lease |
| Route a claim described in prose through one judge command the operator names | Ship a remote model client or hold credentials |
| Probe loopback ports on IPv4 and IPv6 before drawing a range when asked | Hold a kernel reservation on a port after the probe |
| Refuse uncommitted, untracked, or unmerged work on `release --safe` | Check gitignored files or the env file on `release --safe`, or protect any work on a bare `release`, which deletes the worktree |

## Related repos

These tools sit beside switchyard, each one a separate tool for running agents on one machine.

- [mayflybox](https://github.com/david-engelmann/mayflybox) runs one command in a disposable directory with a scrubbed environment and the network off by default.
- [wayside](https://github.com/david-engelmann/wayside) snapshots the working state of an agent session so a run can resume, fork, or rewind.
- [dibs](https://github.com/david-engelmann/dibs) lets parallel agents claim tasks from one backlog with expiring leases.
- [arvin](https://github.com/david-engelmann/arvin) keeps a run's tools, budget, and sandbox only while the run keeps proving progress.
- [ironpost](https://github.com/david-engelmann/ironpost) allows, denies, or rewrites an agent's shell, file, and network calls by rule.
- [nightlatch](https://github.com/david-engelmann/nightlatch) brokers secrets as scoped, expiring tokens so the real key never reaches the agent process.

## Docs

- [docs/README.md](docs/README.md) maps every documentation surface in the repository.
- [docs/GUIDE.md](docs/GUIDE.md) walks through status, doctor, leases, and the wait queue with captured output.
- [docs/media/](docs/media/switchyard-run-it-light.svg) holds a captured run of the Run it claims and list.
- [docs/BENCHMARKS.md](docs/BENCHMARKS.md) records one furnishing run of examples/benchmark_furnish.sh.
- [examples/](examples/README.md) covers the offline reference judge, a routed claim run against it, and the furnishing benchmark.
- [CONTRACT.md](CONTRACT.md) is the specification every behaviour is held to.
- [CHANGELOG.md](CHANGELOG.md) records what changed in each version.

## Install

Install the `switchyard` command line from crates.io with Cargo or from prebuilt Unix release archives with `cargo-binstall`.

```sh
cargo install switchyard-ai
```

```sh
cargo binstall switchyard-ai
```

Install the typed Python package (`import switchyard`) from PyPI. Prebuilt `abi3` wheels cover Python 3.9 and newer across Linux and macOS.

```sh
pip install switchyard-ai
```

Run the non-root container image (carrying `switchyard` and `git` at UID `65532`) directly against a mounted working directory.

```sh
docker run --rm -v "$PWD:/work" ghcr.io/david-engelmann/switchyard:1.0.0 --help
```

To build and install from a local checkout, run Cargo from the repository root. Because the workspace isolates the internal `codepoint_scan` helper under `crates/codepoint_scan` with `publish = false`, installing the root crate places only `switchyard` in `~/.cargo/bin` without helper binary collisions.

```sh
git clone https://github.com/david-engelmann/switchyard.git
cd switchyard
cargo install --path .
```

## Quickstart

Create a stack, furnish one agent, and return everything.

```
switchyard init --stack ./stack
```

```
initialised stack at /demo/stack
port pool 16 ranges of 10 ports from 20000
```

```
switchyard claim alpha --stack ./stack
```

```
claimed alpha
branch switchyard/alpha
worktree worktrees/alpha
ports 20000-20009
database switchyard_alpha
env file worktrees/alpha/.env.switchyard
```

```
switchyard list --stack ./stack
```

```
AGENT  BRANCH            PORTS        DATABASE          WORKTREE
alpha  switchyard/alpha  20000-20009  switchyard_alpha  worktrees/alpha
```

```
switchyard release alpha --stack ./stack
```

```
released alpha
ports 20000-20009 returned
```

## Usage

The examples below run in one directory. The profile and routed examples use the quickstart's stack, and the queue example builds a small stack of its own, so every line of output follows from the commands as written.

### Profiles

A plain claim draws one port range. A claim under a declared profile draws the profile's ranges, one for lean, two for standard, and four for roomy.

```
switchyard claim beta --stack ./stack --profile standard
```

```
claimed beta
branch switchyard/beta
worktree worktrees/beta
ports 20000-20019
database switchyard_beta
env file worktrees/beta/.env.switchyard
```

### The wait queue

A claim whose draw does not stand free refuses, unless the claim carries the wait option. A waiting claim creates nothing and takes no port span. It stands in the queue until a release furnishes it or its bound passes. This run uses a small pool of two ranges so the queue forms at once.

```
switchyard init --stack ./small --range-count 2
switchyard claim alpha --stack ./small
switchyard claim beta --stack ./small --profile standard --wait
```

```
initialised stack at /demo/small
port pool 2 ranges of 10 ports from 20000
claimed alpha
branch switchyard/alpha
worktree worktrees/alpha
ports 20000-20009
database switchyard_alpha
env file worktrees/alpha/.env.switchyard
waiting beta
profile standard
score none
fallback no transport
```

The standard profile draws two ranges and only one stands free, so beta waits. With no judge command named, the wait stands scoreless and orders by arrival among the scoreless. A plain claim that carries the wait option still allocates at once where its own draw stands free.

```
switchyard claim gamma --stack ./small --wait
switchyard list --stack ./small --queue
```

```
claimed gamma
branch switchyard/gamma
worktree worktrees/gamma
ports 20010-20019
database switchyard_gamma
env file worktrees/gamma/.env.switchyard
AGENT  PROFILE   SCORE  RECORDED
beta   standard  none   2026-11-08T17:06:54.771778+00:00
```

A release serves the standing waits in offer order before it publishes, furnishing each wait whose whole draw stands free in the state being built and skipping the rest without splitting a draw. Alpha's release frees one range, which is not enough for beta. Gamma's release frees the second, and beta is furnished inside that release.

```
switchyard release alpha --stack ./small
switchyard release gamma --stack ./small
switchyard list --stack ./small
```

```
released alpha
ports 20000-20009 returned
released gamma
ports 20010-20019 returned
AGENT  BRANCH           PORTS        DATABASE         WORKTREE
beta   switchyard/beta  20000-20019  switchyard_beta  worktrees/beta
```

A wait can carry a bound in seconds. A bounded wait that no release furnishes is swept as expired at the head of the next claim or release after its bound passes, and releasing a waiting agent cancels its wait.

```
switchyard claim delta --stack ./small --wait --wait-for 600
switchyard release delta --stack ./small
```

```
waiting delta
profile plain
score none
fallback no transport
wait bound 600 seconds
released delta
wait cancelled
```

### Routed claims and the offline reference judge

A routed claim describes the job in prose and a decision model settles which profile the claim takes, landing on a declared default where the consultation does not decide. The consultation runs through one judge command the operator names, which receives the request document on its standard input and answers with the reply body on its standard output. The repository ships an offline pure Python 3 standard library reference judge at examples/reference_judge.py that answers both the routing question and the queue scoring question with zero external packages and zero network access.

```
switchyard claim epsilon --stack ./stack \
  --describe "Run 4 shard servers that each bind their own port" \
  --default-profile lean \
  --judge-command python3 \
  --judge-arg examples/reference_judge.py
```

```
claimed epsilon
branch switchyard/epsilon
worktree worktrees/epsilon
ports 20020-20039
database switchyard_epsilon
env file worktrees/epsilon/.env.switchyard
```

### Local repositories, port probing, env templates, and doctor

A stack can clone a local git repository offline through --from and record its base branch in switchyard-config.json through --branch, detaching HEAD inside the stack repository so every claimed worktree branches from refs/heads/<base_branch>. When the source repository carries a regular .worktreeinclude file, init validates each listed relative file path against symlink traversal, copies each seed file into the stack seed store, records its SHA-256 digest in switchyard-config.json, and materialises those files into each claimed or offered worktree. Passing --probe-ports on init records stack-wide probing for subsequent claims and release offers while passing --probe-ports on claim enables probing for that call, checking both 127.0.0.1 and the IPv6 loopback address across every port of a candidate span before allocating, and passing --env-template on init records validated KEY=TEMPLATE overrides and custom variables for .env.switchyard while protecting the reserved SWITCHYARD_ prefix. A release can preserve the claim branch with --keep-branch and refuse uncommitted, untracked, or modified seed work, or unmerged commits when the branch would be deleted, with --safe, and doctor audits stack health and repairs clean orphan residue under --fix.

```
git init -q -b main ./my-repo
git -C ./my-repo -c user.name=demo -c user.email=demo@example.invalid commit -q --allow-empty -m "Initial commit"
printf 'PORT={{port_0}}\n' > ./app.env.tpl
switchyard init --stack ./repo-stack --from ./my-repo --branch main --probe-ports --env-template ./app.env.tpl
switchyard claim zeta --stack ./repo-stack
git -C ./repo-stack/worktrees/zeta -c user.name=demo -c user.email=demo@example.invalid commit --allow-empty -m "Record agent checkpoint"
switchyard release zeta --stack ./repo-stack --safe --keep-branch
switchyard doctor --stack ./repo-stack --fix
```

### Claim leases, blocking waits, JSON output, status, and completions

Every claim shape accepts --ttl <seconds> from 1 to 31,536,000 seconds to bound the claim with an expiring lease, and renew <agent> --ttl <seconds> sets expires_at to the renewal instant plus <seconds> on any bounded or unbounded standing claim. When a later lock-taking mutation finds an expired claim, switchyard preserves refs/heads/switchyard/<agent>, removes a clean worktree cleanly or renames a dirty worktree into <stack>/expired/<agent>-<unix_ms> in place with zero bytes deleted before pruning the stale git worktree record, appends an expired event line to switchyard-claims.jsonl, and serves standing waits in offer order over the freed ranges. Passing --prune-expired to doctor removes quarantined entries under <stack>/expired once an operator has inspected them.

A waiting claim can also pass --block with optional --poll-ms <ms> from 50 to 5,000 milliseconds to poll outside switchyard.lock with an async-signal-safe SIGINT and SIGTERM handler until the wait is furnished, its wait bound expires, or a signal cancels the pending wait while preserving any claim already furnished during the last sleep. Setting SWITCHYARD_STACK provides a fallback stack path whenever --stack is omitted, passing -j or --json before or after init, claim, renew, list, release, status, or doctor emits single-line sorted-key JSON, status <agent> inspects claimed, waiting, or absent state read-only without sweeping expired items, -V or --version prints the binary version, and completions bash, zsh, or fish emits shell completion scripts.

```
export SWITCHYARD_STACK=./stack
switchyard claim eta --ttl 900 --json
switchyard renew eta --ttl 1800 --json
switchyard status eta --json
switchyard claim theta --wait --block --poll-ms 100 --ttl 600 --json
switchyard doctor --prune-expired --json
switchyard completions zsh > _switchyard
```

### The Python binding

The `switchyard-ai` Python distribution (`import switchyard`) wraps the same Rust library the command line wraps, so a claim made through Python and a claim made through the binary land in the same registry and follow the same rules. Install it from PyPI with `pip install switchyard-ai`, or build it from source into a virtual environment with `maturin`. The package ships PEP 561 `py.typed` markers and complete `python/switchyard/__init__.pyi` static type stubs verified under `mypy --strict` and `pyright`.

```
python -m venv .venv
. .venv/bin/activate
pip install maturin
maturin develop --manifest-path bindings/Cargo.toml
```

The switchyard package exposes the lifecycle operations as the functions init, claim, renew, release, release_with_report, status, and list, stack health inspection as the function doctor, the queue read as the function queue, and the routing operations as the functions claim_profile and claim_routed. The init function accepts keyword-only from_repo, branch, probe_ports, and env_template arguments beside the pool arguments, renew takes a required keyword-only ttl argument, release and release_with_report accept keyword-only boolean keep_branch and safe arguments, status inspects one agent read-only, and doctor accepts keyword-only boolean fix and prune_expired arguments. The claim functions take keyword-only wait, wait_for, transport, probe_ports, ttl, block, and poll_ms arguments, refusing wait_for or block without wait and refusing poll_ms without block. Each function takes the stack path as a string or a path and the agent name where the operation names one, and each returns plain dictionaries carrying the facts the command line prints, with init returning the port pool, claim and release returning the claim record or the wait record where the claim waited or the release cancelled one, renew returning agent and expires_at, release_with_report returning outcome, agent, kept_branch, record, wait, and furnishing_failures, status returning agent, status, record, wait, dirty, and ahead_commits, doctor returning ok, fixed, issues, kept_branches, quarantined_worktrees, and pruned_expired, list returning one record per live claim, and queue returning one record per standing wait in offer order. A refusal from the library raises a subclass of SwitchyardError carrying the same message text the command line prints, with RefusalError for a plain refusal and NotInitialisedError for an uninitialised stack and CorruptRegistryError for a corrupt registry or config and InvalidNameError for an agent name the library rejects, while an argument of the wrong shape raises TypeError instead.

## Status

What works. The seven stack commands init, claim, renew, list, release, status, and doctor run against the registry file, accepting --stack or falling back to SWITCHYARD_STACK and emitting human text or single-line JSON under -j and --json, while completions prints shell completion scripts without touching a stack. Bare init creates a synthetic repository on main, init with --from attaches offline to a local git repository in switchyard-config.json with hooks and smudge filters neutralised in the stack repository and any validated .worktreeinclude seed files captured by SHA-256 digest, init with --branch selects a custom base branch recorded in switchyard-config.json, init with --probe-ports enables stack-wide IPv4 and IPv6 loopback port probing, and init with --env-template validates and records custom .env.switchyard templates with SWITCHYARD_ prefix protection. A claim furnishes a worktree on a fresh branch from the stack's base branch with a drawn port range, a derived database name, any configured seed files, an enriched .env.switchyard file, and an optional lease duration under --ttl, while renew extends or sets a lease on a standing claim. Claims, renewals, and releases hold one file lock across the whole read and check and write of the registry, sweeping expired claims on access with zero data loss by preserving branches, quarantining dirty expired worktrees into <stack>/expired, recording evidence in switchyard-claims.jsonl, and serving standing waits in offer order. A claim whose draw does not stand free can wait in the queue or block with async-signal-safe polling under --wait --block, status inspects one agent read-only, release supports --keep-branch and --safe, doctor inspects and optionally repairs orphan residue under --fix and prunes quarantined worktrees under --prune-expired, completions emits bash, zsh, and fish scripts, and examples/reference_judge.py provides an offline Python 3 standard library judge for routing and scoring. A corrupt registry or config stops every command with a loud error while nothing on disk changes.

What does not. Consultation runs through one operator supplied command per consultation bounded by a thirty second deadline or a Python transport callable, and switchyard ships no remote model client of its own beyond the offline heuristic script in examples/reference_judge.py. With no judge named, a routed claim lands on its declared default and a waiting claim stands scoreless. Host port probing tests point-in-time loopback availability on 127.0.0.1 and the IPv6 loopback address and does not hold a kernel reservation after the probe socket closes. Expiry of both claims and waits is lazy on access at the head of lock-taking mutations, never driven by a background timer or daemon, and nothing watches a stack between commands unless a caller stands in claim --wait --block. A bare release without --safe is destructive by design, because the worktree goes away with whatever the agent left uncommitted in it.

What is not built. Unbounded claims that omit --ttl and renew never expire on their own. There is no network service and no process supervision inside the worktrees a claim furnishes, and one stack serves the callers that share its filesystem. Switchyard runs no network client and holds no credentials.

The contract lives in CONTRACT.md and carries the setup obligations S1 to S5 and the Round 1 feature obligations SY-1 to SY-10 and the Round 3 routing amendment adding obligations SY-11 to SY-16 and the Round 4 wait queue amendment adding obligations SY-17 to SY-24 and the Round 5 hardening amendment adding obligation SY-25 and the slice SY-S1 gate parity and durability amendment adding obligation SY-26 and the slice SY-S2 repository attachment, safe release, and doctor amendment adding obligations SY-27 to SY-29 and the slice SY-S3 host port probing, env templates, and worktreeinclude seeding amendment adding obligations SY-30 and SY-31 and the slice SY-S4 claim leases, blocking waits, JSON output, and reference judge amendment adding obligations SY-32 to SY-34 and the slice SY-S5 workspace isolation, public packaging, type stubs, and release automation amendment updating obligation S2 and adding obligation SY-35. The registry document, the optional stack config document, and the routing, queue, and claims logs are contract surfaces specified there, and the registry shape the retired Python implementation wrote is carried in tests as fixtures the Rust suite reads. The Rust workspace suite carries 261 tests across 245 root switchyard-ai tests and 16 codepoint_scan tests, and the Python binding smoke test carries 32, and all suites alongside mypy --strict and pyright pass on the current head.

Closed perfection rounds are 100 of 100. A round closes only when its full cycle of work and audit and review and red team and approval has run. The program began as a seed commit whose state is independently verifiable against e7e7d53dcd4d41fe5b46d0c51f1808872ff133fb.

## License

MIT. See [LICENSE](LICENSE).
