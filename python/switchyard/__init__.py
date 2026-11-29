"""switchyard, a worktree and port orchestrator with a Rust core.

This package is the thin Python face of the switchyard library.
Each function calls the library and returns the facts the command
line prints as plain dictionaries, across init, claim, claim_profile,
claim_routed, renew, list, queue, release, release_with_report,
status, and doctor, with list and queue returning one dictionary for
each standing claim or wait. A refusal from the library raises a
subclass of SwitchyardError carrying the same message text the
command line prints. RefusalError covers the plain refusals,
NotInitialisedError an uninitialised stack, CorruptRegistryError a
corrupt registry or config, and InvalidNameError an agent name the
library rejects, mirroring the exit classes the command line reports.
An argument of the wrong shape raises TypeError instead, a boolean
where an integer stands, a non-boolean where a strict boolean stands,
a value passed by position for an argument that stands keyword-only,
or a value of a wrong type in a pool argument, in a lease bound, or
in a wait bound beside a claim that waits.
"""

import os
from typing import Callable, List, Literal, Optional, TypedDict, Union

StrPath = Union[str, os.PathLike[str]]
TransportCallable = Callable[[str], str]


class PortPoolDict(TypedDict):
    port_start: int
    range_size: int
    range_count: int


class _RecordRequired(TypedDict):
    agent: str
    branch: str
    worktree: str
    port_start: int
    port_end: int
    database: str
    env_file: str
    claimed_at: str


class RecordDict(_RecordRequired, total=False):
    expires_at: str


class WaitDict(TypedDict):
    agent: str
    profile: str
    recorded_at: str
    wait_for: Optional[int]
    score: Optional[int]
    confidence: Optional[float]
    model: Optional[str]
    fallback: str


ClaimOutcomeDict = Union[RecordDict, WaitDict]


class RenewReportDict(TypedDict):
    agent: str
    expires_at: str


class ReleaseReportDict(TypedDict):
    outcome: Literal["released", "cancelled"]
    agent: str
    kept_branch: bool
    record: Optional[RecordDict]
    wait: Optional[WaitDict]
    furnishing_failures: List[str]


class DoctorIssueDict(TypedDict):
    kind: str
    target: str
    detail: str
    fixed: bool


class DoctorReportDict(TypedDict):
    ok: bool
    fixed: int
    issues: List[DoctorIssueDict]
    kept_branches: List[str]
    quarantined_worktrees: List[str]
    pruned_expired: List[str]


class StatusReportDict(TypedDict):
    agent: str
    status: Literal["claimed", "waiting", "absent"]
    record: Optional[RecordDict]
    wait: Optional[WaitDict]
    dirty: Optional[bool]
    ahead_commits: Optional[int]


from ._switchyard import (  # noqa: E402
    CorruptRegistryError,
    InvalidNameError,
    NotInitialisedError,
    RefusalError,
    SwitchyardError,
    claim,
    claim_profile,
    claim_routed,
    doctor,
    init,
    list,
    queue,
    release,
    release_with_report,
    renew,
    status,
)

__all__ = [
    "ClaimOutcomeDict",
    "CorruptRegistryError",
    "DoctorIssueDict",
    "DoctorReportDict",
    "InvalidNameError",
    "NotInitialisedError",
    "PortPoolDict",
    "RecordDict",
    "RefusalError",
    "ReleaseReportDict",
    "RenewReportDict",
    "StatusReportDict",
    "StrPath",
    "SwitchyardError",
    "TransportCallable",
    "WaitDict",
    "__version__",
    "claim",
    "claim_profile",
    "claim_routed",
    "doctor",
    "init",
    "list",
    "queue",
    "release",
    "release_with_report",
    "renew",
    "status",
]

__version__ = "1.0.0"
