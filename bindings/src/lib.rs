//! The thin Python binding over the switchyard crate.
//!
//! Every rule lives in the library this crate wraps. The functions
//! here translate Python values into the library arguments, call
//! the one library function each one names, and translate the
//! result or the refusal back, and nothing else. Each call runs
//! detached from the interpreter, so the filesystem and lock and
//! git work inside a call never stalls the other threads of the
//! calling process while it waits. A library refusal
//! becomes a Python exception carrying the same message text the
//! command line prints, under a subclass of SwitchyardError picked
//! by the exit class of the refusal, so a Python caller can tell a
//! validation failure from a plain refusal from a corrupt registry
//! by the subclass it catches, where a shell caller tells the
//! plain refusals from the named classes by exit code and the named
//! classes apart by the message text alone.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use pyo3::create_exception;
use pyo3::exceptions::{PyKeyboardInterrupt, PyOverflowError, PySystemExit, PyTypeError};
use pyo3::prelude::*;
use pyo3::types::{PyBool, PyDict, PyInt, PyList};

use switchyard_core::{
    format_furnishing_failure, AgentStatus, ClaimCallOptions, ClaimOutcome, DoctorOptions,
    DoctorReport, Error, InitOptions, PollWaitStep, Record, ReleaseOptions, ReleaseOutcome,
    ReleaseReport, RenewReport, Wait, DEFAULT_POLL_MS,
};

create_exception!(switchyard, SwitchyardError, pyo3::exceptions::PyException);
create_exception!(switchyard, RefusalError, SwitchyardError);
create_exception!(switchyard, NotInitialisedError, SwitchyardError);
create_exception!(switchyard, CorruptRegistryError, SwitchyardError);
create_exception!(switchyard, InvalidNameError, SwitchyardError);

fn to_py_error(error: Error) -> PyErr {
    let message = error.message().to_string();
    match error {
        Error::Plain(_) | Error::Io(_) => RefusalError::new_err(message),
        Error::NotInitialised(_) => NotInitialisedError::new_err(message),
        Error::Corrupt(_) => CorruptRegistryError::new_err(message),
        Error::InvalidName(_) => InvalidNameError::new_err(message),
    }
}

fn record_dict(py: Python<'_>, record: &Record) -> PyResult<Py<PyDict>> {
    let dict = PyDict::new(py);
    dict.set_item("agent", &record.agent)?;
    dict.set_item("branch", &record.branch)?;
    dict.set_item("worktree", &record.worktree)?;
    dict.set_item("port_start", record.port_start)?;
    dict.set_item("port_end", record.port_end)?;
    dict.set_item("database", &record.database)?;
    dict.set_item("env_file", &record.env_file)?;
    dict.set_item("claimed_at", &record.claimed_at)?;
    if let Some(expires_at) = &record.expires_at {
        dict.set_item("expires_at", expires_at)?;
    }
    Ok(dict.unbind())
}

fn wait_dict(py: Python<'_>, wait: &Wait) -> PyResult<Py<PyDict>> {
    let dict = PyDict::new(py);
    dict.set_item("agent", &wait.agent)?;
    dict.set_item("profile", &wait.profile)?;
    dict.set_item("recorded_at", &wait.recorded_at)?;
    dict.set_item("wait_for", wait.wait_for)?;
    dict.set_item("score", wait.score)?;
    dict.set_item("confidence", wait.confidence)?;
    dict.set_item("model", &wait.model)?;
    dict.set_item("fallback", &wait.fallback)?;
    Ok(dict.unbind())
}

fn outcome_dict(py: Python<'_>, outcome: &ClaimOutcome) -> PyResult<Py<PyDict>> {
    match outcome {
        ClaimOutcome::Claim(record) => record_dict(py, record),
        ClaimOutcome::Wait(wait) => wait_dict(py, wait),
    }
}

fn extraction_refusal(error: PyErr, py: Python<'_>, name: &str, width: u32) -> PyErr {
    if error.is_instance_of::<PyOverflowError>(py) {
        RefusalError::new_err(format!("{name} must fit in a {width}-bit integer"))
    } else {
        error
    }
}

fn wait_bound(wait: bool, wait_for: Option<&Bound<'_, PyAny>>) -> PyResult<Option<i64>> {
    match wait_for {
        None => Ok(None),
        Some(value) if value.is_instance_of::<PyBool>() => Err(PyTypeError::new_err(
            "wait_for must be an integer, not a boolean",
        )),
        Some(value) => {
            if !wait {
                return Err(RefusalError::new_err("wait_for stands only beside wait"));
            }
            let bound = value
                .extract::<i64>()
                .map_err(|error| extraction_refusal(error, value.py(), "wait_for", 64))?;
            Ok(Some(bound))
        }
    }
}

fn transport_bound(wait: bool, transport: Option<&Py<PyAny>>) -> PyResult<()> {
    if !wait && transport.is_some() {
        return Err(RefusalError::new_err("transport stands only beside wait"));
    }
    Ok(())
}

fn optional_ttl_argument(ttl: Option<&Bound<'_, PyAny>>) -> PyResult<Option<i64>> {
    match ttl {
        None => Ok(None),
        Some(value) if value.is_instance_of::<PyBool>() => Err(PyTypeError::new_err(
            "ttl must be an integer, not a boolean",
        )),
        Some(value) if !value.is_instance_of::<PyInt>() => {
            Err(PyTypeError::new_err("ttl must be an integer"))
        }
        Some(value) => {
            let seconds = value
                .extract::<i64>()
                .map_err(|error| extraction_refusal(error, value.py(), "ttl", 64))?;
            switchyard_core::validate_required_ttl(seconds).map_err(to_py_error)?;
            Ok(Some(seconds))
        }
    }
}

fn required_ttl_argument(value: &Bound<'_, PyAny>) -> PyResult<i64> {
    if value.is_instance_of::<PyBool>() {
        return Err(PyTypeError::new_err(
            "ttl must be an integer, not a boolean",
        ));
    }
    if !value.is_instance_of::<PyInt>() {
        return Err(PyTypeError::new_err("ttl must be an integer"));
    }
    let seconds = value
        .extract::<i64>()
        .map_err(|error| extraction_refusal(error, value.py(), "ttl", 64))?;
    switchyard_core::validate_required_ttl(seconds).map_err(to_py_error)?;
    Ok(seconds)
}

fn poll_ms_argument(wait: bool, block: bool, poll_ms: Option<&Bound<'_, PyAny>>) -> PyResult<u64> {
    if block && !wait {
        return Err(RefusalError::new_err("block stands only beside wait"));
    }
    match poll_ms {
        None => Ok(DEFAULT_POLL_MS),
        Some(value) if value.is_instance_of::<PyBool>() => Err(PyTypeError::new_err(
            "poll_ms must be an integer, not a boolean",
        )),
        Some(value) if !value.is_instance_of::<PyInt>() => {
            Err(PyTypeError::new_err("poll_ms must be an integer"))
        }
        Some(value) => {
            if !block {
                return Err(RefusalError::new_err("poll_ms stands only beside block"));
            }
            let raw = value
                .extract::<i64>()
                .map_err(|error| extraction_refusal(error, value.py(), "poll_ms", 64))?;
            if raw <= 0 {
                return Err(to_py_error(switchyard_core::Error::Plain(format!(
                    "poll_ms must be between {} and {} milliseconds, not {raw}",
                    switchyard_core::MIN_POLL_MS,
                    switchyard_core::MAX_POLL_MS
                ))));
            }
            let ms = raw as u64;
            switchyard_core::validate_poll_ms(ms).map_err(to_py_error)?;
            Ok(ms)
        }
    }
}

fn pool_argument(value: Option<&Bound<'_, PyAny>>, name: &str, default: i64) -> PyResult<i128> {
    match value {
        None => Ok(i128::from(default)),
        Some(value) if value.is_instance_of::<PyBool>() => Err(PyTypeError::new_err(format!(
            "{name} must be an integer, not a boolean"
        ))),
        Some(value) => value
            .extract::<i128>()
            .map_err(|error| extraction_refusal(error, value.py(), name, 128)),
    }
}

fn default_false() -> Py<PyAny> {
    Python::attach(|py| PyBool::new(py, false).to_owned().into_any().unbind())
}

fn bool_argument(py: Python<'_>, value: &Py<PyAny>, name: &str) -> PyResult<bool> {
    let bound = value.bind(py);
    if !bound.is_exact_instance_of::<PyBool>() {
        return Err(PyTypeError::new_err(format!("{name} must be a boolean")));
    }
    bound.extract::<bool>()
}

fn check_python_interrupt(
    py: Python<'_>,
    stack: &Path,
    agent: &str,
) -> Option<PyResult<Py<PyDict>>> {
    match py.check_signals() {
        Ok(()) => None,
        Err(py_err) => Some(
            match py.detach(|| switchyard_core::poll_wait_step(stack, agent, true)) {
                Ok((PollWaitStep::Claimed(record), _)) => record_dict(py, &record),
                Ok(_) => Err(py_err),
                Err(cleanup_err) => {
                    let err = to_py_error(cleanup_err);
                    err.set_cause(py, Some(py_err));
                    Err(err)
                }
            },
        ),
    }
}

fn finish_waiting_claim(
    py: Python<'_>,
    stack: &Path,
    agent: &str,
    outcome: ClaimOutcome,
    block: bool,
    poll_ms: u64,
) -> PyResult<Py<PyDict>> {
    if !block {
        return outcome_dict(py, &outcome);
    }
    if let ClaimOutcome::Claim(record) = outcome {
        // A Python signal that arrived while initial furnishing ran
        // stands pending against the interpreter and would raise at
        // the call boundary in place of the record. The claim stands
        // furnished, so the pending signal is drained by this closing
        // check and the record is returned, matching the Claimed poll
        // arm and check_python_interrupt.
        match py.check_signals() {
            Ok(()) | Err(_) => return record_dict(py, &record),
        }
    }
    loop {
        if let Some(settled) = check_python_interrupt(py, stack, agent) {
            return settled;
        }
        py.detach(|| std::thread::sleep(Duration::from_millis(poll_ms)));
        if let Some(settled) = check_python_interrupt(py, stack, agent) {
            return settled;
        }
        let (step, _) = py
            .detach(|| switchyard_core::poll_wait_step(stack, agent, false))
            .map_err(to_py_error)?;
        match step {
            PollWaitStep::Claimed(record) => {
                // A Python signal that arrived while this poll step
                // furnished the claim stands pending against the
                // interpreter and would raise at the call boundary
                // in place of the record. The claim stands
                // furnished, so the pending signal is drained by
                // this closing check and the record is returned,
                // the same precedence a furnished claim holds over
                // a pending interrupt in check_python_interrupt.
                match py.check_signals() {
                    Ok(()) | Err(_) => return record_dict(py, &record),
                }
            }
            PollWaitStep::StillWaiting => continue,
            PollWaitStep::Gone => {
                return Err(RefusalError::new_err(format!(
                    "waiting claim for {agent} is no longer queued, its wait bound expired or it was cancelled"
                )));
            }
            PollWaitStep::Cancelled(_) => unreachable!("non-interrupted poll never cancels"),
        }
    }
}

/// Create a stack at the given path and return its port pool.
///
/// The pool arguments default to the values the library records
/// as DEFAULT_PORT_START and DEFAULT_RANGE_SIZE and
/// DEFAULT_RANGE_COUNT, resolved from the library itself. The
/// pool arguments stand keyword-only, so no caller can place
/// one in another's slot by position.
#[allow(clippy::too_many_arguments)]
#[pyfunction]
#[pyo3(
    signature = (
        stack,
        *,
        port_start = None,
        range_size = None,
        range_count = None,
        from_repo = None,
        branch = None,
        probe_ports = default_false(),
        env_template = None
    ),
    text_signature = "(stack, *, port_start=None, range_size=None, range_count=None, from_repo=None, branch=None, probe_ports=False, env_template=None)"
)]
fn init(
    py: Python<'_>,
    stack: PathBuf,
    port_start: Option<Bound<'_, PyAny>>,
    range_size: Option<Bound<'_, PyAny>>,
    range_count: Option<Bound<'_, PyAny>>,
    from_repo: Option<PathBuf>,
    branch: Option<String>,
    probe_ports: Py<PyAny>,
    env_template: Option<PathBuf>,
) -> PyResult<Py<PyDict>> {
    let probe_ports = bool_argument(py, &probe_ports, "probe_ports")?;
    let port_start = pool_argument(
        port_start.as_ref(),
        "port_start",
        switchyard_core::DEFAULT_PORT_START,
    )?;
    let range_size = pool_argument(
        range_size.as_ref(),
        "range_size",
        switchyard_core::DEFAULT_RANGE_SIZE,
    )?;
    let range_count = pool_argument(
        range_count.as_ref(),
        "range_count",
        switchyard_core::DEFAULT_RANGE_COUNT,
    )?;
    let options = InitOptions {
        from_repo,
        branch,
        probe_ports,
        env_template,
    };
    let pool = py
        .detach(|| {
            switchyard_core::init_stack_with_options(
                &stack,
                port_start,
                range_size,
                range_count,
                &options,
            )
        })
        .map_err(to_py_error)?;
    let dict = PyDict::new(py);
    dict.set_item("port_start", pool.start)?;
    dict.set_item("range_size", pool.range_size)?;
    dict.set_item("range_count", pool.range_count)?;
    Ok(dict.unbind())
}

/// Allocate a worktree, a port range, a database, and an env file
/// for one agent in the stack at the given path. With the wait
/// option standing, the claim waits exactly as a command line
/// claim with --wait waits and returns the wait record where it
/// waited (or blocks until settled when `block` is True), and the
/// transport callable is consulted for the scoring question only
/// where the claim waits. A transport supplied beside a claim
/// that does not wait is refused by name, mirroring the command
/// line's refusal of a judge command beside a claim that neither
/// describes nor waits. The optional arguments stand keyword-only,
/// as in every claim function of this binding, so no caller can
/// place one in another's slot.
#[allow(clippy::too_many_arguments)]
#[pyfunction]
#[pyo3(
    signature = (
        stack,
        agent,
        *,
        wait = false,
        wait_for = None,
        transport = None,
        probe_ports = default_false(),
        ttl = None,
        block = default_false(),
        poll_ms = None
    ),
    text_signature = "(stack, agent, *, wait=False, wait_for=None, transport=None, probe_ports=False, ttl=None, block=False, poll_ms=None)"
)]
fn claim(
    py: Python<'_>,
    stack: PathBuf,
    agent: &str,
    wait: bool,
    wait_for: Option<Bound<'_, PyAny>>,
    transport: Option<Py<PyAny>>,
    probe_ports: Py<PyAny>,
    ttl: Option<Bound<'_, PyAny>>,
    block: Py<PyAny>,
    poll_ms: Option<Bound<'_, PyAny>>,
) -> PyResult<Py<PyDict>> {
    let probe_ports = bool_argument(py, &probe_ports, "probe_ports")?;
    let block = bool_argument(py, &block, "block")?;
    let bound = wait_bound(wait, wait_for.as_ref())?;
    let ttl = optional_ttl_argument(ttl.as_ref())?;
    let poll_ms = poll_ms_argument(wait, block, poll_ms.as_ref())?;
    transport_bound(wait, transport.as_ref())?;
    let options = ClaimCallOptions { probe_ports, ttl };
    if !wait {
        let (record, _) = py
            .detach(|| switchyard_core::claim_with_call_options(&stack, agent, options))
            .map_err(to_py_error)?;
        return record_dict(py, &record);
    }
    let stack = switchyard_core::resolve_path(&stack);
    let transport = wrapped_transport(transport);
    let (outcome, _) = py
        .detach(|| {
            switchyard_core::claim_waiting_with_call_options(
                &stack,
                agent,
                bound,
                lent_transport(&transport),
                options,
            )
        })
        .map_err(to_py_error)?;
    raise_held(&transport)?;
    finish_waiting_claim(py, &stack, agent, outcome, block, poll_ms)
}

/// Allocate a claim under a named declared profile, with no
/// consultation at all, by the same path a plain claim takes with
/// the draw of the profile. An unknown profile name is refused
/// with the message the command line prints for it. With the wait
/// option standing, the claim waits exactly as a command line
/// claim with --wait waits (or blocks until settled when `block`
/// is True). A transport supplied beside a claim that does not
/// wait is refused by name, as in claim. The optional arguments
/// stand keyword-only, as in claim.
#[allow(clippy::too_many_arguments)]
#[pyfunction]
#[pyo3(
    signature = (
        stack,
        agent,
        profile,
        *,
        wait = false,
        wait_for = None,
        transport = None,
        probe_ports = default_false(),
        ttl = None,
        block = default_false(),
        poll_ms = None
    ),
    text_signature = "(stack, agent, profile, *, wait=False, wait_for=None, transport=None, probe_ports=False, ttl=None, block=False, poll_ms=None)"
)]
fn claim_profile(
    py: Python<'_>,
    stack: PathBuf,
    agent: &str,
    profile: &str,
    wait: bool,
    wait_for: Option<Bound<'_, PyAny>>,
    transport: Option<Py<PyAny>>,
    probe_ports: Py<PyAny>,
    ttl: Option<Bound<'_, PyAny>>,
    block: Py<PyAny>,
    poll_ms: Option<Bound<'_, PyAny>>,
) -> PyResult<Py<PyDict>> {
    let probe_ports = bool_argument(py, &probe_ports, "probe_ports")?;
    let block = bool_argument(py, &block, "block")?;
    let bound = wait_bound(wait, wait_for.as_ref())?;
    let ttl = optional_ttl_argument(ttl.as_ref())?;
    let poll_ms = poll_ms_argument(wait, block, poll_ms.as_ref())?;
    transport_bound(wait, transport.as_ref())?;
    let profile = switchyard_core::profile_named(profile).map_err(to_py_error)?;
    let options = ClaimCallOptions { probe_ports, ttl };
    if !wait {
        let (record, _) = py
            .detach(|| {
                switchyard_core::claim_profile_with_call_options(&stack, agent, profile, options)
            })
            .map_err(to_py_error)?;
        return record_dict(py, &record);
    }
    let stack = switchyard_core::resolve_path(&stack);
    let transport = wrapped_transport(transport);
    let (outcome, _) = py
        .detach(|| {
            switchyard_core::claim_profile_waiting_with_call_options(
                &stack,
                agent,
                profile,
                bound,
                lent_transport(&transport),
                options,
            )
        })
        .map_err(to_py_error)?;
    raise_held(&transport)?;
    finish_waiting_claim(py, &stack, agent, outcome, block, poll_ms)
}

struct CallableTransport {
    callable: Py<PyAny>,
    held: Mutex<Option<PyErr>>,
}

impl CallableTransport {
    fn take_held(&self) -> Option<PyErr> {
        self.held.lock().ok().and_then(|mut held| held.take())
    }
}

impl switchyard_core::JudgeTransport for CallableTransport {
    fn consult(&self, request: &str) -> Result<String, String> {
        Python::attach(|py| {
            let reply = match self.callable.call1(py, (request,)) {
                Ok(reply) => reply,
                Err(error) => {
                    let failure = format!("the transport callable raised, {error}");
                    if error.is_instance_of::<PyKeyboardInterrupt>(py)
                        || error.is_instance_of::<PySystemExit>(py)
                    {
                        if let Ok(mut held) = self.held.lock() {
                            *held = Some(error);
                        }
                    }
                    return Err(failure);
                }
            };
            reply
                .extract::<String>(py)
                .map_err(|_| "the transport callable returned a value that is not text".to_string())
        })
    }
}

fn wrapped_transport(transport: Option<Py<PyAny>>) -> Option<CallableTransport> {
    transport.map(|callable| CallableTransport {
        callable,
        held: Mutex::new(None),
    })
}

fn raise_held(transport: &Option<CallableTransport>) -> PyResult<()> {
    if let Some(transport) = transport {
        if let Some(error) = transport.take_held() {
            return Err(error);
        }
    }
    Ok(())
}

fn lent_transport(
    transport: &Option<CallableTransport>,
) -> Option<&dyn switchyard_core::JudgeTransport> {
    transport
        .as_ref()
        .map(|transport| transport as &dyn switchyard_core::JudgeTransport)
}

/// Allocate a claim whose profile a model settles from a job
/// description. The transport argument is a callable standing
/// behind the library seam, and leaving it out configures no
/// transport at all, so the claim lands on its declared default
/// under the no transport class exactly as a routed claim from the
/// command line with no judge command does. With the wait option
/// standing, the claim waits exactly as a command line claim with
/// --wait waits (or blocks until settled when `block` is True),
/// and the same callable answers the scoring question beside the
/// routing question. The optional arguments stand keyword-only,
/// as in every claim function of this binding.
#[allow(clippy::too_many_arguments)]
#[pyfunction]
#[pyo3(
    signature = (
        stack,
        agent,
        description,
        default_profile,
        *,
        transport = None,
        wait = false,
        wait_for = None,
        probe_ports = default_false(),
        ttl = None,
        block = default_false(),
        poll_ms = None
    ),
    text_signature = "(stack, agent, description, default_profile, *, transport=None, wait=False, wait_for=None, probe_ports=False, ttl=None, block=False, poll_ms=None)"
)]
fn claim_routed(
    py: Python<'_>,
    stack: PathBuf,
    agent: &str,
    description: &str,
    default_profile: &str,
    transport: Option<Py<PyAny>>,
    wait: bool,
    wait_for: Option<Bound<'_, PyAny>>,
    probe_ports: Py<PyAny>,
    ttl: Option<Bound<'_, PyAny>>,
    block: Py<PyAny>,
    poll_ms: Option<Bound<'_, PyAny>>,
) -> PyResult<Py<PyDict>> {
    let probe_ports = bool_argument(py, &probe_ports, "probe_ports")?;
    let block = bool_argument(py, &block, "block")?;
    let bound = wait_bound(wait, wait_for.as_ref())?;
    let ttl = optional_ttl_argument(ttl.as_ref())?;
    let poll_ms = poll_ms_argument(wait, block, poll_ms.as_ref())?;
    let default = switchyard_core::profile_named(default_profile).map_err(to_py_error)?;
    let options = ClaimCallOptions { probe_ports, ttl };
    let transport = wrapped_transport(transport);
    if wait {
        let stack = switchyard_core::resolve_path(&stack);
        let (outcome, _) = py
            .detach(|| {
                switchyard_core::claim_routed_waiting_with_call_options(
                    &stack,
                    agent,
                    description,
                    default,
                    bound,
                    lent_transport(&transport),
                    options,
                )
            })
            .map_err(to_py_error)?;
        raise_held(&transport)?;
        return finish_waiting_claim(py, &stack, agent, outcome, block, poll_ms);
    }
    let (record, _) = py
        .detach(|| {
            switchyard_core::claim_routed_with_call_options(
                &stack,
                agent,
                description,
                default,
                lent_transport(&transport),
                options,
            )
        })
        .map_err(to_py_error)?;
    raise_held(&transport)?;
    record_dict(py, &record)
}

/// Renew or set the lease ttl in seconds on a standing claim,
/// sweeping expired claims and waits first, under obligation SY-32.
#[pyfunction]
#[pyo3(
    signature = (stack, agent, *, ttl),
    text_signature = "(stack, agent, *, ttl)"
)]
fn renew(
    py: Python<'_>,
    stack: PathBuf,
    agent: &str,
    ttl: Bound<'_, PyAny>,
) -> PyResult<Py<PyDict>> {
    let seconds = required_ttl_argument(&ttl)?;
    let report: RenewReport = py
        .detach(|| switchyard_core::renew_claim(&stack, agent, seconds))
        .map_err(to_py_error)?;
    let dict = PyDict::new(py);
    dict.set_item("agent", &report.agent)?;
    dict.set_item("expires_at", &report.expires_at)?;
    Ok(dict.unbind())
}

/// Return every resource the agent holds in the stack at the
/// given path and remove its record. Where the agent holds only
/// a wait, the release cancels the wait and returns the wait
/// record, under obligation SY-22. Keyword-only `keep_branch`
/// and `safe` flags expose the non-destructive workflows of
/// obligation SY-28.
#[pyfunction]
#[pyo3(signature = (stack, agent, *, keep_branch = false, safe = false))]
fn release(
    py: Python<'_>,
    stack: PathBuf,
    agent: &str,
    keep_branch: bool,
    safe: bool,
) -> PyResult<Py<PyDict>> {
    let options = ReleaseOptions { keep_branch, safe };
    let outcome = py
        .detach(|| switchyard_core::release_with_options(&stack, agent, options))
        .map_err(to_py_error)?;
    match &outcome {
        ReleaseOutcome::Claim(record) => record_dict(py, record),
        ReleaseOutcome::Wait(wait) => wait_dict(py, wait),
    }
}

/// Release an agent with optional `keep_branch` and `safe` flags
/// and return the full release report dictionary including
/// `outcome`, `kept_branch`, `record`, `wait`, and formatted
/// `furnishing_failures`, under obligations SY-25, SY-28, and SY-34.
#[pyfunction]
#[pyo3(
    signature = (stack, agent, *, keep_branch = false, safe = false),
    text_signature = "(stack, agent, *, keep_branch=False, safe=False)"
)]
fn release_with_report(
    py: Python<'_>,
    stack: PathBuf,
    agent: &str,
    keep_branch: bool,
    safe: bool,
) -> PyResult<Py<PyDict>> {
    let options = ReleaseOptions { keep_branch, safe };
    let report: ReleaseReport = py
        .detach(|| switchyard_core::release_report_with_options(&stack, agent, options))
        .map_err(to_py_error)?;
    let failures: Vec<String> = report
        .furnishing_failures
        .iter()
        .map(format_furnishing_failure)
        .collect();
    let dict = PyDict::new(py);
    match &report.outcome {
        ReleaseOutcome::Claim(record) => {
            dict.set_item("outcome", "released")?;
            dict.set_item("agent", &record.agent)?;
            dict.set_item("kept_branch", report.branch_kept)?;
            dict.set_item("record", record_dict(py, record)?)?;
            dict.set_item("wait", py.None())?;
        }
        ReleaseOutcome::Wait(wait) => {
            dict.set_item("outcome", "cancelled")?;
            dict.set_item("agent", &wait.agent)?;
            dict.set_item("kept_branch", false)?;
            dict.set_item("record", py.None())?;
            dict.set_item("wait", wait_dict(py, wait)?)?;
        }
    }
    dict.set_item("furnishing_failures", failures)?;
    Ok(dict.unbind())
}

/// Inspect one agent's claimed, waiting, or absent state read-only
/// without sweeping expired claims or waits, under obligation SY-34.
#[pyfunction]
fn status(py: Python<'_>, stack: PathBuf, agent: &str) -> PyResult<Py<PyDict>> {
    let info: AgentStatus = py
        .detach(|| switchyard_core::agent_status(&stack, agent))
        .map_err(to_py_error)?;
    let dict = PyDict::new(py);
    dict.set_item("agent", &info.agent)?;
    dict.set_item("status", info.status.as_str())?;
    match &info.record {
        Some(record) => dict.set_item("record", record_dict(py, record)?)?,
        None => dict.set_item("record", py.None())?,
    }
    match &info.wait {
        Some(wait) => dict.set_item("wait", wait_dict(py, wait)?)?,
        None => dict.set_item("wait", py.None())?,
    }
    dict.set_item("dirty", info.dirty)?;
    dict.set_item("ahead_commits", info.ahead_commits)?;
    Ok(dict.unbind())
}

fn doctor_dict(py: Python<'_>, report: &DoctorReport) -> PyResult<Py<PyDict>> {
    let dict = PyDict::new(py);
    dict.set_item("ok", report.ok)?;
    dict.set_item("fixed", report.fixed)?;
    let issues = PyList::empty(py);
    for issue in &report.issues {
        let item = PyDict::new(py);
        item.set_item("kind", &issue.kind)?;
        item.set_item("target", &issue.target)?;
        item.set_item("detail", &issue.detail)?;
        item.set_item("fixed", issue.fixed)?;
        issues.append(item)?;
    }
    dict.set_item("issues", issues)?;
    dict.set_item("kept_branches", &report.kept_branches)?;
    dict.set_item("quarantined_worktrees", &report.quarantined_worktrees)?;
    dict.set_item("pruned_expired", &report.pruned_expired)?;
    Ok(dict.unbind())
}

/// Audit stack health under `switchyard.lock`, optionally repairing
/// clean orphan residue when `fix` is True and optionally pruning
/// quarantined `<stack>/expired` entries when `prune_expired` is
/// True, under obligations SY-29 and SY-32.
#[pyfunction]
#[pyo3(
    signature = (stack, *, fix = false, prune_expired = default_false()),
    text_signature = "(stack, *, fix=False, prune_expired=False)"
)]
fn doctor(
    py: Python<'_>,
    stack: PathBuf,
    fix: bool,
    prune_expired: Py<PyAny>,
) -> PyResult<Py<PyDict>> {
    let prune_expired = bool_argument(py, &prune_expired, "prune_expired")?;
    let outcome = py
        .detach(|| {
            switchyard_core::doctor_with_options(&stack, DoctorOptions { fix, prune_expired })
        })
        .map_err(to_py_error)?;
    doctor_dict(py, &outcome.report)
}

/// List the recorded claims of the stack at the given path,
/// derived only from the registry.
#[pyfunction(name = "list")]
fn list_claims(py: Python<'_>, stack: PathBuf) -> PyResult<Vec<Py<PyDict>>> {
    let records = py
        .detach(|| switchyard_core::list_claims(&stack))
        .map_err(to_py_error)?;
    records
        .iter()
        .map(|record| record_dict(py, record))
        .collect()
}

/// List the standing waits of the stack at the given path in
/// offer order, as plain dictionaries carrying the fields of
/// obligation SY-18, under obligation SY-24.
#[pyfunction(name = "queue")]
fn queue(py: Python<'_>, stack: PathBuf) -> PyResult<Vec<Py<PyDict>>> {
    let waits = py
        .detach(|| switchyard_core::list_waits(&stack))
        .map_err(to_py_error)?;
    waits.iter().map(|wait| wait_dict(py, wait)).collect()
}

#[pymodule]
fn _switchyard(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add("SwitchyardError", m.py().get_type::<SwitchyardError>())?;
    m.add("RefusalError", m.py().get_type::<RefusalError>())?;
    m.add(
        "NotInitialisedError",
        m.py().get_type::<NotInitialisedError>(),
    )?;
    m.add(
        "CorruptRegistryError",
        m.py().get_type::<CorruptRegistryError>(),
    )?;
    m.add("InvalidNameError", m.py().get_type::<InvalidNameError>())?;
    m.add_function(wrap_pyfunction!(init, m)?)?;
    m.add_function(wrap_pyfunction!(claim, m)?)?;
    m.add_function(wrap_pyfunction!(claim_profile, m)?)?;
    m.add_function(wrap_pyfunction!(claim_routed, m)?)?;
    m.add_function(wrap_pyfunction!(renew, m)?)?;
    m.add_function(wrap_pyfunction!(release, m)?)?;
    m.add_function(wrap_pyfunction!(release_with_report, m)?)?;
    m.add_function(wrap_pyfunction!(status, m)?)?;
    m.add_function(wrap_pyfunction!(doctor, m)?)?;
    m.add_function(wrap_pyfunction!(list_claims, m)?)?;
    m.add_function(wrap_pyfunction!(queue, m)?)?;
    Ok(())
}
