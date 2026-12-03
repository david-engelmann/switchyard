# Switchyard documentation

This page maps where each part of switchyard is documented. [CONTRACT.md](../CONTRACT.md) is the specification, and where any other page and the contract differ, the contract wins.

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="media/switchyard-run-it-dark.svg">
    <source media="(prefers-color-scheme: light)" srcset="media/switchyard-run-it-light.svg">
    <img alt="switchyard Run it claims and list, captured from the documented commands" src="media/switchyard-run-it-light.svg" width="880">
  </picture>
</p>

## Start here

| Page | What it covers |
|---|---|
| [README, Run it](../README.md#run-it) | A fresh clone, a build, and two agents furnished side by side with the output they print |
| [media/switchyard-run-it-light.svg](media/switchyard-run-it-light.svg) | Captured output of the Run it claims and list |
| [README, Install](../README.md#install) | The install routes for the command line, the Python package, and the container image |
| [README, Quickstart](../README.md#quickstart) | One stack, one claim, the live table, and a release |

## Using switchyard

| Page | What it covers |
|---|---|
| [Profiles](../README.md#profiles) | How a declared profile draws one, two, or four port ranges |
| [The wait queue](../README.md#the-wait-queue) | Claims that wait for ranges, offer order, and wait bounds |
| [Routed claims and the offline reference judge](../README.md#routed-claims-and-the-offline-reference-judge) | Describing a job in prose and letting a judge command pick the profile |
| [Local repositories, port probing, env templates, and doctor](../README.md#local-repositories-port-probing-env-templates-and-doctor) | Attaching a local repository, seed files, loopback probing, safe release, and stack repair |
| [Claim leases, blocking waits, JSON output, status, and completions](../README.md#claim-leases-blocking-waits-json-output-status-and-completions) | Expiring leases, blocking waits, JSON output, read-only status, and shell completions |
| [GUIDE.md](GUIDE.md) | Status, doctor, leases, and the wait queue, with captured output |
| [BENCHMARKS.md](BENCHMARKS.md) | One furnishing run of examples/benchmark_furnish.sh |
| [The Python binding](../README.md#the-python-binding) | The `switchyard` Python package, its functions, and its error types |
| [examples/](../examples/README.md) | The offline reference judge, a routed claim run against it, and the furnishing benchmark |

The command line also documents itself. `switchyard --help` lists every command and option.

## Reference

| Page | What it covers |
|---|---|
| [CONTRACT.md](../CONTRACT.md) | Every obligation the code is held to, including the registry, config, and log formats |
| [python/switchyard/__init__.pyi](../python/switchyard/__init__.pyi) | The typed signatures of the Python package |
| [CHANGELOG.md](../CHANGELOG.md) | What changed in each version |
| [README, Status](../README.md#status) | What works, what does not, and what is not built |
