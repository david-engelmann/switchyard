# Examples

Every file here is synthetic and written for this repo.

## reference_judge.py

[reference_judge.py](reference_judge.py) is an offline judge command for routed claims and queue scoring. It reads one single-line JSON request on its standard input and writes one single-line JSON reply on its standard output. It uses only the Python 3 standard library and makes no network calls.

For a routed claim it reads the job description and picks a profile, lean, standard, or roomy, or answers other when it does not settle on one. Where it answers other, the claim lands on the default profile the caller declared.

Run from the root of a clone after `cargo build`. The stack is created next to the clone.

```sh
./target/debug/switchyard init --stack ../routed-stack > /dev/null
./target/debug/switchyard claim epsilon --stack ../routed-stack --describe "Run 4 shard servers that each bind their own port" --default-profile lean --judge-command python3 --judge-arg examples/reference_judge.py
```

```text
claimed epsilon
branch switchyard/epsilon
worktree worktrees/epsilon
ports 20000-20019
database switchyard_epsilon
env file worktrees/epsilon/.env.switchyard
```

The judge picked the standard profile for four servers, so the claim drew two ranges even though the declared default was lean. Each routed claim consultation appends one line to `switchyard-routing.jsonl` in the stack, naming the verdict, the profile allocated, and any fallback.

The routed claim walkthrough in the README [Usage](../README.md#routed-claims-and-the-offline-reference-judge) section passes the same judge.

## benchmark_furnish.sh

[benchmark_furnish.sh](benchmark_furnish.sh) initialises a fresh stack, claims a count of agents, prints the live table, and releases them. It prints elapsed seconds for the claims and for the releases. The default count is 8, which fits in the default pool of 16 ranges.

Run from the root of a clone after `cargo build`. The stack path must not already exist.

```sh
./examples/benchmark_furnish.sh 8 ../furnish-bench-stack
```

The numbers from one run on this head are recorded in [docs/BENCHMARKS.md](../docs/BENCHMARKS.md).
