"""Smoke tests for the Python binding over the switchyard library.

The suite drives the full lifecycle through the binding against a
real stack the library builds on disk, worktrees and branches and
registry included, and checks the facts each call returns against
the disk and against each other. The cargo suite remains the gate
for the library itself, and this file is the consumer proof that a
Python caller can drive the same lifecycle the command line drives.
"""

import pytest

import switchyard


def test_the_full_lifecycle_through_the_binding(tmp_path):
    stack = str(tmp_path / "stack")

    pool = switchyard.init(stack)
    assert pool == {"port_start": 20000, "range_size": 10, "range_count": 16}

    alpha = switchyard.claim(stack, "alpha")
    assert alpha["agent"] == "alpha"
    assert alpha["branch"] == "switchyard/alpha"
    assert alpha["worktree"] == "worktrees/alpha"
    assert alpha["port_start"] == 20000
    assert alpha["port_end"] == 20009
    assert alpha["database"] == "switchyard_alpha"
    assert alpha["env_file"] == "worktrees/alpha/.env.switchyard"
    assert alpha["claimed_at"]

    beta = switchyard.claim(stack, "beta")
    assert beta["port_start"] == 20010
    assert beta["port_end"] == 20019

    worktree = tmp_path / "stack" / "worktrees" / "alpha"
    assert worktree.is_dir()
    assert (worktree / ".env.switchyard").is_file()

    rows = switchyard.list(stack)
    assert [row["agent"] for row in rows] == ["alpha", "beta"]
    ranges = [(row["port_start"], row["port_end"]) for row in rows]
    assert ranges == [(20000, 20009), (20010, 20019)]

    released = switchyard.release(stack, "alpha")
    assert released == alpha
    assert not worktree.exists()

    rows = switchyard.list(stack)
    assert [row["agent"] for row in rows] == ["beta"]


def test_refusals_raise_with_the_command_line_messages(tmp_path):
    stack = str(tmp_path / "stack")
    switchyard.init(stack)
    switchyard.claim(stack, "alpha")

    with pytest.raises(switchyard.RefusalError) as duplicate:
        switchyard.claim(stack, "alpha")
    assert str(duplicate.value) == "agent alpha already holds a claim in this stack"

    with pytest.raises(switchyard.RefusalError) as unknown:
        switchyard.release(stack, "gamma")
    assert str(unknown.value) == "agent gamma holds no claim in this stack"

    with pytest.raises(switchyard.SwitchyardError):
        switchyard.claim(stack, "alpha")


def test_init_refuses_boolean_pool_arguments(tmp_path):
    stack = str(tmp_path / "stack")

    with pytest.raises(TypeError) as start:
        switchyard.init(stack, port_start=True)
    assert "port_start" in str(start.value)

    with pytest.raises(TypeError) as size:
        switchyard.init(stack, range_size=False)
    assert "range_size" in str(size.value)

    with pytest.raises(TypeError) as count:
        switchyard.init(stack, range_count=True)
    assert "range_count" in str(count.value)

    assert not (tmp_path / "stack").exists()

def test_init_pool_arguments_stand_keyword_only(tmp_path):
    stack = str(tmp_path / "stack")

    # The pool arguments stand keyword-only, as the optional
    # arguments of the claim functions do, so a caller cannot
    # transpose range_size and range_count by position and build
    # a pool of the wrong shape in silence. This pin fails on
    # the old signature for the real reason that it accepted
    # the positional call and built the stack, and its keyword
    # half names non-default values for all three arguments,
    # so a build that ignored a keyword value would fail it.
    with pytest.raises(TypeError):
        switchyard.init(stack, 20000, 10, 16)
    assert not (tmp_path / "stack").exists()

    with pytest.raises(TypeError):
        switchyard.init(stack, 20000)
    assert not (tmp_path / "stack").exists()

    pool = switchyard.init(
        stack, port_start=21000, range_size=5, range_count=4
    )
    assert pool == {"port_start": 21000, "range_size": 5, "range_count": 4}


def test_the_other_refusal_classes_raise_their_own_types(tmp_path):
    stack = str(tmp_path / "stack")

    with pytest.raises(switchyard.NotInitialisedError) as missing:
        switchyard.list(stack)
    assert "run switchyard init to create the stack" in str(missing.value)

    switchyard.init(stack)
    with pytest.raises(switchyard.InvalidNameError) as invalid:
        switchyard.claim(stack, "Not A Name")
    assert "invalid agent name" in str(invalid.value)


def test_a_corrupt_registry_raises_the_corrupt_class_through_the_binding(tmp_path):
    stack = str(tmp_path / "stack")
    switchyard.init(stack)

    registry = tmp_path / "stack" / "switchyard-registry.json"
    registry.write_text("this is not json")

    # The binding maps each refusal class to its own exception
    # subclass, and the corrupt registry class is the one the
    # Rust suites can only ever meet as exit code 2, so this pin
    # is its only consumer proof. It fails if the mapping ever
    # classes a corrupt registry as a plain refusal or as the
    # base error, because the raises check names the subclass.
    with pytest.raises(switchyard.CorruptRegistryError) as corrupt:
        switchyard.list(stack)
    assert "corrupt" in str(corrupt.value)


def _verdict_body(choice, confidence):
    import json

    rest = (1.0 - confidence) / 3.0
    probabilities = {
        label: (confidence if label == choice else rest)
        for label in ("lean", "standard", "roomy", "other")
    }
    return json.dumps(
        {
            "model": "jev-1.13.0",
            "answers": {
                "profile": {
                    "type": "choice",
                    "choice": choice,
                    "confidence": 0.5,
                    "probabilities": probabilities,
                }
            },
            "usage": {"input_tokens": 1, "output_tokens": 1},
        }
    )


def test_a_profiled_claim_through_the_binding(tmp_path):
    stack = str(tmp_path / "stack")
    switchyard.init(stack)

    record = switchyard.claim_profile(stack, "alpha", "roomy")
    assert (record["port_start"], record["port_end"]) == (20000, 20039)

    with pytest.raises(switchyard.RefusalError) as unknown:
        switchyard.claim_profile(stack, "beta", "huge")
    assert "unknown profile huge" in str(unknown.value)


def test_a_routed_claim_through_a_callable_transport(tmp_path):
    import json

    stack = str(tmp_path / "stack")
    switchyard.init(stack)
    seen = []

    def judge(request):
        seen.append(request)
        return _verdict_body("standard", 0.9)

    record = switchyard.claim_routed(
        stack, "alpha", "Run the app and its API and a worker.", "lean", transport=judge
    )
    assert (record["port_start"], record["port_end"]) == (20000, 20019)
    assert len(seen) == 1
    assert '"jev-1.13.0"' in seen[0]
    assert '"profile"' in seen[0]

    lines = (tmp_path / "stack" / "switchyard-routing.jsonl").read_text().splitlines()
    assert len(lines) == 1
    line = json.loads(lines[0])
    assert line["fallback"] == "none"
    assert line["verdict"] == "standard"
    assert line["allocated"] == "standard"
    assert line["confidence"] == 0.9


def test_a_routed_claim_with_no_transport_and_with_a_raising_callable(tmp_path):
    import json

    stack = str(tmp_path / "stack")
    switchyard.init(stack)

    record = switchyard.claim_routed(stack, "alpha", "Run one server.", "standard")
    assert (record["port_start"], record["port_end"]) == (20000, 20019)

    def broken(request):
        raise RuntimeError("the judge is down in this test")

    record = switchyard.claim_routed(stack, "beta", "Run one server.", "lean", transport=broken)
    assert (record["port_start"], record["port_end"]) == (20020, 20029)

    lines = (tmp_path / "stack" / "switchyard-routing.jsonl").read_text().splitlines()
    assert len(lines) == 2
    first = json.loads(lines[0])
    second = json.loads(lines[1])
    assert first["fallback"] == "no transport"
    assert first["model"] is None
    assert second["fallback"] == "transport"
    assert second["allocated"] == "lean"


def test_a_routed_claim_reraises_a_callable_keyboard_interrupt(tmp_path):
    stack = str(tmp_path / "stack")
    switchyard.init(stack)

    def interrupted(request):
        raise KeyboardInterrupt

    with pytest.raises(KeyboardInterrupt):
        switchyard.claim_routed(
            stack, "alpha", "Run one server.", "lean", transport=interrupted
        )


def test_a_routed_claim_reraises_a_callable_system_exit(tmp_path):
    stack = str(tmp_path / "stack")
    switchyard.init(stack)

    def exiting(request):
        raise SystemExit(3)

    with pytest.raises(SystemExit):
        switchyard.claim_routed(stack, "alpha", "Run one server.", "lean", transport=exiting)


def _score_body(choice, confidence):
    import json

    labels = [str(level) for level in range(1, 11)] + ["other"]
    rest = (1.0 - confidence) / 10.0
    probabilities = {
        label: (confidence if label == choice else rest) for label in labels
    }
    return json.dumps(
        {
            "model": "jev-1.13.0",
            "answers": {
                "score": {
                    "type": "choice",
                    "choice": choice,
                    "confidence": 0.5,
                    "probabilities": probabilities,
                }
            },
            "usage": {"input_tokens": 1, "output_tokens": 1},
        }
    )


def test_a_waiting_claim_through_the_binding(tmp_path):
    stack = str(tmp_path / "stack")
    switchyard.init(stack, range_count=1)
    switchyard.claim(stack, "holder")

    wait = switchyard.claim(stack, "waiter", wait=True, wait_for=120)
    assert wait["agent"] == "waiter"
    assert wait["profile"] == "plain"
    assert wait["score"] is None
    assert wait["confidence"] is None
    assert wait["model"] is None
    assert wait["fallback"] == "no transport"
    assert wait["wait_for"] == 120
    assert wait["recorded_at"]

    rows = switchyard.queue(stack)
    assert [row["agent"] for row in rows] == ["waiter"]
    assert rows[0]["profile"] == "plain"

    released = switchyard.release(stack, "waiter")
    assert released == wait
    assert switchyard.queue(stack) == []

    offered = switchyard.release(stack, "holder")
    assert offered["agent"] == "holder"


def test_a_scored_wait_through_a_callable_transport(tmp_path):
    stack = str(tmp_path / "stack")
    switchyard.init(stack, range_count=1)
    switchyard.claim(stack, "holder")
    seen = []

    def judge(request):
        seen.append(request)
        return _score_body("8", 0.75)

    wait = switchyard.claim(stack, "waiter", wait=True, transport=judge)
    assert wait["score"] == 8
    assert wait["confidence"] == 0.75
    assert wait["fallback"] == "none"
    assert wait["model"] == "jev-1.13.0"
    assert len(seen) == 1
    assert '"score"' in seen[0]

    released = switchyard.release(stack, "holder")
    assert released["agent"] == "holder"
    rows = switchyard.list(stack)
    assert [row["agent"] for row in rows] == ["waiter"]
    assert (rows[0]["port_start"], rows[0]["port_end"]) == (20000, 20009)
    assert switchyard.queue(stack) == []


def test_a_routed_waiting_claim_through_a_callable_transport(tmp_path):
    import json

    stack = str(tmp_path / "stack")
    switchyard.init(stack, range_count=2)
    switchyard.claim(stack, "holder")
    seen = []

    def judge(request):
        seen.append(request)
        if '"profile"' in request:
            return _verdict_body("standard", 0.9)
        return _score_body("5", 0.6)

    wait = switchyard.claim_routed(
        stack,
        "waiter",
        "Run the app and its API and a worker.",
        "lean",
        transport=judge,
        wait=True,
    )
    assert wait["profile"] == "standard"
    assert wait["score"] == 5
    assert wait["confidence"] == 0.6
    assert len(seen) == 2

    lines = (tmp_path / "stack" / "switchyard-routing.jsonl").read_text().splitlines()
    assert len(lines) == 1
    line = json.loads(lines[0])
    assert line["refusal"] == "queued"
    assert line["verdict"] == "standard"
    assert line["allocated"] is None


def test_a_transport_beside_a_claim_that_does_not_wait_is_refused(tmp_path):
    stack = str(tmp_path / "stack")
    switchyard.init(stack)

    def judge(request):
        return "{}"

    with pytest.raises(switchyard.RefusalError) as caught:
        switchyard.claim(stack, "alpha", transport=judge)
    assert str(caught.value) == "transport stands only beside wait"

    with pytest.raises(switchyard.RefusalError) as profiled:
        switchyard.claim_profile(stack, "alpha", "lean", transport=judge)
    assert str(profiled.value) == "transport stands only beside wait"

    assert switchyard.list(stack) == []


def test_the_wait_bound_refusals_of_the_binding(tmp_path):
    stack = str(tmp_path / "stack")
    switchyard.init(stack)

    with pytest.raises(switchyard.RefusalError) as beside:
        switchyard.claim(stack, "waiter", wait_for=30)
    assert "wait" in str(beside.value)

    with pytest.raises(TypeError) as boolean:
        switchyard.claim(stack, "waiter", wait=True, wait_for=True)
    assert "wait_for" in str(boolean.value)

    with pytest.raises(switchyard.RefusalError) as bound:
        switchyard.claim(stack, "waiter", wait=True, wait_for=0)
    assert "positive" in str(bound.value)


def test_an_oversized_pool_argument_is_a_named_refusal(tmp_path):
    stack = str(tmp_path / "stack")

    with pytest.raises(switchyard.RefusalError) as caught:
        switchyard.init(stack, port_start=10**40)
    assert "port_start" in str(caught.value)
    assert "128-bit" in str(caught.value)
    assert not (tmp_path / "stack").exists()


def test_an_oversized_wait_bound_is_a_named_refusal(tmp_path):
    stack = str(tmp_path / "stack")
    switchyard.init(stack)

    with pytest.raises(switchyard.RefusalError) as caught:
        switchyard.claim(stack, "waiter", wait=True, wait_for=10**40)
    assert "wait_for" in str(caught.value)
    assert "64-bit" in str(caught.value)
    assert switchyard.list(stack) == []


def test_the_claim_functions_take_their_options_by_keyword_only(tmp_path):
    stack = str(tmp_path / "stack")
    switchyard.init(stack)

    def judge(request):
        return "{}"

    with pytest.raises(TypeError):
        switchyard.claim(stack, "alpha", False, None, judge)
    with pytest.raises(TypeError):
        switchyard.claim_profile(stack, "alpha", "lean", False, None, judge)
    with pytest.raises(TypeError):
        switchyard.claim_routed(stack, "alpha", "Run one server.", "lean", judge)

    assert switchyard.list(stack) == []


def test_a_pool_argument_of_a_wrong_type_raises_type_error(tmp_path):
    stack = str(tmp_path / "stack")

    # A value of a wrong type at extraction passes through as
    # the TypeError the extraction raises, beside the one width
    # failure the binding maps to a named RefusalError and the
    # boolean shape it refuses by name. A build that mapped
    # every extraction failure to RefusalError would fail this
    # pin, because the documented TypeError would arrive as a
    # SwitchyardError instead.
    with pytest.raises(TypeError) as caught:
        switchyard.init(stack, port_start="20000")
    assert not isinstance(caught.value, switchyard.SwitchyardError)
    assert not (tmp_path / "stack").exists()


def test_a_wait_bound_of_a_wrong_type_raises_type_error(tmp_path):
    stack = str(tmp_path / "stack")
    switchyard.init(stack)

    with pytest.raises(TypeError) as caught:
        switchyard.claim(stack, "waiter", wait=True, wait_for="30")
    assert not isinstance(caught.value, switchyard.SwitchyardError)
    assert switchyard.list(stack) == []


def test_a_transport_returning_a_non_text_value_lands_as_transport(tmp_path):
    import json

    stack = str(tmp_path / "stack")
    switchyard.init(stack)

    # A callable that returns a value that is not text surfaces
    # as a transport failure, so the claim lands on its declared
    # default under the transport class. A build that stringified
    # the return would land the claim under the malformed class,
    # and a build that let the extraction failure escape as an
    # exception would break the claim instead of landing it, and
    # this pin fails against either. The callable is passed by
    # keyword, so the pin stands true on both sides of the claim
    # family's keyword only signatures.
    def judge(request):
        return {"not": "text"}

    record = switchyard.claim_routed(
        stack, "alpha", "Run one server.", "lean", transport=judge
    )
    assert (record["port_start"], record["port_end"]) == (20000, 20009)

    lines = (tmp_path / "stack" / "switchyard-routing.jsonl").read_text().splitlines()
    assert len(lines) == 1
    line = json.loads(lines[0])
    assert line["fallback"] == "transport"
    assert line["verdict"] is None
    assert line["allocated"] == "lean"

def test_a_waiting_profiled_claim_through_the_binding(tmp_path):
    stack = str(tmp_path / "stack")
    switchyard.init(stack, range_count=2)
    switchyard.claim(stack, "holder")
    wait = switchyard.claim_profile(stack, "waiter", "standard", wait=True, wait_for=120)
    assert wait["agent"] == "waiter"
    assert wait["profile"] == "standard"
    assert wait["wait_for"] == 120
    assert wait["score"] is None
    assert wait["confidence"] is None
    assert wait["model"] is None
    assert wait["fallback"] == "no transport"
    assert wait["recorded_at"]
    queue = switchyard.queue(stack)
    assert [entry["agent"] for entry in queue] == ["waiter"]
    assert queue[0]["profile"] == "standard"

    def judge(description):
        return _score_body("7", 0.8)

    scored = switchyard.claim_profile(
        stack, "scored", "roomy", wait=True, transport=judge
    )
    assert scored["profile"] == "roomy"
    assert scored["score"] == 7
    assert scored["confidence"] == 0.8
    assert scored["fallback"] == "none"
    assert scored["model"] == "jev-1.13.0"
    switchyard.release(stack, "holder")
    claims = switchyard.list(stack)
    assert [claim["agent"] for claim in claims] == ["waiter"]
    assert (claims[0]["port_start"], claims[0]["port_end"]) == (20000, 20019)
    queue = switchyard.queue(stack)
    assert [entry["agent"] for entry in queue] == ["scored"]


def test_init_from_repo_and_branch_through_the_binding(tmp_path):
    import json
    import subprocess

    src = tmp_path / "src_repo"
    src.mkdir()
    subprocess.run(["git", "-C", str(src), "init", "-q", "-b", "trunk"], check=True)
    subprocess.run(
        ["git", "-C", str(src), "config", "user.email", "py@example.invalid"],
        check=True,
    )
    subprocess.run(
        ["git", "-C", str(src), "config", "user.name", "py"],
        check=True,
    )
    (src / "README.md").write_text("trunk\n")
    subprocess.run(["git", "-C", str(src), "add", "README.md"], check=True)
    subprocess.run(["git", "-C", str(src), "commit", "-q", "-m", "trunk"], check=True)
    subprocess.run(
        ["git", "-C", str(src), "checkout", "-q", "-b", "feature-base"], check=True
    )
    (src / "feature.txt").write_text("feature\n")
    subprocess.run(["git", "-C", str(src), "add", "feature.txt"], check=True)
    subprocess.run(["git", "-C", str(src), "commit", "-q", "-m", "feature"], check=True)
    subprocess.run(["git", "-C", str(src), "checkout", "-q", "trunk"], check=True)

    with pytest.raises(switchyard.RefusalError):
        switchyard.init(
            str(tmp_path / "bad_url"), from_repo="https://example.invalid/repo.git"
        )

    stack = str(tmp_path / "stack")
    pool = switchyard.init(stack, from_repo=src, branch="feature-base")
    assert pool == {"port_start": 20000, "range_size": 10, "range_count": 16}

    cfg = json.loads((tmp_path / "stack" / "switchyard-config.json").read_text())
    assert cfg["base_branch"] == "feature-base"
    assert cfg["version"] == 1

    alpha = switchyard.claim(stack, "alpha")
    assert alpha["branch"] == "switchyard/alpha"
    assert (tmp_path / "stack" / "worktrees" / "alpha" / "feature.txt").is_file()


def test_safe_release_keep_branch_and_doctor_through_the_binding(tmp_path):
    import subprocess

    stack = str(tmp_path / "stack")
    switchyard.init(stack)

    with pytest.raises(TypeError):
        switchyard.release(stack, "alpha", True)
    with pytest.raises(TypeError):
        switchyard.release(stack, "alpha", keep_branch=1)
    with pytest.raises(TypeError):
        switchyard.doctor(stack, True)
    with pytest.raises(TypeError):
        switchyard.doctor(stack, fix=1)

    switchyard.claim(stack, "alpha")
    wt = tmp_path / "stack" / "worktrees" / "alpha"
    (wt / "dirty.txt").write_text("unsaved\n")

    with pytest.raises(switchyard.RefusalError):
        switchyard.release(stack, "alpha", safe=True)
    assert wt.is_dir()

    subprocess.run(["git", "-C", str(wt), "add", "dirty.txt"], check=True)
    subprocess.run(
        ["git", "-C", str(wt), "config", "user.email", "py@example.invalid"],
        check=True,
    )
    subprocess.run(["git", "-C", str(wt), "config", "user.name", "py"], check=True)
    subprocess.run(["git", "-C", str(wt), "commit", "-q", "-m", "saved"], check=True)

    with pytest.raises(switchyard.RefusalError):
        switchyard.release(stack, "alpha", safe=True)

    released = switchyard.release(stack, "alpha", safe=True, keep_branch=True)
    assert released["agent"] == "alpha"
    assert not wt.exists()

    (tmp_path / "stack" / ".tmp-stale").write_text("stale\n")
    audit = switchyard.doctor(stack)
    assert audit["ok"] is False
    assert audit["fixed"] == 0
    assert audit["kept_branches"] == ["switchyard/alpha"]
    assert [i["kind"] for i in audit["issues"]] == ["stale_temp_file"]
    # Recorded correction under SY-P153: assert target and detail alongside kind and fixed on doctor issues.
    assert audit["issues"][0]["target"] == ".tmp-stale"
    assert ".tmp-stale" in audit["issues"][0]["detail"]
    assert audit["issues"][0]["fixed"] is False

    repaired = switchyard.doctor(stack, fix=True)
    assert repaired["ok"] is True
    assert repaired["fixed"] == 1
    assert repaired["kept_branches"] == ["switchyard/alpha"]
    # Recorded correction under SY-P153: assert target and detail on the repaired doctor issue as well.
    assert repaired["issues"][0]["target"] == ".tmp-stale"
    assert ".tmp-stale" in repaired["issues"][0]["detail"]
    assert repaired["issues"][0]["fixed"] is True
    assert not (tmp_path / "stack" / ".tmp-stale").exists()

    (tmp_path / "stack" / "switchyard-config.json").write_text("{corrupt config\n")
    with pytest.raises(switchyard.CorruptRegistryError):
        switchyard.list(stack)
    with pytest.raises(switchyard.CorruptRegistryError):
        switchyard.doctor(stack)


def _find_free_loopback_block(total_ports, start_hint=38000):
    import errno
    import socket

    port = start_hint
    while port + total_ports < 62000:
        ok = True
        for offset in range(total_ports):
            candidate = port + offset
            with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s4:
                s4.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
                try:
                    s4.bind(("127.0.0.1", candidate))
                except OSError:
                    ok = False
                    break
            try:
                s6 = socket.socket(socket.AF_INET6, socket.SOCK_STREAM)
            except OSError:
                continue
            with s6:
                s6.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
                try:
                    s6.bind(("::1", candidate))
                except OSError as exc:
                    if exc.errno not in (
                        errno.EADDRNOTAVAIL,
                        errno.EAFNOSUPPORT,
                        errno.EPROTONOSUPPORT,
                    ):
                        ok = False
                        break
        if ok:
            return port
        port += total_ports + 4
    raise RuntimeError("could not locate free loopback port block")


def test_probe_ports_across_init_and_claim_entrypoints_through_the_binding(tmp_path):
    import json
    import socket

    stack = str(tmp_path / "stack")

    with pytest.raises(TypeError):
        switchyard.init(stack, probe_ports=1)
    assert not (tmp_path / "stack").exists()

    base = _find_free_loopback_block(16)
    s4 = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    s4.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    s4.bind(("127.0.0.1", base + 2))
    s4.listen(1)

    s6 = None
    try:
        cand = socket.socket(socket.AF_INET6, socket.SOCK_STREAM)
        cand.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        cand.bind(("::1", base + 5))
        cand.listen(1)
        s6 = cand
    except OSError:
        s6 = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        s6.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        s6.bind(("127.0.0.1", base + 5))
        s6.listen(1)

    try:
        switchyard.init(stack, port_start=base, range_size=4, range_count=4)

        with pytest.raises(TypeError):
            switchyard.claim(stack, "alpha", probe_ports=1)
        with pytest.raises(TypeError):
            switchyard.claim_profile(stack, "alpha", "lean", probe_ports="yes")
        with pytest.raises(TypeError):
            switchyard.claim_routed(
                stack, "alpha", "Run one server.", "lean", probe_ports=1
            )

        alpha = switchyard.claim(stack, "alpha", probe_ports=True)
        assert (alpha["port_start"], alpha["port_end"]) == (base + 8, base + 11)

        beta = switchyard.claim_profile(stack, "beta", "lean", probe_ports=True)
        assert (beta["port_start"], beta["port_end"]) == (base + 12, base + 15)

        with pytest.raises(switchyard.RefusalError) as busy:
            switchyard.claim_routed(
                stack, "gamma", "Run one server.", "lean", probe_ports=True
            )
        assert "host loopback ports are occupied" in str(busy.value)

        wait = switchyard.claim(stack, "waiter", wait=True, probe_ports=True)
        assert wait["agent"] == "waiter"
        assert wait["profile"] == "plain"

        cfg_stack = str(tmp_path / "cfg_stack")
        switchyard.init(
            cfg_stack,
            port_start=base,
            range_size=4,
            range_count=3,
            probe_ports=True,
        )
        cfg = json.loads((tmp_path / "cfg_stack" / "switchyard-config.json").read_text())
        assert cfg["probe_ports"] is True
        auto = switchyard.claim(cfg_stack, "alpha")
        assert (auto["port_start"], auto["port_end"]) == (base + 8, base + 11)
    finally:
        s4.close()
        s6.close()


def test_enriched_env_and_env_template_through_the_binding(tmp_path):
    bad_tpl = tmp_path / "bad.tpl"
    bad_tpl.write_text("SWITCHYARD_PORT_0=9999\n")
    with pytest.raises(switchyard.RefusalError) as reserved:
        switchyard.init(str(tmp_path / "bad_stack"), env_template=bad_tpl)
    assert "SWITCHYARD_" in str(reserved.value)
    assert not (tmp_path / "bad_stack").exists()

    tpl = tmp_path / "good.tpl"
    tpl.write_text(
        "# custom app template\n"
        "PORT={{port_3}}\n"
        "APP_URL=http://127.0.0.1:{{port_1}}/{{agent}}\n"
        "LOCAL_DB={{worktree_abs}}/state.sqlite\n"
    )

    stack = str(tmp_path / "stack")
    switchyard.init(stack, range_size=4, range_count=2, env_template=tpl)
    rec = switchyard.claim(stack, "alpha")
    assert (rec["port_start"], rec["port_end"]) == (20000, 20003)

    wt = (tmp_path / "stack" / "worktrees" / "alpha").resolve()
    env_lines = (wt / ".env.switchyard").read_text().splitlines()
    assert env_lines[0] == "# Written by switchyard. This file dies with the worktree."
    assert env_lines[1] == "SWITCHYARD_AGENT=alpha"
    assert env_lines[6] == "PORT=20003"
    assert f"SWITCHYARD_WORKTREE_ABS={wt}" in env_lines
    assert "SWITCHYARD_PORT_COUNT=4" in env_lines
    assert "SWITCHYARD_PORT_0=20000" in env_lines
    assert "SWITCHYARD_PORT_3=20003" in env_lines
    assert f"SQLITE_PATH={wt}/.switchyard.db" in env_lines
    assert env_lines[-2] == "APP_URL=http://127.0.0.1:20001/alpha"
    assert env_lines[-1] == f"LOCAL_DB={wt}/state.sqlite"


def test_worktreeinclude_seeding_safe_release_and_doctor_through_the_binding(tmp_path):
    import json
    import subprocess

    src = tmp_path / "src_repo"
    src.mkdir()
    subprocess.run(["git", "-C", str(src), "init", "-q", "-b", "main"], check=True)
    subprocess.run(
        ["git", "-C", str(src), "config", "user.email", "py@example.invalid"],
        check=True,
    )
    subprocess.run(["git", "-C", str(src), "config", "user.name", "py"], check=True)
    (src / ".gitignore").write_text(".env.local\n")
    (src / "README.md").write_text("seed test\n")
    subprocess.run(["git", "-C", str(src), "add", ".gitignore", "README.md"], check=True)
    subprocess.run(["git", "-C", str(src), "commit", "-q", "-m", "init"], check=True)

    outside = tmp_path / "outside.txt"
    outside.write_text("secret\n")
    (src / "evil_link.env").symlink_to(outside)
    (src / ".worktreeinclude").write_text("evil_link.env\n")
    with pytest.raises(switchyard.RefusalError):
        switchyard.init(str(tmp_path / "sym_stack"), from_repo=src)
    assert not (tmp_path / "sym_stack").exists()
    (src / "evil_link.env").unlink()

    (src / ".env.local").write_text("API_KEY=synthetic\n")
    (src / "nested").mkdir()
    (src / "nested" / "seed.txt").write_text("seeded-body\n")
    (src / ".worktreeinclude").write_text(".env.local\nnested/seed.txt\n")

    stack = str(tmp_path / "stack")
    switchyard.init(stack, from_repo=src)
    cfg = json.loads((tmp_path / "stack" / "switchyard-config.json").read_text())
    assert [entry["path"] for entry in cfg["seed_files"]] == [
        ".env.local",
        "nested/seed.txt",
    ]

    switchyard.claim(stack, "alpha")
    alpha_wt = tmp_path / "stack" / "worktrees" / "alpha"
    assert (alpha_wt / ".env.local").read_text() == "API_KEY=synthetic\n"
    assert (alpha_wt / "nested" / "seed.txt").read_text() == "seeded-body\n"

    released = switchyard.release(stack, "alpha", safe=True)
    assert released["agent"] == "alpha"

    switchyard.claim(stack, "clean-orphan")
    switchyard.claim(stack, "dirty-orphan")
    dirty_wt = tmp_path / "stack" / "worktrees" / "dirty-orphan"
    (dirty_wt / ".env.local").write_text("API_KEY=edited\n")
    with pytest.raises(switchyard.RefusalError):
        switchyard.release(stack, "dirty-orphan", safe=True)

    reg_path = tmp_path / "stack" / "switchyard-registry.json"
    reg = json.loads(reg_path.read_text())
    reg["claims"] = {}
    reg_path.write_text(json.dumps(reg, indent=2) + "\n")

    report = switchyard.doctor(stack, fix=True)
    assert report["ok"] is False
    # Recorded correction under SY-P153: include issue detail alongside kind and fixed when indexing by target.
    by_target = {
        item["target"]: (item["kind"], item["fixed"], item["detail"])
        for item in report["issues"]
        if item["target"].startswith("worktrees/")
    }
    assert by_target["worktrees/clean-orphan"][:2] == ("orphan_worktree_dir", True)
    assert "worktrees/clean-orphan" in by_target["worktrees/clean-orphan"][2]
    assert by_target["worktrees/dirty-orphan"][:2] == ("dirty_orphan_worktree", False)
    assert "worktrees/dirty-orphan" in by_target["worktrees/dirty-orphan"][2]
    assert not (tmp_path / "stack" / "worktrees" / "clean-orphan").exists()
    assert (dirty_wt / ".env.local").read_text() == "API_KEY=edited\n"


def test_s3_keyword_only_type_errors_and_corrupt_config_through_the_binding(tmp_path):
    import inspect
    import json

    sig_init = inspect.signature(switchyard.init)
    assert (
        sig_init.parameters["probe_ports"].kind is inspect.Parameter.KEYWORD_ONLY
    )
    assert sig_init.parameters["probe_ports"].default is False
    assert (
        sig_init.parameters["env_template"].kind is inspect.Parameter.KEYWORD_ONLY
    )
    assert sig_init.parameters["env_template"].default is None

    for fn in (
        switchyard.claim,
        switchyard.claim_profile,
        switchyard.claim_routed,
    ):
        sig = inspect.signature(fn)
        assert sig.parameters["probe_ports"].kind is inspect.Parameter.KEYWORD_ONLY
        assert sig.parameters["probe_ports"].default is False

    class Truthy:
        def __bool__(self):
            return True

    stack = str(tmp_path / "stack")

    with pytest.raises(TypeError):
        switchyard.init(stack, False)
    with pytest.raises(TypeError):
        switchyard.init(stack, probe_ports=None)
    with pytest.raises(TypeError):
        switchyard.init(stack, probe_ports=Truthy())
    with pytest.raises(TypeError):
        switchyard.init(stack, env_template=123)
    assert not (tmp_path / "stack").exists()

    switchyard.init(stack, probe_ports=True)

    with pytest.raises(TypeError):
        switchyard.claim(stack, "alpha", True)
    with pytest.raises(TypeError):
        switchyard.claim(stack, "alpha", probe_ports=Truthy())
    with pytest.raises(TypeError):
        switchyard.claim_profile(stack, "alpha", "lean", True)
    with pytest.raises(TypeError):
        switchyard.claim_profile(stack, "alpha", "lean", probe_ports=Truthy())
    with pytest.raises(TypeError):
        switchyard.claim_routed(
            stack, "alpha", "Run one server.", "lean", True
        )
    with pytest.raises(TypeError):
        switchyard.claim_routed(
            stack, "alpha", "Run one server.", "lean", probe_ports=Truthy()
        )

    cfg_path = tmp_path / "stack" / "switchyard-config.json"
    bad_configs = [
        {
            "base_branch": "main",
            "env_template": [{"key": "APP_PORT", "template": "{port_0}"}],
            "probe_ports": False,
            "seed_files": [],
            "source_repo": None,
            "version": 1,
        },
        {
            "base_branch": "main",
            "env_template": [{"key": "SWITCHYARD_X", "template": "1"}],
            "probe_ports": False,
            "seed_files": [],
            "source_repo": None,
            "version": 1,
        },
        {
            "base_branch": "main",
            "env_template": None,
            "probe_ports": False,
            "seed_files": [
                {"path": "Foo.env", "sha256": "a" * 64},
                {"path": "foo.env", "sha256": "a" * 64},
            ],
            "source_repo": None,
            "version": 1,
        },
    ]
    for payload in bad_configs:
        cfg_path.write_text(json.dumps(payload, indent=2) + "\n")
        with pytest.raises(switchyard.CorruptRegistryError):
            switchyard.list(stack)
        with pytest.raises(switchyard.CorruptRegistryError):
            switchyard.doctor(stack)


def test_s4_leases_renew_status_block_prune_expired_and_release_with_report_through_the_binding(
    tmp_path,
):
    import inspect
    import json
    import subprocess
    import threading
    import time

    for export in ("renew", "status", "release_with_report"):
        assert export in switchyard.__all__

    for fn in (
        switchyard.claim,
        switchyard.claim_profile,
        switchyard.claim_routed,
    ):
        sig = inspect.signature(fn)
        assert sig.parameters["ttl"].kind is inspect.Parameter.KEYWORD_ONLY
        assert sig.parameters["block"].kind is inspect.Parameter.KEYWORD_ONLY
        assert sig.parameters["poll_ms"].kind is inspect.Parameter.KEYWORD_ONLY

    sig_renew = inspect.signature(switchyard.renew)
    assert sig_renew.parameters["ttl"].kind is inspect.Parameter.KEYWORD_ONLY

    sig_doc = inspect.signature(switchyard.doctor)
    assert sig_doc.parameters["prune_expired"].kind is inspect.Parameter.KEYWORD_ONLY

    stack = str(tmp_path / "stack")
    switchyard.init(stack, range_count=2)

    # Strict boolean and integer type checks.
    with pytest.raises(TypeError):
        switchyard.claim(stack, "alpha", ttl=True)
    with pytest.raises(TypeError):
        switchyard.claim(stack, "alpha", ttl="60")
    with pytest.raises(switchyard.RefusalError):
        switchyard.claim(stack, "alpha", ttl=0)
    with pytest.raises(switchyard.RefusalError):
        switchyard.claim(stack, "alpha", ttl=31_536_001)
    with pytest.raises(TypeError):
        switchyard.claim(stack, "alpha", wait=True, block=1)
    with pytest.raises(switchyard.RefusalError):
        switchyard.claim(stack, "alpha", block=True)
    with pytest.raises(switchyard.RefusalError):
        switchyard.claim(stack, "alpha", wait=True, poll_ms=100)
    with pytest.raises(TypeError):
        switchyard.claim(stack, "alpha", wait=True, block=True, poll_ms=True)
    with pytest.raises(switchyard.RefusalError):
        switchyard.claim(stack, "alpha", wait=True, block=True, poll_ms=10)
    with pytest.raises(TypeError):
        switchyard.doctor(stack, prune_expired=1)
    with pytest.raises(TypeError):
        switchyard.renew(stack, "alpha", 60)
    with pytest.raises(TypeError):
        switchyard.renew(stack, "alpha", ttl=False)

    # Non-TTL claim keeps exact 8 Round-1 keys; TTL claim adds 9th key expires_at.
    plain = switchyard.claim(stack, "plain-agent")
    assert "expires_at" not in plain
    assert len(plain) == 8

    leased = switchyard.claim(stack, "leased-agent", ttl=120)
    assert "expires_at" in leased
    assert len(leased) == 9

    renewed = switchyard.renew(stack, "plain-agent", ttl=600)
    assert renewed["agent"] == "plain-agent"
    assert isinstance(renewed["expires_at"], str)

    # status across claimed, waiting, and absent.
    st_claimed = switchyard.status(stack, "leased-agent")
    assert st_claimed["status"] == "claimed"
    assert st_claimed["dirty"] is False
    assert st_claimed["ahead_commits"] == 0
    assert st_claimed["record"]["agent"] == "leased-agent"
    assert st_claimed["wait"] is None

    st_absent = switchyard.status(stack, "nobody")
    assert st_absent["status"] == "absent"
    assert st_absent["record"] is None
    assert st_absent["wait"] is None

    wait_rec = switchyard.claim(stack, "waiter", wait=True, ttl=300)
    assert "expires_at" not in wait_rec
    st_wait = switchyard.status(stack, "waiter")
    assert st_wait["status"] == "waiting"
    assert st_wait["wait"]["agent"] == "waiter"
    assert st_wait["record"] is None

    # release_with_report on wait and on claim with furnishing failure.
    rel_wait = switchyard.release_with_report(stack, "waiter")
    assert rel_wait["outcome"] == "cancelled"
    assert rel_wait["wait"]["agent"] == "waiter"
    assert rel_wait["record"] is None
    assert rel_wait["furnishing_failures"] == []

    # Queue blocked-waiter and pre-create its branch so release_with_report captures furnishing_failures.
    switchyard.claim(stack, "blocked-waiter", wait=True)
    subprocess.run(
        [
            "git",
            "-C",
            str(tmp_path / "stack" / "repo"),
            "branch",
            "switchyard/blocked-waiter",
            "refs/heads/main",
        ],
        check=True,
    )
    rel_claim = switchyard.release_with_report(
        stack, "plain-agent", keep_branch=True
    )
    assert rel_claim["outcome"] == "released"
    assert rel_claim["kept_branch"] is True
    assert rel_claim["record"]["agent"] == "plain-agent"
    assert len(rel_claim["furnishing_failures"]) == 1
    assert "blocked-waiter" in rel_claim["furnishing_failures"][0]
    switchyard.release(stack, "blocked-waiter")

    # Dirty expired claim quarantined, reported in doctor, and pruned by prune_expired=True.
    wt_leased = tmp_path / "stack" / "worktrees" / "leased-agent"
    (wt_leased / "dirty.txt").write_text("precious\n")
    reg_path = tmp_path / "stack" / "switchyard-registry.json"
    reg = json.loads(reg_path.read_text())
    reg["claims"]["leased-agent"]["claimed_at"] = "2020-01-01T00:00:00+00:00"
    reg["claims"]["leased-agent"]["expires_at"] = "2020-01-01T00:01:00+00:00"
    reg_path.write_text(json.dumps(reg, indent=2) + "\n")

    fresh = switchyard.claim(stack, "fresh-one")
    assert fresh["agent"] == "fresh-one"
    doc_before = switchyard.doctor(stack)
    assert len(doc_before["quarantined_worktrees"]) == 1
    assert doc_before["pruned_expired"] == []

    doc_pruned = switchyard.doctor(stack, prune_expired=True)
    assert doc_pruned["quarantined_worktrees"] == []
    assert doc_pruned["pruned_expired"] == doc_before["quarantined_worktrees"]

    # Blocking claim woken by concurrent thread release!
    switchyard.claim(stack, "fresh-two")

    stop_rel = threading.Event()

    def delayed_release():
        deadline = time.monotonic() + 5.0
        while time.monotonic() < deadline and not stop_rel.is_set():
            if any(w["agent"] == "blocking-py" for w in switchyard.queue(stack)):
                switchyard.release(stack, "fresh-one")
                return
            time.sleep(0.02)

    releaser = threading.Thread(target=delayed_release)
    releaser.start()
    try:
        woken = switchyard.claim(
            stack, "blocking-py", wait=True, block=True, poll_ms=50, ttl=180
        )
    finally:
        stop_rel.set()
        releaser.join(timeout=5.0)
    assert woken["agent"] == "blocking-py"
    assert "expires_at" in woken


def test_s4_docstrings_inclusive_bounds_profile_routed_block_timeout_and_sigint_through_the_binding(
    tmp_path,
):
    import os
    import signal
    import threading
    import time

    def wait_until_queued(target_stack, agent_name, stop_event, timeout=5.0):
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline and not stop_event.is_set():
            if any(w["agent"] == agent_name for w in switchyard.queue(target_stack)):
                return True
            time.sleep(0.02)
        return False

    # 1. All 11 exported Python functions carry non-empty __doc__.
    for name in (
        "init",
        "claim",
        "claim_profile",
        "claim_routed",
        "renew",
        "release",
        "release_with_report",
        "status",
        "doctor",
        "list",
        "queue",
    ):
        fn = getattr(switchyard, name)
        assert isinstance(fn.__doc__, str) and len(fn.__doc__.strip()) > 0, name

    stack = str(tmp_path / "stack")
    switchyard.init(stack, range_count=2)

    # 2. release_with_report keyword-only and boolean/custom __index__ TypeError checks.
    with pytest.raises(TypeError):
        switchyard.release_with_report(stack, "alpha", True)
    with pytest.raises(TypeError):
        switchyard.release_with_report(stack, "alpha", keep_branch=1)
    with pytest.raises(TypeError):
        switchyard.release_with_report(stack, "alpha", safe=1)

    class FakeIdx:
        def __index__(self):
            return 60

    with pytest.raises(TypeError):
        switchyard.claim(stack, "idx-ttl", ttl=FakeIdx())
    with pytest.raises(TypeError):
        switchyard.renew(stack, "idx-ttl", ttl=FakeIdx())
    with pytest.raises(TypeError):
        switchyard.claim(
            stack, "idx-poll", wait=True, block=True, poll_ms=FakeIdx()
        )

    # 3. Inclusive ttl bounds (1 and 31_536_000) and inclusive poll_ms bounds (50 and 5000).
    # Test ttl=1 in dedicated isolated stacks so 1-second wall-clock leases never race subsequent commands.
    ttl1_stack = str(tmp_path / "ttl1-stack")
    switchyard.init(ttl1_stack)
    c_min = switchyard.claim(ttl1_stack, "min-ttl", ttl=1)
    assert "expires_at" in c_min

    renew_bounds_stack = str(tmp_path / "renew-bounds-stack")
    switchyard.init(renew_bounds_stack, range_count=2)
    switchyard.claim(renew_bounds_stack, "unb-min")
    r_min = switchyard.renew(renew_bounds_stack, "unb-min", ttl=1)
    assert r_min["agent"] == "unb-min"
    assert "expires_at" in r_min
    switchyard.claim(renew_bounds_stack, "unb-max")
    r_max = switchyard.renew(renew_bounds_stack, "unb-max", ttl=31_536_000)
    assert r_max["agent"] == "unb-max"
    assert "expires_at" in r_max

    c_hold_one = switchyard.claim(stack, "hold-one", ttl=31_536_000)
    assert "expires_at" in c_hold_one
    c_poll_max = switchyard.claim(
        stack, "max-ttl", ttl=31_536_000, wait=True, block=True, poll_ms=5000
    )
    assert "expires_at" in c_poll_max

    # 4. Blocking timeout (`wait_for=1, block=True, poll_ms=50`) raises RefusalError with zero ghost wait.
    with pytest.raises(switchyard.RefusalError) as timeout_exc:
        switchyard.claim(
            stack, "py-timeout", wait=True, wait_for=1, block=True, poll_ms=50
        )
    assert "no longer queued" in str(timeout_exc.value)
    assert switchyard.queue(stack) == []

    # 5. Blocking `claim_profile` and `claim_routed` with `ttl` and `block=True`.
    stop_t1 = threading.Event()

    def release_both():
        if wait_until_queued(stack, "prof-py", stop_t1):
            switchyard.release(stack, "hold-one")
            switchyard.release(stack, "max-ttl")

    t1 = threading.Thread(target=release_both)
    t1.start()
    try:
        prof_rec = switchyard.claim_profile(
            stack, "prof-py", "standard", wait=True, block=True, poll_ms=50, ttl=300
        )
    finally:
        stop_t1.set()
        t1.join(timeout=5.0)
    assert (prof_rec["port_start"], prof_rec["port_end"]) == (20000, 20019)
    assert "expires_at" in prof_rec

    stop_t2 = threading.Event()

    def release_prof():
        if wait_until_queued(stack, "routed-py", stop_t2):
            switchyard.release(stack, "prof-py")

    t2 = threading.Thread(target=release_prof)
    t2.start()
    try:
        routed_rec = switchyard.claim_routed(
            stack,
            "routed-py",
            "Run one server.",
            "lean",
            wait=True,
            block=True,
            poll_ms=50,
            ttl=300,
        )
    finally:
        stop_t2.set()
        t2.join(timeout=5.0)
    assert routed_rec["agent"] == "routed-py"
    assert "expires_at" in routed_rec

    # Occupy second slot so pool is full for SIGINT tests.
    switchyard.claim(stack, "second-holder")

    # 6a. Python `py.check_signals()` SIGINT cancels a pending wait cleanly and raises KeyboardInterrupt.
    stop_sig = threading.Event()

    def send_sigint_soon():
        if wait_until_queued(stack, "sigint-pending", stop_sig):
            time.sleep(0.03)
            os.kill(os.getpid(), signal.SIGINT)

    sig_thread = threading.Thread(target=send_sigint_soon)
    sig_thread.start()
    try:
        with pytest.raises(KeyboardInterrupt):
            switchyard.claim(
                stack, "sigint-pending", wait=True, block=True, poll_ms=100, ttl=120
            )
    finally:
        stop_sig.set()
        sig_thread.join(timeout=5.0)
    assert switchyard.queue(stack) == []

    # 6b. Python `py.check_signals()` SIGINT after wait was ALREADY furnished during sleep
    #     preserves the live claim and worktree and returns the claim dictionary!
    stop_race = threading.Event()
    claim_done = threading.Event()

    def furnish_then_sigint():
        if wait_until_queued(stack, "sigint-furnished", stop_race):
            time.sleep(0.05)
            switchyard.release(stack, "second-holder")
            if not claim_done.is_set():
                os.kill(os.getpid(), signal.SIGINT)

    race_thread = threading.Thread(target=furnish_then_sigint)
    race_thread.start()
    try:
        preserved = switchyard.claim(
            stack,
            "sigint-furnished",
            wait=True,
            wait_for=30,
            block=True,
            poll_ms=5000,
            ttl=120,
        )
        claim_done.set()
    finally:
        claim_done.set()
        stop_race.set()
        try:
            race_thread.join(timeout=5.0)
        except KeyboardInterrupt:
            race_thread.join(timeout=5.0)
    assert preserved["agent"] == "sigint-furnished"
    assert (tmp_path / "stack" / "worktrees" / "sigint-furnished").is_dir()


def test_block_claim_sigint_during_the_furnishing_poll_returns_the_record(tmp_path):
    import os
    import signal
    import subprocess
    import threading
    import time

    def wait_until_queued(target_stack, agent_name, stop_event, timeout=10.0):
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline and not stop_event.is_set():
            if any(w["agent"] == agent_name for w in switchyard.queue(target_stack)):
                return True
            time.sleep(0.02)
        return False

    # A source repo with enough files that furnishing a worktree
    # from it takes real time, so the poll step that furnishes the
    # waiting claim runs for a wide window once it starts.
    src = tmp_path / "src"
    src.mkdir()
    subprocess.run(["git", "-C", str(src), "init", "-q", "-b", "main"], check=True)
    subprocess.run(
        ["git", "-C", str(src), "config", "user.email", "py@example.invalid"],
        check=True,
    )
    subprocess.run(
        ["git", "-C", str(src), "config", "user.name", "py"],
        check=True,
    )
    for index in range(1200):
        (src / f"file-{index:04}.txt").write_text(f"seed content {index}\n")
    subprocess.run(["git", "-C", str(src), "add", "."], check=True)
    subprocess.run(["git", "-C", str(src), "commit", "-q", "-m", "seed"], check=True)

    stack = str(tmp_path / "stack")
    switchyard.init(stack, range_count=2, from_repo=str(src))
    switchyard.claim(stack, "holder-one")
    switchyard.claim(stack, "second-holder")

    agent = "sigint-during-poll"
    worktree = tmp_path / "stack" / "worktrees" / agent
    stop = threading.Event()
    claim_done = threading.Event()

    def release_then_signal_inside_the_poll():
        if not wait_until_queued(stack, agent, stop):
            return
        switchyard.release(stack, "second-holder")
        # The waiting claim furnishes itself inside its next
        # detached poll step, and the first outward sign of that
        # step is this agent's worktree directory appearing. Send
        # the SIGINT the moment it appears, while the poll step is
        # still checking out the tree and publishing, so the
        # signal lands inside the poll step by construction and
        # never in a poll sleep where the standing interrupt check
        # would settle it first.
        deadline = time.monotonic() + 60.0
        while time.monotonic() < deadline and not claim_done.is_set():
            if worktree.is_dir():
                os.kill(os.getpid(), signal.SIGINT)
                return
            time.sleep(0.001)

    thread = threading.Thread(target=release_then_signal_inside_the_poll)
    thread.start()
    try:
        record = switchyard.claim(
            stack,
            agent,
            wait=True,
            wait_for=60,
            block=True,
            poll_ms=5000,
            ttl=120,
        )
        claim_done.set()
    finally:
        claim_done.set()
        stop.set()
        try:
            thread.join(timeout=10.0)
        except KeyboardInterrupt:
            thread.join(timeout=10.0)
    assert record["agent"] == agent
    assert worktree.is_dir()
    assert agent in [entry["agent"] for entry in switchyard.list(stack)]
    assert switchyard.queue(stack) == []


def test_block_claim_sigint_during_immediate_furnishing_returns_the_record(tmp_path):
    import os
    import signal
    import subprocess
    import threading
    import time

    # Stage a 1,200-file synthetic tree so immediate furnishing under
    # wait=True, block=True takes real time and opens a wide window to
    # deliver SIGINT before finish_waiting_claim hits its immediate
    # Claim return arm.
    src = tmp_path / "src"
    src.mkdir()
    subprocess.run(["git", "-C", str(src), "init", "-q", "-b", "main"], check=True)
    subprocess.run(
        ["git", "-C", str(src), "config", "user.email", "py@example.invalid"],
        check=True,
    )
    subprocess.run(
        ["git", "-C", str(src), "config", "user.name", "py"],
        check=True,
    )
    for index in range(1200):
        (src / f"file-{index:04}.txt").write_text(f"seed content {index}\n")
    subprocess.run(["git", "-C", str(src), "add", "."], check=True)
    subprocess.run(["git", "-C", str(src), "commit", "-q", "-m", "seed"], check=True)

    stack = str(tmp_path / "stack")
    switchyard.init(stack, range_count=2, from_repo=str(src))

    agent = "sigint-during-immediate"
    worktree = tmp_path / "stack" / "worktrees" / agent
    claim_done = threading.Event()
    sigint_sent = threading.Event()

    def signal_inside_initial_furnishing():
        deadline = time.monotonic() + 60.0
        while time.monotonic() < deadline and not claim_done.is_set():
            if worktree.is_dir():
                sigint_sent.set()
                os.kill(os.getpid(), signal.SIGINT)
                return
            time.sleep(0.001)

    thread = threading.Thread(target=signal_inside_initial_furnishing)
    thread.start()
    try:
        record = switchyard.claim(
            stack,
            agent,
            wait=True,
            wait_for=60,
            block=True,
            poll_ms=5000,
            ttl=120,
        )
        claim_done.set()
    finally:
        claim_done.set()
        try:
            thread.join(timeout=10.0)
        except KeyboardInterrupt:
            thread.join(timeout=10.0)

    assert sigint_sent.is_set()
    assert record["agent"] == agent
    assert worktree.is_dir()
    assert agent in [entry["agent"] for entry in switchyard.list(stack)]
    assert switchyard.queue(stack) == []

    # Draining the furnishing-window signal must leave Python's SIGINT
    # handler intact so a post-return signal still raises normally.
    with pytest.raises(KeyboardInterrupt):
        os.kill(os.getpid(), signal.SIGINT)
        time.sleep(0.01)


def test_v1_0_0_version_exports_and_pep561_stub_parity(tmp_path):
    import ast
    import inspect
    import os
    import pathlib
    import re
    import typing

    try:
        import tomllib
    except ModuleNotFoundError:
        tomllib = None

    def extract_toml_version_fallback(text, section):
        in_sec = False
        header = f"[{section}]"
        for raw_line in text.splitlines():
            stripped = raw_line.strip()
            if stripped.startswith("[") and stripped.endswith("]"):
                in_sec = stripped == header
                continue
            if in_sec:
                m = re.match(r'^version\s*=\s*"([^"]+)"$', stripped)
                if m is not None:
                    return m.group(1)
        raise AssertionError(f"missing [{section}] version")

    def extract_toml_version(path, section):
        text = path.read_text(encoding="utf-8")
        fallback_ver = extract_toml_version_fallback(text, section)
        if tomllib is not None:
            parsed_ver = tomllib.loads(text)[section]["version"]
            assert parsed_ver == fallback_ver
            return parsed_ver
        return fallback_ver

    repo_root = pathlib.Path(__file__).resolve().parent.parent
    cargo_ver = extract_toml_version(repo_root / "Cargo.toml", "package")
    bind_ver = extract_toml_version(repo_root / "bindings" / "Cargo.toml", "package")
    pyproj_ver = extract_toml_version(repo_root / "pyproject.toml", "project")
    assert switchyard.__version__ == "1.0.0"
    assert cargo_ver == bind_ver == pyproj_ver == switchyard.__version__

    # Verify StrPath and TransportCallable resolve cleanly under typing.get_type_hints
    # without os or Callable in globalns.
    ns = {
        "StrPath": switchyard.StrPath,
        "TransportCallable": switchyard.TransportCallable,
    }
    exec(
        "def _hint_consumer(p: StrPath, t: TransportCallable) -> None:\n    pass\n",
        ns,
    )
    hints = typing.get_type_hints(
        ns["_hint_consumer"],
        globalns={
            "StrPath": switchyard.StrPath,
            "TransportCallable": switchyard.TransportCallable,
        },
    )
    assert hints["p"] == typing.Union[str, os.PathLike[str]]
    assert hints["t"] == typing.Callable[[str], str]

    py_typed = repo_root / "python" / "switchyard" / "py.typed"
    assert py_typed.is_file()
    assert py_typed.read_bytes() == b""

    pyi_path = repo_root / "python" / "switchyard" / "__init__.pyi"
    tree = ast.parse(pyi_path.read_text(encoding="utf-8"))
    stub_fns = {}
    stub_classes = {}
    stub_all = None
    for node in tree.body:
        if isinstance(node, ast.FunctionDef):
            stub_fns.setdefault(node.name, []).append(node)
        elif isinstance(node, ast.ClassDef):
            stub_classes[node.name] = node
        elif isinstance(node, ast.Assign):
            for target in node.targets:
                if isinstance(target, ast.Name) and target.id == "__all__":
                    stub_all = ast.literal_eval(node.value)

    assert stub_all == switchyard.__all__

    expected_fns = {
        "init",
        "claim",
        "claim_profile",
        "claim_routed",
        "renew",
        "release",
        "release_with_report",
        "status",
        "doctor",
        "list",
        "queue",
    }
    assert set(stub_fns.keys()) == expected_fns

    for fn_name, fn_nodes in stub_fns.items():
        runtime_sig = inspect.signature(getattr(switchyard, fn_name))
        runtime_pos = [
            p.name
            for p in runtime_sig.parameters.values()
            if p.kind == inspect.Parameter.POSITIONAL_OR_KEYWORD
        ]
        runtime_kwonly = [
            p.name
            for p in runtime_sig.parameters.values()
            if p.kind == inspect.Parameter.KEYWORD_ONLY
        ]
        for fn_node in fn_nodes:
            pos_names = [a.arg for a in fn_node.args.args]
            kwonly_names = [a.arg for a in fn_node.args.kwonlyargs]
            assert pos_names == runtime_pos, f"positional mismatch on {fn_name}"
            assert kwonly_names == runtime_kwonly, f"kwonly mismatch on {fn_name}"
        general_node = fn_nodes[-1]
        pos_defaults = [ast.literal_eval(d) for d in general_node.args.defaults]
        runtime_pos_defaults = [
            p.default
            for p in runtime_sig.parameters.values()
            if p.kind == inspect.Parameter.POSITIONAL_OR_KEYWORD
            and p.default is not inspect.Parameter.empty
        ]
        assert pos_defaults == runtime_pos_defaults, f"defaults mismatch on {fn_name}"
        kw_defaults = [
            ast.literal_eval(d)
            for d in general_node.args.kw_defaults
            if d is not None
        ]
        runtime_kw_defaults = [
            p.default
            for p in runtime_sig.parameters.values()
            if p.kind == inspect.Parameter.KEYWORD_ONLY
            and p.default is not inspect.Parameter.empty
        ]
        assert kw_defaults == runtime_kw_defaults, f"kw defaults mismatch on {fn_name}"

    def typed_dict_keys(cls_name):
        cls_node = stub_classes[cls_name]
        keys = []
        for base in cls_node.bases:
            if isinstance(base, ast.Name) and base.id in stub_classes:
                keys.extend(typed_dict_keys(base.id))
        for stmt in cls_node.body:
            if isinstance(stmt, ast.AnnAssign) and isinstance(stmt.target, ast.Name):
                keys.append(stmt.target.id)
        return keys

    stack = tmp_path / "stub-parity-stack"
    pool = switchyard.init(stack, range_count=1)
    claimed_ttl = switchyard.claim(stack, "alpha", ttl=120)
    renewed = switchyard.renew(stack, "alpha", ttl=300)
    st_row = switchyard.status(stack, "alpha")
    wait_row = switchyard.claim(stack, "waiter", wait=True)
    rel_rep = switchyard.release_with_report(stack, "alpha")
    switchyard.release(stack, "waiter")
    claimed_plain = switchyard.claim(stack, "plain")
    (stack / ".tmp-orphan").write_text("x\n", encoding="utf-8")
    doc_rep = switchyard.doctor(stack)

    assert typed_dict_keys("PortPoolDict") == list(pool.keys())
    assert typed_dict_keys("RecordDict") == list(claimed_ttl.keys())
    assert typed_dict_keys("_RecordRequired") == list(claimed_plain.keys())
    assert typed_dict_keys("WaitDict") == list(wait_row.keys())
    assert typed_dict_keys("RenewReportDict") == list(renewed.keys())
    assert typed_dict_keys("ReleaseReportDict") == list(rel_rep.keys())
    assert typed_dict_keys("StatusReportDict") == list(st_row.keys())
    assert typed_dict_keys("DoctorReportDict") == list(doc_rep.keys())
    assert typed_dict_keys("DoctorIssueDict") == list(doc_rep["issues"][0].keys())

    for exc_name in (
        "SwitchyardError",
        "RefusalError",
        "NotInitialisedError",
        "CorruptRegistryError",
        "InvalidNameError",
    ):
        assert exc_name in stub_classes
        cls = getattr(switchyard, exc_name)
        assert issubclass(cls, switchyard.SwitchyardError)

    import sys

    sys.path.insert(0, str(repo_root / "tests"))
    try:
        import typecheck_switchyard  # noqa: F401
    finally:
        sys.path.pop(0)
