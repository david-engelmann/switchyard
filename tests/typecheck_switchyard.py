"""Static typing verification harness for PEP 561 stubs under mypy --strict and pyright."""

from __future__ import annotations

import pathlib

import switchyard
from switchyard import (
    ClaimOutcomeDict,
    CorruptRegistryError,
    DoctorIssueDict,
    DoctorReportDict,
    InvalidNameError,
    NotInitialisedError,
    PortPoolDict,
    RecordDict,
    RefusalError,
    ReleaseReportDict,
    RenewReportDict,
    StatusReportDict,
    StrPath,
    SwitchyardError,
    TransportCallable,
    WaitDict,
)


def _judge(request: str) -> str:
    return request


def verify_all_signatures(
    stack_str: str,
    stack_path: pathlib.Path,
    repo_path: pathlib.Path,
    tpl_path: pathlib.Path,
) -> None:
    version_text: str = switchyard.__version__
    assert isinstance(version_text, str)

    p1: StrPath = stack_str
    p2: StrPath = stack_path
    transport_fn: TransportCallable = _judge

    pool_default: PortPoolDict = switchyard.init(p1)
    pool_full: PortPoolDict = switchyard.init(
        p2,
        port_start=20000,
        range_size=10,
        range_count=16,
        from_repo=repo_path,
        branch="main",
        probe_ports=True,
        env_template=tpl_path,
    )
    ps: int = pool_default["port_start"]
    rs: int = pool_full["range_size"]
    rc: int = pool_full["range_count"]
    _ = (ps, rs, rc)

    rec_plain: RecordDict = switchyard.claim(p1, "alpha", probe_ports=True, ttl=120)
    rec_block: RecordDict = switchyard.claim(
        p2,
        "alpha-block",
        wait=True,
        wait_for=60,
        transport=transport_fn,
        probe_ports=False,
        ttl=120,
        block=True,
        poll_ms=100,
    )
    out_wait: ClaimOutcomeDict = switchyard.claim(
        p1,
        "alpha-wait",
        wait=True,
        wait_for=30,
        transport=transport_fn,
        ttl=60,
    )

    rec_prof: RecordDict = switchyard.claim_profile(
        p2, "beta", "standard", probe_ports=False, ttl=None
    )
    rec_prof_block: RecordDict = switchyard.claim_profile(
        p1,
        "beta-block",
        "lean",
        wait=True,
        wait_for=15,
        transport=transport_fn,
        block=True,
        poll_ms=200,
    )
    out_prof_wait: ClaimOutcomeDict = switchyard.claim_profile(
        p2, "beta-wait", "roomy", wait=True
    )

    rec_routed: RecordDict = switchyard.claim_routed(
        p1,
        "gamma",
        "Run one server.",
        "lean",
        transport=transport_fn,
        probe_ports=True,
        ttl=300,
    )
    rec_routed_block: RecordDict = switchyard.claim_routed(
        p2,
        "gamma-block",
        "Run four workers.",
        "standard",
        transport=transport_fn,
        wait=True,
        wait_for=45,
        block=True,
        poll_ms=250,
    )
    out_routed_wait: ClaimOutcomeDict = switchyard.claim_routed(
        p1,
        "gamma-wait",
        "Run shards.",
        "lean",
        transport=None,
        wait=True,
    )
    _ = (
        rec_block,
        out_wait,
        rec_prof,
        rec_prof_block,
        out_prof_wait,
        rec_routed,
        rec_routed_block,
        out_routed_wait,
    )

    r_agent: str = rec_plain["agent"]
    r_branch: str = rec_plain["branch"]
    r_wt: str = rec_plain["worktree"]
    r_pstart: int = rec_plain["port_start"]
    r_pend: int = rec_plain["port_end"]
    r_db: str = rec_plain["database"]
    r_env: str = rec_plain["env_file"]
    r_cat: str = rec_plain["claimed_at"]
    r_exp: str | None = rec_plain.get("expires_at")
    _ = (r_agent, r_branch, r_wt, r_pstart, r_pend, r_db, r_env, r_cat, r_exp)

    rec_min_lit: RecordDict = {
        "agent": "a",
        "branch": "switchyard/a",
        "worktree": "worktrees/a",
        "port_start": 20000,
        "port_end": 20009,
        "database": "switchyard_a",
        "env_file": "worktrees/a/.env.switchyard",
        "claimed_at": "2026-11-29T00:00:00+00:00",
    }
    rec_ttl_lit: RecordDict = {
        "agent": "b",
        "branch": "switchyard/b",
        "worktree": "worktrees/b",
        "port_start": 20010,
        "port_end": 20019,
        "database": "switchyard_b",
        "env_file": "worktrees/b/.env.switchyard",
        "claimed_at": "2026-11-29T00:00:00+00:00",
        "expires_at": "2026-11-29T01:00:00+00:00",
    }
    _ = (rec_min_lit, rec_ttl_lit)

    renewed: RenewReportDict = switchyard.renew(p2, "alpha", ttl=600)
    ren_agent: str = renewed["agent"]
    ren_exp: str = renewed["expires_at"]
    _ = (ren_agent, ren_exp)

    rel_out: ClaimOutcomeDict = switchyard.release(
        p1, "alpha", keep_branch=True, safe=True
    )
    rel_agent: str = rel_out["agent"]
    wait_lit: WaitDict = {
        "agent": "w",
        "profile": "plain",
        "recorded_at": "2026-11-29T00:00:00+00:00",
        "wait_for": 60,
        "score": 8,
        "confidence": 0.9,
        "model": "jev-1.13.0",
        "fallback": "none",
    }
    out_from_rec: ClaimOutcomeDict = rec_plain
    out_from_wait: ClaimOutcomeDict = wait_lit
    _ = (rel_agent, out_from_rec, out_from_wait)

    rel_rep: ReleaseReportDict = switchyard.release_with_report(
        p2, "beta", keep_branch=False, safe=False
    )
    rr_outcome: str = rel_rep["outcome"]
    rr_agent: str = rel_rep["agent"]
    rr_kept: bool = rel_rep["kept_branch"]
    rr_rec: RecordDict | None = rel_rep["record"]
    rr_wait: WaitDict | None = rel_rep["wait"]
    rr_fail: list[str] = rel_rep["furnishing_failures"]
    _ = (rr_outcome, rr_agent, rr_kept, rr_rec, rr_wait, rr_fail)

    st: StatusReportDict = switchyard.status(p1, "gamma")
    st_agent: str = st["agent"]
    st_state: str = st["status"]
    st_rec: RecordDict | None = st["record"]
    st_wait: WaitDict | None = st["wait"]
    st_dirty: bool | None = st["dirty"]
    st_ahead: int | None = st["ahead_commits"]
    _ = (st_agent, st_state, st_rec, st_wait, st_dirty, st_ahead)

    doc: DoctorReportDict = switchyard.doctor(p2, fix=True, prune_expired=True)
    d_ok: bool = doc["ok"]
    d_fixed: int = doc["fixed"]
    d_issues: list[DoctorIssueDict] = doc["issues"]
    d_kept: list[str] = doc["kept_branches"]
    d_quar: list[str] = doc["quarantined_worktrees"]
    d_pruned: list[str] = doc["pruned_expired"]
    for issue in d_issues:
        i_kind: str = issue["kind"]
        i_target: str = issue["target"]
        i_detail: str = issue["detail"]
        i_fixed: bool = issue["fixed"]
        _ = (i_kind, i_target, i_detail, i_fixed)
    _ = (d_ok, d_fixed, d_kept, d_quar, d_pruned)

    claims: list[RecordDict] = switchyard.list(p1)
    waits: list[WaitDict] = switchyard.queue(p2)
    for w in waits:
        w_agent: str = w["agent"]
        w_prof: str = w["profile"]
        w_rec_at: str = w["recorded_at"]
        w_bound: int | None = w["wait_for"]
        w_score: int | None = w["score"]
        w_conf: float | None = w["confidence"]
        w_model: str | None = w["model"]
        w_fb: str = w["fallback"]
        _ = (claims, w_agent, w_prof, w_rec_at, w_bound, w_score, w_conf, w_model, w_fb)

    err_classes: tuple[type[SwitchyardError], ...] = (
        SwitchyardError,
        RefusalError,
        NotInitialisedError,
        CorruptRegistryError,
        InvalidNameError,
    )
    for cls in err_classes:
        assert issubclass(cls, Exception)
