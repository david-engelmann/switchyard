# Furnishing benchmark

This page records one run of [examples/benchmark_furnish.sh](../examples/benchmark_furnish.sh) at switchyard head aa1f3225578f3fa0317a5d79897990d0c9c28629. The numbers are that run only. They are not a typical or average time.

## How to run

From the root of a clone after `cargo build`.

```sh
./examples/benchmark_furnish.sh 8 /path/to/a-fresh-stack
```

The first argument is the number of agents, 8 by default, and must fit in the default pool of 16 ranges. The second argument is the stack path. The path must not already exist. Set `SWITCHYARD_BIN` to use a binary other than `target/debug/switchyard`.

The script initialises the stack, claims each agent, prints the live table, and releases each agent. It leaves the stack directory in place.

## One run

This run used the debug binary `target/debug/switchyard` (switchyard 1.0.0) built with cargo 1.100.0 and rustc 1.100.0 on Darwin arm64. The absolute stack path in the command and in the captured output was replaced with a synthetic path.

```sh
./examples/benchmark_furnish.sh 8 /tmp/furnish-bench-stack
```

```text
initialised stack at /tmp/furnish-bench-stack
port pool 16 ranges of 10 ports from 20000
claimed 8
claim_elapsed_seconds 3.794855
AGENT    BRANCH              PORTS        DATABASE            WORKTREE         
agent00  switchyard/agent00  20000-20009  switchyard_agent00  worktrees/agent00
agent01  switchyard/agent01  20010-20019  switchyard_agent01  worktrees/agent01
agent02  switchyard/agent02  20020-20029  switchyard_agent02  worktrees/agent02
agent03  switchyard/agent03  20030-20039  switchyard_agent03  worktrees/agent03
agent04  switchyard/agent04  20040-20049  switchyard_agent04  worktrees/agent04
agent05  switchyard/agent05  20050-20059  switchyard_agent05  worktrees/agent05
agent06  switchyard/agent06  20060-20069  switchyard_agent06  worktrees/agent06
agent07  switchyard/agent07  20070-20079  switchyard_agent07  worktrees/agent07
released 8
release_elapsed_seconds 1.954793
```
