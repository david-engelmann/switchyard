# Operator guide

This page walks through status, doctor, leases, and the wait queue with output captured on this head. The [README Run it](../README.md#run-it) section is the 30-second first run. `switchyard --help` lists every command and option. [CONTRACT.md](../CONTRACT.md) is the specification, and where this page and the contract differ, the contract wins.

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="media/switchyard-run-it-dark.svg">
    <source media="(prefers-color-scheme: light)" srcset="media/switchyard-run-it-light.svg">
    <img alt="switchyard Run it claims and list, captured from the documented commands" src="media/switchyard-run-it-light.svg" width="880">
  </picture>
</p>

The commands were run from the root of a clone after `cargo build`, using the debug binary. Timestamps belong to this run. The absolute stack paths in the captured output were replaced with a synthetic path. A later run prints its own path.

## A stack, a claim, status, and doctor

```sh
./target/debug/switchyard init --stack ../gb-runs/guide-stack
./target/debug/switchyard claim alpha --stack ../gb-runs/guide-stack
./target/debug/switchyard list --stack ../gb-runs/guide-stack
./target/debug/switchyard status alpha --stack ../gb-runs/guide-stack
./target/debug/switchyard doctor --stack ../gb-runs/guide-stack
```

```text
initialised stack at /tmp/guide-stack
port pool 16 ranges of 10 ports from 20000
claimed alpha
branch switchyard/alpha
worktree worktrees/alpha
ports 20000-20009
database switchyard_alpha
env file worktrees/alpha/.env.switchyard
AGENT  BRANCH            PORTS        DATABASE          WORKTREE       
alpha  switchyard/alpha  20000-20009  switchyard_alpha  worktrees/alpha
agent alpha
status claimed
branch switchyard/alpha
worktree worktrees/alpha
ports 20000-20009
database switchyard_alpha
env file worktrees/alpha/.env.switchyard
claimed_at 2026-12-03T04:27:24.233826+00:00
dirty false
ahead_commits 0
doctor ok
```

`status` inspects one agent without sweeping expired leases. `doctor` on a healthy stack prints `doctor ok`.

## Leases

A claim that carries `--ttl` is bounded by a lease. `renew` sets a new expiry. `--json` emits one sorted-key line. `release --safe` returned the range here because the worktree was clean.

```sh
./target/debug/switchyard claim beta --stack ../gb-runs/guide-stack --ttl 900
./target/debug/switchyard renew beta --stack ../gb-runs/guide-stack --ttl 1800
./target/debug/switchyard status beta --stack ../gb-runs/guide-stack
./target/debug/switchyard status beta --stack ../gb-runs/guide-stack --json
./target/debug/switchyard release beta --stack ../gb-runs/guide-stack --safe
```

```text
claimed beta
branch switchyard/beta
worktree worktrees/beta
ports 20010-20019
database switchyard_beta
env file worktrees/beta/.env.switchyard
expires_at 2026-12-03T04:42:25.276077+00:00
renewed beta
expires_at 2026-12-03T04:57:25.582785+00:00
agent beta
status claimed
branch switchyard/beta
worktree worktrees/beta
ports 20010-20019
database switchyard_beta
env file worktrees/beta/.env.switchyard
claimed_at 2026-12-03T04:27:25.276077+00:00
expires_at 2026-12-03T04:57:25.582785+00:00
dirty false
ahead_commits 0
{"agent":"beta","ahead_commits":0,"dirty":false,"record":{"agent":"beta","branch":"switchyard/beta","claimed_at":"2026-12-03T04:27:25.276077+00:00","database":"switchyard_beta","env_file":"worktrees/beta/.env.switchyard","expires_at":"2026-12-03T04:57:25.582785+00:00","port_end":20019,"port_start":20010,"worktree":"worktrees/beta"},"status":"claimed","wait":null}
released beta
ports 20010-20019 returned
```

## When the pool is full

A claim whose draw is not free refuses unless it carries `--wait`. This run uses a pool of one range. Releasing the standing claim furnishes the wait.

```sh
./target/debug/switchyard init --stack ../gb-runs/small-stack --range-count 1
./target/debug/switchyard claim gamma --stack ../gb-runs/small-stack
./target/debug/switchyard claim delta --stack ../gb-runs/small-stack
./target/debug/switchyard claim delta --stack ../gb-runs/small-stack --wait
./target/debug/switchyard list --stack ../gb-runs/small-stack --queue
./target/debug/switchyard status delta --stack ../gb-runs/small-stack
./target/debug/switchyard release gamma --stack ../gb-runs/small-stack
./target/debug/switchyard list --stack ../gb-runs/small-stack
```

```text
initialised stack at /tmp/small-stack
port pool 1 ranges of 10 ports from 20000
claimed gamma
branch switchyard/gamma
worktree worktrees/gamma
ports 20000-20009
database switchyard_gamma
env file worktrees/gamma/.env.switchyard
error: the port pool is exhausted, every range is held
waiting delta
profile plain
score none
fallback no transport
AGENT  PROFILE  SCORE  RECORDED                        
delta  plain    none   2026-12-03T04:27:28.752305+00:00
agent delta
status waiting
profile plain
recorded_at 2026-12-03T04:27:28.752305+00:00
score none
released gamma
ports 20000-20009 returned
AGENT  BRANCH            PORTS        DATABASE          WORKTREE       
delta  switchyard/delta  20000-20009  switchyard_delta  worktrees/delta
```

`status` reports a waiting agent as waiting and does not create a worktree until a release furnishes it.
