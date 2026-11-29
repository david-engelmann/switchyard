import builtins
import os
import sys
from typing import Callable, Literal, TypedDict, overload

if sys.version_info >= (3, 10):
    from typing import TypeAlias
else:
    from typing_extensions import TypeAlias

StrPath: TypeAlias = str | os.PathLike[str]
TransportCallable: TypeAlias = Callable[[str], str]

class SwitchyardError(Exception): ...
class RefusalError(SwitchyardError): ...
class NotInitialisedError(SwitchyardError): ...
class CorruptRegistryError(SwitchyardError): ...
class InvalidNameError(SwitchyardError): ...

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
    wait_for: int | None
    score: int | None
    confidence: float | None
    model: str | None
    fallback: str

ClaimOutcomeDict: TypeAlias = RecordDict | WaitDict

class RenewReportDict(TypedDict):
    agent: str
    expires_at: str

class ReleaseReportDict(TypedDict):
    outcome: Literal["released", "cancelled"]
    agent: str
    kept_branch: bool
    record: RecordDict | None
    wait: WaitDict | None
    furnishing_failures: builtins.list[str]

class DoctorIssueDict(TypedDict):
    kind: str
    target: str
    detail: str
    fixed: bool

class DoctorReportDict(TypedDict):
    ok: bool
    fixed: int
    issues: builtins.list[DoctorIssueDict]
    kept_branches: builtins.list[str]
    quarantined_worktrees: builtins.list[str]
    pruned_expired: builtins.list[str]

class StatusReportDict(TypedDict):
    agent: str
    status: Literal["claimed", "waiting", "absent"]
    record: RecordDict | None
    wait: WaitDict | None
    dirty: bool | None
    ahead_commits: int | None

def init(
    stack: StrPath,
    *,
    port_start: int | None = None,
    range_size: int | None = None,
    range_count: int | None = None,
    from_repo: StrPath | None = None,
    branch: str | None = None,
    probe_ports: bool = False,
    env_template: StrPath | None = None,
) -> PortPoolDict: ...

@overload
def claim(
    stack: StrPath,
    agent: str,
    *,
    wait: Literal[False] = False,
    wait_for: int | None = None,
    transport: TransportCallable | None = None,
    probe_ports: bool = False,
    ttl: int | None = None,
    block: Literal[False] = False,
    poll_ms: int | None = None,
) -> RecordDict: ...
@overload
def claim(
    stack: StrPath,
    agent: str,
    *,
    wait: Literal[True],
    wait_for: int | None = None,
    transport: TransportCallable | None = None,
    probe_ports: bool = False,
    ttl: int | None = None,
    block: Literal[True],
    poll_ms: int | None = None,
) -> RecordDict: ...
@overload
def claim(
    stack: StrPath,
    agent: str,
    *,
    wait: bool = False,
    wait_for: int | None = None,
    transport: TransportCallable | None = None,
    probe_ports: bool = False,
    ttl: int | None = None,
    block: bool = False,
    poll_ms: int | None = None,
) -> ClaimOutcomeDict: ...

@overload
def claim_profile(
    stack: StrPath,
    agent: str,
    profile: str,
    *,
    wait: Literal[False] = False,
    wait_for: int | None = None,
    transport: TransportCallable | None = None,
    probe_ports: bool = False,
    ttl: int | None = None,
    block: Literal[False] = False,
    poll_ms: int | None = None,
) -> RecordDict: ...
@overload
def claim_profile(
    stack: StrPath,
    agent: str,
    profile: str,
    *,
    wait: Literal[True],
    wait_for: int | None = None,
    transport: TransportCallable | None = None,
    probe_ports: bool = False,
    ttl: int | None = None,
    block: Literal[True],
    poll_ms: int | None = None,
) -> RecordDict: ...
@overload
def claim_profile(
    stack: StrPath,
    agent: str,
    profile: str,
    *,
    wait: bool = False,
    wait_for: int | None = None,
    transport: TransportCallable | None = None,
    probe_ports: bool = False,
    ttl: int | None = None,
    block: bool = False,
    poll_ms: int | None = None,
) -> ClaimOutcomeDict: ...

@overload
def claim_routed(
    stack: StrPath,
    agent: str,
    description: str,
    default_profile: str,
    *,
    transport: TransportCallable | None = None,
    wait: Literal[False] = False,
    wait_for: int | None = None,
    probe_ports: bool = False,
    ttl: int | None = None,
    block: Literal[False] = False,
    poll_ms: int | None = None,
) -> RecordDict: ...
@overload
def claim_routed(
    stack: StrPath,
    agent: str,
    description: str,
    default_profile: str,
    *,
    transport: TransportCallable | None = None,
    wait: Literal[True],
    wait_for: int | None = None,
    probe_ports: bool = False,
    ttl: int | None = None,
    block: Literal[True],
    poll_ms: int | None = None,
) -> RecordDict: ...
@overload
def claim_routed(
    stack: StrPath,
    agent: str,
    description: str,
    default_profile: str,
    *,
    transport: TransportCallable | None = None,
    wait: bool = False,
    wait_for: int | None = None,
    probe_ports: bool = False,
    ttl: int | None = None,
    block: bool = False,
    poll_ms: int | None = None,
) -> ClaimOutcomeDict: ...

def renew(
    stack: StrPath,
    agent: str,
    *,
    ttl: int,
) -> RenewReportDict: ...

def release(
    stack: StrPath,
    agent: str,
    *,
    keep_branch: bool = False,
    safe: bool = False,
) -> ClaimOutcomeDict: ...

def release_with_report(
    stack: StrPath,
    agent: str,
    *,
    keep_branch: bool = False,
    safe: bool = False,
) -> ReleaseReportDict: ...

def status(
    stack: StrPath,
    agent: str,
) -> StatusReportDict: ...

def doctor(
    stack: StrPath,
    *,
    fix: bool = False,
    prune_expired: bool = False,
) -> DoctorReportDict: ...

def list(
    stack: StrPath,
) -> builtins.list[RecordDict]: ...

def queue(
    stack: StrPath,
) -> builtins.list[WaitDict]: ...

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
__version__: str
